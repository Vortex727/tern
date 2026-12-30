//! A local terminal's output queue and the thread filling it: it drains the
//! pseudoterminal into the queue, so reading overlaps parsing.
//!
//! macOS hands the master at most 1 KiB per read however much the program
//! wrote, so a thread that woke its consumer per read would wake it per KiB,
//! and every syscall per KiB caps the stream. The master is non-blocking
//! (input that finds no room waits in `port::Port`): after `poll` reports
//! output the thread reads until the pseudoterminal runs dry, up to
//! [`BATCH`], one syscall per KiB. An interactive trickle is queued at once.
//! A stream that filled the kernel queue ([`SATURATED`]) gets
//! [`REFILL_RETRIES`] immediate reads to ride out short refill gaps. Before
//! sleeping for a refill it publishes even a partial batch: an idle parser
//! gets the tail now, and a busy one finds it with the bytes already queued.
//! Thus no poll timeout lies on the path to answering the last query in a
//! burst. A full batch needs neither a refill poll nor a copy into an empty
//! queue; its allocation passes from reader to queue to consumer and back.
//!
//! The queue is bounded: while it holds [`QUEUE_CAP`] bytes the thread reads
//! nothing until the consumer takes them ([`Shared::take`]), so a program
//! that writes faster than its terminal parses (`yes`) blocks on the kernel
//! queue instead of growing memory.
//!
//! On Unix a thread reads only while output flows ([`read_loop`]): it polls
//! the pseudoterminal together with a stop pipe, so a stop ends it between
//! batches with everything it read queued, and after [`IDLE`] without output
//! it hands the pseudoterminal back to the shared poller (`poller`) and ends,
//! so a quiet terminal holds no thread. A `ConPTY` pipe cannot be polled;
//! there the thread ([`Reader`]) blocks in its reads for the terminal's life.

#[cfg(windows)]
use std::io::Read;
#[cfg(windows)]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::{
	fs::File,
	io::PipeReader,
	mem::MaybeUninit,
	os::fd::{AsRawFd as _, RawFd},
	time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex};
use stencil_thread::Wake;
#[cfg(windows)]
use stencil_thread::{Builder, Qos};

/// Most bytes gathered into one batch.
pub(super) const BATCH: usize = 64 * 1024;
/// Largest recycled reader buffer kept in [`Shared`]'s spare slot so idle
/// terminals never retain oversized backlog allocations.
const MAX_SPARE_CAP: usize = BATCH * 2;
/// Bytes gathered that mark the program as streaming: a full kernel queue
/// on macOS, so the writer is waiting for room.
#[cfg(unix)]
const SATURATED: usize = 1024;
/// Initial `EAGAIN` retry probe count before a batch proves it is part of an
/// active stream: catches fast refills without burning 64 syscalls on one-shot
/// 1–15 KiB bursts (a prompt redraw or TUI frame).
#[cfg(unix)]
const INITIAL_REFILL_RETRIES: usize = 8;
/// Immediate reads a streaming batch gets each time the pseudoterminal
/// runs dry, before it waits in `poll`: the writer refills the kernel queue
/// within microseconds, and a failed read is cheaper than a sleep and a
/// wakeup, which on a busy machine may come late enough to stall the
/// writer. Measured with a window drawing the stream: 64 drains `cat`
/// steadiest (median 222 MB/s, worst 210), against 8 (135, worst 58), 16
/// and 32.
#[cfg(unix)]
const REFILL_RETRIES: usize = 64;
/// The longest a streaming batch gathers: well under a frame, so batching
/// never shows.
#[cfg(unix)]
const BATCH_BUDGET: Duration = Duration::from_millis(3);
/// How long a reader thread waits for more output before it parks the
/// pseudoterminal with the poller and ends: a program that prints every few
/// seconds costs one thread start per burst, a quiet one no thread at all.
#[cfg(unix)]
pub(super) const IDLE: Duration = Duration::from_secs(2);
/// The most a terminal's queue holds before its reader stops reading.
///
/// 1 MiB is 16 batches. A consumer parsing faster than the program writes
/// never reaches it, and one that takes the queue once per frame still
/// passes over 100 MB/s at 120 Hz, about what the parser does; beyond that
/// the program is held back by the kernel queue. At most one final read
/// of up to `BATCH` crosses this watermark. The consumer can be parsing
/// the preceding queue while the reader fills the next. A consumer here
/// may be a UI or daemon loop busy elsewhere for a few milliseconds.
pub(super) const QUEUE_CAP: usize = 1 << 20;

/// The output queue and a recycled reader buffer guarded by one lock so
/// steady bursts and park/wake cycles reuse [`BATCH`] storage instead of
/// allocating a fresh 64 KiB `Vec<u8>` on every burst.
struct Buffers {
	/// The bytes queued by the PTY reader.
	queue: Vec<u8>,
	/// Recycled empty reader buffer kept across parks and zero-copy swaps.
	spare: Vec<u8>,
}

/// A terminal's output queue as the thread filling it and the consumer
/// taking it share it.
pub(super) struct Shared {
	/// The bytes queued by the PTY reader and its recycled spare buffer.
	bufs:      Mutex<Buffers>,
	/// Wakes the consumer.
	wake:      Wake,
	/// Signaled when the consumer takes the queue, or the thread must stop.
	taken:     Condvar,
	/// The thread must stop (set under the queue's lock).
	stopping:  AtomicBool,
	/// The thread holds bytes of a batch it has yet to queue (cleared under
	/// the queue's lock as it queues them, so a consumer that sees it set
	/// under that lock is sure to be woken for them).
	gathering: AtomicBool,
	/// The pseudoterminal reached its end: nothing more will be read.
	closed:    AtomicBool,
}

impl Shared {
	/// A queue that runs `wake` for its consumer.
	pub(super) const fn new(wake: Wake) -> Self {
		Self {
			bufs: Mutex::new(Buffers { queue: Vec::new(), spare: Vec::new() }),
			wake,
			taken: Condvar::new(),
			stopping: AtomicBool::new(false),
			gathering: AtomicBool::new(false),
			closed: AtomicBool::new(false),
		}
	}

	/// Takes a recycled [`BATCH`]-sized reader buffer when one is available
	/// (either parked in `spare` or sitting idle in an empty `queue` after a
	/// consumer swap).
	fn take_spare(&self) -> Vec<u8> {
		let mut bufs = self.bufs.lock();
		if bufs.spare.capacity() >= BATCH {
			std::mem::take(&mut bufs.spare)
		} else if bufs.queue.is_empty() && bufs.queue.capacity() >= BATCH {
			std::mem::take(&mut bufs.queue)
		} else {
			Vec::new()
		}
	}

	/// Parks a cleared [`BATCH`]-sized reader buffer for reuse on the next
	/// burst, dropping oversized backlog buffers so quiet terminals stay
	/// compact.
	fn return_spare(&self, mut buf: Vec<u8>) {
		if buf.capacity() < BATCH || buf.capacity() > MAX_SPARE_CAP {
			return;
		}
		buf.clear();
		let mut bufs = self.bufs.lock();
		if bufs.spare.capacity() < BATCH {
			bufs.spare = buf;
		}
	}

	/// Waits while the queue is full; false when the thread must stop.
	fn room(&self) -> bool {
		let mut bufs = self.bufs.lock();
		while bufs.queue.len() >= QUEUE_CAP && !self.stopping.load(Ordering::Relaxed) {
			self.taken.wait(&mut bufs);
		}
		!self.stopping.load(Ordering::Relaxed)
	}

	/// Publishes the reader's first `n` bytes, ending its gather. The first
	/// publication after each take wakes the consumer; the queue lock orders
	/// that decision with both the take and any injected output.
	fn push(&self, buf: &mut Vec<u8>, n: usize) {
		let _span = tracing::trace_span!("pty_read", bytes = n).entered();
		let wake = {
			let mut bufs = self.bufs.lock();
			let empty = bufs.queue.is_empty();
			// Don't trade a tiny echo for a 64 KiB allocation that a quiet
			// terminal then holds onto. Backlogged batches append in order.
			if empty && n >= BATCH / 4 {
				buf.truncate(n);
				std::mem::swap(&mut bufs.queue, buf);
				// Ping-pong into the recycled spare when `queue` had no
				// backing storage yet so the reader avoids a fresh allocation.
				if buf.capacity() < BATCH && bufs.spare.capacity() >= BATCH {
					std::mem::swap(buf, &mut bufs.spare);
				}
			} else {
				bufs.queue.extend_from_slice(&buf[..n]);
			}
			self.gathering.store(false, Ordering::Relaxed);
			empty
		};
		if wake {
			self.wake.wake();
		}
	}

	/// The pseudoterminal ended: says so and wakes the consumer, which
	/// learns it from [`Shared::closed`].
	pub(super) fn close(&self) {
		self.closed.store(true, Ordering::Release);
		self.wake.wake();
	}

	/// Wakes the consumer when a closed Unix PTY's child becomes reapable.
	#[cfg(unix)]
	pub(super) fn child_exited(&self) {
		self.wake.wake();
	}

	/// Tells the thread to stop: at once while it waits for room, after the
	/// batch it is gathering otherwise.
	pub(super) fn halt(&self) {
		{
			let _bufs = self.bufs.lock();
			self.stopping.store(true, Ordering::Relaxed);
		}
		self.taken.notify_all();
	}

	/// Lets a thread read again after [`Shared::halt`].
	#[cfg(unix)]
	pub(super) fn go(&self) {
		self.stopping.store(false, Ordering::Relaxed);
	}

	/// Whether a thread must stop.
	#[cfg(unix)]
	pub(super) fn stopping(&self) -> bool {
		self.stopping.load(Ordering::Relaxed)
	}

	/// Takes the queue into the consumer's empty `buf`, leaving its previous
	/// allocation for the next read. A thread waiting for room goes on.
	pub(super) fn take(&self, buf: &mut Vec<u8>) {
		debug_assert!(buf.is_empty());
		let mut bufs = self.bufs.lock();
		if !bufs.queue.is_empty() {
			std::mem::swap(&mut bufs.queue, buf);
			if buf.len() >= QUEUE_CAP {
				self.taken.notify_one();
			}
		}
	}

	/// What wakes the consumer.
	pub(super) const fn waker(&self) -> &Wake {
		&self.wake
	}

	/// Whether the queue or the reader's current batch holds more output.
	pub(super) fn pending(&self) -> bool {
		let bufs = self.bufs.lock();
		!bufs.queue.is_empty() || self.gathering.load(Ordering::Relaxed)
	}

	/// Bytes waiting in the local reader's queue.
	#[cfg(all(test, unix))]
	pub(super) fn queued(&self) -> usize {
		self.bufs.lock().queue.len()
	}

	/// Queues `bytes` as if the program had written them, waking the
	/// consumer: what the terminal itself shows in the program's place (a
	/// question it asks for `kitten ssh`) reaches the screen and its mirrors
	/// in order with the program's output.
	pub(super) fn inject(&self, bytes: &[u8]) {
		if bytes.is_empty() {
			return;
		}
		let wake = {
			let mut bufs = self.bufs.lock();
			let empty = bufs.queue.is_empty();
			bufs.queue.extend_from_slice(bytes);
			empty
		};
		if wake {
			self.wake.wake();
		}
	}

	/// The pseudoterminal reached its end (every process holding its
	/// other side closed it): nothing more will be read. Never on Windows,
	/// where the pseudoconsole stays open until the terminal drops.
	pub(super) fn closed(&self) -> bool {
		self.closed.load(Ordering::Acquire)
	}
}

/// A `ConPTY` terminal's reader thread (see the [module docs](self)).
#[cfg(windows)]
pub(super) struct Reader {
	/// What it shares with the thread.
	shared: Arc<Shared>,
}

#[cfg(windows)]
impl Reader {
	/// Starts reading `source`, running `wake` when output arrives or the pipe
	/// closes.
	pub(super) fn start(source: impl Read + Send + 'static, wake: Wake) -> std::io::Result<Self> {
		let shared = Arc::new(Shared::new(wake));
		let thread_shared = Arc::clone(&shared);
		Builder::new("term-pty-reader", Qos::User)
			.spawn(move || {
				let mut source = source;
				tracing::debug!("pty reader started");
				read_pipe(&mut source, &thread_shared);
			})
			.inspect_err(|e| tracing::warn!(error = %e, "cannot start pty reader"))?;
		Ok(Self { shared })
	}

	/// The queue the thread fills.
	pub(super) fn shared(&self) -> &Shared {
		&self.shared
	}
}

#[cfg(windows)]
impl Drop for Reader {
	/// Ends the thread without waiting for it (the terminal is gone, its
	/// output with it).
	fn drop(&mut self) {
		self.shared.halt();
	}
}

/// A Unix reader thread (see the [module docs](self)): waits for room in
/// the queue and for output (or the stop pipe), gathers a batch and queues
/// it, until the pseudoterminal closes, it is told to stop, or [`IDLE`]
/// passes without output and `park` hands the pseudoterminal on (true; false
/// when it must read on, or stop).
#[cfg(unix)]
pub(super) fn read_loop(
	source: &File,
	stopped: &PipeReader,
	shared: &Shared,
	mut park: impl FnMut() -> bool,
) {
	tracing::debug!("pty reader started");
	let mut buf = shared.take_spare();
	let fd = source.as_raw_fd();
	let stop = stopped.as_raw_fd();
	let mut last = Instant::now();
	let mut streaming = false;
	loop {
		if !shared.room() {
			break;
		}
		buf.clear();
		if buf.capacity() < BATCH {
			buf.reserve_exact(BATCH);
		}
		let (n, ended) =
			gather(fd, &mut buf.spare_capacity_mut()[..BATCH], &shared.gathering, streaming);
		if n > 0 {
			// SAFETY: `gather` initialized the first `n` spare bytes.
			unsafe { buf.set_len(n) };
			shared.push(&mut buf, n);
		}
		if ended {
			shared.close();
			break;
		}
		if n == BATCH {
			// Still streaming. Check for stop and queue room, then drain on
			// without taking a clock sample on every 64 KiB batch.
			streaming = true;
			continue;
		}
		if n > 0 || streaming {
			last = Instant::now();
			streaming = n >= BATCH / 4;
		}
		// The PTY ran dry. Everything read is visible to the consumer before
		// we sleep, even if it takes the queue just after this point.
		let left = IDLE.saturating_sub(last.elapsed());
		// Rounded up, so a wait never ends just short of `IDLE`.
		let timeout =
			libc::c_int::try_from(left.as_micros().div_ceil(1000)).unwrap_or(libc::c_int::MAX);
		let mut fds = [pollfd(fd), pollfd(stop)];
		// SAFETY: `fds` is a valid array of two pollfd structs that
		// outlives the call.
		let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
		if ready < 0 {
			let error = std::io::Error::last_os_error();
			if error.kind() == std::io::ErrorKind::Interrupted {
				continue;
			}
			tracing::warn!(error = %error, "pty reader cannot poll");
			shared.close();
			break;
		}
		if fds[1].revents != 0 {
			break;
		}
		if ready == 0 && last.elapsed() >= IDLE {
			if park() {
				shared.return_spare(buf);
				tracing::trace!("pty reader parked");
				return;
			}
			// Reads on (or finds it must stop): another full wait first.
			last = Instant::now();
		}
	}
	shared.return_spare(buf);
	tracing::debug!("pty reader stopped");
}

/// Adaptive `EAGAIN` retry ceiling for [`gather`]:
/// - Below [`SATURATED`]: `0` so interactive echoes publish immediately.
/// - Once streaming (`was_streaming`, `refills > 0`, or `gathered >= BATCH /
///   4`): full [`REFILL_RETRIES`] so bulk streams stay saturated.
/// - Otherwise (first >= 1 KiB burst not yet proven to stream):
///   [`INITIAL_REFILL_RETRIES`] probes to catch quick refills without burning
///   64 syscalls on one-shot frames.
#[cfg(unix)]
const fn refill_retry_limit(gathered: usize, refills: usize, was_streaming: bool) -> usize {
	if gathered < SATURATED {
		0
	} else if was_streaming || refills > 0 || gathered >= BATCH / 4 {
		REFILL_RETRIES
	} else {
		INITIAL_REFILL_RETRIES
	}
}

/// Reads one batch from the non-blocking master `fd` until it runs dry
/// (see the [module docs](self)), setting `gathering` once it holds bytes.
/// Returns the length of the initialized prefix of `buf` and whether the
/// pseudoterminal ended.
#[cfg(unix)]
fn gather(
	fd: RawFd,
	buf: &mut [MaybeUninit<u8>],
	gathering: &AtomicBool,
	was_streaming: bool,
) -> (usize, bool) {
	let mut started: Option<Instant> = None;
	let mut gathered = 0;
	let mut retries = 0;
	let mut refills = 0;
	loop {
		let tail = &mut buf[gathered..];
		// SAFETY: `tail` is writable for its entire length and `read`
		// initializes exactly the returned prefix on success.
		let read = unsafe { libc::read(fd, tail.as_mut_ptr().cast(), tail.len()) };
		match usize::try_from(read).map_err(|_| std::io::Error::last_os_error()) {
			Ok(0) => {
				tracing::debug!("pty reader reached end of output");
				return (gathered, true);
			},
			Ok(n) => {
				if gathered == 0 {
					gathering.store(true, Ordering::Relaxed);
				}
				if retries > 0 {
					refills += 1;
					retries = 0;
				}
				gathered += n;
				if gathered == buf.len() {
					return (gathered, false);
				}
				if started.is_none() && gathered >= SATURATED {
					started = Some(Instant::now());
				}
			},
			Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
				let limit = refill_retry_limit(gathered, refills, was_streaming);
				if retries >= limit
					|| (retries == 0 && started.is_some_and(|s| s.elapsed() >= BATCH_BUDGET))
				{
					return (gathered, false);
				}
				retries += 1;
			},
			Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {},
			Err(e) => {
				// macOS reports a closed pseudoterminal as EIO.
				if e.raw_os_error() == Some(libc::EIO) {
					tracing::debug!(error = %e, "pty reader reached end of output");
				} else {
					tracing::warn!(error = %e, "pty reader exited after a read failure");
				}
				return (gathered, true);
			},
		}
	}
}

/// A poll entry waiting for input on `fd`.
#[cfg(unix)]
pub(super) const fn pollfd(fd: RawFd) -> libc::pollfd {
	libc::pollfd { fd, events: libc::POLLIN, revents: 0 }
}

/// The Windows thread: waits for room in the queue, reads and queues what
/// the pipe has, until it closes or the terminal drops.
#[cfg(windows)]
fn read_pipe(source: &mut (impl Read + Send), shared: &Shared) {
	let mut buf = shared.take_spare();
	while shared.room() {
		// `Read` needs initialized storage. Small and backlogged batches
		// keep this allocation and its initialized tail for the next read.
		buf.resize(BATCH, 0);
		match source.read(&mut buf) {
			Ok(0) => {
				tracing::debug!("pty reader reached end of output");
				shared.close();
				break;
			},
			Ok(n) => shared.push(&mut buf, n),
			Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {},
			Err(e) => {
				tracing::warn!(error = %e, "pty reader exited after a read failure");
				shared.close();
				break;
			},
		}
	}
	shared.return_spare(buf);
	tracing::debug!("pty reader stopped");
}

#[cfg(test)]
mod tests {
	use super::{BATCH, MAX_SPARE_CAP, Shared, Wake};

	#[test]
	fn taking_output_recycles_storage_and_rearms_one_wake_for_ordered_appends() {
		let (wake, wakes) = flume::unbounded();
		let shared = Shared::new(Wake::Channel(wake));
		let mut reader = vec![b'a'; BATCH];
		let mut consumer = Vec::with_capacity(BATCH);
		let (first, spare) = (reader.as_ptr(), consumer.as_ptr());

		// The suffix of the read buffer didn't come from this read.
		shared.push(&mut reader, BATCH / 2);
		shared.take(&mut consumer);
		assert_eq!(consumer.as_ptr(), first);
		assert_eq!(consumer.len(), BATCH / 2);
		assert!(consumer.iter().all(|&b| b == b'a'));
		assert_eq!(wakes.try_iter().count(), 1);
		consumer.clear();

		reader.resize(BATCH, b'b');
		shared.push(&mut reader, BATCH / 2);
		assert_eq!(reader.as_ptr(), spare);
		shared.inject(b"!");
		reader.extend_from_slice(b"end");
		shared.push(&mut reader, 3);
		shared.take(&mut consumer);
		assert_eq!(consumer.len(), BATCH / 2 + 4);
		assert!(consumer[..BATCH / 2].iter().all(|&b| b == b'b'));
		assert_eq!(&consumer[BATCH / 2..], b"!end");
		assert_eq!(wakes.try_iter().count(), 1);
	}

	#[test]
	fn spare_buffer_recycles_across_parks_and_drops_oversized() {
		let (wake, _wakes) = flume::unbounded();
		let shared = Shared::new(Wake::Channel(wake));

		// Parking and restarting reuses the exact 64 KiB allocation.
		let buf = Vec::with_capacity(BATCH);
		let ptr = buf.as_ptr();
		shared.return_spare(buf);
		let reused = shared.take_spare();
		assert_eq!(reused.as_ptr(), ptr);
		assert!(reused.capacity() >= BATCH);

		// A spare waiting in `Shared` is handed straight back to the reader
		// when a burst swaps into an unallocated empty queue.
		let standby = Vec::with_capacity(BATCH);
		let standby_ptr = standby.as_ptr();
		shared.return_spare(standby);
		let mut reader = vec![b'x'; BATCH];
		let reader_ptr = reader.as_ptr();
		shared.push(&mut reader, BATCH / 2);
		assert_eq!(reader.as_ptr(), standby_ptr);

		// Taking output leaves consumer's recycled buffer in the empty queue,
		// which `take_spare` reclaims on the next reader start.
		let mut consumer = Vec::with_capacity(BATCH);
		let consumer_ptr = consumer.as_ptr();
		shared.take(&mut consumer);
		assert_eq!(consumer.as_ptr(), reader_ptr);
		let reclaimed = shared.take_spare();
		assert_eq!(reclaimed.as_ptr(), consumer_ptr);

		// Oversized backlog buffers are not retained in the idle spare slot.
		shared.return_spare(Vec::with_capacity(MAX_SPARE_CAP + 1));
		assert_eq!(shared.take_spare().capacity(), 0);
	}

	#[cfg(unix)]
	#[test]
	fn adaptive_refill_limit_scales_from_interactive_to_streaming() {
		use super::{INITIAL_REFILL_RETRIES, REFILL_RETRIES, SATURATED, refill_retry_limit};

		assert_eq!(refill_retry_limit(0, 0, false), 0);
		assert_eq!(refill_retry_limit(SATURATED - 1, 0, true), 0);
		assert_eq!(refill_retry_limit(SATURATED, 0, false), INITIAL_REFILL_RETRIES);
		assert_eq!(refill_retry_limit(SATURATED, 1, false), REFILL_RETRIES);
		assert_eq!(refill_retry_limit(BATCH / 4, 0, false), REFILL_RETRIES);
		assert_eq!(refill_retry_limit(SATURATED, 0, true), REFILL_RETRIES);
	}
}

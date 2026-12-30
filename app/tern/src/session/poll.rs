//! The window's per-frame pass over its panes and hosts ([`Session::poll`]).

use stencil_filetype::{clipboard::Text, mime};
#[cfg(native)]
use stencil_hash::HashMap;
use stencil_hash::HashSet;

use super::{exits::Exit, *};

/// Reusable scratch buffers for [`Session::poll`] to avoid per-frame
/// allocations and skip provably idle background-parsed panes without
/// acquiring their screen leases.
#[derive(Default)]
pub(super) struct PollScratch {
	/// Reusable visible pane ids buffer.
	visible:     Vec<u64>,
	/// Reusable O(1) membership set when many panes are visible.
	visible_set: HashSet<u64>,
	/// Last polled state per pane id for lock-free idle-pane skipping.
	#[cfg(native)]
	seen:        HashMap<u64, PollSeen>,
	/// Count of idle skips in this session, for unit tests.
	#[cfg(all(test, native))]
	idle_skips:  usize,
}

/// Inputs last applied to a pane's terminal in [`Session::poll`].
#[cfg(native)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct PollSeen {
	screen_id:        u64,
	instance:         u64,
	visible:          bool,
	clipboard_policy: stencil_term::ClipboardPolicy,
	hyperlinks:       bool,
	tab_activity:     bool,
	clock_fixed:      Option<u64>,
	bg_installed:     bool,
}

/// Populates `out` (and `set` when `out.len() > 8`) with the window's visible
/// pane ids without allocating in the common single-pane or zoomed cases.
fn fill_visible(session: &Session, out: &mut Vec<u64>, set: &mut HashSet<u64>) {
	out.clear();
	set.clear();
	if !session.window_shown {
		return;
	}
	if let Some(tab) = session.tab() {
		if tab.pips.is_empty()
			&& tab.sheets.is_empty()
			&& tab.glimpse.is_none()
			&& session.summoned.is_empty()
		{
			if tab.zoomed {
				out.push(tab.focused_leaf());
			} else if let crate::layout::Node::Leaf(id) = tab.root {
				out.push(id);
			} else {
				out.extend(tab.visible());
			}
		} else {
			out.extend(tab.visible());
			out.extend(session.summoned.first().copied());
		}
	} else {
		out.extend(session.summoned.first().copied());
	}
	if out.len() > 8 {
		set.extend(out.iter().copied());
	}
}

/// Whether `id` is in the current visible pane set.
fn is_visible(list: &[u64], set: &HashSet<u64>, id: u64) -> bool {
	if set.is_empty() {
		list.contains(&id)
	} else {
		set.contains(&id)
	}
}

/// What [`Session::poll`] changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Polled {
	/// Nothing.
	Nothing,
	/// Only panes' screens: output without events, exits or other state.
	Screens,
	/// The session's state (and maybe screens too).
	State,
}

impl Session {
	/// Whether pane `pane`'s program failed unseen, by its mark or, with a
	/// newer one over it, its inbox entry (a pane from another window brings
	/// its mark without entries).
	pub(crate) fn failed_unseen(&self, pane: u64) -> bool {
		self
			.pane(pane)
			.is_some_and(|p| p.signals.alert == Some(Alert::Failed))
			|| self
				.inbox
				.entries()
				.iter()
				.any(|e| e.pane == pane && e.alert == Alert::Failed)
	}

	/// A worker can be inside one large frame or a disk-backed blob read.
	/// Don't wait for it in the loop over every pane. Starting a parser
	/// releases the initial lease, so take it again before touching the
	/// screen; in later turns this merely observes the lease already held.
	#[cfg(native)]
	pub(super) fn prepare_pump(
		term: &mut Terminal,
		clock: SurfaceClock,
		now: u64,
		wake: Option<&Wake>,
	) -> bool {
		if !term.try_acquire() {
			return false;
		}
		term.set_surface_clock_ms(clock, now);
		if let Some(wake) = wake
			&& term.is_remote()
		{
			term.parse_in_background(wake.clone());
			return term.try_acquire();
		}
		true
	}

	/// Parses queued output of every pane, handles what the programs asked
	/// for and notices exits; says what changed.
	pub fn poll(&mut self) -> Polled {
		let _span = tracing::trace_span!("session_poll", panes = self.panes.len()).entered();
		#[cfg(native)]
		let daemon_changed =
			self.poll_attempts() | self.apply_daemon() | self.poll_plugins() | self.poll_prompts();
		#[cfg(wasm)]
		let daemon_changed = self.apply_daemon() | self.poll_prompts();
		self.flush_canvas();
		let heard = self.plugin.events.len();
		// A window out of sight shows none of its panes: frames stop, so
		// their screens acknowledge program frames as they apply them.
		let mut scratch = std::mem::take(&mut self.poll_scratch);
		fill_visible(self, &mut scratch.visible, &mut scratch.visible_set);
		let focus = self.window_focused.then(|| self.focus_id()).flatten();
		let clock = self.surface_clock();
		let clock_ms = clock.now_ms();
		#[cfg(native)]
		let clock_fixed = match clock {
			SurfaceClock::Fixed(ms) => Some(ms),
			SurfaceClock::Realtime { .. } => None,
		};
		let mut changed = daemon_changed;
		let mut screens = false;
		let mut has_mirrors = false;
		let mut touched_screens = daemon_changed || !self.plugin.pending_views.is_empty();
		let mut exits = Vec::new();
		// Agent turns that ended: pane, how.
		let mut turn_ends = Vec::new();
		let mut toasts = Vec::new();
		let mut clipboard = None;
		let mut primary = None;
		enum AlertChange {
			New(u64, Alert, Option<String>),
			StatusWait(u64, Option<String>),
			/// `reported`: by the program itself, not its progress alone.
			Failed {
				pane:     u64,
				detail:   Option<String>,
				reported: bool,
			},
			/// The program now says itself what its progress did.
			SaidFailed(u64),
			RefreshStatus(u64, Alert, String),
			ResolveStatusWait(u64),
		}
		let mut alerts = Vec::new();
		let held = if self.hosts.iter().any(|h| h.link.held.is_some()) {
			self.held_hosts()
		} else {
			Vec::new()
		};
		let clipboard_policy = self.settings.clipboard_policy();
		let hyperlinks = self.settings.hyperlinks != Permission::Deny;
		let tab_activity = self.settings.tab_activity;
		#[cfg(native)]
		let parsed = self.parse_wake();
		for pane in &mut self.panes {
			has_mirrors |= pane.tmux.is_some();
			#[cfg(native)]
			let handing_over = pane.handing_over();
			let Some(term) = pane.term.as_mut() else {
				#[cfg(native)]
				scratch.seen.remove(&pane.id);
				continue;
			};
			if !held.is_empty() && held.contains(&hosts::host_of(pane.id)) {
				continue;
			}
			let pane_visible = is_visible(&scratch.visible, &scratch.visible_set, pane.id);
			#[cfg(native)]
			let expected = PollSeen {
				screen_id: term.screen_id(),
				instance: pane.instance,
				visible: pane_visible,
				clipboard_policy,
				hyperlinks,
				tab_activity,
				clock_fixed,
				bg_installed: parsed.is_some() && term.is_remote(),
			};
			#[cfg(native)]
			let prev_seen = scratch.seen.get(&pane.id).copied();
			// Skip provably idle background-parsed remote panes without taking
			// their screen lease: `backlogged()`, `history_pending()`,
			// `sync_deadline()`, and `exit_signaled()` never acquire the screen
			// lease or mutate `status`.
			#[cfg(native)]
			if !daemon_changed
				&& expected.bg_installed
				&& prev_seen == Some(expected)
				&& !handing_over
				&& term.sync_deadline().is_none()
				&& !term.backlogged()
				&& !term.history_pending()
				&& !term.exit_signaled()
			{
				#[cfg(test)]
				{
					scratch.idle_skips += 1;
				}
				continue;
			}
			#[cfg(native)]
			{
				let install_wake = parsed.as_ref().filter(|_| {
					prev_seen.is_none_or(|s| s.screen_id != expected.screen_id || !s.bg_installed)
				});
				if !Self::prepare_pump(term, clock, clock_ms, install_wake) {
					continue;
				}
			}
			#[cfg(wasm)]
			term.set_surface_clock_ms(clock, clock_ms);
			touched_screens = true;
			term.set_visible(pane_visible);
			let screen = term.screen_mut();
			screen.set_clipboard_policy(clipboard_policy);
			screen.set_allow_hyperlinks(hyperlinks);
			let listened = term.screen().surfaces().listening();
			screens |= term.pump();
			let events = term.events();
			let seen = focus == Some(pane.id);
			#[cfg(native)]
			let local = hosts::on_this_machine(hosts::host_of(pane.id));
			// A streamed surface frame (not the command's first surface) is
			// the pane's screen alone unless it changed what other views
			// read of the surfaces (below); every other event is state.
			let mut streamed = false;
			use shell_events::{HandleVar, ShellEvent};
			for event in events {
				let classified = shell_events::classify_event(event);
				if matches!(classified, ShellEvent::SurfaceChanged(_))
					&& (pane.surfaced || !term.screen().surfaces().listening())
				{
					streamed = true;
					continue;
				}
				changed = true;
				match classified {
					ShellEvent::HandleVar(var) => {
						let cleared_omp = matches!(var, HandleVar::OmpSession(None));
						pane.commands.handles.apply_var(var);
						if cleared_omp {
							pane.agent.listed_omp_session = None;
						}
					},
					ShellEvent::Bell => {
						pane.signals.bells += 1;
						if !seen {
							alerts.push(AlertChange::New(pane.id, Alert::Bell, None));
						}
					},
					ShellEvent::TitleChanged { title } => {
						self
							.plugin
							.events
							.push(crate::plugins::Event::Title { pane: pane.id, title: title.clone() });
						pane.title = title;
					},
					ShellEvent::CwdChanged { path, host } => {
						pane.dir.reported = true;
						let Some(path) = path else {
							continue;
						};
						let at = hosts::host_of(pane.id);
						pane.dir.host = host.filter(|h| !hosts::names_machine_of(&self.hosts, at, h));
						self.plugin.events.push(crate::plugins::Event::Cwd {
							pane: pane.id,
							path: path.to_string_lossy().into_owned(),
						});
						// A new directory is read as it comes into sight
						// (`watch_git` below).
						pane.dir.path = path;
						self.prompts.observe(pane.id, &pane.dir.path, None, false);
					},
					// A pane running here (a mirror's shell is the daemon's
					// to observe).
					ShellEvent::PromptState { state, new_prompt } => {
						self
							.prompts
							.observe(pane.id, &pane.dir.path, Some(state), new_prompt);
					},
					ShellEvent::CommandStarted { cmdline, cwd } => {
						pane.commands.handles.command_started();
						self.out.completions.push(Completing::Moved(pane.id));
						self
							.plugin
							.events
							.push(crate::plugins::Event::CommandStarted {
								pane: pane.id,
								line: cmdline.clone(),
								cwd,
							});
						pane.commands.generation = pane
							.commands
							.generation
							.checked_add(1)
							.expect("shell command generation exhausted");
						pane.commands.running =
							Some(Running { line: cmdline, started: stencil_time::clock::instant() });
						pane.commands.run_mark =
							Some((stencil_time::clock::now(), term.screen().command_row()));
						pane.surfaced = false;
						pane.commands.reports = false;
					},
					ShellEvent::SurfaceChanged(_)
						if !pane.surfaced && term.screen().surfaces().listening() =>
					{
						pane.surfaced = true;
						// The command's first surface: the title so far is the
						// shell's (zsh's preexec sets the command line), so the
						// surface's own title stands in until the program sets
						// one. A screen restored with open surfaces had them
						// before this window saw the command start.
						if !listened {
							pane.title.clear();
						}
					},
					ShellEvent::CommandFinished { exit_status, .. } => {
						let _ = pane.commands.handles.command_finished();
						self.out.completions.push(Completing::Moved(pane.id));
						// A program that died mid-work leaves its progress up.
						pane.commands.reports = false;
						pane.signals.progress = None;
						let Some(run) = pane.commands.running.take() else {
							continue;
						};
						// The command may have committed, staged or checked out.
						#[cfg(native)]
						if local {
							self.git.refresh(&pane.dir.path);
							self.command_refresh.queue(&pane.dir.path, cfg!(hosts));
							#[cfg(hosts)]
							{
								// It may also have made or removed a checkout.
								self.checkout_epoch += 1;
							}
						}
						// On another host: the repository found holding the
						// directory there; a directory found outside one is
						// looked at again, as the command may have made one.
						if !hosts::runs_git_here(hosts::host_of(pane.id)) {
							use stencil_git::{repo::RepoSession, repos::Place};
							let dir = Place::new(hosts::host_of(pane.id), pane.dir.path.clone());
							self.repos.retry(&dir);
							if let Some(root) = self.repos.holding(&dir).map(RepoSession::location) {
								self.repos.refresh(&root);
							}
						}
						let took = stencil_time::clock::since(run.started);
						self
							.plugin
							.events
							.push(crate::plugins::Event::CommandFinished {
								pane:    pane.id,
								line:    run.line.clone(),
								status:  exit_status,
								took_ms: u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
							});
						if took >= LONG_COMMAND && !seen {
							let detail = crate::inbox::done_detail(&run.line, exit_status, Some(took));
							alerts.push(AlertChange::New(pane.id, Alert::Done(exit_status), Some(detail)));
							toasts.push(finished_toast(pane.id, &run.line, exit_status, took));
						}
						pane.commands.finished = Some(pane.commands.generation);
						pane.commands.ran.push_front(Ran {
							line: run.line.clone(),
							status: exit_status,
							took,
							at: stencil_time::clock::now(),
							row: pane.commands.run_mark.take().and_then(|(_, row)| row),
						});
						pane.commands.ran.truncate(RAN);
						pane.commands.last = Some(Finished { line: run.line, status: exit_status, took });
					},
					ShellEvent::Notification(n) => {
						let shown = self.settings.notifications
							&& !self
								.filters
								.drops(&self.settings.notification_filters, &n, &mut toasts);
						if !shown {
							continue;
						}
						// A program reporting its status says when it waits
						// or finished (`Event::Status`), which its banner
						// announces: its notices would only repeat that.
						let Some(state) = AttentionState::of_notice(term.screen()) else {
							continue;
						};
						let (text, sub) = attention::notice_text(n);
						if let Some(alert) = state.alert().filter(|_| !seen) {
							let detail = attention::notice_line(&text, &sub);
							alerts.push(AlertChange::New(pane.id, alert, Some(detail)));
						}
						toasts.push(Toast { level: ToastLevel::Info, text, sub, pane: Some(pane.id) });
					},
					ShellEvent::Other(Event::Progress { state, percent }) => {
						pane.signals.progress =
							(state != ProgressState::Unset).then_some((state, percent));
						pane.commands.reports = true;
					},
					ShellEvent::Resume(_) => {},
					ShellEvent::Status(Update { record, entered, mapped }) => {
						pane.commands.reports |= record.is_some();
						let (state, msg) = record.map_or_default(|r| {
							let state = r.state;
							let text = attention::status_text(r);
							(Some(state), (!text.is_empty()).then_some(text))
						});
						if !entered {
							if state == Some(State::Error) && !mapped {
								alerts.push(AlertChange::SaidFailed(pane.id));
							}
							if let Some(alert) = AttentionState::of(state).alert().filter(|_| !seen) {
								alerts.push(AlertChange::RefreshStatus(
									pane.id,
									alert,
									msg.unwrap_or_default(),
								));
							}
							continue;
						}
						// `record` is the effective status after this event, so
						// clearing a child that reveals another blocker keeps the
						// wait.
						if state != Some(State::Blocked) {
							alerts.push(AlertChange::ResolveStatusWait(pane.id));
						}
						pane.signals.since = state.map(|_| stencil_time::clock::now());
						pane.signals.failure_seen = false;
						if state.is_some_and(State::under_way) {
							// The agent took up the prompt handed to it.
							if pane.agent.prompt.is_none() {
								pane.agent.pending = false;
							}
						} else if !pane.agent.pending {
							// Carly's turn ends when the agent leaves work
							// after taking her prompt.
							pane.agent.carly_turn = false;
						}
						if state == Some(State::Done) {
							pane.signals.turns += 1;
						}
						let end = match state {
							Some(State::Done) => Some(TurnEnd::Done),
							Some(State::Error) => Some(TurnEnd::Failed),
							_ => None,
						};
						// The turn's tools may have committed, staged or
						// checked out.
						#[cfg(native)]
						if local && end.is_some() {
							self.git.refresh(&pane.dir.path);
							self.command_refresh.queue(&pane.dir.path, false);
						}
						// With a prompt waiting, the agent is about to work
						// again: the turn that ended is not the one asked for.
						if let Some(end) = end
							&& pane.agent.prompt.is_none()
							&& !pane.agent.pending
						{
							turn_ends.push((pane.id, end));
						}
						match AttentionState::of(state).alert().filter(|_| !seen) {
							Some(Alert::Waiting) => alerts.push(AlertChange::StatusWait(pane.id, msg)),
							Some(Alert::Failed) => alerts.push(AlertChange::Failed {
								pane:     pane.id,
								detail:   msg,
								reported: !mapped,
							}),
							Some(alert) => alerts.push(AlertChange::New(pane.id, alert, msg)),
							None => {},
						}
					},
					// Only Linux has a primary selection.
					ShellEvent::Other(Event::ClipboardWrite { target, data })
						if target == ClipboardTarget::Clipboard || cfg!(target_os = "linux") =>
					{
						let (mut text, mut html, mut custom) = (None, None, Vec::new());
						for (mime, bytes) in data {
							match Text::from_mime(&mime) {
								Some(Text::Plain) if text.is_none() => text = String::from_utf8(bytes).ok(),
								Some(Text::Html) if html.is_none() => html = String::from_utf8(bytes).ok(),
								_ if mime::is(&mime, tern_surface::OMP_RICHTEXT_MIME)
									&& !custom
										.iter()
										.any(|(kind, _)| kind == tern_surface::OMP_RICHTEXT_FLAVOR) =>
								{
									custom.push((tern_surface::OMP_RICHTEXT_FLAVOR.to_owned(), bytes));
								},
								_ => {},
							}
						}
						let clip = (text.is_some() || html.is_some() || !custom.is_empty())
							.then(|| Clip { text: text.unwrap_or_default(), html, custom });
						// A write already under way when the setting turned
						// to Never still arrives.
						match (self.settings.clipboard_write, clip, target) {
							(Permission::Allow, clip @ Some(_), ClipboardTarget::Clipboard) => {
								clipboard = clip;
							},
							(Permission::Allow, Some(clip), ClipboardTarget::PrimarySelection) => {
								primary = Some(clip.text);
							},
							(Permission::Ask, Some(clip), _) => {
								self.out.copy_asks.push((pane.id, target, clip));
							},
							_ => {},
						}
					},
					ShellEvent::ClipboardRead(request) => {
						term.respond(|s| s.clipboard_read_denied(&request));
					},
					ShellEvent::ClipboardPermission(request) => {
						term
							.respond(|s| s.resolve_clipboard_permission(&request, PermissionAnswer::Deny));
					},
					// Only the window showing the focused pane answers (the
					// daemon never does); unanswered, the widget falls back to
					// the shell's own listing.
					ShellEvent::Other(Event::Completion(request))
						if seen && self.settings.native_completion =>
					{
						term.write(&stencil_term::completion::ack(request.id));
						self
							.out
							.completions
							.push(Completing::Asked { pane: pane.id, request });
					},
					ShellEvent::Other(Event::CompletionEnded(id)) if seen => {
						self
							.out
							.completions
							.push(Completing::Ended { pane: pane.id, id });
					},
					ShellEvent::Other(Event::CompletionFound(found)) if seen => {
						self
							.out
							.completions
							.push(Completing::Found { pane: pane.id, found });
					},
					ShellEvent::TransferRequest(request) => {
						term.respond(|s| s.permit_transfer(&request.id, false));
					},
					ShellEvent::Other(Event::MediaNamed(named)) => {
						self.out.named_media.push((pane.id, named));
					},
					ShellEvent::CloseNotification(_)
					| ShellEvent::SurfaceChanged(_)
					| ShellEvent::Other(_) => {},
				}
			}
			// `Event::Status` follows the current record alone; a tab's line
			// can be another one's (`attention::read_first`).
			let records = term.screen().status();
			if tab_activity && pane.signals.records != records.revision() {
				pane.signals.records = records.revision();
				let line = attention::line_hash(records);
				changed |= std::mem::replace(&mut pane.signals.line, line) != line;
			}
			if streamed {
				if pane
					.surface_facts
					.as_ref()
					.is_some_and(|f| f.holds(term, tab_activity))
				{
					screens = true;
				} else {
					pane.surface_facts = Some(SurfaceFacts::of(term, tab_activity));
					changed = true;
				}
			}
			if let Some(status) = term.exit_status() {
				// A chat surface or the shell's running command can be
				// the only sign this was an agent. Both go away below.
				exits.push((pane.id, status, pane.is_agent()));
				let term = pane.term.as_mut().expect("the exiting terminal");
				term.screen_mut().close_live_surfaces();
				term.screen_mut().program_exited();
				if pane.handing_over() {
					pane.recover_wake_input();
				}
				pane.ended = pane.term.take();
				pane.commands.running = None;
				pane.title.clear();
				pane.signals.progress = None;
				alerts.push(AlertChange::ResolveStatusWait(pane.id));
				#[cfg(native)]
				scratch.seen.remove(&pane.id);
				changed = true;
			} else {
				#[cfg(native)]
				scratch.seen.insert(pane.id, expected);
				changed |= pane.replay_wake_input();
			}
		}
		#[cfg(native)]
		if scratch.seen.len() > self.panes.len().saturating_mul(2).max(64) {
			let live_panes = &self.panes;
			scratch
				.seen
				.retain(|&id, _| live_panes.iter().any(|p| p.id == id && p.term.is_some()));
		}
		#[cfg(native)]
		self.poll_command_refresh();
		if has_mirrors {
			screens |= self.pump_mirrors(&scratch.visible, &held, clock);
		}
		for (pane, end) in turn_ends {
			// Only an agent's turns: other programs report status too.
			if self.pane(pane).is_some_and(Pane::is_agent) {
				self
					.plugin
					.events
					.push(crate::plugins::Event::AgentFinished { pane, end });
			}
		}
		changed |= crate::plugins::ops::agents::poll(self);
		self.hook_here(heard, &exits);
		if !self.plugin.pending_views.is_empty() {
			screens |= self.retry_lens_views(Instant::now());
		}
		for (id, status, was_agent) in exits {
			tracing::debug!(id, status, "pane program exited");
			if was_agent {
				self
					.plugin
					.events
					.push(crate::plugins::Event::AgentFinished { pane: id, end: TurnEnd::Exited });
			}
			let unsent = self.pane(id).is_some_and(|p| p.unsent.is_some());
			if !unsent && self.end_session_on_success(id, status) {
				continue;
			}
			let kept = unsent || self.keeps_open(id);
			// In sight (drawn in the window that has the keys), the pane's own
			// card says how it ended: a toast would say it twice.
			let in_sight = status != 0 && self.window_focused && self.drawn(id);
			// A reconnect or a launch hears of an old failure again. The
			// window that started a pane never hears its first instance.
			let news = status != 0
				&& self
					.client_of(id)
					.and_then(crate::daemon::client::Client::run)
					.zip(self.pane(id))
					.map(|(run, pane)| Exit {
						run,
						pane: hosts::native(id),
						instance: pane.instance.max(1),
					})
					.is_none_or(|exit| self.exits.tell(exit));
			if status == 0 && !kept {
				self.close_pane(id);
			} else if let Some(place) = self.pane(id).map(|p| self.place(p).label)
				&& let Some(pane) = self.pane_mut(id)
			{
				pane.exited = Some(status);
				pane.agent.prompt = None;
				pane.agent.pending = false;
				pane.agent.error = None;
				pane.agent.carly_turn = false;
				// A kept-open pane whose program succeeded just stays to be read.
				if !news {
					continue;
				}
				if focus != Some(id) {
					alerts.push(AlertChange::New(
						id,
						Alert::Exited(status),
						Some(crate::inbox::exited_detail(status, &place)),
					));
				}
				if in_sight {
					continue;
				}
				let what = if pane.plugin.is_some() {
					"Block"
				} else {
					"Shell"
				};
				toasts.push(Toast {
					level: ToastLevel::Error,
					text:  stencil_i18n::tr!(
						"cli.session_poll.exited_with",
						what = stencil_i18n::Arg::display(&what),
						status = stencil_i18n::Arg::display(&status),
					),
					sub:   place,
					pane:  Some(id),
				});
			}
		}
		for change in alerts {
			match change {
				AlertChange::New(id, alert, detail) => {
					let detail = detail
						.or_else(|| self.pane(id).map(Pane::label))
						.unwrap_or_default();
					self.record(id, alert, detail);
				},
				AlertChange::StatusWait(id, detail) => self.record_status_wait(id, detail),
				AlertChange::Failed { pane: id, detail, reported } => {
					let unseen = self.failed_unseen(id);
					let Some(pane) = self.pane_mut(id) else {
						continue;
					};
					// Progress failing does not unsay a report still unseen.
					let signals = &mut pane.signals;
					signals.said_failed = reported || (unseen && signals.said_failed);
					let detail = detail.unwrap_or_else(|| pane.label());
					self.record(id, Alert::Failed, detail);
				},
				AlertChange::SaidFailed(id) => {
					if let Some(pane) = self.pane_mut(id) {
						pane.signals.said_failed = true;
					}
				},
				AlertChange::RefreshStatus(id, alert, detail) => {
					self.inbox.refresh_status(id, alert, detail);
				},
				AlertChange::ResolveStatusWait(id) => self.resolve_status_wait(id),
			}
		}
		self.exits.save();
		if clipboard.is_some() {
			self.out.clipboard = clipboard;
		}
		if primary.is_some() {
			self.out.primary = primary;
		}
		#[cfg(native)]
		if let Some(error) = crate::settings::save_failure() {
			toasts.push(unsaved_toast(error));
			changed = true;
		}
		self.out.toasts.extend(toasts);
		// Routed windows drain git independently; headless sessions still
		// get every result through this full poll.
		let git_changed = self.wakes.bus.is_none() && self.poll_git();
		changed |= git_changed;
		changed |= self.themes.poll();
		#[cfg(desktop)]
		{
			changed |= self.agents.poll();
		}
		if touched_screens || has_mirrors {
			for pane in &mut self.panes {
				if !held.is_empty() && held.contains(&hosts::host_of(pane.id)) {
					continue;
				}
				let mirrors = pane.tmux.iter_mut().flat_map(|t| &mut t.mirrors);
				let terms = pane.term.iter_mut().chain(pane.ended.iter_mut());
				for term in terms.chain(mirrors.filter_map(|m| m.term.as_mut())) {
					term.release();
				}
			}
		}
		self.poll_scratch = scratch;
		#[cfg(native)]
		self.poll_backlog_later();
		if changed {
			if !git_changed {
				self.touch();
			}
			Polled::State
		} else if screens {
			Polled::Screens
		} else {
			Polled::Nothing
		}
	}
}

#[cfg(all(test, native))]
mod tests {
	use std::sync::{
		Arc,
		atomic::{AtomicI32, Ordering},
	};

	use stencil_term::{Inbox, Link, Screen, Terminal};

	use super::*;

	struct MockLink {
		exit: Arc<AtomicI32>,
	}

	impl Link for MockLink {
		fn write(&mut self, _: &[u8]) {}

		fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

		fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

		fn exit_status(&mut self) -> Option<i32> {
			let code = self.exit.load(Ordering::Acquire);
			(code != i32::MIN).then_some(code)
		}

		fn clear(&mut self) {}
	}

	#[test]
	fn poll_skips_idle_remote_panes_and_catches_output_and_exit() {
		let mut session =
			Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
		let bus = CapabilityBus::default();
		let (wake, _driver) = flume::unbounded();
		bus.set_wake(Wake::Channel(wake));
		session.set_bus(bus);
		let id = session.focus_id().expect("initial pane");
		let inbox = Inbox::new();
		let exit = Arc::new(AtomicI32::new(i32::MIN));
		let term =
			Terminal::remote(Screen::new(80, 24), MockLink { exit: Arc::clone(&exit) }, &inbox);
		session.pane_mut(id).expect("pane").term = Some(term);

		// First poll installs the background parser and records PollSeen.
		assert_eq!(session.poll(), Polled::Nothing);
		assert_eq!(session.poll_scratch.idle_skips, 0);

		// Second poll with no output, timer, or setting change skips the idle
		// pane.
		assert_eq!(session.poll(), Polled::Nothing);
		assert_eq!(session.poll_scratch.idle_skips, 1);

		// Remote output pushed to the inbox wakes the pane via `backlogged()`.
		inbox.push(b"\x1b]2;updated\x07");
		let deadline = Instant::now() + Duration::from_secs(2);
		let mut saw_title = false;
		while Instant::now() < deadline {
			let _ = session.poll();
			if session.pane(id).is_some_and(|p| p.title == "updated") {
				saw_title = true;
				break;
			}
			std::thread::sleep(Duration::from_millis(2));
		}
		assert!(saw_title, "remote title event must never be missed");

		// Once the background worker finishes settling, subsequent idle polls
		// skip the pane.
		let before = session.poll_scratch.idle_skips;
		let settle_deadline = Instant::now() + Duration::from_secs(2);
		while Instant::now() < settle_deadline {
			let _ = session.poll();
			if session.poll_scratch.idle_skips > before {
				break;
			}
			std::thread::sleep(Duration::from_millis(5));
		}
		assert!(session.poll_scratch.idle_skips > before);
		assert_eq!(session.poll(), Polled::Nothing);

		// Remote exit is detected immediately even while otherwise idle.
		exit.store(7, Ordering::Release);
		assert_eq!(session.poll(), Polled::State);
		assert_eq!(session.pane(id).and_then(|p| p.exited), Some(7));
	}

	#[test]
	fn poll_scratch_is_isolated_between_sessions() {
		let make = || {
			let mut session =
				Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
			let bus = CapabilityBus::default();
			let (wake, driver) = flume::unbounded();
			bus.set_wake(Wake::Channel(wake));
			session.set_bus(bus);
			let id = session.focus_id().expect("initial pane");
			let inbox = Inbox::new();
			let exit = Arc::new(AtomicI32::new(i32::MIN));
			let term = Terminal::remote(Screen::new(80, 24), MockLink { exit }, &inbox);
			session.pane_mut(id).expect("pane").term = Some(term);
			(session, id, driver)
		};

		let (mut a, id_a, _driver_a) = make();
		let (mut b, id_b, _driver_b) = make();
		assert_eq!(id_a, id_b, "both sessions start with the same pane id");

		assert_eq!(a.poll(), Polled::Nothing);
		assert_eq!(a.poll_scratch.idle_skips, 0);
		assert_eq!(a.poll(), Polled::Nothing);
		assert_eq!(a.poll_scratch.idle_skips, 1);

		// Session B has its own PollScratch and must not skip its first poll
		// even though Session A cached the same pane id on this thread.
		assert_eq!(b.poll(), Polled::Nothing);
		assert_eq!(b.poll_scratch.idle_skips, 0);
		assert_eq!(b.poll(), Polled::Nothing);
		assert_eq!(b.poll_scratch.idle_skips, 1);
	}

	#[test]
	fn idle_skip_keeps_realtime_surface_clock_live() {
		let mut session =
			Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
		session.clock_origin = Some(Instant::now());
		let bus = CapabilityBus::default();
		let (wake, _driver) = flume::unbounded();
		bus.set_wake(Wake::Channel(wake));
		session.set_bus(bus);
		let id = session.focus_id().expect("initial pane");
		let inbox = Inbox::new();
		let exit = Arc::new(AtomicI32::new(i32::MIN));
		let term = Terminal::remote(Screen::new(80, 24), MockLink { exit }, &inbox);
		session.pane_mut(id).expect("pane").term = Some(term);

		assert_eq!(session.poll(), Polled::Nothing);
		assert_eq!(session.poll_scratch.idle_skips, 0);
		let t0 = session
			.pane(id)
			.and_then(|p| p.term.as_ref())
			.expect("term")
			.screen()
			.surfaces()
			.clock();
		session
			.pane_mut(id)
			.and_then(|p| p.term.as_mut())
			.expect("term")
			.release();

		std::thread::sleep(Duration::from_millis(25));
		// Idle poll skips the pane without taking its lease, yet the live
		// surface clock still advances.
		assert_eq!(session.poll(), Polled::Nothing);
		assert_eq!(session.poll_scratch.idle_skips, 1);
		let t1 = session
			.pane(id)
			.and_then(|p| p.term.as_ref())
			.expect("term")
			.screen()
			.surfaces()
			.clock();
		assert!(t1 >= t0 + 15, "idle-skipped realtime clock froze: t0={t0}, t1={t1}");
	}
}

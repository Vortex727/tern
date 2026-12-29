//! Git blame engine: porcelain parsing, relative-time formatting, and
//! `(repo, path, HEAD)` caching for instant file switching.

#[cfg(native)]
use std::{
	collections::VecDeque,
	path::{Path, PathBuf},
	sync::{Arc, LazyLock},
};

#[cfg(native)]
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use stencil_hash::HashMap;

#[cfg(native)]
use crate::{GitConfig, GitError, Repo, model::Rev};

/// The 40-zero SHA git blame emits for uncommitted working-tree lines.
pub const UNCOMMITTED_SHA: &str = "0000000000000000000000000000000000000000";

/// Interned commit metadata shared across every [`BlameLine`] attributed to
/// the same commit within a [`BlameFile`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameCommit {
	/// Full 40-character commit SHA (all zeroes when [`Self::uncommitted`]).
	pub sha:         String,
	/// Author display name (`author`).
	pub author:      String,
	/// Author email without surrounding `<` / `>` (`author-mail`).
	pub author_mail: String,
	/// Author timestamp in Unix seconds (`author-time`).
	pub author_time: i64,
	/// First line of the commit message (`summary`).
	pub summary:     String,
	/// Whether this commit represents uncommitted lines (`00000000…`).
	pub uncommitted: bool,
}

impl BlameCommit {
	/// Short 7-character commit hash (empty for uncommitted lines).
	#[must_use]
	pub fn short_sha(&self) -> &str {
		if self.uncommitted {
			""
		} else {
			let end = self.sha.len().min(7);
			&self.sha[..end]
		}
	}
}

/// Blame metadata for a single line of a file, referencing an interned
/// [`BlameCommit`] in [`BlameFile::commits`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameLine {
	/// Index into [`BlameFile::commits`].
	pub commit_idx: u32,
	/// 1-based line number in the original commit.
	pub orig_line:  u32,
	/// 1-based line number in the final file.
	pub final_line: u32,
}

/// Parsed blame result for an entire file, indexed by 0-based line number.
///
/// Unique commit metadata is interned once in [`Self::commits`] so large files
/// do not duplicate four heap strings per line.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameFile {
	/// Interned commit metadata indexed by [`BlameLine::commit_idx`].
	#[serde(default)]
	pub commits:     Vec<BlameCommit>,
	/// One entry per line of the file, ordered by [`BlameLine::final_line`].
	pub lines:       Vec<BlameLine>,
	/// Precomputed `(min, max)` author timestamps across committed lines.
	#[serde(default)]
	pub time_bounds: Option<(i64, i64)>,
}

impl BlameFile {
	/// Blame entry for 0-based `line`.
	#[must_use]
	pub fn line(&self, line: usize) -> Option<&BlameLine> {
		self.lines.get(line)
	}

	/// Blame entry for 1-based `line_no`.
	#[must_use]
	pub fn line_1based(&self, line_no: u32) -> Option<&BlameLine> {
		let idx = line_no.checked_sub(1)? as usize;
		if let Some(entry) = self.lines.get(idx)
			&& entry.final_line == line_no
		{
			return Some(entry);
		}
		self
			.lines
			.binary_search_by_key(&line_no, |l| l.final_line)
			.ok()
			.and_then(|i| self.lines.get(i))
	}

	/// Interned commit metadata for `line`.
	#[must_use]
	pub fn commit(&self, line: &BlameLine) -> Option<&BlameCommit> {
		self.commits.get(line.commit_idx as usize)
	}

	/// Blame line and its interned commit metadata for 0-based `line`.
	#[must_use]
	pub fn line_commit(&self, line: usize) -> Option<(&BlameLine, &BlameCommit)> {
		let entry = self.line(line)?;
		let commit = self.commit(entry)?;
		Some((entry, commit))
	}

	/// Blame line and its interned commit metadata for 1-based `line_no`.
	#[must_use]
	pub fn line_commit_1based(&self, line_no: u32) -> Option<(&BlameLine, &BlameCommit)> {
		let entry = self.line_1based(line_no)?;
		let commit = self.commit(entry)?;
		Some((entry, commit))
	}

	/// Iterates over every `(line, commit)` pair in file order.
	pub fn iter_lines(&self) -> impl Iterator<Item = (&BlameLine, &BlameCommit)> {
		self
			.lines
			.iter()
			.filter_map(|line| self.commit(line).map(|commit| (line, commit)))
	}

	/// Oldest and newest timestamps across committed lines (`(0, 0)` when none).
	#[must_use]
	pub const fn time_bounds(&self) -> (i64, i64) {
		match self.time_bounds {
			Some(bounds) => bounds,
			None => (0, 0),
		}
	}
}

/// Normalized age heat in `0.0..=1.0` (`1.0` = newest, `0.0` = oldest).
#[must_use]
pub fn age_heat(author_time: i64, min_time: i64, max_time: i64) -> f32 {
	if max_time <= min_time {
		return 0.5;
	}
	#[expect(clippy::cast_precision_loss, reason = "unix timestamp deltas fit f64 cleanly")]
	let span = (max_time - min_time) as f64;
	#[expect(clippy::cast_precision_loss, reason = "unix timestamp deltas fit f64 cleanly")]
	let pos = author_time.saturating_sub(min_time) as f64;
	#[expect(clippy::cast_possible_truncation, reason = "clamped to 0.0..=1.0")]
	let ratio = (pos / span).clamp(0.0, 1.0) as f32;
	ratio
}

/// Returns true if `sha` is git's all-zeroes uncommitted sentinel.
#[must_use]
pub fn is_uncommitted_sha(sha: &str) -> bool {
	!sha.is_empty() && sha.bytes().all(|b| b == b'0')
}

/// Cached per-commit metadata encountered during porcelain parsing.
#[derive(Clone, Debug, Default)]
struct CommitMeta {
	author:      String,
	author_mail: String,
	author_time: i64,
	summary:     String,
}

/// Parses the stdout of `git blame --porcelain` into a [`BlameFile`].
///
/// Porcelain format emits commit header fields (`author`, `author-mail`,
/// `author-time`, `summary`, …) only on the first appearance of each SHA and
/// omits them on subsequent lines attributed to the same commit. Each line
/// record ends with a tab-prefixed source content line (`\t…`).
#[must_use]
pub fn parse_porcelain(output: &str) -> BlameFile {
	let mut sha_to_idx: HashMap<String, u32> = HashMap::default();
	let mut commits: Vec<BlameCommit> = Vec::new();
	let mut lines = Vec::new();
	let mut min_t = i64::MAX;
	let mut max_t = i64::MIN;

	let mut current_sha: Option<String> = None;
	let mut orig_line: u32 = 0;
	let mut final_line: u32 = 0;
	let mut meta = CommitMeta::default();
	let mut has_meta = false;

	for raw in output.lines() {
		// Content line (`\t<source>`) terminates the current entry.
		if raw.starts_with('\t') {
			if let Some(sha) = current_sha.take() {
				let commit_idx = if let Some(&idx) = sha_to_idx.get(&sha) {
					if has_meta {
						let m = std::mem::take(&mut meta);
						if let Some(existing) = commits.get_mut(idx as usize) {
							if existing.author.is_empty() && !m.author.is_empty() {
								existing.author = m.author;
							}
							if existing.author_mail.is_empty() && !m.author_mail.is_empty() {
								existing.author_mail = m.author_mail;
							}
							if existing.author_time == 0 && m.author_time != 0 {
								existing.author_time = m.author_time;
								if !existing.uncommitted && m.author_time > 0 {
									min_t = min_t.min(m.author_time);
									max_t = max_t.max(m.author_time);
								}
							}
							if existing.summary.is_empty() && !m.summary.is_empty() {
								existing.summary = m.summary;
							}
						}
					}
					idx
				} else {
					let m = if has_meta {
						std::mem::take(&mut meta)
					} else {
						CommitMeta::default()
					};
					let uncommitted = is_uncommitted_sha(&sha);
					if !uncommitted && m.author_time > 0 {
						min_t = min_t.min(m.author_time);
						max_t = max_t.max(m.author_time);
					}
					let idx = u32::try_from(commits.len()).unwrap_or(u32::MAX);
					sha_to_idx.insert(sha.clone(), idx);
					commits.push(BlameCommit {
						sha,
						author: m.author,
						author_mail: m.author_mail,
						author_time: m.author_time,
						summary: m.summary,
						uncommitted,
					});
					idx
				};
				lines.push(BlameLine { commit_idx, orig_line, final_line });
			}
			has_meta = false;
			continue;
		}

		if current_sha.is_none() {
			// Header line: `<40-hex-sha> <orig_line> <final_line> [<num_lines>]`
			if let Some((sha, orig, fin)) = parse_header_line(raw) {
				current_sha = Some(sha.to_owned());
				orig_line = orig;
				final_line = fin;
				meta = CommitMeta::default();
				has_meta = false;
			}
			continue;
		}

		// Metadata lines for the current commit.
		if let Some(val) = raw.strip_prefix("author ") {
			val.clone_into(&mut meta.author);
			has_meta = true;
		} else if let Some(val) = raw.strip_prefix("author-mail ") {
			strip_angle_brackets(val).clone_into(&mut meta.author_mail);
			has_meta = true;
		} else if let Some(val) = raw.strip_prefix("author-time ") {
			if let Ok(ts) = val.trim().parse::<i64>() {
				meta.author_time = ts;
				has_meta = true;
			}
		} else if let Some(val) = raw.strip_prefix("summary ") {
			val.clone_into(&mut meta.summary);
			has_meta = true;
		}
	}

	// Ensure lines are ordered by 1-based `final_line` even if porcelain
	// emitted hunks out of order.
	if lines.windows(2).any(|w| w[0].final_line > w[1].final_line) {
		lines.sort_by_key(|l| l.final_line);
	}

	let time_bounds = (min_t <= max_t).then_some((min_t, max_t));
	BlameFile { commits, lines, time_bounds }
}

/// Returns true if `bytes` is a 40-char SHA-1 or 64-char SHA-256 hex OID.
fn is_hex_oid(bytes: &[u8]) -> bool {
	matches!(bytes.len(), 40 | 64) && bytes.iter().all(u8::is_ascii_hexdigit)
}

/// Parses `<sha> <orig_line> <final_line> [<num_lines>]`.
fn parse_header_line(line: &str) -> Option<(&str, u32, u32)> {
	let mut parts = line.split_ascii_whitespace();
	let sha = parts.next()?;
	if !is_hex_oid(sha.as_bytes()) {
		return None;
	}
	let orig: u32 = parts.next()?.parse().ok()?;
	let fin: u32 = parts.next()?.parse().ok()?;
	Some((sha, orig, fin))
}

/// Strips optional surrounding `<` and `>` from an email field.
fn strip_angle_brackets(s: &str) -> &str {
	let s = s.trim();
	s.strip_prefix('<')
		.and_then(|rest| rest.strip_suffix('>'))
		.unwrap_or(s)
}

/// Formats `author_time` relative to `now_secs` as human-readable text
/// (e.g. `"just now"`, `"5 mins ago"`, `"3 days ago"`, `"2 months ago"`).
#[must_use]
pub fn format_relative_time(author_time: i64, now_secs: i64) -> String {
	let delta = now_secs.saturating_sub(author_time);
	if delta < 60 {
		return String::from("just now");
	}
	let mins = delta / 60;
	if mins < 60 {
		return if mins == 1 {
			String::from("1 min ago")
		} else {
			format!("{mins} mins ago")
		};
	}
	let hours = delta / 3_600;
	if hours < 24 {
		return if hours == 1 {
			String::from("1 hour ago")
		} else {
			format!("{hours} hours ago")
		};
	}
	let days = delta / 86_400;
	if days < 30 {
		return if days == 1 {
			String::from("1 day ago")
		} else {
			format!("{days} days ago")
		};
	}
	let months = days / 30;
	if months < 12 {
		return if months == 1 {
			String::from("1 month ago")
		} else {
			format!("{months} months ago")
		};
	}
	let years = days / 365;
	if years <= 1 {
		String::from("1 year ago")
	} else {
		format!("{years} years ago")
	}
}

/// Compact relative time for the gutter blame lane (e.g. `"now"`, `"5m"`,
/// `"3d"`, `"2mo"`, `"1y"`).
#[must_use]
pub fn format_relative_short(author_time: i64, now_secs: i64) -> String {
	let delta = now_secs.saturating_sub(author_time);
	if delta < 60 {
		return String::from("now");
	}
	let mins = delta / 60;
	if mins < 60 {
		return format!("{mins}m");
	}
	let hours = delta / 3_600;
	if hours < 24 {
		return format!("{hours}h");
	}
	let days = delta / 86_400;
	if days < 30 {
		return format!("{days}d");
	}
	let months = days / 30;
	if months < 12 {
		return format!("{months}mo");
	}
	let years = (days / 365).max(1);
	format!("{years}y")
}

#[cfg(native)]
impl Repo {
	/// Runs `git blame --porcelain -- <rel_path>` and parses the result.
	pub fn blame(&self, rel_path: &str) -> Result<BlameFile, GitError> {
		let _span = tracing::debug_span!("git_blame", path = rel_path).entered();
		let out = self.git(&["--literal-pathspecs", "blame", "--porcelain", "--", rel_path])?;
		Ok(parse_porcelain(&out))
	}

	/// Blames `rel_path` at `rev` (worktree, index, or a specific commit).
	pub fn blame_at(&self, rel_path: &str, rev: &Rev) -> Result<BlameFile, GitError> {
		match rev {
			Rev::Worktree => self.blame(rel_path),
			Rev::Commit(id) => {
				if id.is_empty() || id.starts_with('-') {
					return Err(GitError::Failed {
						args:    format!("blame {id}"),
						code:    None,
						message: format!("invalid revision: {id}"),
					});
				}
				let _span = tracing::debug_span!("git_blame_at", path = rel_path, rev = %id).entered();
				let out =
					self.git(&["--literal-pathspecs", "blame", "--porcelain", id, "--", rel_path])?;
				Ok(parse_porcelain(&out))
			},
			Rev::Index => {
				let _span = tracing::debug_span!("git_blame_index", path = rel_path).entered();
				let Some(bytes) = read_index_blob_checked(self, rel_path)? else {
					return Ok(BlameFile::default());
				};
				if self.head_oid() == "UNBORN" {
					return Ok(uncommitted_blame(&bytes));
				}
				let tree_entry =
					self.git(&["--literal-pathspecs", "ls-tree", "HEAD", "--", rel_path])?;
				if tree_entry.split_whitespace().nth(1) != Some("blob") {
					return Ok(uncommitted_blame(&bytes));
				}
				let out = self.git_bytes(
					&["--literal-pathspecs", "blame", "--porcelain", "--contents", "-", "--", rel_path],
					Some(&bytes),
				)?;
				Ok(parse_porcelain(&String::from_utf8_lossy(&out)))
			},
		}
	}

	/// Returns the current `HEAD` commit SHA, or `"UNBORN"` on an unborn branch.
	///
	/// Resolves `.git/HEAD` (loose refs and `packed-refs`, including linked
	/// worktrees) in-process to avoid spawning `git rev-parse` on blame cache
	/// hits, falling back to `git rev-parse --verify HEAD` only when the
	/// repository uses an unsupported ref backend (such as reftable).
	pub fn head_oid(&self) -> String {
		if let Some(oid) = resolve_head_in_process(&self.root) {
			return oid;
		}
		self
			.git(&["rev-parse", "--verify", "HEAD"])
			.map_or_else(|_| String::from("UNBORN"), |s| s.trim().to_owned())
	}
}

/// Resolves `HEAD` in-process by reading `.git/HEAD`, loose refs, and
/// `packed-refs` (handling linked worktrees via `commondir`).
///
/// Returns `Some(oid)` for a valid commit SHA, `Some("UNBORN")` for an unborn
/// branch, or `None` if `.git` cannot be located, uses a non-files ref
/// backend (e.g. `reftable`), or encounters a non-`NotFound` I/O error,
/// letting callers fall back to `git rev-parse`.
#[cfg(native)]
fn resolve_head_in_process(root: &Path) -> Option<String> {
	let git_dir = crate::read::resolve_git_dir(root)?;
	if git_dir.join("reftable").is_dir() {
		return None;
	}
	let common_dir = match std::fs::read_to_string(git_dir.join("commondir")) {
		Ok(text) => {
			let rel = text.trim();
			if rel.is_empty() {
				git_dir.clone()
			} else {
				let joined = git_dir.join(rel);
				joined.canonicalize().unwrap_or(joined)
			}
		},
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => git_dir.clone(),
		Err(_) => return None,
	};
	if common_dir.join("reftable").is_dir() {
		return None;
	}
	let mut target = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
	for _ in 0..8 {
		let line = target.trim();
		if is_hex_oid(line.as_bytes()) {
			return Some(line.to_owned());
		}
		let ref_name = line.strip_prefix("ref:")?.trim();
		if ref_name.is_empty()
			|| ref_name == "refs/heads/.invalid"
			|| ref_name.starts_with('/')
			|| ref_name.contains("..")
			|| ref_name.contains('\\')
		{
			return None;
		}
		match std::fs::read_to_string(git_dir.join(ref_name)) {
			Ok(loose) => {
				target = loose;
				continue;
			},
			Err(err) if err.kind() == std::io::ErrorKind::NotFound => {},
			Err(_) => return None,
		}
		if common_dir != git_dir {
			match std::fs::read_to_string(common_dir.join(ref_name)) {
				Ok(loose) => {
					target = loose;
					continue;
				},
				Err(err) if err.kind() == std::io::ErrorKind::NotFound => {},
				Err(_) => return None,
			}
		}
		let ref_bytes = ref_name.as_bytes();
		match std::fs::read(common_dir.join("packed-refs")) {
			Ok(packed) => {
				for raw in packed.split(|&b| b == b'\n') {
					let raw = raw.trim_ascii();
					if raw.is_empty() || raw.starts_with(b"#") || raw.starts_with(b"^") {
						continue;
					}
					let Some(space) = raw.iter().position(|&b| b == b' ') else {
						continue;
					};
					let oid = &raw[..space];
					let name = &raw[space + 1..];
					if name == ref_bytes && is_hex_oid(oid) {
						return std::str::from_utf8(oid).ok().map(str::to_owned);
					}
				}
			},
			Err(err) if err.kind() == std::io::ErrorKind::NotFound => {},
			Err(_) => return None,
		}
		return Some(String::from("UNBORN"));
	}
	None
}

/// Outcome of probing `:0:<rel_path>` in-process via `gix`.
#[cfg(native)]
enum IndexBlobProbe {
	/// Staged text blob within [`crate::asset::MAX_FILE_BYTES`].
	Text(Vec<u8>),
	/// Staged blob is binary or larger than [`crate::asset::MAX_FILE_BYTES`].
	Skipped,
	/// Path has no stage-0 blob entry in the index.
	Missing,
	/// In-process probe unavailable (e.g. reftable, sparse index, ODB miss).
	Fallback,
}

/// Opens the repository with `gix` and loads the unverified worktree index,
/// returning `None` for reftable or sparse-index repositories.
#[cfg(native)]
fn open_gix_index(root: &Path) -> Option<(gix::Repository, gix::index::File)> {
	let git_dir = crate::read::resolve_git_dir(root)?;
	if git_dir.join("reftable").is_dir() {
		return None;
	}
	let gix_repo = gix::open::Options::isolated()
		.with(gix::sec::Trust::Full)
		.open(&git_dir)
		.ok()?
		.to_thread_local();
	let index = gix::index::File::at_or_default(
		gix_repo.index_path(),
		gix_repo.object_hash(),
		true,
		gix::index::decode::Options::default(),
	)
	.ok()?;
	if index.is_sparse() {
		return None;
	}
	Some((gix_repo, index))
}

/// Outcome of looking up `:0:<rel_path>`'s OID in-process via `gix`.
#[cfg(native)]
enum IndexOidLookup {
	/// Stage-0 blob entry exists with this hex OID.
	Found(String),
	/// Index read cleanly and `:0:<rel_path>` has no stage-0 blob entry.
	Missing,
	/// In-process index lookup unavailable (e.g. reftable, sparse index).
	Fallback,
}

/// Returns true if `mode` is stored as a blob object in the ODB.
#[cfg(native)]
const fn is_index_blob_mode(mode: gix::index::entry::Mode) -> bool {
	matches!(
		mode,
		gix::index::entry::Mode::FILE
			| gix::index::entry::Mode::FILE_EXECUTABLE
			| gix::index::entry::Mode::SYMLINK
	)
}

/// Resolves the stage-0 blob OID for `rel_path` in-process.
#[cfg(native)]
fn resolve_index_blob_oid_in_process(root: &Path, rel_path: &str) -> IndexOidLookup {
	let Some((_gix_repo, index)) = open_gix_index(root) else {
		return IndexOidLookup::Fallback;
	};
	let entry = index.entry_by_path_and_stage(
		gix::bstr::BStr::new(rel_path),
		gix::index::entry::Stage::Unconflicted,
	);
	match entry.filter(|e| is_index_blob_mode(e.mode)) {
		Some(e) => IndexOidLookup::Found(e.id.to_hex().to_string()),
		None => IndexOidLookup::Missing,
	}
}

/// Resolves the stage-0 blob OID for `rel_path`, returning `None` when absent.
#[cfg(native)]
fn index_blob_oid(repo: &Repo, rel_path: &str) -> Option<String> {
	match resolve_index_blob_oid_in_process(&repo.root, rel_path) {
		IndexOidLookup::Found(oid) => return Some(oid),
		IndexOidLookup::Missing => return None,
		IndexOidLookup::Fallback => {},
	}
	let spec = format!(":0:{rel_path}");
	let out = repo
		.git(&["rev-parse", "--verify", "--quiet", &spec])
		.ok()?;
	let oid = out.trim();
	(!oid.is_empty()).then(|| oid.to_owned())
}

/// Probes and reads `:0:<rel_path>` in-process, checking size before loading
/// blob data and rejecting binary blobs.
#[cfg(native)]
fn probe_index_blob_in_process(root: &Path, rel_path: &str) -> IndexBlobProbe {
	let Some((gix_repo, index)) = open_gix_index(root) else {
		return IndexBlobProbe::Fallback;
	};
	let Some(entry) = index
		.entry_by_path_and_stage(
			gix::bstr::BStr::new(rel_path),
			gix::index::entry::Stage::Unconflicted,
		)
		.filter(|e| is_index_blob_mode(e.mode))
	else {
		return IndexBlobProbe::Missing;
	};
	let Ok(header) = gix_repo.find_header(entry.id) else {
		return IndexBlobProbe::Fallback;
	};
	if header.kind() != gix::objs::Kind::Blob {
		return IndexBlobProbe::Missing;
	}
	if header.size() > crate::asset::MAX_FILE_BYTES {
		return IndexBlobProbe::Skipped;
	}
	let Ok(blob) = gix_repo.find_blob(entry.id) else {
		return IndexBlobProbe::Fallback;
	};
	let bytes = blob.detach().data;
	if bytes.len() as u64 > crate::asset::MAX_FILE_BYTES || crate::diff::is_binary(&bytes) {
		return IndexBlobProbe::Skipped;
	}
	IndexBlobProbe::Text(bytes)
}

/// Reads the staged `:0:<rel_path>` blob if it is text within
/// [`crate::asset::MAX_FILE_BYTES`]; returns `Ok(None)` when binary or too
/// large, and `Err` when absent or unreadable.
#[cfg(native)]
fn read_index_blob_checked(repo: &Repo, rel_path: &str) -> Result<Option<Vec<u8>>, GitError> {
	match probe_index_blob_in_process(&repo.root, rel_path) {
		IndexBlobProbe::Text(bytes) => return Ok(Some(bytes)),
		IndexBlobProbe::Skipped => return Ok(None),
		IndexBlobProbe::Missing => {
			return Err(GitError::Failed {
				args:    format!("cat-file blob :0:{rel_path}"),
				code:    None,
				message: format!("path not staged at stage 0: {rel_path}"),
			});
		},
		IndexBlobProbe::Fallback => {},
	}
	let spec = format!(":0:{rel_path}");
	let size_out = repo.git(&["cat-file", "-s", &spec])?;
	if size_out
		.trim()
		.parse::<u64>()
		.is_ok_and(|size| size > crate::asset::MAX_FILE_BYTES)
	{
		return Ok(None);
	}
	let bytes = repo.git_bytes(&["cat-file", "blob", &spec], None)?;
	if bytes.len() as u64 > crate::asset::MAX_FILE_BYTES || crate::diff::is_binary(&bytes) {
		return Ok(None);
	}
	Ok(Some(bytes))
}

/// Synthesizes uncommitted blame entries for a newly staged file whose path
/// does not exist in `HEAD`.
#[cfg(native)]
fn uncommitted_blame(bytes: &[u8]) -> BlameFile {
	if bytes.is_empty() {
		return BlameFile::default();
	}
	let text = String::from_utf8_lossy(bytes);
	let commits = vec![BlameCommit {
		sha:         String::from(UNCOMMITTED_SHA),
		author:      String::from("Not Committed Yet"),
		author_mail: String::new(),
		author_time: 0,
		summary:     String::new(),
		uncommitted: true,
	}];
	let lines = text
		.lines()
		.enumerate()
		.map(|(i, _)| {
			let line_no = u32::try_from(i + 1).unwrap_or(u32::MAX);
			BlameLine { commit_idx: 0, orig_line: line_no, final_line: line_no }
		})
		.collect();
	BlameFile { commits, lines, time_bounds: None }
}

/// Maximum number of `(repo, path, HEAD)` blame files held in memory.
#[cfg(native)]
const CACHE_CAP: usize = 128;

/// Cache key: `(worktree root, repo-relative path, HEAD SHA)`.
#[cfg(native)]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BlameCacheKey {
	/// Worktree root directory.
	pub repo: PathBuf,
	/// Path relative to `repo`.
	pub path: String,
	/// `HEAD` OID when blamed.
	pub head: String,
}

/// Bounded FIFO/LRU cache of parsed [`BlameFile`]s keyed by `(repo, path,
/// HEAD)`.
#[cfg(native)]
pub struct BlameCache {
	inner: Mutex<BlameCacheInner>,
}

#[cfg(native)]
struct BlameCacheInner {
	entries: HashMap<BlameCacheKey, Arc<BlameFile>>,
	order:   VecDeque<BlameCacheKey>,
	cap:     usize,
}

#[cfg(native)]
impl BlameCache {
	/// Creates a cache holding at most `cap` blame files.
	#[must_use]
	pub fn new(cap: usize) -> Self {
		Self {
			inner: Mutex::new(BlameCacheInner {
				entries: HashMap::default(),
				order:   VecDeque::new(),
				cap:     cap.max(1),
			}),
		}
	}

	/// Looks up a cached blame file.
	#[must_use]
	pub fn get(&self, key: &BlameCacheKey) -> Option<Arc<BlameFile>> {
		self.inner.lock().entries.get(key).cloned()
	}

	/// Inserts `blame` under `key`, evicting any superseded mutable entry for
	/// the same `(repo, path)` and evicting the oldest entry if full.
	pub fn insert(&self, key: BlameCacheKey, blame: Arc<BlameFile>) {
		let mut inner = self.inner.lock();
		if let Some(existing) = inner.entries.get_mut(&key) {
			*existing = blame;
			return;
		}
		// When inserting a mutable worktree or index blame snapshot, drop any
		// superseded entry of the same kind for `(repo, path)` so repeated
		// edits or staging operations don't churn warm `COMMIT:` entries.
		let mutable_prefix = if key.head.starts_with("WT:") {
			Some("WT:")
		} else if key.head.starts_with("INDEX:") {
			Some("INDEX:")
		} else {
			None
		};
		if let Some(prefix) = mutable_prefix {
			let keep = |k: &BlameCacheKey| {
				!(k.repo == key.repo && k.path == key.path && k.head.starts_with(prefix))
			};
			inner.entries.retain(|k, _| keep(k));
			inner.order.retain(keep);
		}
		while inner.entries.len() >= inner.cap {
			let Some(oldest) = inner.order.pop_front() else {
				break;
			};
			inner.entries.remove(&oldest);
		}
		inner.order.push_back(key.clone());
		inner.entries.insert(key, blame);
	}

	/// Removes all cached blame entries for `repo_root` and `rel_path` (e.g.
	/// after saving edits to the file).
	pub fn invalidate_file(&self, repo_root: &Path, rel_path: &str) {
		let mut inner = self.inner.lock();
		inner
			.entries
			.retain(|k, _| !(k.repo == repo_root && k.path == rel_path));
		inner
			.order
			.retain(|k| !(k.repo == repo_root && k.path == rel_path));
	}

	/// Removes all cached blame entries for `repo_root`.
	pub fn invalidate_repo(&self, repo_root: &Path) {
		let mut inner = self.inner.lock();
		inner.entries.retain(|k, _| k.repo != repo_root);
		inner.order.retain(|k| k.repo != repo_root);
	}

	/// Removes mutable cached blame entries (`WT:*`, `INDEX:*`, raw `HEAD`)
	/// for `repo_root`, keeping immutable `COMMIT:*` entries warm across
	/// staging, checkout, and branch operations.
	pub fn invalidate_mutable(&self, repo_root: &Path) {
		let mut inner = self.inner.lock();
		let keep = |k: &BlameCacheKey| k.repo != repo_root || k.head.starts_with("COMMIT:");
		inner.entries.retain(|k, _| keep(k));
		inner.order.retain(keep);
	}

	/// Returns the cached blame for `(repo, rel_path, rev)` or runs
	/// [`Repo::blame_at`] and caches the result.
	pub fn get_or_load_at(
		&self,
		repo: &Repo,
		rel_path: &str,
		rev: &Rev,
	) -> Result<Arc<BlameFile>, GitError> {
		let Some(rev_key) = rev_cache_key(repo, rel_path, rev) else {
			if matches!(rev, Rev::Index) {
				return Err(GitError::Failed {
					args:    format!("cat-file blob :0:{rel_path}"),
					code:    None,
					message: format!("path not staged at stage 0: {rel_path}"),
				});
			}
			return Ok(Arc::new(repo.blame_at(rel_path, rev)?));
		};
		let key = BlameCacheKey { repo: repo.root.clone(), path: rel_path.to_owned(), head: rev_key };
		if let Some(cached) = self.get(&key) {
			return Ok(cached);
		}
		let parsed = Arc::new(repo.blame_at(rel_path, rev)?);
		self.insert(key, Arc::clone(&parsed));
		Ok(parsed)
	}
}

/// Fingerprint of a worktree file's mtime and byte length, so external edits
/// while `HEAD` is unchanged never serve stale cached blame.
#[cfg(native)]
fn worktree_fingerprint(repo: &Repo, rel_path: &str) -> Option<String> {
	let meta = std::fs::metadata(repo.root.join(rel_path)).ok()?;
	let modified = meta.modified().ok()?;
	let (sign, dur) = match modified.duration_since(std::time::UNIX_EPOCH) {
		Ok(d) => ('+', d),
		Err(e) => ('-', e.duration()),
	};
	Some(format!("{sign}{}.{}:{}", dur.as_secs(), dur.subsec_nanos(), meta.len()))
}

/// Cache key discriminator for `(repo, rel_path, rev)`.
/// Returns `None` if a worktree file cannot be fingerprinted or an index
/// stage-0 entry is absent, so callers never cache under an empty/stale key.
#[cfg(native)]
fn rev_cache_key(repo: &Repo, rel_path: &str, rev: &Rev) -> Option<String> {
	match rev {
		Rev::Worktree => {
			let fp = worktree_fingerprint(repo, rel_path)?;
			let head = repo.head_oid();
			Some(format!("WT:{head}:{fp}"))
		},
		Rev::Commit(id) => Some(format!("COMMIT:{id}")),
		Rev::Index => {
			let blob = index_blob_oid(repo, rel_path)?;
			let head = repo.head_oid();
			Some(format!("INDEX:{head}:{blob}"))
		},
	}
}

/// Process-wide blame cache shared across file views.
#[cfg(native)]
pub fn shared_cache() -> &'static BlameCache {
	static CACHE: LazyLock<BlameCache> = LazyLock::new(|| BlameCache::new(CACHE_CAP));
	&CACHE
}

/// Blames `rel_path` in `repo`, returning a cached result for the current
/// `HEAD` and worktree file fingerprint when available.
#[cfg(native)]
pub fn cached_blame(repo: &Repo, rel_path: &str) -> Result<Arc<BlameFile>, GitError> {
	cached_blame_at(repo, rel_path, &Rev::Worktree)
}

/// Blames `rel_path` in `repo` at `rev`, returning a cached result for
/// `(repo, rel_path, rev)` when available.
#[cfg(native)]
pub fn cached_blame_at(repo: &Repo, rel_path: &str, rev: &Rev) -> Result<Arc<BlameFile>, GitError> {
	shared_cache().get_or_load_at(repo, rel_path, rev)
}

/// Discovers the repository containing `abs_path` and runs cached blame on it,
/// returning `(repo_root, rel_path, blame)`.
#[cfg(native)]
pub fn blame_path(
	abs_path: &Path,
	config: GitConfig,
) -> Result<(PathBuf, String, Arc<BlameFile>), GitError> {
	let dir = abs_path.parent().unwrap_or(abs_path);
	let repo = Repo::open(dir, config)?;
	let canonical_root = std::fs::canonicalize(&repo.root).unwrap_or_else(|_| repo.root.clone());
	let canonical_file = std::fs::canonicalize(abs_path).unwrap_or_else(|_| abs_path.to_path_buf());
	let rel = canonical_file
		.strip_prefix(&canonical_root)
		.or_else(|_| abs_path.strip_prefix(&repo.root))
		.map_err(|_| {
			GitError::Invalid(format!("path {} is outside repository", abs_path.display()))
		})?;
	let rel_str = rel.to_string_lossy().replace('\\', "/");
	let blame = cached_blame(&repo, &rel_str)?;
	Ok((repo.root, rel_str, blame))
}

#[cfg(test)]
mod tests {
	use super::*;

	const SAMPLE_PORCELAIN: &str = "\
1111111111111111111111111111111111111111 1 1 2
author Can
author-mail <can@stencil.so>
author-time 1700000000
author-tz +0000
committer Can
committer-mail <can@stencil.so>
committer-time 1700000000
committer-tz +0000
summary Fix frame pacing: avoid extra layout
filename src/main.rs
\tfn main() {
1111111111111111111111111111111111111111 2 2
\t    println!(\"hello\");
0000000000000000000000000000000000000000 3 3 1
author Not Committed Yet
author-mail <not.committed.yet>
author-time 1700259200
author-tz +0000
committer Not Committed Yet
committer-mail <not.committed.yet>
committer-time 1700259200
committer-tz +0000
summary Version of src/main.rs from the working tree
previous 1111111111111111111111111111111111111111 src/main.rs
filename src/main.rs
\t    let x = 42;
2222222222222222222222222222222222222222 10 4 1
author Ada Lovelace
author-mail <ada@example.com>
author-time 1699000000
author-tz -0500
committer Ada Lovelace
committer-mail <ada@example.com>
committer-time 1699000000
committer-tz -0500
summary Initial engine
filename src/main.rs
\t}
";

	#[test]
	fn parses_porcelain_with_repeated_commits_and_uncommitted() {
		let file = parse_porcelain(SAMPLE_PORCELAIN);
		assert_eq!(file.lines.len(), 4);
		assert_eq!(file.commits.len(), 3, "repeated commit metadata is interned once");

		let (l0, c0) = file.line_commit(0).unwrap();
		assert_eq!(c0.sha, "1111111111111111111111111111111111111111");
		assert_eq!(c0.short_sha(), "1111111");
		assert_eq!(c0.author, "Can");
		assert_eq!(c0.author_mail, "can@stencil.so");
		assert_eq!(c0.author_time, 1_700_000_000);
		assert_eq!(c0.summary, "Fix frame pacing: avoid extra layout");
		assert_eq!(l0.orig_line, 1);
		assert_eq!(l0.final_line, 1);
		assert!(!c0.uncommitted);

		// Second line repeats commit 1111... and shares the interned commit
		// entry.
		let (l1, c1) = file.line_commit(1).unwrap();
		assert_eq!(l1.commit_idx, l0.commit_idx);
		assert_eq!(c1.sha, c0.sha);
		assert_eq!(c1.author, "Can");
		assert_eq!(c1.author_mail, "can@stencil.so");
		assert_eq!(c1.author_time, 1_700_000_000);
		assert_eq!(c1.summary, "Fix frame pacing: avoid extra layout");
		assert_eq!(l1.orig_line, 2);
		assert_eq!(l1.final_line, 2);
		assert!(!c1.uncommitted);

		// Third line is uncommitted.
		let (l2, c2) = file.line_commit(2).unwrap();
		assert!(c2.uncommitted);
		assert_eq!(c2.short_sha(), "");
		assert_eq!(l2.final_line, 3);

		// Fourth line is a distinct commit with different orig_line vs
		// final_line.
		let (l3, c3) = file.line_commit(3).unwrap();
		assert_eq!(c3.author, "Ada Lovelace");
		assert_eq!(c3.author_mail, "ada@example.com");
		assert_eq!(l3.orig_line, 10);
		assert_eq!(l3.final_line, 4);
		assert!(!c3.uncommitted);
	}

	#[test]
	fn parses_empty_output() {
		let file = parse_porcelain("");
		assert!(file.lines.is_empty());
	}

	#[test]
	fn relative_time_formatting() {
		let now = 1_700_000_000;
		assert_eq!(format_relative_time(now, now), "just now");
		assert_eq!(format_relative_time(now + 100, now), "just now");
		assert_eq!(format_relative_time(now - 60, now), "1 min ago");
		assert_eq!(format_relative_time(now - 300, now), "5 mins ago");
		assert_eq!(format_relative_time(now - 3_600, now), "1 hour ago");
		assert_eq!(format_relative_time(now - 7_200, now), "2 hours ago");
		assert_eq!(format_relative_time(now - 86_400, now), "1 day ago");
		assert_eq!(format_relative_time(now - 3 * 86_400, now), "3 days ago");
		assert_eq!(format_relative_time(now - 35 * 86_400, now), "1 month ago");
		assert_eq!(format_relative_time(now - 65 * 86_400, now), "2 months ago");
		assert_eq!(format_relative_time(now - 400 * 86_400, now), "1 year ago");
		assert_eq!(format_relative_time(now - 800 * 86_400, now), "2 years ago");

		assert_eq!(format_relative_short(now - 10, now), "now");
		assert_eq!(format_relative_short(now - 300, now), "5m");
		assert_eq!(format_relative_short(now - 7_200, now), "2h");
		assert_eq!(format_relative_short(now - 3 * 86_400, now), "3d");
		assert_eq!(format_relative_short(now - 65 * 86_400, now), "2mo");
		assert_eq!(format_relative_short(now - 800 * 86_400, now), "2y");
	}

	#[cfg(native)]
	#[test]
	fn cache_keys_by_repo_path_and_head_and_evicts() {
		let cache = BlameCache::new(2);
		let k1 = BlameCacheKey {
			repo: PathBuf::from("/repo"),
			path: String::from("a.rs"),
			head: String::from("aaa"),
		};
		let k2 = BlameCacheKey {
			repo: PathBuf::from("/repo"),
			path: String::from("a.rs"),
			head: String::from("bbb"),
		};
		let k3 = BlameCacheKey {
			repo: PathBuf::from("/repo"),
			path: String::from("b.rs"),
			head: String::from("bbb"),
		};
		let b1 = Arc::new(parse_porcelain(SAMPLE_PORCELAIN));
		let b2 = Arc::new(BlameFile::default());
		cache.insert(k1.clone(), Arc::clone(&b1));
		cache.insert(k2.clone(), Arc::clone(&b2));
		assert_eq!(cache.get(&k1).map(|b| b.lines.len()), Some(4));
		assert_eq!(cache.get(&k2).map(|b| b.lines.len()), Some(0));

		// Inserting a 3rd entry evicts the oldest (k1).
		cache.insert(k3.clone(), Arc::clone(&b1));
		assert!(cache.get(&k1).is_none());
		assert!(cache.get(&k2).is_some());
		assert!(cache.get(&k3).is_some());

		cache.invalidate_file(Path::new("/repo"), "b.rs");
		assert!(cache.get(&k3).is_none());
		assert!(cache.get(&k2).is_some());

		cache.invalidate_repo(Path::new("/repo"));
		assert!(cache.get(&k2).is_none());
	}

	#[test]
	fn line_1based_and_time_bounds_and_age_heat() {
		let file = parse_porcelain(SAMPLE_PORCELAIN);
		assert_eq!(file.line_commit_1based(0), None);
		assert_eq!(file.line_commit_1based(1).map(|(_, c)| c.author.as_str()), Some("Can"));
		assert_eq!(file.line_commit_1based(3).map(|(_, c)| c.uncommitted), Some(true));
		assert_eq!(file.line_commit_1based(4).map(|(_, c)| c.author.as_str()), Some("Ada Lovelace"));
		assert_eq!(file.line_commit_1based(5), None);

		// Uncommitted line 3 (time 1_700_259_200) is excluded from bounds.
		let (min_t, max_t) = file.time_bounds();
		assert_eq!((min_t, max_t), (1_699_000_000, 1_700_000_000));
		assert!((age_heat(min_t, min_t, max_t) - 0.0).abs() < f32::EPSILON);
		assert!((age_heat(max_t, min_t, max_t) - 1.0).abs() < f32::EPSILON);
		assert!((age_heat(min_t, min_t, min_t) - 0.5).abs() < f32::EPSILON);
	}

	#[cfg(native)]
	#[test]
	fn blame_at_rev_distinguishes_commits_and_index_and_worktree() {
		use std::process::Command;

		let dir = std::env::temp_dir().join(format!("stencil-git-blame-rev-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir_all(&dir).unwrap();
		let run = |args: &[&str]| {
			let out = Command::new("git")
				.args(args)
				.current_dir(&dir)
				.env("GIT_AUTHOR_NAME", "Tester")
				.env("GIT_AUTHOR_EMAIL", "t@example.com")
				.env("GIT_COMMITTER_NAME", "Tester")
				.env("GIT_COMMITTER_EMAIL", "t@example.com")
				.output()
				.unwrap();
			assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
			String::from_utf8_lossy(&out.stdout).trim().to_owned()
		};
		run(&["init", "-q"]);
		assert_eq!(resolve_head_in_process(&dir).as_deref(), Some("UNBORN"));

		std::fs::write(dir.join("a.txt"), "one\n").unwrap();
		run(&["add", "a.txt"]);
		// Staged file on an unborn branch falls back to uncommitted blame.
		let unborn_repo = Repo::open(&dir, GitConfig::default()).unwrap();
		let b_unborn = unborn_repo.blame_at("a.txt", &Rev::Index).unwrap();
		assert_eq!(b_unborn.lines.len(), 1);
		assert!(b_unborn.line_commit_1based(1).unwrap().1.uncommitted);

		run(&["commit", "-q", "-m", "first"]);
		let c1 = run(&["rev-parse", "HEAD"]);
		assert_eq!(resolve_head_in_process(&dir).as_deref(), Some(c1.as_str()));

		std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
		run(&["add", "a.txt"]);
		run(&["commit", "-q", "-m", "second"]);
		let c2 = run(&["rev-parse", "HEAD"]);

		// Verify packed-refs resolution in-process as well.
		run(&["pack-refs", "--all"]);
		assert_eq!(resolve_head_in_process(&dir).as_deref(), Some(c2.as_str()));

		// Stage a 3rd line in index and add a 4th line only in worktree.
		std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
		run(&["add", "a.txt"]);
		std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();

		let repo = Repo::open(&dir, GitConfig::default()).unwrap();
		let cache = BlameCache::new(8);

		let b_c1 = cache
			.get_or_load_at(&repo, "a.txt", &Rev::Commit(c1.clone()))
			.unwrap();
		assert_eq!(b_c1.lines.len(), 1);
		assert_eq!(b_c1.line_commit_1based(1).unwrap().1.sha, c1);

		let b_c2 = cache
			.get_or_load_at(&repo, "a.txt", &Rev::Commit(c2.clone()))
			.unwrap();
		assert_eq!(b_c2.lines.len(), 2);
		assert_eq!(b_c2.line_commit_1based(1).unwrap().1.sha, c1);
		assert_eq!(b_c2.line_commit_1based(2).unwrap().1.sha, c2);

		let b_idx = cache.get_or_load_at(&repo, "a.txt", &Rev::Index).unwrap();
		assert_eq!(b_idx.lines.len(), 3);
		assert_eq!(b_idx.line_commit_1based(1).unwrap().1.sha, c1);
		assert_eq!(b_idx.line_commit_1based(2).unwrap().1.sha, c2);
		assert!(!b_idx.line_commit_1based(2).unwrap().1.uncommitted);
		assert!(b_idx.line_commit_1based(3).unwrap().1.uncommitted);

		// Newly staged file missing from HEAD falls back to uncommitted blame.
		std::fs::write(dir.join("new.txt"), "alpha\nbeta\n").unwrap();
		run(&["add", "new.txt"]);
		let b_new = cache.get_or_load_at(&repo, "new.txt", &Rev::Index).unwrap();
		assert_eq!(b_new.lines.len(), 2);
		assert!(b_new.line_commit_1based(1).unwrap().1.uncommitted);
		assert!(b_new.line_commit_1based(2).unwrap().1.uncommitted);

		let b_wt = cache
			.get_or_load_at(&repo, "a.txt", &Rev::Worktree)
			.unwrap();
		assert_eq!(b_wt.lines.len(), 4);
		assert!(b_wt.line_commit_1based(4).unwrap().1.uncommitted);

		// Second call hits cache (same Arc).
		let b_c1_again = cache
			.get_or_load_at(&repo, "a.txt", &Rev::Commit(c1))
			.unwrap();
		assert!(Arc::ptr_eq(&b_c1, &b_c1_again));

		// Modifying the worktree file while HEAD is unchanged invalidates
		// cached worktree blame.
		let b_wt_cached = cache
			.get_or_load_at(&repo, "a.txt", &Rev::Worktree)
			.unwrap();
		assert!(Arc::ptr_eq(&b_wt, &b_wt_cached));

		std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
		let b_wt_edited = cache
			.get_or_load_at(&repo, "a.txt", &Rev::Worktree)
			.unwrap();
		assert!(!Arc::ptr_eq(&b_wt, &b_wt_edited));
		assert_eq!(b_wt_edited.lines.len(), 5);
		assert!(b_wt_edited.line_commit_1based(5).unwrap().1.uncommitted);

		let _ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn parses_sha256_headers_and_backfills_time_bounds() {
		let sha256 = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
		let uncommitted256 = "0".repeat(64);
		let porcelain = format!(
			"{sha256} 1 1 2\nauthor Grace\nauthor-mail <grace@example.com>\nsummary sha256 \
			 commit\nfilename f.rs\n\tline one\n{sha256} 2 2\nauthor-time 1700500000\n\tline \
			 two\n{uncommitted256} 3 3 1\nauthor Not Committed Yet\nauthor-time 1700999999\n\tline \
			 three\n"
		);
		let file = parse_porcelain(&porcelain);
		assert_eq!(file.lines.len(), 3);
		assert_eq!(file.commits.len(), 2);
		let (_, c0) = file.line_commit(0).unwrap();
		assert_eq!(c0.sha, sha256);
		assert_eq!(c0.short_sha(), "a1b2c3d");
		assert_eq!(c0.author_time, 1_700_500_000);
		assert!(!c0.uncommitted);
		let (_, c2) = file.line_commit(2).unwrap();
		assert!(c2.uncommitted);
		assert_eq!(c2.short_sha(), "");
		// Backfilled author_time on repeated SHA updates time_bounds, while
		// uncommitted line timestamp remains excluded.
		assert_eq!(file.time_bounds(), (1_700_500_000, 1_700_500_000));
	}

	#[cfg(native)]
	#[test]
	fn cache_evicts_superseded_wt_and_index_without_churning_commits() {
		let cache = BlameCache::new(3);
		let repo = PathBuf::from("/repo");
		let c1 = BlameCacheKey {
			repo: repo.clone(),
			path: String::from("a.rs"),
			head: String::from("COMMIT:1111"),
		};
		let c2 = BlameCacheKey {
			repo: repo.clone(),
			path: String::from("b.rs"),
			head: String::from("COMMIT:2222"),
		};
		let wt1 = BlameCacheKey {
			repo: repo.clone(),
			path: String::from("a.rs"),
			head: String::from("WT:head1:fp1"),
		};
		let wt2 = BlameCacheKey {
			repo: repo.clone(),
			path: String::from("a.rs"),
			head: String::from("WT:head1:fp2"),
		};
		let wt3 = BlameCacheKey {
			repo: repo.clone(),
			path: String::from("a.rs"),
			head: String::from("WT:head1:fp3"),
		};
		let blame = Arc::new(BlameFile::default());

		cache.insert(c1.clone(), Arc::clone(&blame));
		cache.insert(c2.clone(), Arc::clone(&blame));
		cache.insert(wt1.clone(), Arc::clone(&blame));
		// Repeated worktree edits supersede earlier WT entries instead of
		// evicting warm COMMIT entries.
		cache.insert(wt2.clone(), Arc::clone(&blame));
		cache.insert(wt3.clone(), Arc::clone(&blame));

		assert!(cache.get(&c1).is_some(), "warm COMMIT entry preserved");
		assert!(cache.get(&c2).is_some(), "warm COMMIT entry preserved");
		assert!(cache.get(&wt1).is_none(), "superseded WT entry evicted");
		assert!(cache.get(&wt2).is_none(), "superseded WT entry evicted");
		assert!(cache.get(&wt3).is_some(), "latest WT entry kept");

		// Index entries similarly supersede earlier INDEX entries for the same
		// `(repo, path)` without touching distinct prefixes when capacity allows.
		let cache2 = BlameCache::new(3);
		let idx1 = BlameCacheKey {
			repo: repo.clone(),
			path: String::from("a.rs"),
			head: String::from("INDEX:head1:blob1"),
		};
		let idx2 = BlameCacheKey {
			repo,
			path: String::from("a.rs"),
			head: String::from("INDEX:head1:blob2"),
		};
		cache2.insert(c1.clone(), Arc::clone(&blame));
		cache2.insert(wt3.clone(), Arc::clone(&blame));
		cache2.insert(idx1.clone(), Arc::clone(&blame));
		cache2.insert(idx2.clone(), Arc::clone(&blame));
		assert!(cache2.get(&c1).is_some());
		assert!(cache2.get(&wt3).is_some());
		assert!(cache2.get(&idx1).is_none());
		assert!(cache2.get(&idx2).is_some());
	}

	#[cfg(native)]
	#[test]
	fn resolve_head_in_process_guards_reftable_invalid_and_non_utf8_packed_refs() {
		let base =
			std::env::temp_dir().join(format!("stencil-git-blame-head-guards-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&base);

		// Non-UTF-8 ref in packed-refs does not break lookup of HEAD's ref.
		let repo_packed = base.join("packed-non-utf8");
		std::fs::create_dir_all(repo_packed.join(".git/refs/heads")).unwrap();
		std::fs::write(repo_packed.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
		let expected_oid = "1234567890abcdef1234567890abcdef12345678";
		let mut packed = Vec::new();
		packed.extend_from_slice(b"# pack-refs with: peeled fully-peeled sorted\n");
		packed
			.extend_from_slice(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/heads/bad-\xff-ref\n");
		packed.extend_from_slice(format!("{expected_oid} refs/heads/main\n").as_bytes());
		std::fs::write(repo_packed.join(".git/packed-refs"), &packed).unwrap();
		assert_eq!(resolve_head_in_process(&repo_packed).as_deref(), Some(expected_oid));

		// `refs/heads/.invalid` returns None so callers fall back to git.
		let repo_invalid = base.join("invalid-ref");
		std::fs::create_dir_all(repo_invalid.join(".git")).unwrap();
		std::fs::write(repo_invalid.join(".git/HEAD"), "ref: refs/heads/.invalid\n").unwrap();
		assert_eq!(resolve_head_in_process(&repo_invalid), None);

		// `reftable` directory in git_dir returns None.
		let repo_reftable = base.join("reftable");
		std::fs::create_dir_all(repo_reftable.join(".git/reftable")).unwrap();
		std::fs::write(repo_reftable.join(".git/HEAD"), format!("{expected_oid}\n")).unwrap();
		assert_eq!(resolve_head_in_process(&repo_reftable), None);

		// Non-NotFound I/O error on packed-refs (e.g. directory) returns None
		// instead of falsely reporting UNBORN.
		let repo_io_err = base.join("packed-is-dir");
		std::fs::create_dir_all(repo_io_err.join(".git/packed-refs")).unwrap();
		std::fs::write(repo_io_err.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
		assert_eq!(resolve_head_in_process(&repo_io_err), None);

		let _ = std::fs::remove_dir_all(&base);
	}

	#[cfg(native)]
	#[test]
	fn index_blame_guards_binary_blobs_and_missing_stage0() {
		use std::process::Command;

		let dir =
			std::env::temp_dir().join(format!("stencil-git-blame-index-guard-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir_all(&dir).unwrap();
		let run = |args: &[&str]| {
			let out = Command::new("git")
				.args(args)
				.current_dir(&dir)
				.env("GIT_AUTHOR_NAME", "Tester")
				.env("GIT_AUTHOR_EMAIL", "t@example.com")
				.env("GIT_COMMITTER_NAME", "Tester")
				.env("GIT_COMMITTER_EMAIL", "t@example.com")
				.output()
				.unwrap();
			assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
		};
		run(&["init", "-q"]);
		std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
		run(&["add", "a.txt"]);
		run(&["commit", "-q", "-m", "init"]);

		std::fs::write(dir.join("bin.dat"), b"PNG\0\x01\x02\x03").unwrap();
		run(&["add", "bin.dat"]);
		std::fs::write(dir.join("untracked.txt"), "nope\n").unwrap();

		let repo = Repo::open(&dir, GitConfig::default()).unwrap();
		let cache = BlameCache::new(8);

		// Missing stage-0 entry returns None from rev_cache_key and errors
		// cleanly without caching under an empty OID.
		assert_eq!(rev_cache_key(&repo, "untracked.txt", &Rev::Index), None);
		assert!(
			cache
				.get_or_load_at(&repo, "untracked.txt", &Rev::Index)
				.is_err()
		);

		// Staged binary blob is guarded and returns an empty BlameFile.
		let binary_blame = cache.get_or_load_at(&repo, "bin.dat", &Rev::Index).unwrap();
		assert!(binary_blame.lines.is_empty());

		let _ = std::fs::remove_dir_all(&dir);
	}
}

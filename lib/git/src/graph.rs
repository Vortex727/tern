//! Commit-graph lanes: which column each commit sits in and the line
//! segments each row draws.
//!
//! Rules: the checked-out commit's first-parent chain keeps lane 0; a
//! commit takes the leftmost lane expecting it (other lanes expecting it end
//! with an elbow into its node); a commit's first parent continues its lane,
//! further parents (merges) take the leftmost free lane to the right; freed
//! lanes are reused. Colors follow lanes and cycle through
//! [`PALETTE_LEN`] entries.
//!
//! Every row carries all the segments crossing its band, so a painter draws
//! any row on its own: lanes passing by run `Top → Bottom`, lanes ending in
//! the node run `Top → Mid` (an elbow when they come from another lane), and
//! the node's parents leave `Mid → Bottom`. A parent missing from the list
//! (history cut at a limit) keeps its lane down to the bottom edge.
//!
//! [`layout`] is one pass over the rows, O(rows × lanes): 100 000 commits of
//! a busy synthetic history (12 lanes) lay out in about 10 ms in release
//! builds (`cargo test -p stencil-git --release -- --ignored graph`).

use serde::{Deserialize, Serialize};
use stencil_hash::HashMap;

use crate::model::Commit;

/// Distinct lane colors (`--lane-0` … in the stylesheet).
pub const PALETTE_LEN: u8 = 10;

/// Configurable horizontal columns of the commit graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GraphColumn {
	/// Branch, tag and worktree chips.
	Ref,
	/// Commit lane graph.
	Graph,
	/// Commit subject and summary.
	Message,
	/// Commit author avatar and name.
	Author,
	/// Diffstat file count and stacked add/del bar.
	Changes,
	/// Commit date and time.
	Datetime,
	/// Abbreviated commit SHA.
	Sha,
}

/// Default left-to-right order of the seven graph columns.
pub const DEFAULT_COLUMN_ORDER: [GraphColumn; 7] = [
	GraphColumn::Ref,
	GraphColumn::Graph,
	GraphColumn::Message,
	GraphColumn::Author,
	GraphColumn::Changes,
	GraphColumn::Datetime,
	GraphColumn::Sha,
];

/// Static layout constraints for a [`GraphColumn`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColumnMeta {
	/// Narrowest width the column can shrink to (px).
	pub min_width:       f32,
	/// Default width when reset (px; `0.0` means auto-fit for `Graph`).
	pub default_width:   f32,
	/// Width at or below which the column header collapses its label to an icon
	/// (px).
	pub show_icon_width: f32,
}

impl GraphColumn {
	/// Static layout metadata for this column.
	pub const fn meta(self) -> ColumnMeta {
		match self {
			Self::Ref => {
				ColumnMeta { min_width: 32.0, default_width: 180.0, show_icon_width: 55.0 }
			},
			Self::Graph => {
				ColumnMeta { min_width: 56.0, default_width: 0.0, show_icon_width: 56.0 }
			},
			Self::Message => {
				ColumnMeta { min_width: 50.0, default_width: 420.0, show_icon_width: 55.0 }
			},
			Self::Author => {
				ColumnMeta { min_width: 32.0, default_width: 150.0, show_icon_width: 55.0 }
			},
			Self::Changes => {
				ColumnMeta { min_width: 108.0, default_width: 140.0, show_icon_width: 58.0 }
			},
			Self::Datetime => {
				ColumnMeta { min_width: 50.0, default_width: 96.0, show_icon_width: 55.0 }
			},
			Self::Sha => {
				ColumnMeta { min_width: 50.0, default_width: 78.0, show_icon_width: 50.0 }
			},
		}
	}

	/// Minimum width of this column, adding `scrollbar_w` when it is the last
	/// visible column unless doing so would exceed `max_width`.
	pub fn effective_min_width(self, is_last: bool, graph_content_w: f32, scrollbar_w: f32) -> f32 {
		let base = self.meta().min_width;
		if !is_last {
			return base;
		}
		let expanded = base + scrollbar_w.max(0.0);
		let max = self.max_width(is_last, graph_content_w);
		if expanded <= max { expanded } else { base }
	}

	/// Header icon-collapse threshold for this column, adding `scrollbar_w`
	/// when it is the last visible column unless doing so would exceed
	/// `max_width`.
	pub fn effective_show_icon_width(
		self,
		is_last: bool,
		graph_content_w: f32,
		scrollbar_w: f32,
	) -> f32 {
		let base = self.meta().show_icon_width;
		if !is_last {
			return base;
		}
		let expanded = base + scrollbar_w.max(0.0);
		let max = self.max_width(is_last, graph_content_w);
		if expanded <= max { expanded } else { base }
	}

	/// Upper width cap for this column: `Graph` is capped at `graph_content_w`
	/// except when it is the last visible column (which fills the remaining
	/// viewport).
	pub fn max_width(self, is_last: bool, graph_content_w: f32) -> f32 {
		if self == Self::Graph && !is_last {
			graph_content_w.max(self.meta().min_width)
		} else {
			f32::MAX
		}
	}

	/// Whether the header should collapse its text label to an icon at `width`.
	pub fn should_collapse_header(
		self,
		width: f32,
		is_last: bool,
		graph_content_w: f32,
		scrollbar_w: f32,
	) -> bool {
		width <= self.effective_show_icon_width(is_last, graph_content_w, scrollbar_w)
	}
}

/// Deduplicates `order` and appends any missing [`GraphColumn`]s in
/// [`DEFAULT_COLUMN_ORDER`], so all seven columns appear exactly once.
pub fn normalize_column_order(order: &[GraphColumn]) -> Vec<GraphColumn> {
	let mut out = Vec::with_capacity(DEFAULT_COLUMN_ORDER.len());
	for &col in order {
		if !out.contains(&col) {
			out.push(col);
		}
	}
	for col in DEFAULT_COLUMN_ORDER {
		if !out.contains(&col) {
			out.push(col);
		}
	}
	out
}

/// Moves `source` immediately before (`after == false`) or after
/// (`after == true`) `target` within `order`, returning a normalized seven-item
/// order.
pub fn reorder_columns(
	order: &[GraphColumn],
	source: GraphColumn,
	target: GraphColumn,
	after: bool,
) -> Vec<GraphColumn> {
	let mut next = normalize_column_order(order);
	if source == target {
		return next;
	}
	next.retain(|&c| c != source);
	if let Some(pos) = next.iter().position(|&c| c == target) {
		let at = if after { pos + 1 } else { pos };
		next.insert(at, source);
	} else {
		next.push(source);
	}
	next
}

/// Computes updated widths across visible columns when dragging column `idx`
/// toward `desired` px.
///
/// - Respects the dragged column's minimum width and the `Graph` column's
///   `graph_content_w` upper cap. Only non-last columns have resize grips, so
///   `idx + 1 >= visible.len()` is a no-op.
/// - Growing or shrinking any column resizes only that column directly without
///   crushing trailing fixed metadata columns (`Author`, `Changes`, `Datetime`,
///   `Sha`) or inflating `Message`, so every drag is smooth, predictable, and
///   reversible.
pub fn redistribute_resize(
	visible: &[GraphColumn],
	initial: &[f32],
	idx: usize,
	desired: f32,
	graph_content_w: f32,
) -> Vec<f32> {
	let n = visible.len();
	let mut out = initial.to_vec();
	if n < 2 || idx + 1 >= n || initial.len() != n {
		return out;
	}
	let min_w = visible[idx].meta().min_width;
	let max_w = visible[idx].max_width(false, graph_content_w);
	let clamped = desired.clamp(min_w, max_w);
	if (clamped - initial[idx]).abs() < 0.5 {
		return out;
	}
	out[idx] = clamped;
	out
}

/// Per-commit diffstat shown in the graph's `Changes` column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitStat {
	/// Files touched by the commit.
	pub files:     u32,
	/// Lines inserted.
	pub additions: u32,
	/// Lines deleted.
	pub deletions: u32,
}

impl CommitStat {
	/// Total changed lines (`additions + deletions`).
	pub const fn total(self) -> u32 {
		self.additions.saturating_add(self.deletions)
	}
}

/// Tukey IQR fence bounds computed across loaded commit diff totals.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RowStatsConstraints {
	/// Lower Tukey fence clamped to the observed minimum.
	pub min: f64,
	/// Upper Tukey fence clamped to the observed maximum.
	pub max: f64,
}

/// Computes Tukey IQR outlier fences over non-zero per-commit line-change
/// totals so empty/merge commits never collapse the upper fence to zero.
pub fn row_stats_constraints(totals: &[u32]) -> RowStatsConstraints {
	let mut sorted: Vec<f64> = totals
		.iter()
		.copied()
		.filter(|&v| v > 0)
		.map(f64::from)
		.collect();
	let n = sorted.len();
	if n == 0 {
		return RowStatsConstraints { min: 0.0, max: 0.0 };
	}
	sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
	if n == 1 {
		return RowStatsConstraints { min: 0.0, max: sorted[0] };
	}
	let q1 = sorted[n / 4];
	let median = sorted[n / 2];
	let q3 = sorted[n.saturating_mul(3) / 4];
	let iqr = q3 - q1;
	let upper = median + 1.5 * iqr;
	RowStatsConstraints {
		min: sorted[0].max(median - 1.5 * iqr),
		max: if upper > 0.0 {
			sorted[n - 1].min(upper)
		} else {
			sorted[n - 1]
		},
	}
}

/// Formats a changed-file count with a `999+` cap.
pub fn format_files_count(files: u32) -> String {
	if files > 999 {
		String::from("999+")
	} else {
		files.to_string()
	}
}

/// Formats a line addition/deletion count compactly (`310`, `1.5k`, `18.4k`,
/// `1.2m`) for the hover/selected readout of the graph `Changes` column.
pub fn format_compact_delta(lines: u32) -> String {
	if lines >= 999_950 {
		format!("{:.1}m", f64::from(lines) / 1_000_000.0)
	} else if lines >= 1_000 {
		format!("{:.1}k", f64::from(lines) / 1_000.0)
	} else {
		lines.to_string()
	}
}

/// Computes log-scaled `(added_pct, deleted_pct)` fill percentages in
/// `0.0..=100.0` for the monochrome-glass `Changes` meter track.
pub fn changes_glass_bar_pcts(
	additions: u32,
	deletions: u32,
	constraints: RowStatsConstraints,
) -> (f32, f32) {
	let total = f64::from(additions) + f64::from(deletions);
	if total <= 0.0 {
		return (0.0, 0.0);
	}
	let ref_max = constraints.max.max(256.0);
	let fill = ((total + 1.0).log2() / (ref_max + 1.0).log2()).clamp(0.12, 1.0) * 100.0;
	let mut added = ((f64::from(additions) / total) * fill) as f32;
	let mut deleted = ((f64::from(deletions) / total) * fill) as f32;
	if additions > 0 && deletions > 0 {
		let min_seg = 6.0_f32.min(fill as f32 * 0.5);
		if added < min_seg {
			added = min_seg;
			deleted = (fill as f32 - added).max(min_seg);
		} else if deleted < min_seg {
			deleted = min_seg;
			added = (fill as f32 - deleted).max(min_seg);
		}
	}
	(added, deleted)
}

/// How graph commit search displays matches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
	/// Highlight matching rows in place within the full graph.
	#[default]
	Normal,
	/// Show only matching commits in lane 0 (retaining each commit's lane color)
	/// with inter-row edges suppressed.
	Filter,
}

/// One distinct author entry offered by the graph's Author filter popover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorEntry {
	/// Canonical lowercased filter key (email when present, else author name).
	pub key:   String,
	/// Display name.
	pub name:  String,
	/// Author email.
	pub email: String,
	/// Commits by this author in the loaded snapshot.
	pub count: usize,
}

/// Canonical lowercased filter key for `commit`'s author (email when present,
/// else name).
pub fn author_key(commit: &Commit) -> String {
	identity(commit).trim().to_lowercase()
}

/// Unique authors across `commits`, sorted by commit count descending then
/// name ascending (case-insensitive).
pub fn unique_authors(commits: &[Commit]) -> Vec<AuthorEntry> {
	let mut map: HashMap<String, AuthorEntry> = HashMap::default();
	for commit in commits {
		let key = author_key(commit);
		if key.is_empty() {
			continue;
		}
		map.entry(key.clone())
			.and_modify(|e| {
				e.count += 1;
				if e.name.is_empty() && !commit.author.is_empty() {
					e.name.clone_from(&commit.author);
				}
			})
			.or_insert_with(|| AuthorEntry {
				key,
				name: commit.author.clone(),
				email: commit.email.clone(),
				count: 1,
			});
	}
	let mut out: Vec<AuthorEntry> = map.into_values().collect();
	out.sort_by(|a, b| {
		b.count
			.cmp(&a.count)
			.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
			.then_with(|| a.key.cmp(&b.key))
	});
	out
}

/// Whether the graph is currently in a filtered (flattened) commit list view.
pub fn is_filtered_view<S: std::hash::BuildHasher>(
	author_filter: &std::collections::HashSet<String, S>,
	search_mode: SearchMode,
	search_active: bool,
) -> bool {
	!author_filter.is_empty() || (search_mode == SearchMode::Filter && search_active)
}

/// Indices into `commits` that pass the active author filter and (when
/// `search_mode == SearchMode::Filter && search_active`) commit search hits.
///
/// `search_hits` must be sorted ascending (as produced by a linear scan over
/// `commits`).
pub fn visible_commit_indices<S: std::hash::BuildHasher>(
	commits: &[Commit],
	author_filter: &std::collections::HashSet<String, S>,
	search_hits: &[usize],
	search_mode: SearchMode,
	search_active: bool,
) -> Vec<usize> {
	let filter_search = search_mode == SearchMode::Filter && search_active;
	let filter_authors = !author_filter.is_empty();
	commits
		.iter()
		.enumerate()
		.filter(|(idx, commit)| {
			if filter_authors && !author_filter.contains(&author_key(commit)) {
				return false;
			}
			if filter_search && search_hits.binary_search(idx).is_err() {
				return false;
			}
			true
		})
		.map(|(idx, _)| idx)
		.collect()
}

/// Lane geometry for a list of commits, row for row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layout {
	/// One entry per commit.
	pub rows:  Vec<Row>,
	/// The widest row's lane count (the graph column width in lanes).
	pub width: u16,
}

/// One row's node and segments.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
	/// The commit's lane.
	pub lane:     u16,
	/// The commit node's color index (`0..PALETTE_LEN`).
	pub color:    u8,
	/// Lines drawn in this row's band.
	pub segments: Vec<Segment>,
	/// First commit of a same-author run in its lane: draws the author
	/// avatar instead of a plain dot.
	pub avatar:   bool,
	/// More than one parent.
	pub merge:    bool,
}

/// A line within a row band from one lane point to another; between
/// different lanes it runs level at the node's height ([`Y::Mid`]) and turns
/// into the other lane with a rounded corner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
	/// Start lane.
	pub from:   u16,
	/// Start height.
	pub from_y: Y,
	/// End lane.
	pub to:     u16,
	/// End height.
	pub to_y:   Y,
	/// Color index.
	pub color:  u8,
}

/// A height within a row band.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Y {
	/// The band's top edge.
	Top,
	/// The node's center.
	Mid,
	/// The band's bottom edge.
	Bottom,
}

/// A lane while walking the rows: the commit it runs down to.
#[derive(Clone, Copy, Debug)]
struct Lane<'a> {
	/// The id the lane expects next.
	target: &'a str,
	/// Identity of the last commit drawn in the lane (avatar runs); `None`
	/// for a lane opened by a merge.
	author: Option<&'a str>,
}

/// Lays out `commits` (children before parents, as `git log` lists them);
/// `head` is the checked-out commit id, whose first-parent chain is pinned
/// to lane 0 even when other branches have newer commits.
pub fn layout(commits: &[Commit], head: Option<&str>) -> Layout {
	let _span = tracing::debug_span!("graph_layout", commits = commits.len()).entered();
	let trunk = trunk(commits, head);
	let trunk_end = trunk.iter().rposition(|&on| on);
	let mut lanes: Vec<Option<Lane<'_>>> = Vec::new();
	let mut rows = Vec::with_capacity(commits.len());
	let mut width = 0;
	for (r, commit) in commits.iter().enumerate() {
		let reserved = usize::from(trunk_end.is_some_and(|end| r <= end));
		let above = lanes.len();
		let row = place(&mut lanes, commit, trunk[r], reserved);
		width = width
			.max(above)
			.max(lanes.len())
			.max(usize::from(row.lane) + 1);
		rows.push(row);
	}
	Layout { rows, width: lane_index(width) }
}

/// Lays out one row: picks the node's lane, collects the segments crossing
/// the band and updates `lanes` to what the next row sees.
fn place<'a>(
	lanes: &mut Vec<Option<Lane<'a>>>,
	commit: &'a Commit,
	pinned: bool,
	reserved: usize,
) -> Row {
	let id = commit.id.as_str();
	let lane = node_lane(lanes, id, pinned, reserved);
	if lanes.len() <= lane {
		lanes.resize(lane + 1, None);
	}
	let mut segments = Vec::with_capacity(lanes.len() + commit.parents.len());
	let mut previous = None;
	for (i, slot) in lanes.iter_mut().enumerate() {
		let Some(l) = slot else { continue };
		if l.target == id {
			segments.push(segment(i, Y::Top, lane, Y::Mid, i));
			if i == lane {
				previous = l.author;
			}
			*slot = None;
		} else {
			segments.push(segment(i, Y::Top, i, Y::Bottom, i));
		}
	}
	let author = identity(commit);
	if let Some((first, rest)) = commit.parents.split_first() {
		lanes[lane] = Some(Lane { target: first, author: Some(author) });
		segments.push(segment(lane, Y::Mid, lane, Y::Bottom, lane));
		for parent in rest {
			let to = lanes
				.iter()
				.position(|l| l.is_some_and(|l| l.target == parent))
				.unwrap_or_else(|| {
					let to = free_lane(lanes, lane + 1);
					lanes[to] = Some(Lane { target: parent, author: None });
					to
				});
			let out = segment(lane, Y::Mid, to, Y::Bottom, to);
			if !segments.contains(&out) {
				segments.push(out);
			}
		}
	}
	while lanes.pop_if(|l| l.is_none()).is_some() {}
	Row {
		lane: lane_index(lane),
		color: color(lane),
		segments,
		avatar: previous != Some(author),
		merge: commit.parents.len() > 1,
	}
}

/// The node's lane: lane 0 for a trunk commit (unless lane 0 is busy with
/// another commit, which only a list out of topological order causes), else
/// the leftmost lane expecting it, else the leftmost free lane from
/// `reserved`.
fn node_lane(lanes: &mut Vec<Option<Lane<'_>>>, id: &str, pinned: bool, reserved: usize) -> usize {
	if pinned
		&& lanes
			.first()
			.is_none_or(|l| l.is_none_or(|l| l.target == id))
	{
		return 0;
	}
	lanes
		.iter()
		.position(|l| l.is_some_and(|l| l.target == id))
		.unwrap_or_else(|| free_lane(lanes, reserved))
}

/// The leftmost free lane at or after `start`, growing `lanes` to hold it.
fn free_lane(lanes: &mut Vec<Option<Lane<'_>>>, start: usize) -> usize {
	let at = (start..lanes.len())
		.find(|&i| lanes[i].is_none())
		.unwrap_or_else(|| lanes.len().max(start));
	if lanes.len() <= at {
		lanes.resize(at + 1, None);
	}
	at
}

/// Which rows are on `head`'s first-parent chain (within the list).
fn trunk(commits: &[Commit], head: Option<&str>) -> Vec<bool> {
	let mut on = vec![false; commits.len()];
	let Some(head) = head else { return on };
	let index: HashMap<&str, usize> = commits
		.iter()
		.enumerate()
		.map(|(i, c)| (c.id.as_str(), i))
		.collect();
	let mut next = index.get(head).copied();
	while let Some(i) = next.filter(|&i| !on[i]) {
		on[i] = true;
		next = commits[i]
			.parents
			.first()
			.and_then(|p| index.get(p.as_str()))
			.copied();
	}
	on
}

/// Who a commit counts as for avatar runs: the email, or the name without
/// one.
fn identity(commit: &Commit) -> &str {
	if commit.email.is_empty() {
		&commit.author
	} else {
		&commit.email
	}
}

/// A segment between two lane points, colored like lane `color_of`.
fn segment(from: usize, from_y: Y, to: usize, to_y: Y, color_of: usize) -> Segment {
	Segment { from: lane_index(from), from_y, to: lane_index(to), to_y, color: color(color_of) }
}

/// The palette index of `lane`.
fn color(lane: usize) -> u8 {
	u8::try_from(lane % usize::from(PALETTE_LEN)).unwrap_or(0)
}

/// `lane` as stored in a [`Row`] (saturating; no real graph is that wide).
fn lane_index(lane: usize) -> u16 {
	u16::try_from(lane).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
	use std::time::Instant;

	use super::*;

	/// A commit by `a@x` with `parents`.
	fn c(id: &str, parents: &[&str]) -> Commit {
		by(id, parents, "a@x")
	}

	/// A commit by `email` with `parents`.
	fn by(id: &str, parents: &[&str], email: &str) -> Commit {
		Commit {
			id:      id.to_owned(),
			subject: String::new(),
			summary: String::new(),
			author:  email.to_owned(),
			email:   email.to_owned(),
			time:    0,
			parents: parents.iter().map(|&p| p.to_owned()).collect(),
			refs:    Vec::new(),
			local:   false,
		}
	}

	/// Shorthand segment.
	fn s(from: u16, from_y: Y, to: u16, to_y: Y, color: u8) -> Segment {
		Segment { from, from_y, to, to_y, color }
	}

	/// The node lane of every row.
	fn lanes(layout: &Layout) -> Vec<u16> {
		layout.rows.iter().map(|r| r.lane).collect()
	}

	/// Checks that each row's bottom edge meets the next row's top edge in
	/// the same lanes, and that everything fits `width`.
	fn assert_continuous(layout: &Layout) {
		let edge = |row: &Row, y: Y| {
			let mut v: Vec<u16> = row
				.segments
				.iter()
				.filter_map(|s| {
					if y == Y::Top && s.from_y == Y::Top {
						Some(s.from)
					} else if y == Y::Bottom && s.to_y == Y::Bottom {
						Some(s.to)
					} else {
						None
					}
				})
				.collect();
			v.sort_unstable();
			v.dedup();
			v
		};
		assert!(edge(&layout.rows[0], Y::Top).is_empty());
		for [a, b] in layout.rows.array_windows() {
			assert_eq!(edge(a, Y::Bottom), edge(b, Y::Top));
		}
		for row in &layout.rows {
			assert!(row.lane < layout.width);
			assert!(
				row.segments
					.iter()
					.all(|s| s.from < layout.width && s.to < layout.width)
			);
		}
	}

	#[test]
	fn linear_chain_stays_in_lane_zero() {
		let commits = [c("c", &["b"]), c("b", &["a"]), c("a", &[])];
		for head in [Some("c"), None] {
			let l = layout(&commits, head);
			assert_eq!(lanes(&l), [0, 0, 0]);
			assert_eq!(l.width, 1);
			assert_eq!(l.rows[0].segments, [s(0, Y::Mid, 0, Y::Bottom, 0)]);
			assert_eq!(l.rows[1].segments, [
				s(0, Y::Top, 0, Y::Mid, 0),
				s(0, Y::Mid, 0, Y::Bottom, 0)
			]);
			assert_eq!(l.rows[2].segments, [s(0, Y::Top, 0, Y::Mid, 0)]);
			assert_eq!(l.rows.iter().map(|r| r.avatar).collect::<Vec<_>>(), [true, false, false]);
			assert!(l.rows.iter().all(|r| !r.merge));
		}
	}

	#[test]
	fn merge_opens_a_lane_to_the_right_that_rejoins() {
		let commits = [c("m", &["a", "b"]), c("b", &["r"]), c("a", &["r"]), c("r", &[])];
		let l = layout(&commits, Some("m"));
		assert_eq!(lanes(&l), [0, 1, 0, 0]);
		assert_eq!(l.width, 2);
		assert!(l.rows[0].merge);
		assert_eq!(l.rows[0].segments, [
			s(0, Y::Mid, 0, Y::Bottom, 0),
			s(0, Y::Mid, 1, Y::Bottom, 1)
		]);
		assert_eq!(l.rows[1].segments, [
			s(0, Y::Top, 0, Y::Bottom, 0),
			s(1, Y::Top, 1, Y::Mid, 1),
			s(1, Y::Mid, 1, Y::Bottom, 1),
		]);
		assert_eq!(l.rows[1].color, 1);
		// The merge lane opened without an author: its first commit shows one.
		assert!(l.rows[1].avatar);
		assert_eq!(l.rows[3].segments, [s(0, Y::Top, 0, Y::Mid, 0), s(1, Y::Top, 0, Y::Mid, 1)]);
		assert_continuous(&l);
	}

	#[test]
	fn head_trunk_keeps_lane_zero_under_newer_branches() {
		let commits = [c("f2", &["f1"]), c("f1", &["r"]), c("h", &["r"]), c("r", &[])];
		let pinned = layout(&commits, Some("h"));
		assert_eq!(lanes(&pinned), [1, 1, 0, 0]);
		assert_eq!(pinned.rows[3].segments, [s(0, Y::Top, 0, Y::Mid, 0), s(1, Y::Top, 0, Y::Mid, 1)]);
		assert_continuous(&pinned);
		let free = layout(&commits, None);
		assert_eq!(lanes(&free), [0, 0, 1, 0]);
		assert_continuous(&free);
	}

	#[test]
	fn branches_sharing_a_parent_elbow_into_its_node() {
		let commits = [c("x", &["p"]), c("y", &["p"]), c("z", &["p"]), c("p", &[])];
		let l = layout(&commits, Some("x"));
		assert_eq!(lanes(&l), [0, 1, 2, 0]);
		assert_eq!(l.rows[3].segments, [
			s(0, Y::Top, 0, Y::Mid, 0),
			s(1, Y::Top, 0, Y::Mid, 1),
			s(2, Y::Top, 0, Y::Mid, 2),
		]);
		assert_eq!(l.width, 3);
		assert_continuous(&l);
	}

	#[test]
	fn octopus_merge_fans_out_one_lane_per_parent() {
		let commits =
			[c("m", &["a", "b", "c"]), c("c", &["r"]), c("b", &["r"]), c("a", &["r"]), c("r", &[])];
		let l = layout(&commits, Some("m"));
		assert_eq!(lanes(&l), [0, 2, 1, 0, 0]);
		assert!(l.rows[0].merge);
		assert_eq!(l.rows[0].segments, [
			s(0, Y::Mid, 0, Y::Bottom, 0),
			s(0, Y::Mid, 1, Y::Bottom, 1),
			s(0, Y::Mid, 2, Y::Bottom, 2),
		]);
		assert_eq!(l.width, 3);
		assert_continuous(&l);
	}

	#[test]
	fn merge_parent_already_expected_joins_that_lane() {
		// `b` is expected by lane 1 (tip `t`) when `m` merges it.
		let commits = [c("t", &["b"]), c("m", &["a", "b"]), c("b", &["a"]), c("a", &[])];
		let l = layout(&commits, Some("m"));
		assert_eq!(lanes(&l), [1, 0, 1, 0]);
		assert_eq!(l.rows[1].segments, [
			s(1, Y::Top, 1, Y::Bottom, 1),
			s(0, Y::Mid, 0, Y::Bottom, 0),
			s(0, Y::Mid, 1, Y::Bottom, 1),
		]);
		assert_eq!(l.width, 2);
		assert_continuous(&l);
	}

	#[test]
	fn missing_parents_run_to_the_bottom_edge() {
		let commits = [c("m", &["gone1", "gone2"]), c("d", &["gone3"])];
		let l = layout(&commits, Some("m"));
		assert_eq!(lanes(&l), [0, 2]);
		assert_eq!(l.rows[1].segments, [
			s(0, Y::Top, 0, Y::Bottom, 0),
			s(1, Y::Top, 1, Y::Bottom, 1),
			s(2, Y::Mid, 2, Y::Bottom, 2),
		]);
		assert_eq!(l.width, 3);
		assert_continuous(&l);
	}

	#[test]
	fn freed_lanes_are_reused() {
		let commits = [
			c("m2", &["m1", "f2"]),
			c("f2", &["m1"]),
			c("m1", &["a", "f1"]),
			c("f1", &["a"]),
			c("a", &[]),
			c("orphan", &[]),
		];
		let l = layout(&commits, Some("m2"));
		assert_eq!(lanes(&l), [0, 1, 0, 1, 0, 0]);
		// `f2`'s lane ends in `m1`, whose merge reopens lane 1 for `f1`.
		assert_eq!(l.rows[2].segments, [
			s(0, Y::Top, 0, Y::Mid, 0),
			s(1, Y::Top, 0, Y::Mid, 1),
			s(0, Y::Mid, 0, Y::Bottom, 0),
			s(0, Y::Mid, 1, Y::Bottom, 1),
		]);
		assert_eq!(l.rows[5].segments, []);
		assert_eq!(l.width, 2);
		assert_continuous(&l);
	}

	#[test]
	fn avatars_mark_same_author_runs_per_lane() {
		let commits = [
			by("c3", &["c2"], "ann"),
			by("c2", &["c1"], "ann"),
			by("c1", &["c0"], "bob"),
			by("c0", &[], "ann"),
		];
		let l = layout(&commits, Some("c3"));
		assert_eq!(l.rows.iter().map(|r| r.avatar).collect::<Vec<_>>(), [true, false, true, true]);
	}

	/// A branchy history, newest first: `branches` concurrent branches
	/// with a merge every few commits; HEAD is branch 0's tip.
	fn synthetic(n: usize, branches: usize) -> (Vec<Commit>, String) {
		let mut heads: Vec<Option<String>> = vec![None; branches];
		let mut commits = Vec::with_capacity(n);
		let mut seed = 0x2545_f491_u64;
		for i in 0..n {
			seed = seed
				.wrapping_mul(6_364_136_223_846_793_005)
				.wrapping_add(1_442_695_040_888_963_407);
			let pick = usize::try_from(seed >> 33).unwrap_or(0);
			let b = pick % branches;
			let id = format!("{i:040x}");
			let mut parents: Vec<&str> = heads[b].as_deref().into_iter().collect();
			let other = (pick / branches) % branches;
			if pick % 7 == 0 && other != b {
				parents.extend(heads[other].as_deref());
			}
			let email = if pick % 3 == 0 { "ann" } else { "bob" };
			commits.push(by(&id, &parents, email));
			heads[b] = Some(id);
		}
		commits.reverse();
		let head = heads[0].clone().unwrap_or_default();
		(commits, head)
	}

	#[test]
	fn synthetic_history_stays_continuous() {
		let (commits, head) = synthetic(5_000, 8);
		let l = layout(&commits, Some(&head));
		assert_continuous(&l);
		let pinned = l.rows.iter().zip(&commits).filter(|(_, c)| c.id == head);
		assert!(pinned.into_iter().all(|(r, _)| r.lane == 0));
		assert!(l.width >= 8 && l.width < 64, "{}", l.width);
	}

	#[test]
	#[ignore = "timing: run with --release"]
	fn hundred_thousand_commits_under_a_second() {
		let (commits, head) = synthetic(100_000, 12);
		let start = Instant::now();
		let l = layout(&commits, Some(&head));
		let took = start.elapsed();
		assert_eq!(l.rows.len(), 100_000);
		assert!(took.as_secs_f64() < 1.0, "{took:?}");
		eprintln!("100k commits laid out in {took:?}, width {}", l.width);
	}

	#[test]
	fn row_stats_constraints_clamp_tukey_outliers() {
		assert_eq!(row_stats_constraints(&[]), RowStatsConstraints { min: 0.0, max: 0.0 });
		assert_eq!(row_stats_constraints(&[7]), RowStatsConstraints { min: 0.0, max: 7.0 });
		assert_eq!(row_stats_constraints(&[40, 10, 30, 20]), RowStatsConstraints {
			min: 10.0,
			max: 40.0,
		});
		// Outlier at 100 raises q3 to 4; iqr = 4 - 2 = 2; median + 1.5*iqr = 3 +
		// 3 = 6.
		let c = row_stats_constraints(&[1, 2, 3, 4, 100]);
		assert_eq!(c.min, 1.0);
		assert_eq!(c.max, 6.0);
		// Sparse non-zero commits (>=75% zeros) must not collapse max to 0.0.
		let sparse = row_stats_constraints(&[0, 0, 0, 0, 100]);
		assert_eq!(sparse, RowStatsConstraints { min: 0.0, max: 100.0 });
		let (a, d) = changes_glass_bar_pcts(60, 40, sparse);
		assert!(a > 0.0 && d > 0.0);
		assert_eq!(row_stats_constraints(&[0, 0, 0]), RowStatsConstraints { min: 0.0, max: 0.0 });
	}

	#[test]
	fn changes_formatting_and_glass_bar_pcts() {
		let c = RowStatsConstraints { min: 0.0, max: 100.0 };
		assert_eq!(format_files_count(0), "0");
		assert_eq!(format_files_count(999), "999");
		assert_eq!(format_files_count(1000), "999+");
		assert_eq!(format_compact_delta(310), "310");
		assert_eq!(format_compact_delta(1_500), "1.5k");
		assert_eq!(format_compact_delta(18_420), "18.4k");
		assert_eq!(format_compact_delta(999_949), "999.9k");
		assert_eq!(format_compact_delta(999_950), "1.0m");
		assert_eq!(format_compact_delta(999_999), "1.0m");
		assert_eq!(format_compact_delta(1_250_000), "1.2m");

		let (za, zd) = changes_glass_bar_pcts(0, 0, c);
		assert_eq!((za, zd), (0.0, 0.0));
		let (ga, gd) = changes_glass_bar_pcts(310, 265, c);
		assert!(ga > 0.0 && gd > 0.0 && ga + gd <= 100.01);
		let (sa, sd) = changes_glass_bar_pcts(500, 1, c);
		assert!(sa > sd && sd >= 6.0);
	}

	#[test]
	fn column_order_visibility_persistence_and_resize_redistribution() {
		let defaults = crate::settings::GitSettings::default();
		assert_eq!(defaults.graph_columns_order, DEFAULT_COLUMN_ORDER);
		assert_eq!(defaults.graph_columns_visible, [
			GraphColumn::Ref,
			GraphColumn::Graph,
			GraphColumn::Message,
			GraphColumn::Datetime,
			GraphColumn::Sha,
		]);
		assert_eq!(defaults.visible_columns(), [
			GraphColumn::Ref,
			GraphColumn::Graph,
			GraphColumn::Message,
			GraphColumn::Datetime,
			GraphColumn::Sha,
		]);
		assert!(!defaults.column_visible(GraphColumn::Author));
		assert!(!defaults.column_visible(GraphColumn::Changes));

		// Partial order normalizes to all 7 columns once; drag reorder moves
		// columns.
		assert_eq!(
			normalize_column_order(&[GraphColumn::Sha, GraphColumn::Ref, GraphColumn::Sha]),
			[
				GraphColumn::Sha,
				GraphColumn::Ref,
				GraphColumn::Graph,
				GraphColumn::Message,
				GraphColumn::Author,
				GraphColumn::Changes,
				GraphColumn::Datetime,
			]
		);
		let moved = reorder_columns(&DEFAULT_COLUMN_ORDER, GraphColumn::Sha, GraphColumn::Ref, false);
		assert_eq!(moved[0], GraphColumn::Sha);
		assert_eq!(moved[1], GraphColumn::Ref);
		let moved_after =
			reorder_columns(&DEFAULT_COLUMN_ORDER, GraphColumn::Ref, GraphColumn::Sha, true);
		assert_eq!(moved_after.last(), Some(&GraphColumn::Ref));

		// Persisting order & visibility round-trips and refuses hiding the last
		// column.
		let mut settings = defaults;
		settings.graph_columns_order = moved;
		settings.set_column_visible(GraphColumn::Author, true);
		assert!(settings.column_visible(GraphColumn::Author));
		let json = serde_json::to_string(&settings).unwrap();
		let back: crate::settings::GitSettings = serde_json::from_str(&json).unwrap();
		assert_eq!(back, settings);
		for col in DEFAULT_COLUMN_ORDER {
			settings.set_column_visible(col, false);
		}
		assert_eq!(settings.visible_columns().len(), 1);

		// Resize redistribution: Graph column caps at contentWidth except when
		// last; shrinking `Ref` when `Message` is last never inflates `Message`;
		// last column reserves scrollbar_w; narrow headers collapse to icons.
		let visible = [GraphColumn::Ref, GraphColumn::Graph, GraphColumn::Message];
		let initial = [180.0, 90.0, 420.0];
		let capped = redistribute_resize(&visible, &initial, 1, 260.0, 120.0);
		assert_eq!(capped, [180.0, 120.0, 420.0]);
		let shrunk = redistribute_resize(&visible, &initial, 0, 100.0, 120.0);
		assert_eq!(shrunk, [100.0, 90.0, 420.0]);

		// Narrow-pane `Message` expand tracks 1:1 from 186px with zero dead
		// zone and without crushing trailing `Datetime` / `Sha`.
		let msg_vis = [
			GraphColumn::Ref,
			GraphColumn::Graph,
			GraphColumn::Message,
			GraphColumn::Datetime,
			GraphColumn::Sha,
		];
		let narrow_init = [180.0, 60.0, 186.0, 96.0, 78.0];
		let msg_pref = [180.0, 60.0, 420.0, 96.0, 78.0];
		let nudged = redistribute_resize(&msg_vis, &narrow_init, 2, 200.0, 60.0);
		assert_eq!(nudged, [180.0, 60.0, 200.0, 96.0, 78.0]);
		let widened = redistribute_resize(&msg_vis, &narrow_init, 2, 780.0, 60.0);
		assert_eq!(widened, [180.0, 60.0, 780.0, 96.0, 78.0]);
		let narrowed = redistribute_resize(&msg_vis, &msg_pref, 2, 260.0, 60.0);
		assert_eq!(narrowed, [180.0, 60.0, 260.0, 96.0, 78.0]);

		// Growing `Datetime` never crushes trailing `Sha`, and round-trip drag
		// out & back restores exact initial widths.
		let date_wide = redistribute_resize(&msg_vis, &msg_pref, 3, 180.0, 60.0);
		assert_eq!(date_wide, [180.0, 60.0, 420.0, 180.0, 78.0]);
		let date_back = redistribute_resize(&msg_vis, &date_wide, 3, 96.0, 60.0);
		assert_eq!(date_back, msg_pref);
		let ref_wide = redistribute_resize(&msg_vis, &narrow_init, 0, 260.0, 60.0);
		assert_eq!(ref_wide, [260.0, 60.0, 186.0, 96.0, 78.0]);
		let ref_back = redistribute_resize(&msg_vis, &ref_wide, 0, 180.0, 60.0);
		assert_eq!(ref_back, narrow_init);
		assert_eq!(GraphColumn::Graph.max_width(true, 120.0), f32::MAX);
		assert_eq!(GraphColumn::Sha.effective_min_width(true, 120.0, 14.0), 64.0);
		assert!(GraphColumn::Author.should_collapse_header(55.0, false, 120.0, 14.0));
		assert!(!GraphColumn::Author.should_collapse_header(56.0, false, 120.0, 14.0));
	}

	#[test]
	fn author_and_search_filtering() {
		let mut c0 = by("a", &["b"], "ada@example.com");
		c0.author = String::from("Ada");
		let mut c1 = by("b", &["c"], "bob@example.com");
		c1.author = String::from("Bob");
		let mut c2 = by("c", &[], "ADA@example.com");
		c2.author = String::from("Ada");
		let commits = [c0, c1, c2];

		let authors = unique_authors(&commits);
		assert_eq!(authors.len(), 2);
		assert_eq!(authors[0].key, "ada@example.com");
		assert_eq!(authors[0].count, 2);
		assert_eq!(authors[1].key, "bob@example.com");
		assert_eq!(authors[1].count, 1);

		let mut filter = stencil_hash::HashSet::default();
		filter.insert(String::from("ada@example.com"));
		assert!(is_filtered_view(&filter, SearchMode::Normal, false));
		assert_eq!(visible_commit_indices(&commits, &filter, &[], SearchMode::Normal, false), [0, 2]);

		// Search Normal mode does not hide non-matching commits; Filter mode
		// does.
		let empty = stencil_hash::HashSet::default();
		assert!(!is_filtered_view(&empty, SearchMode::Normal, true));
		assert_eq!(visible_commit_indices(&commits, &empty, &[1], SearchMode::Normal, true), [
			0, 1, 2
		]);
		assert!(is_filtered_view(&empty, SearchMode::Filter, true));
		assert_eq!(visible_commit_indices(&commits, &empty, &[0, 1], SearchMode::Filter, true), [
			0, 1
		]);
		// Combined author + search filter intersects both.
		assert_eq!(visible_commit_indices(&commits, &filter, &[0, 1], SearchMode::Filter, true), [0]);
	}
}

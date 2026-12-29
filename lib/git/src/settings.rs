//! Git preferences: what Preferences › Git edits and the git block views
//! restore.
//!
//! Covers the git, identity (profiles), SSH, signing, external editor,
//! notification, encoding and AI settings plus the layout the git
//! views keep (graph columns, inspector width, diff modes, path tree, folded
//! Refs sections). Tern persists them inside its own settings file (under
//! `git`); every field defaults when absent.

use serde::{Deserialize, Serialize};
use stencil_settings::settings;

use crate::{
	Encoding, GitConfig, Identity, Ssh,
	ai::Ai,
	graph::{DEFAULT_COLUMN_ORDER, GraphColumn, normalize_column_order},
	model::{PullMode, Whitespace},
};

/// The smallest initial history depth (Preferences › Git).
pub const MIN_INITIAL_COMMITS: usize = 200;

/// A named commit identity (Preferences › Git › Profiles).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
	/// Profile name shown in the selector; unique.
	pub name:     String,
	/// Author and committer used while this profile is selected.
	pub identity: Identity,
}

/// Every persisted git preference and piece of restored git view state.
#[settings]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitSettings {
	// Fetching and history.
	/// Background fetch interval in minutes (0 disables auto-fetch).
	pub auto_fetch_minutes:  u16 = 5,
	/// `fetch --prune` stale remote-tracking branches.
	pub auto_prune:          bool = true,
	/// After each auto-fetch, fast-forward checkouts' default branch to
	/// their remote's when nothing can be lost (`fastforward`).
	pub fast_forward_default: bool = false,
	/// Branch name for new repositories.
	pub default_branch_name: String = String::from("main"),
	/// How the toolbar's Pull button integrates.
	pub pull_mode:           PullMode = PullMode::FastForward,
	/// Initial history depth (at least [`MIN_INITIAL_COMMITS`]).
	pub initial_commits:     usize = 500,
	/// Load older history while scrolling near the bottom.
	pub lazy_load_commits:   bool = true,

	// Profiles.
	/// Commit identities.
	pub profiles: Vec<Profile>,
	/// The selected [`Profile::name`]; `None` uses git's own configuration.
	pub profile:  Option<String>,

	// SSH.
	/// Use the system SSH agent and `~/.ssh/config`.
	pub use_local_ssh_agent: bool = true,
	/// Private key path used when not using the agent.
	pub ssh_private_key:     String,
	/// Public key path (the one "Copy public key" reads).
	pub ssh_public_key:      String,

	// External tools.
	/// Editor command (`code --wait`); empty: the system handler.
	pub external_editor: String,

	// Commit signing.
	/// `gpg.program`.
	pub gpg_program:             String = String::from("gpg"),
	/// Signing key id (empty: git's default key).
	pub gpg_key_id:              String,
	/// `commit -S` by default.
	pub sign_commits_by_default: bool,
	/// `tag -s` by default.
	pub sign_tags_by_default:    bool,

	// Notifications.
	/// Note when an operation succeeds.
	pub notify_operation_success: bool = true,
	/// Note when an operation fails.
	pub notify_operation_failure: bool = true,

	// Executable.
	/// Run [`Self::git_executable`] instead of `git` from `PATH`.
	pub use_git_executable: bool,
	/// Custom git executable.
	pub git_executable:     String = String::from("git"),

	// Graph columns.
	/// Graph author column (name and avatar).
	pub show_commit_author: bool,
	/// Graph date column.
	pub show_commit_date:   bool = true,
	/// Graph SHA column.
	pub show_commit_sha:    bool = true,

	// Repository defaults.
	/// Blob text encoding for diffs and the file view.
	pub encoding: Encoding = Encoding::Utf8,

	// Layout and restored view state.
	/// Refs tab sections folded by a click on their title, by kind key
	/// (`tags`, `remotes`, …).
	pub sidebar_folded:        Vec<String>,
	/// Left-to-right order of the seven graph columns.
	pub graph_columns_order:   Vec<GraphColumn> = DEFAULT_COLUMN_ORDER.to_vec(),
	/// Explicitly visible graph columns; `None` derives visibility from the
	/// legacy `show_commit_*` toggles plus `Ref`, `Graph` and `Message`
	/// (`Changes` defaults to hidden).
	pub graph_columns_visible: Option<Vec<GraphColumn>>,
	/// Graph branch/tag column width, px.
	pub ref_column_width:      f32 = 180.0,
	/// Graph lanes column width, px; `None` sizes it to the lane count.
	pub graph_column_width:    Option<f32>,
	/// Graph message column width, px; `None` auto-fits (flex-shrinks down to
	/// its minimum width).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub message_column_width:  Option<f32>,
	/// Graph author column width, px.
	pub author_column_width:   f32 = 150.0,
	/// Graph changes column width, px.
	pub changes_column_width:  f32 = 140.0,
	/// Graph date column width, px.
	pub date_column_width:     f32 = 96.0,
	/// Graph SHA column width, px.
	pub sha_column_width:      f32 = 78.0,
	/// Commit inspector width, px.
	pub inspector_width:       f32 = 360.0,
	/// Side-by-side diff (else unified).
	pub diff_split:           bool,
	/// Show the whole file instead of the diff hunks.
	pub diff_file_view:       bool,
	/// Wrap long diff lines instead of scrolling them sideways.
	pub diff_wrap:            bool,
	/// On a phone: wrap long diff lines (on by default: a phone's column
	/// is too narrow to scroll lines sideways).
	pub phone_diff_wrap:      bool = true,
	/// On a phone: side-by-side diffs (off by default: two columns crush
	/// the code in portrait).
	pub phone_diff_split:     bool,
	/// A picture changed on both sides shows its old and new side by side
	/// (else one over the other under a before/after slider).
	pub diff_image_split:     bool,
	/// A Markdown file's diff shows both sides rendered, the changed blocks
	/// and words marked (else the source lines).
	pub diff_markdown_rendered: bool,
	/// How diffs treat whitespace (exact → ignore whitespace → ignore
	/// formatting).
	pub diff_whitespace:      Whitespace = Whitespace::Exact,
	/// File lists as a directory tree (else flat paths).
	pub path_tree:            bool,

	// AI.
	/// omp model selector the AI help runs on; empty uses
	/// [`DEFAULT_MODEL`].
	pub ai_model: String,
}

impl GitSettings {
	/// The git call settings these preferences imply: the executable, the
	/// selected profile's identity, SSH, signing and blob encoding.
	pub fn git_config(&self) -> GitConfig {
		let program = self.git_executable.trim();
		let gpg_program = self.gpg_program.trim();
		GitConfig {
			program:      String::from(if self.use_git_executable && !program.is_empty() {
				program
			} else {
				"git"
			}),
			identity:     self.identity().cloned(),
			ssh:          Ssh {
				use_agent:   self.use_local_ssh_agent,
				private_key: self.ssh_private_key.trim().to_owned(),
			},
			sign_commits: self.sign_commits_by_default,
			sign_tags:    self.sign_tags_by_default,
			gpg_program:  String::from(if gpg_program.is_empty() {
				"gpg"
			} else {
				gpg_program
			}),
			gpg_key:      self.gpg_key_id.trim().to_owned(),
			encoding:     self.encoding,
		}
	}

	/// The selected profile's identity, when one is selected, exists and is
	/// complete.
	pub fn identity(&self) -> Option<&Identity> {
		let name = self.profile.as_deref()?;
		self
			.profiles
			.iter()
			.find(|profile| profile.name == name)
			.map(|profile| &profile.identity)
			.filter(|identity| !identity.name.trim().is_empty() && !identity.email.trim().is_empty())
	}

	/// How the AI help asks omp: [`Self::ai_model`] (empty:
	/// [`crate::ai::DEFAULT_MODEL`]).
	pub fn ai(&self) -> Ai {
		Ai::new(&self.ai_model)
	}

	/// The history depth to load first (a hand-edited depth below
	/// [`MIN_INITIAL_COMMITS`] is raised to it).
	pub fn commit_limit(&self) -> usize {
		self.initial_commits.max(MIN_INITIAL_COMMITS)
	}

	/// Normalized left-to-right order containing every [`GraphColumn`] once.
	pub fn column_order(&self) -> Vec<GraphColumn> {
		normalize_column_order(&self.graph_columns_order)
	}

	/// Whether `col` is currently visible in the commit graph.
	pub fn column_visible(&self, col: GraphColumn) -> bool {
		if let Some(visible) = &self.graph_columns_visible {
			return visible.contains(&col);
		}
		match col {
			GraphColumn::Ref | GraphColumn::Graph | GraphColumn::Message => true,
			GraphColumn::Changes => false,
			GraphColumn::Author => self.show_commit_author,
			GraphColumn::Datetime => self.show_commit_date,
			GraphColumn::Sha => self.show_commit_sha,
		}
	}

	/// Visible graph columns in configured display order (always non-empty;
	/// falls back to `[GraphColumn::Message]` if every column was hidden).
	pub fn visible_columns(&self) -> Vec<GraphColumn> {
		let visible: Vec<GraphColumn> = self
			.column_order()
			.into_iter()
			.filter(|&col| self.column_visible(col))
			.collect();
		if visible.is_empty() {
			vec![GraphColumn::Message]
		} else {
			visible
		}
	}

	/// Shows or hides `col` (refuses to hide the last remaining visible column)
	/// and keeps the legacy `show_commit_*` flags synchronized.
	pub fn set_column_visible(&mut self, col: GraphColumn, show: bool) {
		let mut visible = self.visible_columns();
		if show {
			if !visible.contains(&col) {
				visible.push(col);
			}
		} else if visible.len() > 1 {
			visible.retain(|&c| c != col);
		}
		self.graph_columns_visible = Some(visible);
		match col {
			GraphColumn::Author => self.show_commit_author = self.column_visible(GraphColumn::Author),
			GraphColumn::Datetime => {
				self.show_commit_date = self.column_visible(GraphColumn::Datetime);
			},
			GraphColumn::Sha => self.show_commit_sha = self.column_visible(GraphColumn::Sha),
			_ => {},
		}
	}

	/// Persisted width of `col` (`None` when `Graph` or `Message` auto-fits).
	pub const fn column_width(&self, col: GraphColumn) -> Option<f32> {
		match col {
			GraphColumn::Ref => Some(self.ref_column_width),
			GraphColumn::Graph => self.graph_column_width,
			GraphColumn::Message => self.message_column_width,
			GraphColumn::Author => Some(self.author_column_width),
			GraphColumn::Changes => Some(self.changes_column_width),
			GraphColumn::Datetime => Some(self.date_column_width),
			GraphColumn::Sha => Some(self.sha_column_width),
		}
	}

	/// Updates the persisted width of `col`.
	pub fn set_column_width(&mut self, col: GraphColumn, width: Option<f32>) {
		let default = col.meta().default_width;
		match col {
			GraphColumn::Ref => self.ref_column_width = width.unwrap_or(default),
			GraphColumn::Graph => self.graph_column_width = width,
			GraphColumn::Message => self.message_column_width = width,
			GraphColumn::Author => self.author_column_width = width.unwrap_or(default),
			GraphColumn::Changes => self.changes_column_width = width.unwrap_or(default),
			GraphColumn::Datetime => self.date_column_width = width.unwrap_or(default),
			GraphColumn::Sha => self.sha_column_width = width.unwrap_or(default),
		}
	}

	/// Resets every graph column width to its default.
	pub fn reset_column_widths(&mut self) {
		let d = Self::default();
		self.ref_column_width = d.ref_column_width;
		self.graph_column_width = d.graph_column_width;
		self.message_column_width = d.message_column_width;
		self.author_column_width = d.author_column_width;
		self.changes_column_width = d.changes_column_width;
		self.date_column_width = d.date_column_width;
		self.sha_column_width = d.sha_column_width;
	}

	/// Resets graph column order to its default without changing widths.
	pub fn reset_column_order(&mut self) {
		self.graph_columns_order = DEFAULT_COLUMN_ORDER.to_vec();
	}

	/// Resets graph column order and widths to their defaults.
	pub fn reset_column_order_and_widths(&mut self) {
		self.reset_column_order();
		self.reset_column_widths();
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Settings with every section changed from the defaults.
	fn configured() -> GitSettings {
		GitSettings {
			auto_fetch_minutes: 17,
			fast_forward_default: true,
			auto_prune: false,
			pull_mode: PullMode::Rebase,
			initial_commits: 1000,
			profiles: vec![Profile {
				name:     String::from("work"),
				identity: Identity {
					name:  String::from("Ada"),
					email: String::from("ada@example.com"),
				},
			}],
			profile: Some(String::from("work")),
			use_local_ssh_agent: false,
			ssh_private_key: String::from("/keys/id_ed25519"),
			sign_commits_by_default: true,
			encoding: Encoding::Latin1,
			graph_column_width: Some(96.0),
			diff_split: true,
			diff_wrap: true,
			diff_whitespace: Whitespace::IgnoreFormatting,
			ai_model: String::from("local-model"),
			..GitSettings::default()
		}
	}

	#[test]
	fn round_trips_and_missing_fields_default() {
		let settings = configured();
		let text = serde_json::to_string(&settings).unwrap();
		assert_eq!(serde_json::from_str::<GitSettings>(&text).unwrap(), settings);
		let partial: GitSettings =
			serde_json::from_str(r#"{"auto_fetch_minutes": 9, "unknown": 1}"#).unwrap();
		assert_eq!(partial, GitSettings { auto_fetch_minutes: 9, ..GitSettings::default() });
	}

	#[test]
	fn commit_limit_clamps_to_the_minimum() {
		let settings = GitSettings { initial_commits: 10, ..GitSettings::default() };
		assert_eq!(settings.commit_limit(), MIN_INITIAL_COMMITS);
	}

	#[test]
	fn git_config_maps_preferences() {
		assert_eq!(GitSettings::default().git_config(), GitConfig::default());

		let mut settings = configured();
		settings.gpg_key_id = String::from(" ABC123 ");
		settings.git_executable = String::from("/opt/git/bin/git");
		let config = settings.git_config();
		assert_eq!(config.program, "git", "custom executable needs use_git_executable");
		assert_eq!(
			config.identity,
			Some(Identity { name: String::from("Ada"), email: String::from("ada@example.com") })
		);
		assert_eq!(config.ssh, Ssh {
			use_agent:   false,
			private_key: String::from("/keys/id_ed25519"),
		});
		assert!(config.sign_commits);
		assert!(!config.sign_tags);
		assert_eq!(config.gpg_key, "ABC123");
		assert_eq!(config.encoding, Encoding::Latin1);

		settings.use_git_executable = true;
		assert_eq!(settings.git_config().program, "/opt/git/bin/git");
		settings.git_executable = String::from("  ");
		assert_eq!(settings.git_config().program, "git");
	}

	#[test]
	fn identity_requires_an_existing_complete_profile() {
		let mut settings = configured();
		settings.profile = Some(String::from("home"));
		assert_eq!(settings.git_config().identity, None);
		settings.profile = None;
		assert_eq!(settings.identity(), None);
		settings.profile = Some(String::from("work"));
		settings.profiles[0].identity.email.clear();
		assert_eq!(settings.identity(), None);
	}

	#[test]
	fn reset_column_order_preserves_custom_column_widths() {
		let mut settings = GitSettings::default();
		settings.graph_columns_order.reverse();
		settings.ref_column_width = 240.0;
		settings.sha_column_width = 110.0;
		settings.reset_column_order();
		assert_eq!(settings.graph_columns_order, DEFAULT_COLUMN_ORDER);
		assert_eq!(settings.ref_column_width, 240.0);
		assert_eq!(settings.sha_column_width, 110.0);
	}

	#[test]
	fn message_column_width_serde_backward_compatible() {
		let defaults = GitSettings::default();
		assert_eq!(defaults.message_column_width, None);
		assert_eq!(defaults.column_width(GraphColumn::Message), None);
		assert!(!defaults.column_visible(GraphColumn::Changes));
		let serialized_default = serde_json::to_string(&defaults).unwrap();
		assert!(!serialized_default.contains("message_column_width"));

		let from_numeric: GitSettings =
			serde_json::from_str(r#"{"message_column_width": 540}"#).unwrap();
		assert_eq!(from_numeric.message_column_width, Some(540.0));

		let from_null: GitSettings =
			serde_json::from_str(r#"{"message_column_width": null}"#).unwrap();
		assert_eq!(from_null.message_column_width, None);

		let from_missing: GitSettings = serde_json::from_str("{}").unwrap();
		assert_eq!(from_missing.message_column_width, None);

		let mut settings = defaults;
		settings.set_column_width(GraphColumn::Message, Some(260.0));
		assert_eq!(settings.column_width(GraphColumn::Message), Some(260.0));
		let json = serde_json::to_string(&settings).unwrap();
		assert_eq!(serde_json::from_str::<GitSettings>(&json).unwrap(), settings);
		settings.set_column_width(GraphColumn::Message, None);
		assert_eq!(settings.message_column_width, None);
	}
}

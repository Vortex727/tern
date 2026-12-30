//! `var()` resolution of declarations, with the parse step memoized: the same
//! substituted text recurs across elements and restyles (a token read by
//! every card, a theme switch recomputing the document), and parsing it is
//! the costly part.

use std::{
	cell::RefCell,
	hash::{Hash, Hasher},
	rc::{Rc, Weak},
};

use hashbrown::HashTable;

use super::{Vars, vars::Flat};
use crate::css::{self, Length, Property, Rgba, Scheme, Value, Variables};

/// Live inputs of a Rust-authored expression. Custom property substitution
/// has already happened, so only the referenced token needs parsing.
pub(super) struct Inputs<'a> {
	vars:                    &'a Vars,
	scheme:                  Scheme,
	pub(super) reads_scheme: bool,
}

impl<'a> Inputs<'a> {
	pub(super) const fn new(vars: &'a Vars, scheme: Scheme) -> Self {
		Self { vars, scheme, reads_scheme: false }
	}

	fn value(&mut self, name: &str, property: Property) -> Option<Expanded> {
		let raw = self.vars.get(name)?;
		let text = css::pick_light_dark(raw, self.scheme);
		self.reads_scheme |= text.len() != raw.len();
		parse_memoized(property, text.trim())
	}
}

impl Variables for Inputs<'_> {
	fn color(&mut self, name: &str) -> Option<Rgba> {
		match &self.value(name, Property::Color)?.first()?.1 {
			Value::Color(color) => Some(*color),
			_ => None,
		}
	}

	fn length(&mut self, name: &str) -> Option<Length> {
		match &self.value(name, Property::Left)?.first()?.1 {
			Value::Length(length) => Some(length.clone()),
			_ => None,
		}
	}

	fn scheme(&mut self) -> Scheme {
		self.reads_scheme = true;
		self.scheme
	}
}

/// Longhands and values a `var()` declaration expands to.
pub(super) type Expanded = Rc<[(Property, Value)]>;

/// Memo entries kept at most; the memo starts over past it (values that keep
/// changing, like an animated width token, would otherwise grow it forever).
const CAPACITY: usize = 4096;

/// L1 base-resolution entries kept at most across declarations sharing a
/// [`Vars`] base.
const L1_CAPACITY: usize = 2048;

/// Maximum text length handled by the zero-allocation `var()` fast paths
/// (comfortably below `css::substitute_vars`'s byte budget).
const FAST_PATH_MAX_LEN: usize = 4096;

/// One cached parse result in [`Memo::parsed`].
struct ParsedEntry {
	hash:     u64,
	property: Property,
	text:     Box<str>,
	expanded: Option<Expanded>,
}

/// One L1 base-resolution entry in [`Memo::l1`]: valid for any [`Vars`]
/// sharing `base` whose `delta_bits` do not overlap `reads`.
struct L1Entry {
	hash:      u64,
	property:  Property,
	dark:      bool,
	base_addr: usize,
	base:      Weak<Flat>,
	raw:       Box<str>,
	reads:     u64,
	expanded:  Option<Expanded>,
	picked:    bool,
}

/// Parse and L1 `var()` resolution results (`None`: invalid).
#[derive(Default)]
struct Memo {
	/// Flat parse cache keyed by `(property, text)`.
	parsed:        HashTable<ParsedEntry>,
	/// L1 resolution cache keyed by `(property, dark, base_addr, raw)`.
	l1:            HashTable<L1Entry>,
	/// [`css::registrations`] when the entries were computed.
	registrations: usize,
}

impl Memo {
	#[inline]
	fn sync(&mut self, registrations: usize) {
		if self.registrations != registrations {
			self.parsed.clear();
			self.l1.clear();
			self.registrations = registrations;
		}
	}
}

thread_local! {
	/// Parsing is a pure function of the property, the text and the
	/// registered longhands and functions, so the memo goes stale only when
	/// those grow: sheet, scheme and environment changes reach it as
	/// different text.
	static MEMO: RefCell<Memo> = RefCell::default();
}

#[inline]
fn parse_hash(property: Property, text: &str) -> u64 {
	let mut hasher = stencil_hash::hasher();
	property.hash(&mut hasher);
	text.hash(&mut hasher);
	hasher.finish()
}

#[inline]
fn l1_hash(property: Property, dark: bool, base_addr: usize, raw: &str) -> u64 {
	let mut hasher = stencil_hash::hasher();
	property.hash(&mut hasher);
	dark.hash(&mut hasher);
	base_addr.hash(&mut hasher);
	raw.hash(&mut hasher);
	hasher.finish()
}

/// If `raw` is a single `var(--name)` or `var(--name, fallback)` call covering
/// the entire value (with a plain ASCII identifier name and no strings,
/// comments, escapes or premature `)`), returns `(name, has_fallback)`.
fn single_var(raw: &str) -> Option<(&str, bool)> {
	let s = raw.trim();
	let bytes = s.as_bytes();
	if bytes.len() < 7 || !bytes[..4].eq_ignore_ascii_case(b"var(") || bytes[bytes.len() - 1] != b')'
	{
		return None;
	}
	let inner = &s[4..s.len() - 1];
	let ib = inner.as_bytes();
	let mut i = 0;
	while i < ib.len() && ib[i].is_ascii_whitespace() {
		i += 1;
	}
	let name_start = i;
	if !inner[i..].starts_with("--") {
		return None;
	}
	i += 2;
	while i < ib.len() && (ib[i].is_ascii_alphanumeric() || ib[i] == b'-' || ib[i] == b'_') {
		i += 1;
	}
	let name_end = i;
	if name_end == name_start + 2 {
		return None;
	}
	while i < ib.len() && ib[i].is_ascii_whitespace() {
		i += 1;
	}
	if i == ib.len() {
		return Some((&inner[name_start..name_end], false));
	}
	if ib[i] != b',' {
		return None;
	}
	let mut depth = 0u32;
	for &b in &ib[i + 1..] {
		match b {
			b'"' | b'\'' | b'/' | b'\\' => return None,
			b'(' => depth += 1,
			b')' => {
				if depth == 0 {
					return None;
				}
				depth -= 1;
			},
			_ => {},
		}
	}
	(depth == 0).then_some((&inner[name_start..name_end], true))
}

/// Substitutes `var()` in declared value `raw` of `property` from `vars`,
/// picks its `light-dark()` branches for `scheme` and parses it (expanding
/// shorthands), as [`css::resolve_unresolved`] does. `None` when a variable
/// is missing without fallback or the result is invalid (invalid at
/// computed-value time).
pub(super) fn resolve(
	property: Property,
	raw: &str,
	vars: &Vars,
	scheme: Scheme,
) -> Option<Expanded> {
	resolve_picking(property, raw, vars, scheme).0
}

/// [`resolve`], and whether the substituted text held a `light-dark()` it
/// picked a branch of: the result then depends on `scheme`
/// ([`super::ComputedStyle::reads_scheme`]).
pub(super) fn resolve_picking(
	property: Property,
	raw: &str,
	vars: &Vars,
	scheme: Scheme,
) -> (Option<Expanded>, bool) {
	let (expanded, picked, _) = resolve_picking_tracking(property, raw, vars, scheme);
	(expanded, picked)
}

/// [`resolve_picking`], also returning the [`super::vars::bit`] mask of every
/// custom property name looked up during substitution (including missing
/// names and transitive references).
pub(super) fn resolve_picking_tracking(
	property: Property,
	raw: &str,
	vars: &Vars,
	scheme: Scheme,
) -> (Option<Expanded>, bool, u64) {
	let dark = scheme == Scheme::Dark;
	let (base_addr, delta_bits) = vars.base_key();
	let registrations = css::registrations();
	let h = l1_hash(property, dark, base_addr, raw);
	let hit = MEMO.with_borrow_mut(|memo| {
		memo.sync(registrations);
		memo
			.l1
			.find(h, |e| {
				e.hash == h
					&& e.property == property
					&& e.dark == dark
					&& e.base_addr == base_addr
					&& e.base.strong_count() > 0
					&& e.base.as_ptr().addr() == base_addr
					&& (e.reads & delta_bits) == 0
					&& *e.raw == *raw
			})
			.map(|e| (e.expanded.clone(), e.picked, e.reads))
	});
	if let Some(hit) = hit {
		return hit;
	}

	let (expanded, picked, reads) = resolve_miss(property, raw, vars, scheme, registrations);

	if (reads & delta_bits) == 0 {
		let (_, base, _) = vars.base_weak();
		MEMO.with_borrow_mut(|memo| {
			memo.sync(registrations);
			if memo.l1.len() >= L1_CAPACITY {
				memo.l1.clear();
			}
			let entry = L1Entry {
				hash: h,
				property,
				dark,
				base_addr,
				base,
				raw: raw.into(),
				reads,
				expanded: expanded.clone(),
				picked,
			};
			if let Some(slot) = memo.l1.find_mut(h, |e| {
				e.hash == h
					&& e.property == property
					&& e.dark == dark
					&& e.base_addr == base_addr
					&& *e.raw == *raw
			}) {
				*slot = entry;
			} else {
				memo.l1.insert_unique(h, entry, |e| e.hash);
			}
		});
	}
	(expanded, picked, reads)
}

/// Computes an uncached `var()` / `light-dark()` resolution, avoiding heap
/// substitution allocations for standalone `light-dark()` and plain single
/// `var(--name[, fallback])` lookups.
fn resolve_miss(
	property: Property,
	raw: &str,
	vars: &Vars,
	scheme: Scheme,
	registrations: usize,
) -> (Option<Expanded>, bool, u64) {
	if raw.len() <= FAST_PATH_MAX_LEN && !css::contains_var(raw) {
		let text = css::pick_light_dark(raw, scheme);
		let picked = text.len() != raw.len();
		return (parse_memoized_at(property, &text, registrations), picked, 0);
	}
	if raw.len() <= FAST_PATH_MAX_LEN
		&& let Some((name, has_fallback)) = single_var(raw)
	{
		let bit = super::vars::bit(name);
		match vars.get(name) {
			Some(val) if val.len() <= FAST_PATH_MAX_LEN && !css::contains_var(val) => {
				let text = css::pick_light_dark(val, scheme);
				let picked = text.len() != val.len();
				return (parse_memoized_at(property, &text, registrations), picked, bit);
			},
			None if !has_fallback => {
				return (None, false, bit);
			},
			_ => {},
		}
	}
	let reads = std::cell::Cell::new(0u64);
	let lookup = |name: &str| {
		reads.set(reads.get() | super::vars::bit(name));
		vars.get(name).map(|v| &**v)
	};
	let Some(substituted) = css::substitute_vars(raw, &lookup) else {
		return (None, false, reads.get());
	};
	let text = css::pick_light_dark(&substituted, scheme);
	// Picking drops at least the `light-dark(` of each call it picks.
	let picked = text.len() != substituted.len();
	(parse_memoized_at(property, &text, registrations), picked, reads.get())
}

/// Parses substituted, picked text `text` of `property`, memoized.
fn parse_memoized(property: Property, text: &str) -> Option<Expanded> {
	parse_memoized_at(property, text, css::registrations())
}

/// [`parse_memoized`] with `registrations` already read.
fn parse_memoized_at(property: Property, text: &str, registrations: usize) -> Option<Expanded> {
	let h = parse_hash(property, text);
	MEMO.with_borrow_mut(|memo| {
		memo.sync(registrations);
		if let Some(hit) = memo
			.parsed
			.find(h, |e| e.hash == h && e.property == property && &*e.text == text)
		{
			return hit.expanded.clone();
		}
		let parsed = css::parse_expanded(property, text).ok().map(Expanded::from);
		if memo.parsed.len() >= CAPACITY {
			memo.parsed.clear();
		}
		memo.parsed.insert_unique(
			h,
			ParsedEntry { hash: h, property, text: text.into(), expanded: parsed.clone() },
			|e| e.hash,
		);
		parsed
	})
}

#[cfg(test)]
mod tests {
	use super::{resolve_picking_tracking, single_var};
	use crate::{
		css::{Property, Scheme},
		style::Vars,
	};

	#[test]
	fn single_var_recognizes_plain_calls_and_rejects_compound_values() {
		assert_eq!(single_var("var(--fg)"), Some(("--fg", false)));
		assert_eq!(single_var("  VAR( --accent_1-2 ) "), Some(("--accent_1-2", false)));
		assert_eq!(single_var("var(--fg, #fff)"), Some(("--fg", true)));
		assert_eq!(single_var("var(--fg, rgb(1, 2, 3))"), Some(("--fg", true)));
		assert_eq!(single_var("var(--a) var(--b)"), None);
		assert_eq!(single_var("var(--a, 1px) var(--b)"), None);
		assert_eq!(single_var("var(--a, \"a)b\")"), None);
		assert_eq!(single_var("var(--)"), None);
		assert_eq!(single_var("calc(var(--a) + 1px)"), None);
	}

	#[test]
	fn l1_cache_shares_base_resolutions_and_respects_delta_and_scheme() {
		let base = Vars::default().with(
			[
				("--fg", Some("light-dark(#111111, #eeeeee)")),
				("--gap", Some("8px")),
				("--pad", Some("4px")),
				("--other", Some("2px")),
			],
			None,
		);
		let (light, picked_l, reads_l) =
			resolve_picking_tracking(Property::Color, "var(--fg)", &base, Scheme::Light);
		assert!(light.is_some());
		assert!(picked_l);
		assert_ne!(reads_l, 0);

		let (dark, picked_d, _) =
			resolve_picking_tracking(Property::Color, "var(--fg)", &base, Scheme::Dark);
		assert!(dark.is_some());
		assert!(picked_d);
		assert_ne!(light, dark);

		// A child overriding an unrelated variable hits the shared L1 entry.
		let sibling = base.with([("--other", Some("10px"))], None);
		let (same, picked_s, _) =
			resolve_picking_tracking(Property::Color, "var(--fg)", &sibling, Scheme::Light);
		assert_eq!(same, light);
		assert!(picked_s);

		// Overriding `--fg` in delta bypasses L1 and returns the new color.
		let overridden = base.with([("--fg", Some("#ff0000"))], None);
		let (red, picked_r, _) =
			resolve_picking_tracking(Property::Color, "var(--fg)", &overridden, Scheme::Light);
		assert!(red.is_some());
		assert!(!picked_r);
		assert_ne!(red, light);

		// Missing variable without fallback returns None; with fallback uses
		// fallback.
		let (missing, _, reads_m) =
			resolve_picking_tracking(Property::Color, "var(--nope)", &base, Scheme::Light);
		assert!(missing.is_none());
		assert_ne!(reads_m, 0);
		let (fallback, ..) =
			resolve_picking_tracking(Property::Color, "var(--nope, #00ff00)", &base, Scheme::Light);
		assert!(fallback.is_some());
	}
}

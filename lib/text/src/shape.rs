//! harfrust shaping with a result cache keyed by (text, instance, size,
//! features).

use std::{
	hash::{Hash, Hasher},
	ops::Range,
};

use harfrust::{
	Direction, Feature, ShapeOptions, ShapePlan, Tag, UnicodeBuffer, font::FontFuncs, script,
};
use skrifa::{
	FontRef as SkrifaFontRef, MetadataProvider as _, Tag as SkrifaTag,
	raw::{
		ReadError, TableProvider as _,
		tables::{
			gpos::{PairPos, PositionLookup, PositionSubtables, SinglePos, ValueRecord},
			gsub::{
				LigatureSubstFormat1, ReverseChainSingleSubstFormat1, SingleSubst, SubstitutionLookup,
				SubstitutionSubtables,
			},
			layout::{
				ChainedSequenceContext, ClassDef, CoverageTable, FeatureList, FeatureVariations,
				ScriptList, SequenceContext,
			},
		},
		types::GlyphId16,
	},
};
use smallvec::SmallVec;
use stencil_css::values::Ligatures;
use stencil_hash::HashMap;
use unicode_bidi::{BidiClass, BidiInfo, Level, bidi_class};
use unicode_vo::{Orientation, char_orientation};

use crate::{
	backend::Advances,
	fonts::{FontSystem, Kerning, SizeCache, TextStyle},
};

/// Enable `tnum` (`font-variant-numeric: tabular-nums`).
const TABULAR_NUMS: u8 = 1;
/// Shape right to left; glyphs come out in visual order with clusters
/// descending.
const RIGHT_TO_LEFT: u8 = 2;
/// Enable `smcp` (`font-variant-caps: small-caps`).
const SMALL_CAPS: u8 = 4;
/// Use the font's vertical advances, origins and substitutions.
const TOP_TO_BOTTOM: u8 = 8;
/// Read advances and positioning from font tables rather than a platform
/// scaler.
const FONT_UNITS: u8 = 16;
/// Turn off optional pair kerning (`font-kerning: none`).
const NO_KERNING: u8 = 32;
/// Explicitly enable vertical pair kerning (`vkrn`).
const VERTICAL_KERNING: u8 = 64;

/// Resolved OpenType settings and shaper mode, shared by both cache keys.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Shaping {
	flags:     u8,
	ligatures: Ligatures,
}

impl Shaping {
	pub fn new(style: &TextStyle) -> Self {
		let mut flags = 0;
		if style.tabular_nums {
			flags |= TABULAR_NUMS;
		}
		if style.small_caps {
			flags |= SMALL_CAPS;
		}
		// Nonzero letter-spacing suppresses optional ligatures unless the
		// author explicitly enables the group. Required shaping is untouched.
		let ligatures = if style.letter_spacing == 0.0 {
			style.ligatures
		} else {
			style.ligatures.with_defaults(Ligatures::NONE)
		};
		Self { flags, ligatures }
	}

	pub const fn for_run(mut self, kerning: Kerning, upright: bool, rtl: bool) -> Self {
		self.flags |= match (kerning, upright) {
			(Kerning::None, _) => NO_KERNING,
			(Kerning::Normal, true) => VERTICAL_KERNING,
			_ => 0,
		};
		if rtl {
			self.flags |= RIGHT_TO_LEFT;
		}
		self
	}

	const fn upright(mut self) -> Self {
		self.flags = (self.flags & !RIGHT_TO_LEFT) | TOP_TO_BOTTOM | FONT_UNITS;
		self
	}
}

/// Entries kept across both cache generations; the current one rotates at half.
const MAX_ENTRIES: usize = 16_384;
/// Bound the text and glyph buffers too. A few hundred long, unbroken
/// lines can otherwise cost more than thousands of labels. Generations
/// rotate at half the budget, but a single long run may borrow the rest.
const MAX_PAYLOAD: usize = 16 * 1024 * 1024;

/// `harfrust` retains both input and output arrays on `clear`. Keep the
/// scratch space for ordinary runs, not a pasted file's longest line.
const MAX_BUFFER_LEN: usize = 64 * 1024;

/// One shaped glyph in CSS px.
#[derive(Clone, Copy, Debug)]
pub struct ShapedGlyph {
	/// Glyph id.
	pub glyph:    u16,
	/// Byte offset of the glyph's cluster in the shaped text.
	pub cluster:  u32,
	/// Horizontal advance.
	pub advance:  f32,
	/// Horizontal offset from the pen.
	pub x_offset: f32,
	/// Vertical offset from the baseline, y down.
	pub y_offset: f32,
}

/// A cached shaping result.
struct Entry {
	/// Shaped text.
	text:   Box<str>,
	/// Font instance id.
	font:   u32,
	/// Size bits.
	size:   u32,
	/// OpenType settings and shaper mode.
	mode:   Shaping,
	/// Result.
	glyphs: Box<[ShapedGlyph]>,
}

impl Entry {
	fn payload(&self) -> usize {
		self.text.len() + std::mem::size_of_val(&*self.glyphs)
	}
}

/// Printable ASCII characters `0x20..=0x7E` in byte order, sliced one byte at
/// a time to populate [`AsciiTable`] via `harfrust`.
const ASCII_PRINTABLE: &str = " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\\
                               ]^_`abcdefghijklmnopqrstuvwxyz{|}~";

const _: () = assert!(ASCII_PRINTABLE.len() == 95);

/// Maximum cached `(font, size_bits, mode)` ASCII lookup tables kept at once.
const MAX_ASCII_TABLES: usize = 256;

/// Lookup flag of OpenType lookups that skip base glyphs.
const IGNORE_BASE_GLYPHS: u16 = 0x0002;

/// Bitmask of ASCII digits and numeric/ticker punctuation `[0-9.,+-:%$ ]`,
/// prioritized to survive pair-kerning conflict elimination ahead of letters.
const NUMERIC_MASK: u128 = {
	const CHARS: &[u8] = b"0123456789.,+-:%$ ";
	let mut mask = 0u128;
	let mut i = 0;
	while i < CHARS.len() {
		mask |= 1u128 << (CHARS[i] - 0x20);
		i += 1;
	}
	mask
};

/// Cached single-character ASCII glyph lookup table for one `(font, size,
/// mode)`.
struct AsciiTable {
	/// Bit `b - 0x20` is set iff byte `b` (`0x20..=0x7E`) is verified
	/// independent of every other byte in `safe` under this font instance and
	/// shaping mode.
	safe:   u128,
	/// Lazily populated single-character `(glyph_id, advance)` pairs.
	glyphs: [Option<(u16, f32)>; 96],
}

/// Auxiliary caches for single-byte ASCII fast paths, kept boxed off the hot
/// [`ShapeCache`] / `FontSystem::placed` cache lines.
#[derive(Default)]
pub struct AsciiCache {
	/// Bitmask of printable ASCII bytes (`0x20..=0x7E`, bit `b - 0x20`)
	/// verified independent for `(face, mode)` (no cross-glyph
	/// GSUB/GPOS/kern/AAT interaction).
	safe:      HashMap<(u32, Shaping), u128>,
	/// Bitmask of printable ASCII bytes (`0x20..=0x7E`, bit `1u128 << b`)
	/// verified GSUB-independent for `(face, mode)` (ignoring GPOS/kerning).
	gsub_safe: HashMap<(u32, Shaping), u128>,
	/// Single-character ASCII glyph lookup tables by `(font, size bits, mode)`.
	tables:    HashMap<(u32, u32, Shaping), Box<AsciiTable>>,
}

/// Shaping results plus reusable harfrust state.
#[derive(Default)]
pub struct ShapeCache {
	/// Current generation by hash of the key; collisions resolved by comparing
	/// keys.
	entries:        HashMap<u64, SmallVec<[Entry; 1]>>,
	/// Number of entries in `entries`.
	len:            usize,
	/// Text and glyph bytes in `entries`. Promotions count as insertions.
	bytes:          usize,
	/// Previous generation; hits move back into `entries`.
	previous:       HashMap<u64, SmallVec<[Entry; 1]>>,
	/// Payload still owned by the previous generation.
	previous_bytes: usize,
	/// Reused input buffer.
	buffer:         Option<UnicodeBuffer>,
	/// Backend advances by (instance, size bits).
	advances:       SizeCache<Advances>,
	/// Shape plans by (instance, script, shaping mode).
	plans:          HashMap<(u32, Option<harfrust::Script>, Shaping), ShapePlan>,
	/// Whether each face's lookups never involve the space glyph, by face
	/// ([`crate::spaces::isolated`]): its runs shape word by word.
	isolated:       HashMap<u32, bool>,

	/// Writable glyph storage for paragraph layout.
	pub(crate) scratch: Vec<ShapedGlyph>,
	/// Fallback chain reused across paragraphs.
	pub(crate) chain:   Vec<crate::fonts::Resolved>,
	/// Processed byte boundaries needed only while preparing a paragraph.
	pub(crate) starts:  Vec<u32>,
}

impl ShapeCache {
	/// Adds `entry`, retiring the current generation at either limit.
	fn insert(&mut self, hash: u64, entry: Entry) {
		let bytes = entry.payload();
		if self.len >= MAX_ENTRIES / 2 || self.bytes + bytes > MAX_PAYLOAD / 2 {
			self.previous = std::mem::take(&mut self.entries);
			self.previous_bytes = self.bytes;
			self.len = 0;
			self.bytes = 0;
		}
		if self.previous_bytes + self.bytes + bytes > MAX_PAYLOAD {
			self.previous.clear();
			self.previous_bytes = 0;
		}
		self.entries.entry(hash).or_default().push(entry);
		self.len += 1;
		self.bytes += bytes;
	}

	/// Visit a hit in place. Only a miss returns a hash for insertion, so
	/// the text is hashed once even when the caller needs writable glyphs.
	fn lookup(
		&mut self,
		font: u32,
		size: f32,
		mode: Shaping,
		text: &str,
		hit: impl FnOnce(&[ShapedGlyph]),
	) -> Option<u64> {
		let hash = {
			let mut hasher = stencil_hash::hasher();
			text.hash(&mut hasher);
			font.hash(&mut hasher);
			size.to_bits().hash(&mut hasher);
			mode.hash(&mut hasher);
			hasher.finish()
		};
		let matches = |e: &Entry| {
			e.font == font && e.size == size.to_bits() && e.mode == mode && &*e.text == text
		};
		if let Some(entry) = self
			.entries
			.get(&hash)
			.and_then(|entries| entries.iter().find(|e| matches(e)))
		{
			hit(&entry.glyphs);
			return None;
		}
		if let Some(entries) = self.previous.get_mut(&hash)
			&& let Some(at) = entries.iter().position(matches)
		{
			let entry = entries.swap_remove(at);
			self.previous_bytes -= entry.payload();
			if entries.is_empty() {
				self.previous.remove(&hash);
			}
			hit(&entry.glyphs);
			self.insert(hash, entry);
			return None;
		}
		Some(hash)
	}
}

impl FontSystem {
	/// Returns a bitmask indexed by ASCII byte `b` (`0x20..=0x7E`, bit
	/// `1u128 << b`) of printable ASCII bytes verified GSUB-independent under
	/// `(font, style)` (no AAT `morx`/`mort`, no active multi-glyph,
	/// contextual, or alternate GSUB substitution covering the byte's glyph).
	/// GPOS and kerning are ignored.
	pub fn ascii_gsub_safe(&mut self, font: u32, style: &TextStyle) -> u128 {
		let Some(instance) = self.fonts.get(font as usize) else {
			return 0;
		};
		let face_id = instance.face;
		let mode = Shaping::new(style);
		let ascii = self.ascii.get_or_insert_default();
		if let Some(&safe) = ascii.gsub_safe.get(&(face_id, mode)) {
			return safe;
		}
		let face = &self.faces[face_id as usize];
		let safe = SkrifaFontRef::from_index(&face.data, face.index)
			.ok()
			.map_or(0, |parsed| compute_ascii_gsub_safe(&parsed, mode));
		ascii.gsub_safe.insert((face_id, mode), safe);
		safe
	}

	/// Appends the glyphs of `text` shaped with instance `font` at `size` CSS
	/// px; clusters are byte offsets into `text`.
	pub(crate) fn shape(
		&mut self,
		font: u32,
		size: f32,
		mode: Shaping,
		text: &str,
		out: &mut Vec<ShapedGlyph>,
	) {
		if size.is_nan() || size <= 0.0 {
			// A 0px font (`font-size: 0` hiding a label) is 0 wide. CoreText
			// reads size 0 as "keep the font's own size" (12pt), so shape at
			// 1px for the glyphs and clusters, and take every advance away.
			let start = out.len();
			self.shape(font, 1.0, mode, text, out);
			for glyph in &mut out[start..] {
				glyph.advance = 0.0;
				glyph.x_offset = 0.0;
				glyph.y_offset = 0.0;
			}
			return;
		}
		if let Some(hash) = self
			.shaping
			.lookup(font, size, mode, text, |glyphs| out.extend_from_slice(glyphs))
		{
			self.shape_miss(hash, font, size, mode, text, out);
		}
	}

	/// Horizontal layout can consume cached glyphs directly. Only misses and
	/// zero-size shaping need a writable buffer.
	pub(crate) fn with_horizontal_glyphs(
		&mut self,
		font: u32,
		size: f32,
		mode: Shaping,
		text: &str,
		scratch: &mut Vec<ShapedGlyph>,
		mut consume: impl FnMut(&[ShapedGlyph]),
	) {
		scratch.clear();
		if size > 0.0 {
			let Some(hash) = self.shaping.lookup(font, size, mode, text, &mut consume) else {
				return;
			};
			self.shape_miss(hash, font, size, mode, text, scratch);
		} else {
			self.shape(font, size, mode, text, scratch);
		}
		consume(scratch);
	}

	/// Fast path for printable ASCII runs whose characters are verified
	/// independent under `(face, mode)` (no cross-glyph GSUB, GPOS/kerning, or
	/// AAT interaction): resolves each byte from a per-`(font, size, mode)`
	/// lookup table without `harfrust` buffer work or whole-string `ShapeCache`
	/// churn. Returns `true` when `out` was populated.
	fn shape_ascii_fast(
		&mut self,
		font: u32,
		size: f32,
		mode: Shaping,
		text: &str,
		out: &mut Vec<ShapedGlyph>,
	) -> bool {
		if text.is_empty() || mode.flags & (RIGHT_TO_LEFT | TOP_TO_BOTTOM | SMALL_CAPS) != 0 {
			return false;
		}
		let bytes = text.as_bytes();
		let mut used = 0u128;
		for &b in bytes {
			if !(0x20..=0x7e).contains(&b) {
				return false;
			}
			used |= 1u128 << (b - 0x20);
		}
		let face_id = self.fonts[font as usize].face;
		let safe = if let Some(&safe) = self
			.ascii
			.as_ref()
			.and_then(|ascii| ascii.safe.get(&(face_id, mode)))
		{
			safe
		} else {
			let face = &self.faces[face_id as usize];
			let safe = SkrifaFontRef::from_index(&face.data, face.index)
				.ok()
				.map_or(0, |parsed| compute_ascii_safe(&parsed, mode));
			self
				.ascii
				.get_or_insert_default()
				.safe
				.insert((face_id, mode), safe);
			safe
		};
		if safe == 0 || used & !safe != 0 {
			return false;
		}
		let key = (font, size.to_bits(), mode);
		let mut missing = 0u128;
		let ascii = self.ascii.get_or_insert_default();
		if let Some(table) = ascii.tables.get(&key) {
			if used & !table.safe != 0 {
				return false;
			}
			let mut rem = used;
			while rem != 0 {
				let idx = rem.trailing_zeros() as usize;
				rem &= rem - 1;
				if table.glyphs[idx].is_none() {
					missing |= 1u128 << idx;
				}
			}
		} else {
			if ascii.tables.len() >= MAX_ASCII_TABLES {
				ascii.tables.clear();
			}
			ascii
				.tables
				.insert(key, Box::new(AsciiTable { safe, glyphs: [None; 96] }));
			missing = used;
		}
		if missing != 0 {
			type AsciiEntry = (usize, Option<(u16, f32)>);
			let mut tmp = Vec::with_capacity(2);
			let mut populated: SmallVec<[AsciiEntry; 16]> = SmallVec::new();
			let mut rem = missing;
			while rem != 0 {
				let idx = rem.trailing_zeros() as usize;
				rem &= rem - 1;
				tmp.clear();
				self.shape_with_context(
					font,
					size,
					mode,
					&ASCII_PRINTABLE[idx..=idx],
					("", ""),
					&mut tmp,
				);
				let entry = match tmp.as_slice() {
					[g] if g.x_offset == 0.0 && g.y_offset == 0.0 => Some((g.glyph, g.advance)),
					_ => None,
				};
				populated.push((idx, entry));
			}
			let Some(table) = self
				.ascii
				.as_mut()
				.and_then(|ascii| ascii.tables.get_mut(&key))
			else {
				return false;
			};
			let mut ok = true;
			for (idx, entry) in populated {
				if let Some(pair) = entry {
					table.glyphs[idx] = Some(pair);
				} else {
					table.safe &= !(1u128 << idx);
					ok = false;
				}
			}
			if !ok {
				return false;
			}
		}
		let Some(table) = self.ascii.as_ref().and_then(|ascii| ascii.tables.get(&key)) else {
			return false;
		};
		let start = out.len();
		out.reserve(bytes.len());
		for (i, &b) in bytes.iter().enumerate() {
			let Some((glyph, advance)) = table.glyphs[(b - 0x20) as usize] else {
				out.truncate(start);
				return false;
			};
			out.push(ShapedGlyph { glyph, cluster: i as u32, advance, x_offset: 0.0, y_offset: 0.0 });
		}
		true
	}

	fn shape_miss(
		&mut self,
		hash: u64,
		font: u32,
		size: f32,
		mode: Shaping,
		text: &str,
		out: &mut Vec<ShapedGlyph>,
	) {
		if self.shape_ascii_fast(font, size, mode, text, out) {
			return;
		}
		if self.shape_words(font, size, mode, text, out) {
			return;
		}
		self.shape_and_cache(hash, font, size, mode, text, out);
	}

	fn shape_and_cache(
		&mut self,
		hash: u64,
		font: u32,
		size: f32,
		mode: Shaping,
		text: &str,
		out: &mut Vec<ShapedGlyph>,
	) {
		let start = out.len();
		self.shape_with_context(font, size, mode, text, ("", ""), out);
		let glyphs = &out[start..];
		if text.len() + std::mem::size_of_val(glyphs) <= MAX_PAYLOAD {
			self.shaping.insert(hash, Entry {
				text: text.into(),
				font,
				size: size.to_bits(),
				mode,
				glyphs: glyphs.into(),
			});
		}
	}

	/// Appends the glyphs of `text` shaped a word at a time, each word with the
	/// spaces after it, through the cache, as Blink's word cache does: a
	/// paragraph of words seen before shapes nothing. Only where that gives
	/// the glyphs shaping `text` whole does: left-to-right horizontal text
	/// in a face whose lookups never involve the space glyph
	/// ([`crate::spaces::isolated`]), of printable ASCII and precomposed
	/// Latin letters ([`latin`]) whose every word has a letter, so each word
	/// takes the run's script (Latin) and the run's shape plan. Returns
	/// whether it did.
	fn shape_words(
		&mut self,
		font: u32,
		size: f32,
		mode: Shaping,
		text: &str,
		out: &mut Vec<ShapedGlyph>,
	) -> bool {
		if mode.flags & (RIGHT_TO_LEFT | TOP_TO_BOTTOM) != 0 {
			return false;
		}
		if !text.chars().all(latin) {
			return false;
		}
		let bytes = text.as_bytes();
		let mut words: SmallVec<[Range<usize>; 16]> = SmallVec::new();
		let mut start = 0;
		for at in 1..bytes.len() {
			if bytes[at - 1] == b' ' && bytes[at] != b' ' {
				words.push(start..at);
				start = at;
			}
		}
		words.push(start..bytes.len());
		if words.len() < 2
			|| !words
				.iter()
				.all(|word| text[word.clone()].chars().any(char::is_alphabetic))
		{
			return false;
		}
		let face = self.fonts[font as usize].face;
		let faces = &self.faces;
		let isolated = *self.shaping.isolated.entry(face).or_insert_with(|| {
			let face = &faces[face as usize];
			skrifa::FontRef::from_index(&face.data, face.index)
				.is_ok_and(|font| crate::spaces::isolated(&font))
		});
		if !isolated {
			return false;
		}
		// Reserve once for the assembled Latin run, not for cache hits that
		// layout can read directly or for each word as it is appended.
		out.reserve(text.len().min(1024));
		for word in words {
			let at = out.len();
			let slice = &text[word.clone()];
			if let Some(hash) = self
				.shaping
				.lookup(font, size, mode, slice, |glyphs| out.extend_from_slice(glyphs))
			{
				self.shape_and_cache(hash, font, size, mode, slice, out);
			}
			for glyph in &mut out[at..] {
				glyph.cluster += word.start as u32;
			}
		}
		true
	}

	/// Shapes each range of a single unbroken vector line, in bidi visual
	/// order. The callback receives the style index, font instance, upright
	/// orientation and each glyph, whose cluster indexes the original text.
	/// Rotation and authored positioning can then be applied to entire clusters.
	pub fn shape_vector_line(
		&mut self,
		text: &str,
		spans: &[(Range<usize>, TextStyle)],
		rtl: bool,
		vertical: bool,
		mut glyph: impl FnMut(usize, u32, bool, ShapedGlyph),
	) {
		let mut chain = Vec::new();
		let mut units = Vec::<(Range<usize>, u32, bool)>::new();
		let mut shaped = Vec::new();
		let mut shape_visual_run = |visual: Range<usize>, rtl: bool| {
			let first = spans.partition_point(|(range, ..)| range.end <= visual.start);
			let end = first + spans[first..].partition_point(|(range, ..)| range.start < visual.end);
			let mut shape_span = |group: Range<usize>| {
				let (range, style) = &spans[group.start];
				let start = range.start.max(visual.start);
				let end = spans[group.end - 1].0.end.min(visual.end);
				if start >= end || style.size <= 0.0 || !style.size.is_finite() {
					return;
				}
				self.resolve_chain(style, &mut chain);
				units.clear();
				let mut last = None;
				for (offset, cluster) in xutf::grapheme_indices_str(&text[start..end]) {
					let at = start + offset;
					let end = at + cluster.len();
					let upright = vertical && upright_cluster(cluster, &text[visual.start..at]);
					let matched = self.face_for_cluster(&chain, cluster, style, true);
					let font = match last {
						Some((previous, font)) if previous == matched => font,
						_ => {
							let font = self.instance(matched, style);
							last = Some((matched, font));
							font
						},
					};
					if let Some((range, previous, orientation)) = units.last_mut()
						&& *previous == font
						&& *orientation == upright
					{
						range.end = end;
					} else {
						units.push((at..end, font, upright));
					}
				}
				let shaping = Shaping::new(style);
				let mut shape_unit = |(range, font, upright): &(Range<usize>, u32, bool)| {
					let mut mode = shaping.for_run(style.kerning, *upright, rtl);
					if *upright {
						mode = mode.upright();
					} else {
						mode.flags |= FONT_UNITS;
					}
					shaped.clear();
					let context = (&text[visual.start..range.start], &text[range.end..visual.end]);
					if context.0.is_empty() && context.1.is_empty() {
						self.shape(*font, style.size, mode, &text[range.clone()], &mut shaped);
					} else {
						self.shape_with_context(
							*font,
							style.size,
							mode,
							&text[range.clone()],
							context,
							&mut shaped,
						);
					}
					if *upright && rtl {
						shaped.reverse();
						for cluster in shaped.chunk_by_mut(|a, b| a.cluster == b.cluster) {
							cluster.reverse();
						}
					}
					for &g in &shaped {
						let cluster = range.start + g.cluster as usize;
						let index = group.start
							+ spans[group.clone()].partition_point(|(range, ..)| range.end <= cluster);
						glyph(index, *font, *upright, ShapedGlyph { cluster: cluster as u32, ..g });
					}
				};
				if rtl {
					units.iter().rev().for_each(&mut shape_unit);
				} else {
					units.iter().for_each(&mut shape_unit);
				}
			};
			// A paint-only tspan boundary does not break kerning, ligatures, or
			// grapheme fallback. Paint still comes from the cluster's first
			// scalar.
			let same_face = |a: usize, b: usize| spans[a].1 == spans[b].1;
			if rtl {
				let mut next = end;
				while next > first {
					let mut start = next - 1;
					while start > first && same_face(start - 1, start) {
						start -= 1;
					}
					shape_span(start..next);
					next = start;
				}
			} else {
				let mut start = first;
				while start < end {
					let mut next = start + 1;
					while next < end && same_face(start, next) {
						next += 1;
					}
					shape_span(start..next);
					start = next;
				}
			}
		};
		if text.is_ascii() && (!rtl || text.bytes().all(|b| b.is_ascii_alphanumeric())) {
			shape_visual_run(0..text.len(), false);
		} else {
			let bidi = BidiInfo::new(text, Some(if rtl { Level::rtl() } else { Level::ltr() }));
			for para in &bidi.paragraphs {
				let (levels, runs) = bidi.visual_runs(para, para.range.clone());
				for range in runs {
					let rtl = levels[range.start].is_rtl();
					shape_visual_run(range, rtl);
				}
			}
		}
	}

	/// Shapes with OpenType vertical advances and origins. Keep glyphs of
	/// each cluster together when its surrounding bidi run reads backward.
	pub(crate) fn shape_upright(
		&mut self,
		font: u32,
		size: f32,
		mode: Shaping,
		text: &str,
		out: &mut Vec<ShapedGlyph>,
	) {
		let start = out.len();
		self.shape(font, size, mode.upright(), text, out);
		if mode.flags & RIGHT_TO_LEFT != 0 {
			out[start..].reverse();
			for cluster in out[start..].chunk_by_mut(|a, b| a.cluster == b.cluster) {
				cluster.reverse();
			}
		}
	}

	fn shape_with_context(
		&mut self,
		font: u32,
		size: f32,
		mode: Shaping,
		text: &str,
		context: (&str, &str),
		out: &mut Vec<ShapedGlyph>,
	) {
		let _span = tracing::trace_span!("shape", id = font, bytes = text.len()).entered();
		let key = (font, size.to_bits());
		let Shaping { flags, ligatures } = mode;
		let vertical = flags & TOP_TO_BOTTOM != 0;
		let instance = &self.fonts[font as usize];
		let advances = if flags & FONT_UNITS != 0 {
			None
		} else {
			self.shaping.advances.get_or_insert_with(key, || {
				Advances::new(&mut self.faces[instance.face as usize], instance, size)
			})
		};
		let face = &self.faces[instance.face as usize];
		let mut funcs = advances.map(|advances| advances.funcs(face, instance));
		let font_ref = match harfrust::FontRef::from_index(&face.data, face.index) {
			Ok(font_ref) => font_ref,
			Err(error) => {
				tracing::debug!(id = font, error = %error, "cannot parse font for shaping");
				return;
			},
		};
		let shaper = face
			.shaper
			.shaper(&font_ref)
			.instance(Some(&instance.shaper))
			.build();
		let direction = if vertical {
			Direction::TopToBottom
		} else if flags & RIGHT_TO_LEFT != 0 {
			Direction::RightToLeft
		} else {
			Direction::LeftToRight
		};
		let mut buffer = self.shaping.buffer.take().unwrap_or_default();
		buffer.push_str(text);
		if !context.0.is_empty() {
			buffer.set_pre_context(context.0);
		}
		if !context.1.is_empty() {
			buffer.set_post_context(context.1);
		}
		buffer.set_direction(direction);
		buffer.guess_segment_properties();
		let script = Some(buffer.script()).filter(|&s| s != script::UNKNOWN);
		// Two variant flags, five optional ligature tags and at most one
		// kerning setting fit inline.
		let mut features: SmallVec<[Feature; 8]> = SmallVec::new();
		if flags & TABULAR_NUMS != 0 {
			features.push(Feature::new(Tag::new(b"tnum"), 1, ..));
		}
		if flags & SMALL_CAPS != 0 {
			features.push(Feature::new(Tag::new(b"smcp"), 1, ..));
		}
		if ligatures.bits() != 0 {
			features.extend(
				ligatures
					.features()
					.map(|(tag, value)| Feature::new(Tag::new(&tag), value, ..)),
			);
		}
		if flags & NO_KERNING != 0 {
			// Required script shaping (such as Arabic joining and mark placement)
			// uses other features, not optional pair kerning.
			let tag = if vertical { b"vkrn" } else { b"kern" };
			features.push(Feature::new(Tag::new(tag), 0, ..));
		} else if flags & VERTICAL_KERNING != 0 {
			features.push(Feature::new(Tag::new(b"vkrn"), 1, ..));
		}
		let plan = self
			.shaping
			.plans
			.entry((font, script, mode))
			.or_insert_with(|| ShapePlan::new(&shaper, direction, script, None, &features));
		// Blink shapes at 16.16 fixed-point scale with backend advances.
		// For vertical text HarfRust reads the font's vmtx and vertical origin.
		let scale = (f64::from(size) * 65536.0).trunc() as i32;
		let options = ShapeOptions::new()
			.plan(Some(&*plan))
			.features(&features)
			.point_size(Some(size))
			.scale(funcs.is_some().then_some(scale))
			.font_funcs(funcs.as_mut().map(|funcs| funcs as &mut dyn FontFuncs));
		let glyphs = shaper.shape(buffer, options);
		let unit = if funcs.is_some() {
			1.0 / 65536.0
		} else {
			f64::from(size) / f64::from(face.upem)
		};
		let px = |value: i32| (f64::from(value) * unit) as f32;
		out.extend(
			glyphs
				.glyph_infos()
				.iter()
				.zip(glyphs.glyph_positions())
				.map(|(info, pos)| ShapedGlyph {
					glyph:    info.glyph_id as u16,
					cluster:  info.cluster,
					advance:  if vertical {
						-px(pos.y_advance)
					} else {
						px(pos.x_advance)
					},
					x_offset: px(pos.x_offset),
					y_offset: if pos.y_offset == 0 {
						0.0
					} else {
						-px(pos.y_offset)
					},
				}),
		);
		if text.len() <= MAX_BUFFER_LEN && glyphs.glyph_infos().len() <= MAX_BUFFER_LEN {
			self.shaping.buffer = Some(glyphs.clear());
		}
	}
}

/// Whether `value` moves or resizes a glyph (a device or variation table
/// counts, whatever it holds).
fn value_adjusts(value: &ValueRecord) -> bool {
	[value.x_placement(), value.y_placement(), value.x_advance(), value.y_advance()]
		.into_iter()
		.any(|v| v.is_some_and(|v| v != 0))
		|| !value.x_placement_device.get().is_null()
		|| !value.y_placement_device.get().is_null()
		|| !value.x_advance_device.get().is_null()
		|| !value.y_advance_device.get().is_null()
}

/// Active lookup indices for `DFLT` default langsys, `latn` default langsys
/// (falling back to `DFLT` when absent), any `FeatureVariations` alternates,
/// and their sorted deduplicated union.
struct ActiveLookups {
	dflt:  Vec<u16>,
	latn:  Vec<u16>,
	var:   Vec<u16>,
	union: Vec<u16>,
}

fn collect_active_lookups(
	scripts: &ScriptList<'_>,
	features: &FeatureList<'_>,
	variations: Option<Result<FeatureVariations<'_>, ReadError>>,
	is_active: impl Fn(SkrifaTag) -> bool,
) -> Option<ActiveLookups> {
	const DFLT: SkrifaTag = SkrifaTag::new(b"DFLT");
	const LATN: SkrifaTag = SkrifaTag::new(b"latn");
	const RAND: SkrifaTag = SkrifaTag::new(b"rand");
	let feat_recs = features.feature_records();
	let mut active_features: Vec<u16> = Vec::new();
	let mut for_script = |target: SkrifaTag| -> Result<Option<Vec<u16>>, ()> {
		let Some(rec) = scripts
			.script_records()
			.iter()
			.find(|r| r.script_tag() == target)
		else {
			return Ok(None);
		};
		let script = rec.script(scripts.offset_data()).map_err(|_| ())?;
		let Some(lang_sys) = script.default_lang_sys() else {
			return Ok(None);
		};
		let lang_sys = lang_sys.map_err(|_| ())?;
		let mut lookups = Vec::new();
		let mut add_feature = |fidx: u16, required: bool| -> Result<(), ()> {
			let frec = feat_recs.get(usize::from(fidx)).ok_or(())?;
			let tag = frec.feature_tag();
			if tag == RAND {
				return Err(());
			}
			if required || is_active(tag) {
				active_features.push(fidx);
				let feat = frec.feature(features.offset_data()).map_err(|_| ())?;
				for li in feat.lookup_list_indices() {
					lookups.push(li.get());
				}
			}
			Ok(())
		};
		let req = lang_sys.required_feature_index();
		if req != 0xffff {
			add_feature(req, true)?;
		}
		for fidx in lang_sys.feature_indices() {
			add_feature(fidx.get(), false)?;
		}
		lookups.sort_unstable();
		lookups.dedup();
		Ok(Some(lookups))
	};
	let dflt = for_script(DFLT).ok()?.unwrap_or_default();
	let latn = for_script(LATN).ok()?.unwrap_or_else(|| dflt.clone());
	active_features.sort_unstable();
	active_features.dedup();
	let mut var = Vec::new();
	if let Some(vars) = variations {
		let vars = vars.ok()?;
		for rec in vars.feature_variation_records() {
			if let Some(subst) = rec.feature_table_substitution(vars.offset_data()) {
				let subst = subst.ok()?;
				for s in subst.substitutions() {
					let fidx = s.feature_index();
					if active_features.binary_search(&fidx).is_ok() {
						let base = feat_recs
							.get(usize::from(fidx))?
							.feature(features.offset_data())
							.ok()?;
						for li in base.lookup_list_indices() {
							var.push(li.get());
						}
						let alt = s.alternate_feature(subst.offset_data()).ok()?;
						for li in alt.lookup_list_indices() {
							var.push(li.get());
						}
					}
				}
			}
		}
	}
	var.sort_unstable();
	var.dedup();
	let mut union = Vec::with_capacity(dflt.len() + latn.len() + var.len());
	union.extend_from_slice(&dflt);
	union.extend_from_slice(&latn);
	union.extend_from_slice(&var);
	union.sort_unstable();
	union.dedup();
	Some(ActiveLookups { dflt, latn, var, union })
}

fn is_active_gsub_tag(tag: SkrifaTag, mode: Shaping) -> bool {
	let raw = tag.to_be_bytes();
	for (feat_tag, value) in mode.ligatures.features() {
		if feat_tag == raw {
			return value != 0;
		}
	}
	if raw == *b"tnum" {
		return mode.flags & TABULAR_NUMS != 0;
	}
	if raw == *b"smcp" {
		return mode.flags & SMALL_CAPS != 0;
	}
	matches!(
		&raw,
		b"rvrn"
			| b"ccmp"
			| b"locl"
			| b"rlig"
			| b"rclt"
			| b"calt"
			| b"clig"
			| b"liga"
			| b"ltra"
			| b"ltrm"
			| b"stch"
	)
}

const fn is_active_gpos_tag(tag: SkrifaTag, mode: Shaping) -> bool {
	let raw = tag.to_be_bytes();
	if matches!(&raw, b"kern") {
		return mode.flags & NO_KERNING == 0;
	}
	matches!(&raw, b"dist" | b"abvm" | b"blwm" | b"mark" | b"mkmk" | b"curs")
}

fn clear_covered(safe: &mut u128, glyphs: &[GlyphId16; 95], coverage: &CoverageTable<'_>) {
	let mut rem = *safe;
	while rem != 0 {
		let i = rem.trailing_zeros() as usize;
		rem &= rem - 1;
		if coverage.get(glyphs[i]).is_some() {
			*safe &= !(1u128 << i);
		}
	}
}

fn single_subst(table: &SingleSubst<'_>, glyph: GlyphId16) -> Result<Option<GlyphId16>, ReadError> {
	match table {
		SingleSubst::Format1(t) => {
			if t.coverage()?.get(glyph).is_some() {
				let delta = i32::from(t.delta_glyph_id());
				let next = (u32::from(glyph.to_u16()).wrapping_add_signed(delta) & 0xffff) as u16;
				Ok(Some(GlyphId16::new(next)))
			} else {
				Ok(None)
			}
		},
		SingleSubst::Format2(t) => {
			if let Some(idx) = t.coverage()?.get(glyph) {
				let sub = t
					.substitute_glyph_ids()
					.get(usize::from(idx))
					.ok_or(ReadError::OutOfBounds)?
					.get();
				Ok(Some(sub))
			} else {
				Ok(None)
			}
		},
	}
}

fn gid_in_safe(safe: u128, glyphs: &[GlyphId16; 95], gid: GlyphId16) -> bool {
	let mut rem = safe;
	while rem != 0 {
		let i = rem.trailing_zeros() as usize;
		rem &= rem - 1;
		if glyphs[i] == gid {
			return true;
		}
	}
	false
}

fn coverage_hits_safe(safe: u128, glyphs: &[GlyphId16; 95], cov: &CoverageTable<'_>) -> bool {
	let mut rem = safe;
	while rem != 0 {
		let i = rem.trailing_zeros() as usize;
		rem &= rem - 1;
		if cov.get(glyphs[i]).is_some() {
			return true;
		}
	}
	false
}

fn class_hits_safe(
	safe: u128,
	glyphs: &[GlyphId16; 95],
	class_def: &ClassDef<'_>,
	class: u16,
) -> bool {
	let mut rem = safe;
	while rem != 0 {
		let i = rem.trailing_zeros() as usize;
		rem &= rem - 1;
		if class_def.get(glyphs[i]) == class {
			return true;
		}
	}
	false
}

fn clear_ligature(
	safe: &mut u128,
	glyphs: &[GlyphId16; 95],
	table: &LigatureSubstFormat1<'_>,
) -> Result<(), ReadError> {
	let cov = table.coverage()?;
	let sets = table.ligature_sets();
	let snap = *safe;
	let mut rem = snap;
	while rem != 0 {
		let i = rem.trailing_zeros() as usize;
		rem &= rem - 1;
		let Some(cov_idx) = cov.get(glyphs[i]) else {
			continue;
		};
		let set = sets.get(usize::from(cov_idx))?;
		for lig in set.ligatures().iter() {
			let lig = lig?;
			if lig
				.component_glyph_ids()
				.iter()
				.all(|g| gid_in_safe(snap, glyphs, g.get()))
			{
				*safe &= !(1u128 << i);
				break;
			}
		}
	}
	Ok(())
}

fn clear_seq_context(
	safe: &mut u128,
	glyphs: &[GlyphId16; 95],
	ctx: &SequenceContext<'_>,
) -> Result<(), ReadError> {
	let snap = *safe;
	match ctx {
		SequenceContext::Format1(t) => {
			let cov = t.coverage()?;
			let sets = t.seq_rule_sets();
			let mut rem = snap;
			while rem != 0 {
				let i = rem.trailing_zeros() as usize;
				rem &= rem - 1;
				let Some(cov_idx) = cov.get(glyphs[i]) else {
					continue;
				};
				let Some(set) = sets.get(usize::from(cov_idx)) else {
					continue;
				};
				let set = set?;
				for rule in set.seq_rules().iter() {
					let rule = rule?;
					if rule
						.input_sequence()
						.iter()
						.all(|g| gid_in_safe(snap, glyphs, g.get()))
					{
						*safe &= !(1u128 << i);
						break;
					}
				}
			}
		},
		SequenceContext::Format2(t) => {
			let cov = t.coverage()?;
			let class_def = t.class_def()?;
			let sets = t.class_seq_rule_sets();
			let mut rem = snap;
			while rem != 0 {
				let i = rem.trailing_zeros() as usize;
				rem &= rem - 1;
				if cov.get(glyphs[i]).is_none() {
					continue;
				}
				let c0 = class_def.get(glyphs[i]);
				let Some(set) = sets.get(usize::from(c0)) else {
					continue;
				};
				let set = set?;
				for rule in set.class_seq_rules().iter() {
					let rule = rule?;
					if rule
						.input_sequence()
						.iter()
						.all(|c| class_hits_safe(snap, glyphs, &class_def, c.get()))
					{
						*safe &= !(1u128 << i);
						break;
					}
				}
			}
		},
		SequenceContext::Format3(t) => {
			let covs = t.coverages();
			let mut all_hit = true;
			for cov in covs.iter() {
				if !coverage_hits_safe(snap, glyphs, &cov?) {
					all_hit = false;
					break;
				}
			}
			if all_hit && let Some(first) = covs.get(0).ok() {
				clear_covered(safe, glyphs, &first);
			}
		},
	}
	Ok(())
}

fn clear_chain_context(
	safe: &mut u128,
	glyphs: &[GlyphId16; 95],
	ctx: &ChainedSequenceContext<'_>,
) -> Result<(), ReadError> {
	let snap = *safe;
	match ctx {
		ChainedSequenceContext::Format1(t) => {
			let cov = t.coverage()?;
			let sets = t.chained_seq_rule_sets();
			let mut rem = snap;
			while rem != 0 {
				let i = rem.trailing_zeros() as usize;
				rem &= rem - 1;
				let Some(cov_idx) = cov.get(glyphs[i]) else {
					continue;
				};
				let Some(set) = sets.get(usize::from(cov_idx)) else {
					continue;
				};
				let set = set?;
				for rule in set.chained_seq_rules().iter() {
					let rule = rule?;
					if rule
						.backtrack_sequence()
						.iter()
						.all(|g| gid_in_safe(snap, glyphs, g.get()))
						&& rule
							.input_sequence()
							.iter()
							.all(|g| gid_in_safe(snap, glyphs, g.get()))
						&& rule
							.lookahead_sequence()
							.iter()
							.all(|g| gid_in_safe(snap, glyphs, g.get()))
					{
						*safe &= !(1u128 << i);
						break;
					}
				}
			}
		},
		ChainedSequenceContext::Format2(t) => {
			let cov = t.coverage()?;
			let bt_def = t.backtrack_class_def()?;
			let in_def = t.input_class_def()?;
			let la_def = t.lookahead_class_def()?;
			let sets = t.chained_class_seq_rule_sets();
			let mut rem = snap;
			while rem != 0 {
				let i = rem.trailing_zeros() as usize;
				rem &= rem - 1;
				if cov.get(glyphs[i]).is_none() {
					continue;
				}
				let c0 = in_def.get(glyphs[i]);
				let Some(set) = sets.get(usize::from(c0)) else {
					continue;
				};
				let set = set?;
				for rule in set.chained_class_seq_rules().iter() {
					let rule = rule?;
					if rule
						.backtrack_sequence()
						.iter()
						.all(|c| class_hits_safe(snap, glyphs, &bt_def, c.get()))
						&& rule
							.input_sequence()
							.iter()
							.all(|c| class_hits_safe(snap, glyphs, &in_def, c.get()))
						&& rule
							.lookahead_sequence()
							.iter()
							.all(|c| class_hits_safe(snap, glyphs, &la_def, c.get()))
					{
						*safe &= !(1u128 << i);
						break;
					}
				}
			}
		},
		ChainedSequenceContext::Format3(t) => {
			for cov in t.backtrack_coverages().iter() {
				if !coverage_hits_safe(snap, glyphs, &cov?) {
					return Ok(());
				}
			}
			for cov in t.lookahead_coverages().iter() {
				if !coverage_hits_safe(snap, glyphs, &cov?) {
					return Ok(());
				}
			}
			let inputs = t.input_coverages();
			for cov in inputs.iter() {
				if !coverage_hits_safe(snap, glyphs, &cov?) {
					return Ok(());
				}
			}
			if let Ok(first) = inputs.get(0) {
				clear_covered(safe, glyphs, &first);
			}
		},
	}
	Ok(())
}

fn clear_reverse_chain(
	safe: &mut u128,
	glyphs: &[GlyphId16; 95],
	table: &ReverseChainSingleSubstFormat1<'_>,
) -> Result<(), ReadError> {
	let snap = *safe;
	for cov in table.backtrack_coverages().iter() {
		if !coverage_hits_safe(snap, glyphs, &cov?) {
			return Ok(());
		}
	}
	for cov in table.lookahead_coverages().iter() {
		if !coverage_hits_safe(snap, glyphs, &cov?) {
			return Ok(());
		}
	}
	let cov = table.coverage()?;
	clear_covered(safe, glyphs, &cov);
	Ok(())
}

/// Computes the bitmask of printable ASCII bytes (`0x20..=0x7E`, bit `b -
/// 0x20`) that are verified GSUB-independent under `font` and `mode`, together
/// with their post-`SingleSubst` glyph ids. Ignores `kern`/`kerx`/GPOS.
#[cold]
#[inline(never)]
fn compute_ascii_gsub(font: &SkrifaFontRef<'_>, mode: Shaping) -> Option<(u128, [GlyphId16; 95])> {
	const AAT_GSUB: [SkrifaTag; 2] = [SkrifaTag::new(b"morx"), SkrifaTag::new(b"mort")];
	if AAT_GSUB.iter().any(|&t| font.table_data(t).is_some()) {
		return Some((0, [GlyphId16::NOTDEF; 95]));
	}
	let charmap = font.charmap();
	let mut glyphs = [GlyphId16::NOTDEF; 95];
	let mut safe = 0u128;
	for (i, ch) in ASCII_PRINTABLE.chars().enumerate() {
		if let Some(gid) = charmap.map(ch)
			&& let Ok(g16) = u16::try_from(gid.to_u32())
		{
			glyphs[i] = GlyphId16::new(g16);
			safe |= 1u128 << i;
		}
	}
	if safe == 0 {
		return Some((0, glyphs));
	}
	// GSUB: trace deterministic SingleSubst in lookup order; disqualify any
	// byte that can trigger a multi-glyph or contextual substitution.
	if let Ok(gsub) = font.gsub() {
		let scripts = gsub.script_list().ok()?;
		let features = gsub.feature_list().ok()?;
		let active = collect_active_lookups(&scripts, &features, gsub.feature_variations(), |t| {
			is_active_gsub_tag(t, mode)
		})?;
		let lookups = gsub.lookup_list().ok()?;
		for &lookup_idx in &active.union {
			let lookup: SubstitutionLookup<'_> =
				lookups.lookups().get(usize::from(lookup_idx)).ok()?;
			let in_var = active.var.binary_search(&lookup_idx).is_ok();
			let in_both = !in_var
				&& active.dflt.binary_search(&lookup_idx).is_ok()
				&& active.latn.binary_search(&lookup_idx).is_ok();
			let skips_bases = lookup.lookup_flag().to_bits() & IGNORE_BASE_GLYPHS != 0;
			match lookup.subtables().ok()? {
				SubstitutionSubtables::Single(tables) => {
					if skips_bases {
						return Some((0, glyphs));
					}
					let mut rem = safe;
					while rem != 0 {
						let i = rem.trailing_zeros() as usize;
						rem &= rem - 1;
						for table in tables.iter() {
							let table = table.ok()?;
							if let Some(next) = single_subst(&table, glyphs[i]).ok()? {
								if in_both {
									glyphs[i] = next;
								} else {
									safe &= !(1u128 << i);
								}
								break;
							}
						}
					}
				},
				SubstitutionSubtables::Multiple(tables) => {
					if skips_bases {
						return Some((0, glyphs));
					}
					for table in tables.iter() {
						let cov = table.ok()?.coverage().ok()?;
						clear_covered(&mut safe, &glyphs, &cov);
					}
				},
				SubstitutionSubtables::Alternate(tables) => {
					if skips_bases {
						return Some((0, glyphs));
					}
					for table in tables.iter() {
						let cov = table.ok()?.coverage().ok()?;
						clear_covered(&mut safe, &glyphs, &cov);
					}
				},
				SubstitutionSubtables::Ligature(tables) => {
					for table in tables.iter() {
						let before = safe;
						clear_ligature(&mut safe, &glyphs, &table.ok()?).ok()?;
						if skips_bases && safe != before {
							return Some((0, glyphs));
						}
					}
				},
				SubstitutionSubtables::Contextual(tables) => {
					for table in tables.iter() {
						let before = safe;
						clear_seq_context(&mut safe, &glyphs, &table.ok()?).ok()?;
						if skips_bases && safe != before {
							return Some((0, glyphs));
						}
					}
				},
				SubstitutionSubtables::ChainContextual(tables) => {
					for table in tables.iter() {
						let before = safe;
						clear_chain_context(&mut safe, &glyphs, &table.ok()?).ok()?;
						if skips_bases && safe != before {
							return Some((0, glyphs));
						}
					}
				},
				SubstitutionSubtables::Reverse(tables) => {
					for table in tables.iter() {
						let before = safe;
						clear_reverse_chain(&mut safe, &glyphs, &table.ok()?).ok()?;
						if skips_bases && safe != before {
							return Some((0, glyphs));
						}
					}
				},
				SubstitutionSubtables::EmptyExtension => {},
			}
			if safe == 0 {
				return Some((0, glyphs));
			}
		}
	} else if font.table_data(SkrifaTag::new(b"GSUB")).is_some() {
		return Some((0, glyphs));
	}
	Some((safe, glyphs))
}

/// Computes the bitmask of printable ASCII bytes (`0x20..=0x7E`, bit
/// `1u128 << b`) that are verified GSUB-independent under `font` and `mode`.
#[cold]
#[inline(never)]
fn compute_ascii_gsub_safe(font: &SkrifaFontRef<'_>, mode: Shaping) -> u128 {
	compute_ascii_gsub(font, mode).map_or(0, |(safe, _)| safe << 0x20)
}

/// Computes the bitmask of printable ASCII bytes (`0x20..=0x7E`, bit `b -
/// 0x20`) that are verified mutually independent under `font` and `mode`: any
/// string built solely from bytes whose bits are set shapes identically one
/// character at a time as through `harfrust`.
#[cold]
#[inline(never)]
fn compute_ascii_safe(font: &SkrifaFontRef<'_>, mode: Shaping) -> u128 {
	compute_ascii_safe_inner(font, mode).unwrap_or(0)
}

#[cold]
#[inline(never)]
fn compute_ascii_safe_inner(font: &SkrifaFontRef<'_>, mode: Shaping) -> Option<u128> {
	const LEGACY_KERN: [SkrifaTag; 2] = [SkrifaTag::new(b"kern"), SkrifaTag::new(b"kerx")];
	if LEGACY_KERN.iter().any(|&t| font.table_data(t).is_some()) {
		return Some(0);
	}
	let (mut safe, glyphs) = compute_ascii_gsub(font, mode)?;
	if safe == 0 {
		return Some(0);
	}
	// GPOS: disqualify non-pair positioning touches and build the symmetric
	// pair-kerning conflict graph among the surviving ASCII bytes.
	if let Ok(gpos) = font.gpos() {
		let scripts = gpos.script_list().ok()?;
		let features = gpos.feature_list().ok()?;
		let active = collect_active_lookups(&scripts, &features, gpos.feature_variations(), |t| {
			is_active_gpos_tag(t, mode)
		})?;
		let lookups = gpos.lookup_list().ok()?;
		let mut kerns_with = [0u128; 95];
		for &lookup_idx in &active.union {
			let lookup: PositionLookup<'_> = lookups.lookups().get(usize::from(lookup_idx)).ok()?;
			let skips_bases = lookup.lookup_flag().to_bits() & IGNORE_BASE_GLYPHS != 0;
			match lookup.subtables().ok()? {
				PositionSubtables::Single(tables) => {
					for table in tables.iter() {
						let cov = match table.ok()? {
							SinglePos::Format1(t) => t.coverage().ok()?,
							SinglePos::Format2(t) => t.coverage().ok()?,
						};
						clear_covered(&mut safe, &glyphs, &cov);
					}
				},
				PositionSubtables::Pair(tables) => {
					if skips_bases {
						return Some(0);
					}
					for table in tables.iter() {
						match table.ok()? {
							PairPos::Format1(t) => {
								let cov = t.coverage().ok()?;
								let sets = t.pair_sets();
								let mut rem_i = safe;
								while rem_i != 0 {
									let i = rem_i.trailing_zeros() as usize;
									rem_i &= rem_i - 1;
									let Some(cov_idx) = cov.get(glyphs[i]) else {
										continue;
									};
									let set = sets.get(usize::from(cov_idx)).ok()?;
									for rec in set.pair_value_records().iter() {
										let rec = rec.ok()?;
										if !value_adjusts(rec.value_record1())
											&& !value_adjusts(rec.value_record2())
										{
											continue;
										}
										let second = rec.second_glyph();
										let mut rem_j = safe;
										while rem_j != 0 {
											let j = rem_j.trailing_zeros() as usize;
											rem_j &= rem_j - 1;
											if glyphs[j] == second {
												kerns_with[i] |= 1u128 << j;
												kerns_with[j] |= 1u128 << i;
											}
										}
									}
								}
							},
							PairPos::Format2(t) => {
								let cov = t.coverage().ok()?;
								let class1 = t.class_def1().ok()?;
								let class2 = t.class_def2().ok()?;
								let records = t.class1_records();
								let mut c2 = [0u16; 95];
								let mut rem_j = safe;
								while rem_j != 0 {
									let j = rem_j.trailing_zeros() as usize;
									rem_j &= rem_j - 1;
									c2[j] = class2.get(glyphs[j]);
								}
								let mut rem_i = safe;
								while rem_i != 0 {
									let i = rem_i.trailing_zeros() as usize;
									rem_i &= rem_i - 1;
									if cov.get(glyphs[i]).is_none() {
										continue;
									}
									let c1 = class1.get(glyphs[i]);
									let row = records.get(usize::from(c1)).ok()?;
									let c2_recs = row.class2_records();
									let mut rem_j = safe;
									while rem_j != 0 {
										let j = rem_j.trailing_zeros() as usize;
										rem_j &= rem_j - 1;
										let pair = c2_recs.get(usize::from(c2[j])).ok()?;
										if value_adjusts(pair.value_record1())
											|| value_adjusts(pair.value_record2())
										{
											kerns_with[i] |= 1u128 << j;
											kerns_with[j] |= 1u128 << i;
										}
									}
								}
							},
						}
					}
				},
				PositionSubtables::Cursive(tables) => {
					if skips_bases {
						return Some(0);
					}
					for table in tables.iter() {
						let cov = table.ok()?.coverage().ok()?;
						clear_covered(&mut safe, &glyphs, &cov);
					}
				},
				PositionSubtables::MarkToBase(tables) => {
					for table in tables.iter() {
						let t = table.ok()?;
						let mark = t.mark_coverage().ok()?;
						if coverage_hits_safe(safe, &glyphs, &mark) {
							clear_covered(&mut safe, &glyphs, &mark);
							clear_covered(&mut safe, &glyphs, &t.base_coverage().ok()?);
						}
					}
				},
				PositionSubtables::MarkToLig(tables) => {
					for table in tables.iter() {
						let t = table.ok()?;
						let mark = t.mark_coverage().ok()?;
						if coverage_hits_safe(safe, &glyphs, &mark) {
							clear_covered(&mut safe, &glyphs, &mark);
							clear_covered(&mut safe, &glyphs, &t.ligature_coverage().ok()?);
						}
					}
				},
				PositionSubtables::MarkToMark(tables) => {
					for table in tables.iter() {
						let t = table.ok()?;
						let mark1 = t.mark1_coverage().ok()?;
						let mark2 = t.mark2_coverage().ok()?;
						if coverage_hits_safe(safe, &glyphs, &mark1)
							&& coverage_hits_safe(safe, &glyphs, &mark2)
						{
							clear_covered(&mut safe, &glyphs, &mark1);
							clear_covered(&mut safe, &glyphs, &mark2);
						}
					}
				},
				PositionSubtables::Contextual(tables) => {
					for table in tables.iter() {
						let before = safe;
						clear_seq_context(&mut safe, &glyphs, &table.ok()?).ok()?;
						if skips_bases && safe != before {
							return Some(0);
						}
					}
				},
				PositionSubtables::ChainContextual(tables) => {
					for table in tables.iter() {
						let before = safe;
						clear_chain_context(&mut safe, &glyphs, &table.ok()?).ok()?;
						if skips_bases && safe != before {
							return Some(0);
						}
					}
				},
				PositionSubtables::EmptyExtension => {},
			}
			if safe == 0 {
				return Some(0);
			}
		}
		// Remove self-kerning bytes, then greedily resolve pair-kerning edges
		// (removing non-numeric letters/symbols first so tabular digits and
		// ticker punctuation survive).
		let mut rem = safe;
		while rem != 0 {
			let i = rem.trailing_zeros() as usize;
			rem &= rem - 1;
			if kerns_with[i] & (1u128 << i) != 0 {
				safe &= !(1u128 << i);
			}
		}
		for pool in [safe & !NUMERIC_MASK, safe] {
			let mut candidates = pool;
			loop {
				let mut worst: Option<(usize, u32)> = None;
				let mut rem = candidates & safe;
				while rem != 0 {
					let i = rem.trailing_zeros() as usize;
					rem &= rem - 1;
					let deg = (kerns_with[i] & safe).count_ones();
					if deg > 0 && worst.is_none_or(|(_, best)| deg > best) {
						worst = Some((i, deg));
					}
				}
				let Some((i, _)) = worst else {
					break;
				};
				safe &= !(1u128 << i);
				candidates &= !(1u128 << i);
			}
		}
	} else if font.table_data(SkrifaTag::new(b"GPOS")).is_some() {
		return Some(0);
	}
	Some(safe)
}

/// Whether `c` is printable ASCII or a precomposed letter of the Latin-1
/// Supplement and Latin Extended-A and -B blocks: Latin script or common
/// punctuation, digits and symbols, none combining, none joining.
pub const fn latin(c: char) -> bool {
	matches!(c, ' '..='~' | '\u{c0}'..='\u{24f}') && !matches!(c, '\u{d7}' | '\u{f7}')
}

pub fn upright_cluster(cluster: &str, before: &str) -> bool {
	let base = |ch: &char| {
		!matches!(*ch, '\u{200c}' | '\u{200d}')
			&& (ch.is_ascii() || bidi_class(*ch) != BidiClass::NSM)
	};
	cluster
		.chars()
		.find(base)
		.or_else(|| before.chars().rev().find(base))
		.is_some_and(|ch| {
			// CSS `text-orientation: mixed`: U and Tu stay upright, R and Tr turn.
			matches!(char_orientation(ch), Orientation::Upright | Orientation::TransformedOrUpright)
		})
}

#[cfg(test)]
mod tests {
	use super::{ShapedGlyph, Shaping};
	use crate::fonts::{Family, FontSystem, MAX_SIZES, TextStyle};

	/// `fonts` with the test font `file` as the family `Test`, and its
	/// instance at 15 px.
	fn font(file: &str) -> (FontSystem, u32) {
		let mut fonts = FontSystem::new();
		fonts
			.add_face(
				"Test",
				&std::path::Path::new("tests/fixtures").join(file),
				(100.0, 900.0),
				false,
			)
			.unwrap();
		let style = TextStyle {
			families: vec![Family::Named("Test".to_owned())],
			size: 15.0,
			..TextStyle::default()
		};
		let font = fonts.primary_font(&style);
		(fonts, font)
	}

	fn bits(glyphs: &[ShapedGlyph]) -> Vec<(u16, u32, u32, u32, u32)> {
		glyphs
			.iter()
			.map(|g| {
				(g.glyph, g.cluster, g.advance.to_bits(), g.x_offset.to_bits(), g.y_offset.to_bits())
			})
			.collect()
	}

	#[test]
	fn hot_advances_survive_font_size_animation() {
		let (mut fonts, font) = font("GeistVariable.ttf");
		let mode = Shaping::new(&TextStyle::default());
		let mut out = Vec::new();
		let hot = 15.125_f32;
		let cold = 17.5_f32;
		let shape = |fonts: &mut FontSystem, size, out: &mut Vec<ShapedGlyph>| {
			out.clear();
			// Bypass the shaping-result cache to exercise backend advances.
			fonts.shape_with_context(font, size, mode, "AV fi", ("", ""), out);
		};
		shape(&mut fonts, hot, &mut out);
		let expected = bits(&out);
		shape(&mut fonts, cold, &mut out);
		for i in 0..MAX_SIZES * 3 {
			shape(&mut fonts, 20.0 + i as f32 / 32.0, &mut out);
			assert!(fonts.shaping.advances.len() <= MAX_SIZES);
			if i % 32 == 0 {
				assert!(fonts.shaping.advances.contains_key((font, hot.to_bits())));
				shape(&mut fonts, hot, &mut out);
				assert_eq!(bits(&out), expected);
			}
		}
		assert!(!fonts.shaping.advances.contains_key((font, cold.to_bits())));

		// Shaping with font-unit advances does not cache backend advances.
		let before = fonts.shaping.advances.len();
		out.clear();
		fonts.shape_with_context(font, 12.0, mode.upright(), "A", ("", ""), &mut out);
		assert_eq!(fonts.shaping.advances.len(), before);
	}

	#[test]
	fn words_shaped_apart_match_the_whole_run() {
		let (mut fonts, font) = font("GeistVariable.ttf");
		let mode = Shaping::new(&TextStyle::default());
		let face = &fonts.faces[fonts.fonts[font as usize].face as usize];
		let parsed = skrifa::FontRef::from_index(&face.data, face.index).unwrap();
		assert!(crate::spaces::isolated(&parsed), "Geist's lookups never involve the space");
		for text in [
			"AVATAR Toward Yes, Wave. LT fi ffl office",
			"Hazel Kernel  quietly   types 1st 2nd 3rd naïve piñata façade Ångström Łódź",
			"To Ty Ta Te We Wa Vo Yo P. F. T, \"quoted\" (paren) [brack]",
		] {
			// Twice: the second run takes every word from the cache.
			for _ in 0..2 {
				let mut words = Vec::new();
				fonts.shape(font, 15.0, mode, text, &mut words);
				let mut whole = Vec::new();
				fonts.shape_with_context(font, 15.0, mode, text, ("", ""), &mut whole);
				assert_eq!(bits(&words), bits(&whole), "{text}");
			}
		}
	}

	#[test]
	fn words_are_shaped_apart_only_where_that_cannot_differ() {
		let (mut fonts, font) = font("GeistVariable.ttf");
		let ltr = Shaping::new(&TextStyle::default());
		let mut out = Vec::new();
		assert!(fonts.shape_words(font, 15.0, ltr, "naïve words apart", &mut out));
		for text in [
			"single",
			// Another script: each word's guessed script must be the run's.
			"λόγος καὶ μῦθος",
			// A word without a letter guesses no script.
			"chapter 12 ends",
			" leading space",
		] {
			assert!(!fonts.shape_words(font, 15.0, ltr, text, &mut out), "{text}");
		}
		let rtl = ltr.for_run(crate::fonts::Kerning::Auto, false, true);
		assert!(!fonts.shape_words(font, 15.0, rtl, "words apart", &mut out));
	}

	#[test]
	fn faces_with_random_alternates_are_not_isolated() {
		let data = std::fs::read("tests/fixtures/GeistVariable.ttf").unwrap();
		let isolated = |data: &[u8]| crate::spaces::isolated(&skrifa::FontRef::new(data).unwrap());
		assert!(isolated(&data));
		// Rename Geist's `ss01` feature `rand`.
		let mut patched = data.clone();
		let gsub = {
			let font = skrifa::FontRef::new(&data).unwrap();
			let table = font
				.table_data(skrifa::Tag::new(b"GSUB"))
				.unwrap()
				.as_bytes();
			table.as_ptr() as usize - data.as_ptr() as usize
		};
		let list = gsub + usize::from(u16::from_be_bytes([data[gsub + 6], data[gsub + 7]]));
		let count = usize::from(u16::from_be_bytes([data[list], data[list + 1]]));
		let record = (0..count)
			.map(|i| list + 2 + i * 6)
			.find(|&at| &data[at..at + 4] == b"ss01")
			.unwrap();
		patched[record..record + 4].copy_from_slice(b"rand");
		assert!(!isolated(&patched));
	}
}

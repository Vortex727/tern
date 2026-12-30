//! CoreText glyph rasterization with the setup of Skia's `SkScalerContext_Mac`
//! and `SkTypeface_Mac::onFilterRec`, as Blink configures them per
//! `-webkit-font-smoothing` (`font_platform_data_mac.mm`):
//!
//! - `antialiased`: `Edging::kAntiAlias` with hinting off, an A8 mask of
//!   CoreGraphics' undilated antialiased coverage (255 − G), no pre-blend.
//! - `auto`: `Edging::kSubpixelAntiAlias` with hinting on. Without LCD text
//!   (current macOS) Skia draws with CoreGraphics font smoothing (dilated
//!   stems), undoes CG's 2.0 coverage gamma per channel (`v² / 255`), reduces
//!   to A8 by luminance and applies the mask gamma pre-blend (sRGB, contrast
//!   0) for the text color's luminance halved.
//! - `none`: `Edging::kAlias`, a 1-bit mask of aliased CoreGraphics output.
//!
//! `-stencil-font-thicken` draws with thickening instead:
//! CoreGraphics font smoothing into an alpha-only bitmap in linear gray, the
//! fill's gray the strength (brighter dilates more), its coverage kept as
//! drawn.

#[cfg(target_os = "macos")]
use std::sync::OnceLock;
use std::{
	cell::RefCell,
	ptr::{self, NonNull},
	slice,
	sync::LazyLock,
};

use objc2_core_foundation::{CFRetained, CGAffineTransform, CGPoint};
use objc2_core_graphics::{
	CGBitmapContextCreate, CGBitmapContextGetBytesPerRow, CGBitmapContextGetData, CGColorSpace,
	CGContext, CGImageAlphaInfo, CGImageByteOrderInfo, CGTextDrawingMode, kCGColorSpaceLinearGray,
};
use objc2_core_text::{CTFont, CTFontOrientation, CTFontUIFontType};
use stencil_color::Rgb8;

use super::{Cf, derive};
#[cfg(target_os = "macos")]
use super::{FaceData, FaceHandle};
use crate::{
	backend::{MAX_EDGE, PAD, color},
	fonts::{Face, FontInstance, SizedFont},
	raster::{
		DeviceGamma, FontSmoothing, GlyphBitmap, GlyphMask, gamma_table, luminance, mask_gamma_tables,
	},
};

/// What CoreGraphics font smoothing does on this system
/// (`SkCTFontSmoothBehavior`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SmoothBehavior {
	/// Smoothing changes nothing (disabled by the user).
	None,
	/// Grayscale smoothing: stems dilate (macOS 10.14+).
	Some,
	/// LCD subpixel smoothing (color fringes).
	Subpixel,
}

/// Loads the system font and the glyph the CoreText probes draw.
fn probe_glyph() -> Option<(CFRetained<CTFont>, u16)> {
	// SAFETY: plain constructor; `None` selects the current system language.
	let font = unsafe { CTFont::new_ui_font_for_language(CTFontUIFontType::System, 16.0, None) };
	let Some(font) = font else {
		tracing::warn!("cannot load CoreText font for smoothing probe");
		return None;
	};
	let glyph = probe_id(&font)?;
	Some((font, glyph))
}

/// Looks the `H` glyph up in `font`, the glyph the CoreText probes draw.
fn probe_id(font: &CTFont) -> Option<u16> {
	let mut glyph = 0u16;
	let ch = u16::from(b'H');
	// SAFETY: one character and one glyph slot, both live for the call.
	let found =
		unsafe { font.glyphs_for_characters(NonNull::from(&ch), NonNull::from(&mut glyph), 1) };
	if !found {
		tracing::warn!("CoreText smoothing probe glyph is missing");
		return None;
	}
	Some(glyph)
}

/// Probes CoreGraphics like `SkCTFontGetSmoothBehavior`: the same glyph drawn
/// white on black with and without smoothing, compared pixel by pixel.
static SMOOTH_BEHAVIOR: LazyLock<SmoothBehavior> = LazyLock::new(|| {
	#[cfg(target_os = "macos")]
	await_prefetch();
	let Some((font, glyph)) = probe_glyph() else {
		return SmoothBehavior::None;
	};
	let (Some(plain), Some(smooth)) = (probe(&font, glyph, false), probe(&font, glyph, true)) else {
		tracing::warn!("cannot create CoreGraphics smoothing probe");
		return SmoothBehavior::None;
	};
	let mut behavior = SmoothBehavior::None;
	for (a, b) in plain
		.as_chunks::<4>()
		.0
		.iter()
		.zip(smooth.as_chunks::<4>().0)
	{
		if b[0] != b[1] || b[0] != b[2] {
			return SmoothBehavior::Subpixel;
		}
		if a != b {
			behavior = SmoothBehavior::Some;
		}
	}
	behavior
});

/// Set once a startup prefetch of CoreText glyph drawing has been requested,
/// holding the app's font bytes the warmup face is built from.
#[cfg(target_os = "macos")]
static PREFETCH_FACE: OnceLock<&'static [u8]> = OnceLock::new();

/// Warms CoreText once through the normal bitmap rasterizer and a
/// data-backed face, since installed fonts bypass that provider path.
#[cfg(target_os = "macos")]
static DRAW_WARMUP: LazyLock<()> = LazyLock::new(|| {
	let mut face = FaceHandle::default();
	if let Some(base) = PREFETCH_FACE
		.get()
		.and_then(|data| face.base(&FaceData::from(*data), 0))
	{
		let font = derive(base, 16.0, None, &[]);
		if let Some(glyph) = probe_id(&font) {
			let _ = raster_glyph(&font, glyph, 0, 0.0, Mask::Antialiased);
		}
	}
});

/// Waits for a requested startup warmup to finish before the first glyph draw.
#[cfg(target_os = "macos")]
fn await_prefetch() {
	if PREFETCH_FACE.get().is_some() && LazyLock::get(&DRAW_WARMUP).is_none() {
		let _span = tracing::trace_span!("await_coretext_draw").entered();
		LazyLock::force(&DRAW_WARMUP);
	}
}

/// Prefetches CoreText's glyph drawing machinery on a background thread.
///
/// It draws a glyph into a bitmap through the same entry point rasterization
/// uses. The caller supplies an embedded face, `data`, that the app uses.
#[cfg(target_os = "macos")]
pub fn prefetch_rasterization(data: &'static [u8]) {
	if PREFETCH_FACE.set(data).is_err() {
		return;
	}
	if let Err(err) = stencil_thread::Builder::new("font-raster", stencil_thread::Qos::Interactive)
		.spawn(|| {
			LazyLock::force(&DRAW_WARMUP);
		}) {
		tracing::debug!(%err, "cannot prefetch CoreText glyph drawing");
	}
}

/// Side of the smoothing probe bitmap.
const PROBE: usize = 16;

/// Draws `glyph` white on black into a `PROBE`² BGRX bitmap.
fn probe(font: &CTFont, glyph: u16, smooth: bool) -> Option<Vec<u8>> {
	let mut pixels = vec![0u8; PROBE * PROBE * 4];
	let space = CGColorSpace::new_device_rgb()?;
	let info = CGImageAlphaInfo::NoneSkipFirst.0 | CGImageByteOrderInfo::Order32Little.0;
	// SAFETY: `pixels` holds `PROBE * PROBE * 4` bytes and outlives the
	// context, which is dropped at the end of this function.
	let context = unsafe {
		CGBitmapContextCreate(
			pixels.as_mut_ptr().cast(),
			PROBE,
			PROBE,
			8,
			PROBE * 4,
			Some(&space),
			info,
		)
	}?;
	let c = Some(&*context);
	CGContext::set_should_smooth_fonts(c, smooth);
	CGContext::set_should_antialias(c, true);
	CGContext::set_text_drawing_mode(c, CGTextDrawingMode::Fill);
	CGContext::set_gray_fill_color(c, 1.0, 1.0);
	let origin = CGPoint::new(0.0, 3.0);
	// SAFETY: one glyph and one position, both live for the call.
	unsafe { font.draw_glyphs(NonNull::from(&glyph), NonNull::from(&origin), 1, &context) };
	drop(context);
	Some(pixels)
}

/// The coverage mask Skia produces for `smoothing` with text color `rgb`.
pub fn glyph_mask(smoothing: FontSmoothing, rgb: Rgb8) -> GlyphMask {
	match smoothing {
		FontSmoothing::Antialiased => GlyphMask::Antialiased,
		FontSmoothing::None => GlyphMask::Aliased,
		FontSmoothing::Thicken(strength) => GlyphMask::Thickened(strength),
		FontSmoothing::Auto => match *SMOOTH_BEHAVIOR {
			// Hinting drops to none: plain antialiased coverage, no pre-blend.
			SmoothBehavior::None => GlyphMask::Antialiased,
			SmoothBehavior::Some => GlyphMask::Smoothed(gamma_table(rgb, 1, 2)),
			SmoothBehavior::Subpixel => GlyphMask::Smoothed(gamma_table(rgb, 3, 4)),
		},
	}
}

/// Chrome's mask gamma on macOS (`SK_GAMMA_SRGB`, `SK_GAMMA_CONTRAST=0.0`).
static GAMMA_TABLES: LazyLock<[[u8; 256]; 8]> =
	LazyLock::new(|| mask_gamma_tables(DeviceGamma::Srgb, 0.0));

/// Undoes CoreGraphics' 2.0 smoothing gamma on a channel of the black-on-white
/// bitmap (`gLinearCoverageFromCGLCDValue`).
const fn linear_cg(v: u8) -> u32 {
	let v = v as u32;
	(v * v + 128) / 255
}

/// Rasterizes `glyph` of `sized` (an instance `font` of `face`) at x-subpixel
/// `bin` with coverage `mask`; `None` when CoreText fails or the glyph is too
/// large.
pub fn rasterize(
	face: &mut Face,
	font: &FontInstance,
	sized: &mut SizedFont,
	glyph: u16,
	bin: u8,
	mask: GlyphMask,
) -> Option<GlyphBitmap> {
	// A font with portable color layers doesn't need a CoreText handle.
	let _ = prepare_raster(face, font, sized);
	rasterize_prepared(face, font, sized, glyph, bin, mask)
}

/// Performs the lazy setup `sized` needs before it can be drawn: building its
/// CoreText font from `face` and `font` when the cache is empty.
pub fn prepare_raster(face: &mut Face, font: &FontInstance, sized: &mut SizedFont) -> Option<()> {
	// A requested startup warmup must finish before any glyph draw.
	#[cfg(target_os = "macos")]
	await_prefetch();
	let skew = font.skew;
	if sized.platform.0.is_none() {
		let base = face.platform.base(&face.data, face.index)?;
		let matrix =
			CGAffineTransform { a: 1.0, b: 0.0, c: f64::from(skew), d: 1.0, tx: 0.0, ty: 0.0 };
		let ct =
			derive(base, f64::from(sized.px), (skew != 0.0).then_some(&matrix), &font.variations);
		sized.platform.0 = Some(Cf(ct));
	}
	Some(())
}

/// Draws `glyph` of a previously prepared `sized` (an instance `font` of
/// `face`) at x-subpixel `bin` with coverage `mask`, without mutating caches.
pub fn rasterize_prepared(
	face: &Face,
	font: &FontInstance,
	sized: &SizedFont,
	glyph: u16,
	bin: u8,
	mask: GlyphMask,
) -> Option<GlyphBitmap> {
	if face.color
		&& let Some(bitmap) = color::rasterize_colr(face, font, sized.px, glyph, bin)
	{
		return Some(bitmap);
	}
	let ct = sized.platform.0.as_deref()?;
	let mask = if face.color {
		Mask::Color
	} else {
		match mask {
			GlyphMask::Antialiased => Mask::Antialiased,
			GlyphMask::Aliased => Mask::Aliased,
			GlyphMask::Smoothed(table) => Mask::Smoothed(&GAMMA_TABLES[usize::from(table & 7)]),
			GlyphMask::PreBlended(table) => Mask::PreBlended(&GAMMA_TABLES[usize::from(table & 7)]),
			GlyphMask::Thickened(strength) => Mask::Thickened(strength),
		}
	};
	raster_glyph(ct, glyph, bin, font.skew, mask)
}

/// Output format of one glyph raster.
#[derive(Clone, Copy)]
enum Mask {
	/// A8, antialiased without smoothing.
	Antialiased,
	/// A8 of aliased output (0 or 255).
	Aliased,
	/// A8 of smoothed output through a mask gamma table.
	Smoothed(&'static [u8; 256]),
	/// A8, antialiased without smoothing, through a mask gamma table.
	PreBlended(&'static [u8; 256]),
	/// A8 of smoothed output drawn alpha-only, the fill's gray the strength.
	Thickened(u8),
	/// Premultiplied RGBA of a color glyph.
	Color,
}

impl Mask {
	/// Bytes per pixel of the bitmap drawn: alpha alone when thickened,
	/// BGRX or BGRA otherwise.
	const fn bpp(self) -> usize {
		match self {
			Self::Thickened(_) => 1,
			_ => 4,
		}
	}

	/// Coverage (alpha for color glyphs) of one pixel ([`Mask::bpp`] bytes);
	/// the other A8 masks come from black-on-white BGRX bitmaps.
	const fn coverage(self, p: &[u8]) -> u8 {
		match self {
			Self::Color => p[3],
			Self::Thickened(_) => p[0],
			Self::Antialiased => 255 - p[1],
			Self::PreBlended(table) => table[255 - p[1] as usize],
			// `cgpixels_to_bits`: ink where the blue byte is below half.
			Self::Aliased => {
				if p[0] < 128 {
					255
				} else {
					0
				}
			},
			Self::Smoothed(table) => {
				let lum =
					luminance(255 - linear_cg(p[2]), 255 - linear_cg(p[1]), 255 - linear_cg(p[0]));
				table[lum as usize]
			},
		}
	}
}

/// Creates a CoreGraphics-owned bitmap context `mask` draws in: alpha-only in
/// linear gray for [`Mask::Thickened`], BGRA premultiplied for
/// [`Mask::Color`], BGRX otherwise.
fn bitmap_context(width: usize, height: usize, mask: Mask) -> Option<CFRetained<CGContext>> {
	let (space, info) = match mask {
		Mask::Thickened(_) => {
			// SAFETY: a constant CoreGraphics exports, read once.
			let name = unsafe { kCGColorSpaceLinearGray };
			(CGColorSpace::with_name(Some(name))?, CGImageAlphaInfo::Only.0)
		},
		Mask::Color => (
			CGColorSpace::new_device_rgb()?,
			CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0,
		),
		_ => (
			CGColorSpace::new_device_rgb()?,
			CGImageAlphaInfo::NoneSkipFirst.0 | CGImageByteOrderInfo::Order32Little.0,
		),
	};
	// SAFETY: passing null data and zero bytes-per-row instructs CoreGraphics
	// to allocate, align, and own the backing buffer for `width × height`.
	unsafe { CGBitmapContextCreate(ptr::null_mut(), width, height, 8, 0, Some(&space), info) }
}

/// Initial side length (in device px) of each thread-local scratch bitmap.
const SCRATCH_INIT: usize = 128;
/// Maximum side length kept in the thread-local scratch bitmap; larger glyphs
/// allocate a one-off surface so huge display headings do not pin memory.
const SCRATCH_MAX: usize = 256;

/// Pixel bounds of one glyph raster in glyph space and bitmap dimensions.
#[derive(Clone, Copy)]
struct GlyphRect {
	left:   f64,
	bottom: f64,
	top:    f64,
	width:  usize,
	height: usize,
}

/// Background byte to fill before drawing: white for black-on-white BGRX
/// masks, transparent zero for premultiplied BGRA and alpha-only masks.
const fn clear_byte(mask: Mask) -> u8 {
	match mask {
		Mask::Color | Mask::Thickened(_) => 0x00,
		_ => 0xff,
	}
}

/// Reusable CoreGraphics-owned bitmap context for scratch glyph rasterization.
struct ScratchSurface {
	context:        CFRetained<CGContext>,
	width:          usize,
	height:         usize,
	bpp:            usize,
	smooth:         bool,
	antialias:      bool,
	thick_strength: Option<u8>,
}

impl ScratchSurface {
	fn new(width: usize, height: usize, mask: Mask) -> Option<Self> {
		let bpp = mask.bpp();
		let context = bitmap_context(width, height, mask)?;
		let c = Some(&*context);
		let stride_bytes = CGBitmapContextGetBytesPerRow(c);
		if CGBitmapContextGetData(c).is_null()
			|| stride_bytes < width.checked_mul(bpp)?
			|| stride_bytes.checked_mul(height).is_none()
		{
			return None;
		}
		let smooth = matches!(mask, Mask::Smoothed(_) | Mask::Thickened(_));
		let antialias = !matches!(mask, Mask::Aliased);
		CGContext::set_allows_font_smoothing(c, smooth);
		CGContext::set_should_smooth_fonts(c, smooth);
		CGContext::set_allows_antialiasing(c, antialias);
		CGContext::set_should_antialias(c, antialias);
		CGContext::set_allows_font_subpixel_positioning(c, true);
		CGContext::set_should_subpixel_position_fonts(c, true);
		CGContext::set_allows_font_subpixel_quantization(c, false);
		CGContext::set_should_subpixel_quantize_fonts(c, false);
		CGContext::set_text_drawing_mode(c, CGTextDrawingMode::Fill);
		let thick_strength = if let Mask::Thickened(strength) = mask {
			// Smoothing dilates stems by the fill's brightness.
			CGContext::set_gray_fill_color(c, f64::from(strength) / 255.0, 1.0);
			Some(strength)
		} else {
			CGContext::set_rgb_fill_color(c, 0.0, 0.0, 0.0, 1.0);
			None
		};
		Some(Self { context, width, height, bpp, smooth, antialias, thick_strength })
	}

	/// Clears only the glyph's `rect.width × rect.height` top-left region,
	/// draws `glyph` into it, and crops the resulting ink.
	fn draw(
		&mut self,
		font: &CTFont,
		glyph: u16,
		bin: u8,
		rect: GlyphRect,
		mask: Mask,
	) -> GlyphBitmap {
		let is_color = matches!(mask, Mask::Color);
		let c = Some(&*self.context);
		let row_bytes = rect.width * self.bpp;
		let stride_bytes = CGBitmapContextGetBytesPerRow(c);
		let data = CGBitmapContextGetData(c).cast::<u8>();
		if data.is_null() || stride_bytes < row_bytes || rect.height > self.height {
			return GlyphBitmap { color: is_color, ..GlyphBitmap::default() };
		}
		let clear = clear_byte(mask);
		{
			// SAFETY: `self.context` owns a `stride_bytes * self.height`-byte
			// buffer and `rect.height <= self.height`; this short-lived mutable
			// borrow ends before any CoreGraphics or CoreText FFI call.
			let pixels = unsafe { slice::from_raw_parts_mut(data, stride_bytes * rect.height) };
			for y in 0..rect.height {
				let start = y * stride_bytes;
				pixels[start..start + row_bytes].fill(clear);
			}
		}
		let smooth = matches!(mask, Mask::Smoothed(_) | Mask::Thickened(_));
		if self.smooth != smooth {
			CGContext::set_allows_font_smoothing(c, smooth);
			CGContext::set_should_smooth_fonts(c, smooth);
			self.smooth = smooth;
		}
		let antialias = !matches!(mask, Mask::Aliased);
		if self.antialias != antialias {
			CGContext::set_allows_antialiasing(c, antialias);
			CGContext::set_should_antialias(c, antialias);
			self.antialias = antialias;
		}
		if let Mask::Thickened(strength) = mask
			&& self.thick_strength != Some(strength)
		{
			CGContext::set_gray_fill_color(c, f64::from(strength) / 255.0, 1.0);
			self.thick_strength = Some(strength);
		}
		CGContext::set_text_matrix(c, CGAffineTransform {
			a:  1.0,
			b:  0.0,
			c:  0.0,
			d:  1.0,
			tx: 0.0,
			ty: 0.0,
		});
		// CoreGraphics puts y=0 at the bottom of the bitmap, so memory rows
		// `0..rect.height` map to CG y in `[self.height - rect.height,
		// self.height]`.
		let y_shift = (self.height - rect.height) as f64;
		let origin = CGPoint::new(-rect.left + f64::from(bin) * 0.25, y_shift - rect.bottom);
		if is_color {
			CGContext::save_g_state(c);
		}
		// SAFETY: one glyph and one position, both live for the call; no Rust
		// slice into the context's backing buffer is alive during the draw.
		unsafe {
			font.draw_glyphs(NonNull::from(&glyph), NonNull::from(&origin), 1, &self.context);
		}
		if is_color {
			CGContext::restore_g_state(c);
		}
		let stride_bytes = CGBitmapContextGetBytesPerRow(c);
		let data = CGBitmapContextGetData(c).cast::<u8>();
		if data.is_null() || stride_bytes < row_bytes {
			return GlyphBitmap { color: is_color, ..GlyphBitmap::default() };
		}
		// SAFETY: `draw_glyphs` has returned and no FFI call occurs while
		// `pixels` is borrowed; `self.context` owns at least
		// `stride_bytes * rect.height` bytes.
		let pixels = unsafe { slice::from_raw_parts(data, stride_bytes * rect.height) };
		crop(pixels, stride_bytes, rect, mask)
	}
}

/// Per-thread scratch surfaces, one per CoreGraphics pixel format.
struct ScratchCache {
	bgrx:  Option<ScratchSurface>,
	bgra:  Option<ScratchSurface>,
	alpha: Option<ScratchSurface>,
}

impl ScratchCache {
	const fn new() -> Self {
		Self { bgrx: None, bgra: None, alpha: None }
	}

	fn surface(&mut self, width: usize, height: usize, mask: Mask) -> Option<&mut ScratchSurface> {
		let slot = match mask {
			Mask::Color => &mut self.bgra,
			Mask::Thickened(_) => &mut self.alpha,
			_ => &mut self.bgrx,
		};
		let needs_new = slot
			.as_ref()
			.is_none_or(|s| s.width < width || s.height < height);
		if needs_new {
			let old_w = slot.as_ref().map_or(SCRATCH_INIT, |s| s.width);
			let old_h = slot.as_ref().map_or(SCRATCH_INIT, |s| s.height);
			let w = width.max(old_w).next_power_of_two().min(SCRATCH_MAX);
			let h = height.max(old_h).next_power_of_two().min(SCRATCH_MAX);
			*slot = None;
			*slot = Some(ScratchSurface::new(w, h, mask)?);
		}
		slot.as_mut()
	}
}

thread_local! {
	static SCRATCH: RefCell<ScratchCache> = const { RefCell::new(ScratchCache::new()) };
}

/// Draws one glyph into a CoreGraphics bitmap and crops it to its ink.
fn raster_glyph(font: &CTFont, glyph: u16, bin: u8, skew: f32, mask: Mask) -> Option<GlyphBitmap> {
	let color = matches!(mask, Mask::Color);
	// SAFETY: `glyph` is a valid single-element buffer; a null rect array is
	// allowed.
	let bounds = unsafe {
		font.bounding_rects_for_glyphs(
			CTFontOrientation::Horizontal,
			NonNull::from(&glyph),
			ptr::null_mut(),
			1,
		)
	};
	if !(bounds.size.width > 0.0 && bounds.size.height > 0.0) {
		return Some(GlyphBitmap { color, ..GlyphBitmap::default() });
	}
	let (mut x0, mut x1) = (bounds.origin.x, bounds.origin.x + bounds.size.width);
	let (y0, y1) = (bounds.origin.y, bounds.origin.y + bounds.size.height);
	if skew != 0.0 {
		let skew = f64::from(skew);
		let (a, b) = (skew * y0, skew * y1);
		x0 += a.min(b).min(0.0);
		x1 += a.max(b).max(0.0);
	}
	let left = (x0 - PAD).floor();
	let right = (x1 + PAD + 1.0).ceil();
	let bottom = (y0 - PAD).floor();
	let top = (y1 + PAD).ceil();
	if right - left > MAX_EDGE || top - bottom > MAX_EDGE {
		return None;
	}
	let rect = GlyphRect {
		left,
		bottom,
		top,
		width: (right - left) as usize,
		height: (top - bottom) as usize,
	};
	if rect.width <= SCRATCH_MAX
		&& rect.height <= SCRATCH_MAX
		&& let Some(result) = SCRATCH.with(|cell| {
			let mut cache = cell.try_borrow_mut().ok()?;
			Some(
				cache
					.surface(rect.width, rect.height, mask)
					.map(|s| s.draw(font, glyph, bin, rect, mask)),
			)
		}) {
		return result;
	}
	let mut surface = ScratchSurface::new(rect.width, rect.height, mask)?;
	Some(surface.draw(font, glyph, bin, rect, mask))
}

/// Converts the pixels `mask` drew in the top-left `rect.width × rect.height`
/// of a bitmap with `stride_bytes` bytes per row to A8 coverage or (color
/// glyphs) RGBA and crops to the rows and columns with ink.
fn crop(pixels: &[u8], stride_bytes: usize, rect: GlyphRect, mask: Mask) -> GlyphBitmap {
	let color = matches!(mask, Mask::Color);
	let bpp = mask.bpp();
	let value = |x: usize, y: usize| mask.coverage(&pixels[y * stride_bytes + x * bpp..][..bpp]);
	let (mut x0, mut y0, mut x1, mut y1) = (rect.width, rect.height, 0, 0);
	for y in 0..rect.height {
		for x in 0..rect.width {
			if value(x, y) != 0 {
				x0 = x0.min(x);
				x1 = x1.max(x + 1);
				y0 = y0.min(y);
				y1 = y1.max(y + 1);
			}
		}
	}
	if x0 >= x1 {
		return GlyphBitmap { color, ..GlyphBitmap::default() };
	}
	let (w, h) = (x1 - x0, y1 - y0);
	let mut data = Vec::with_capacity(w * h * if color { 4 } else { 1 });
	for y in y0..y1 {
		for x in x0..x1 {
			if color {
				let p = &pixels[y * stride_bytes + x * 4..][..4];
				data.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
			} else {
				data.push(value(x, y));
			}
		}
	}
	GlyphBitmap {
		width: w as u32,
		height: h as u32,
		left: rect.left as i32 + x0 as i32,
		top: rect.top as i32 - y0 as i32,
		data,
		color,
	}
}

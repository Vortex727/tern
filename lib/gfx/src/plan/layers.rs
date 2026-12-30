//! Layers, caches, fragments and band rasters.

use smallvec::{SmallVec, smallvec};

use super::{
	effects::{Read, Seed},
	*,
};
use crate::canvas::{LAYER_ATLAS_GUTTER, LayerAtlas, LayerAtlasEntry};

/// Mixed into a seeded raster's backdrop key for the seed's item hash.
const SEED_ITEM: u64 = 0x5eed_0f6c_a55e_ed00;
/// Salted into sequential layer-atlas ids so atlas keys live in a distinct
/// key space from layer content hashes in [`Tex::Cache`].
const LAYER_ATLAS_SALT: u64 = 0xa71a_5ca1_e000_0001;
/// Largest width or height (texels) of a cached layer raster packed into a
/// shared [`LayerAtlas`].
const LAYER_ATLAS_MAX_SIDE: u32 = 256;
/// Preferred width and height (texels) of the first shared [`LayerAtlas`]
/// texture (4 MiB at RGBA8).
const LAYER_ATLAS_FIRST_DIM: u32 = 1024;
/// Preferred width and height (texels) of subsequent shared [`LayerAtlas`]
/// textures (16 MiB at RGBA8).
const LAYER_ATLAS_DIM: u32 = 2048;
/// Maximum number of concurrent [`LayerAtlas`] textures per canvas.
const MAX_LAYER_ATLASES: usize = 4;

/// Where a cached layer hit resolved.
#[derive(Copy, Clone)]
enum CacheHit {
	Standalone,
	Atlas { atlas: u64, origin: [u32; 2] },
}

/// Whether `m` (2D transform on `z = 0`) is a conformal affine transform
/// (translation, rotation, reflection, or uniform scale), where isotropic
/// shape edge coverage matches per-axis `comp_source_cov`.
fn uniform_2d_transform(m: &Mat4) -> bool {
	if m.x_axis.w != 0.0 || m.y_axis.w != 0.0 || (m.w_axis.w - 1.0).abs() > 1e-6 {
		return false;
	}
	let lx2 = m.x_axis.x * m.x_axis.x + m.x_axis.y * m.x_axis.y;
	let ly2 = m.y_axis.x * m.y_axis.x + m.y_axis.y * m.y_axis.y;
	let dot = m.x_axis.x * m.y_axis.x + m.x_axis.y * m.y_axis.y;
	let max_l2 = lx2.max(ly2);
	max_l2 > 0.0
		&& max_l2.is_finite()
		&& (lx2 - ly2).abs() <= 1e-4 * max_l2
		&& dot.abs() <= 1e-4 * max_l2
}

impl Canvas {
	/// Plans `layer`, the command before `cursor`, into `parent`; `top`
	/// when that is the root surface's walk (outside every layer).
	pub(super) fn plan_layer(
		&mut self,
		cx: &mut Cx<'_>,
		sh: &mut Access<'_>,
		cursor: &mut usize,
		parent: &mut Surf,
		layer: &Layer,
		top: bool,
	) {
		// The layer's px into the parent surface's (moved by its offset).
		let Vec2 { x: ox, y: oy } = parent.offset;
		let to_parent = Mat4::from_translation(Vec3::new(ox, oy, 0.0)) * layer.transform;
		if self.plan_fragment_layer(cx, sh, cursor, parent, layer, &to_parent) {
			self.replay.forget();
			return;
		}
		let at = *cursor - 1;
		// What the fragments inside show keys its raster (`layer_showing`):
		// a replay patches no raster key.
		let has_refs = !self.damage.hashes.refs_in(at).is_empty();
		if has_refs {
			self.replay.forget();
		}
		let max = sh.max_dim as f32;
		let visible = parent.visible();
		let backdrop = layer.backdrop_coverage();
		// One without a grid of its own that composites at unit scale snaps
		// onto the parent's texels: rastered at the parent's phase, only its
		// own fraction is snapped, not the parent's.
		let inherit = if layer.raster_offset.is_none()
			&& layer.raster_scale.is_none()
			&& axis_aligned(&to_parent).is_some_and(|(sx, sy, ..)| sx == 1.0 && sy == 1.0)
		{
			parent.phase
		} else {
			Vec2::ZERO
		};
		let Some(geom) =
			layer_geom(layer, &to_parent, &visible, (parent.scale, inherit), cx.scale, max)
		else {
			*cursor = self.damage.hashes.end[at];
			// A foreground graph can produce no visible ink while the
			// separate backdrop still paints (or senses) its own shape.
			let opacity = opacity_of(layer);
			if opacity > 0.0
				&& layer.vibrancy.is_none()
				&& let Some((shape, radii)) = backdrop
			{
				self.plan_backdrop(
					cx,
					sh,
					parent,
					layer,
					&to_parent,
					shape,
					radii,
					opacity,
					Read::Composite,
				);
			}
			return;
		};
		let LayerGeom {
			opacity, clears_transparent, margin, filter_target, scale, offset, need, ..
		} = geom;
		let glyph_scale = layer
			.raster_scale
			.filter(|s| s.is_finite() && *s > 0.0)
			.unwrap_or(parent.glyph_scale);
		// Texel edges sit at local `(n - f) / scale`; `need` is the texel rect
		// the parent can see.
		let Vec2 { x: fx, y: fy } = geom.phase();
		let origin_of = |r: [i64; 4]| geom.origin_of(r);
		// A producer-chosen raster translation already puts the texels on the
		// right grid, but for one a value slot moves since: its rows still
		// land on the parent's ([`snap_rows`]). Otherwise nudge 1:1
		// axis-aligned layers onto it.
		let m = if offset.is_some() && layer.slot.is_none() {
			to_parent
		} else if offset.is_some() {
			snap_rows(&to_parent, origin_of(need), scale, parent)
		} else {
			snap_transform(&to_parent, origin_of(need), scale, parent)
		};
		let fold = (scale, opacity);
		let unfiltered = layer.filters.iter().all(|f| identity_filter(f, scale));
		let origin = origin_of(need);
		let need_src =
			Rect::from_origin_size(origin, Size::new(need[2] as f32, need[3] as f32) / scale);
		// As with no filter, a folded group's colors blend into the parent
		// without rounding through an intermediate RGBA8 raster.
		let foldable_filters = layer.filters.is_empty()
			|| (unfiltered
				&& parent.can_inline_filtered(need_src + m.w_axis.truncate().truncate(), scale));
		if foldable_filters
			&& let Some(shift) = self.folded(cx, sh, parent, layer, &m, fold, at, FOLD_UNITS)
		{
			// Removing a filtered raster must keep its texel-rounded reach,
			// including any padding reserved for a subthreshold blur.
			let bounds = if layer.filters.is_empty() {
				&layer.bounds
			} else {
				&need_src
			};
			self.plan_folded(cx, sh, cursor, parent, layer, bounds, shift, opacity, glyph_scale);
			return;
		}
		// Rotated or skewed: drawn through its transform when it can be, so
		// its edges are antialiased along the transformed geometry instead of
		// resampled from a raster.
		if let Some(map) = self.affine_folded(cx, parent, layer, &to_parent, opacity, at) {
			self.plan_affine(cx, sh, cursor, parent, layer, map);
			return;
		}
		// Minified far below 1 texel per pixel: box-filter down so bilinear
		// compositing does not alias.
		let factor = minify_factor(scale, parent.scale, &m, &need_src);
		let frame = sh.frame;
		// A see-through layer's raster depends on its ancestors' content (the
		// backdrops inside read it), so it is never cached.
		let through = see_through(layer) && self.damage.hashes.backdrop_below[at];
		// Glass holding vibrant ink starts its raster with its own filtered
		// backdrop ([`Self::plan_seed`]), the face the ink reads. That raster
		// depends on what lies under it: it is keyed by the backdrop's result
		// too, and like a see-through layer's, its passes run among the
		// parent's (after the backdrop's).
		let seed: Option<Seed> = backdrop
			.filter(|_| {
				!layer.backdrop.is_empty()
					&& layer.filters.is_empty()
					&& self.damage.hashes.vibrant_below[at]
			})
			.and_then(|b| self.plan_seed(cx, sh, parent, layer, &m, b, opacity, scale));
		let inline = through || seed.is_some();
		// The layer's content hash is relative to its anchor: the raster is
		// keyed by it and the anchor's phase on the texel grid, and placed
		// by the texel the anchor falls in, so a layer moved by whole texels
		// (scrolled, or shifted by content above) keeps its raster. Phases
		// are told apart in steps ([`PHASES`]): such a move changes them by
		// rounding alone, at coordinates that are not whole fractions.
		let step = |v: f32| (v * PHASES).round();
		let anchor = crate::damage::anchor(layer);
		let at_texel = (anchor * scale + Vec2::new(fx, fy)).map(|v| step(v) / PHASES);
		let phase = at_texel.fract_gl();
		let grid = [at_texel.x.floor() as i64, at_texel.y.floor() as i64];
		// That texel's origin in local px, which cached items are relative to.
		let lift = Vec2::new(grid[0] as f32 / scale, grid[1] as f32 / scale);
		// What the fragments referenced inside show is part of the content:
		// a recording kept around a fragment that recorded anew still holds
		// the old one, while its references draw the newest.
		let content = if has_refs {
			self.damage.hashes.layer_showing(cx.scene, at, |id| {
				if cx.me == Some(id) {
					0
				} else {
					cx.frags.get(id).map_or(0, |p| p.generation)
				}
			})
		} else {
			self.damage.hashes.layer[at]
		};
		let content = seed
			.as_ref()
			.map_or(content, |s| mix(content, mix(s.key, SEED_ITEM)));
		let mut key = mix(content, hash_of(&(((scale, glyph_scale), [fx, fy].map(step)), phase)));
		if seed.is_some() {
			// Ink inside reads the face up to the raster's edges, so another
			// window onto the same layer is another raster.
			key = mix(key, hash_of(&shift(need, [-grid[0], -grid[1]]).map(|v| v as u64)));
		}
		let can_composite_atlas = !clears_transparent
			&& (layer.vibrancy.is_none() || backdrop.is_none())
			&& uniform_2d_transform(&m);
		let cache_hit = if !through && seed.as_ref().is_none_or(|s| s.complete) {
			let atlas_hit = can_composite_atlas
				.then(|| self.caches.layer_entries.get(&key))
				.flatten()
				.filter(|e| {
					(e.created < frame || e.ordered)
						&& e.scale == scale
						&& e.offset.map(step) == Vec2::from([fx, fy].map(step))
						// A producer-chosen grid is exact: two of them a step
						// apart (a raster held while moving and the one it
						// settles on) are told apart.
						&& (layer.raster_offset.is_none() || e.offset == Vec2::new(fx, fy))
						&& e.factor == factor
						&& e.complete
						&& contains(shift(e.rect, grid), need)
						&& parent.target != Tex::Cache(e.atlas)
						&& self.caches.layer_atlases.contains_key(&e.atlas)
				})
				.map(|e| CacheHit::Atlas { atlas: e.atlas, origin: e.origin });
			atlas_hit.or_else(|| {
				self
					.caches
					.cache
					.get(&key)
					.is_some_and(|e| {
						(e.created < frame || e.ordered)
							&& e.scale == scale
							&& e.offset.map(step) == Vec2::from([fx, fy].map(step))
							&& (layer.raster_offset.is_none() || e.offset == Vec2::new(fx, fy))
							&& e.factor == factor
							&& e.complete
							&& contains(shift(e.rect, grid), need)
					})
					.then_some(CacheHit::Standalone)
			})
		} else {
			None
		};
		let hit = cache_hit.is_some();
		// A group whose content changed in the plan before too (a list
		// scrolled by what it holds, text streaming in) would get a new
		// raster plan after plan and reuse none: it draws straight into the
		// parent, as a small one does, until a plan finds it as it was.
		// Only one whose raster would have been copied texel for texel
		// ([`on_texels`]), and within the texels it would have shown: with
		// and without a raster it then shows the same pixels.
		let restless = !hit
			&& self
				.bufs
				.prev_layers
				.get(&at)
				.is_some_and(|was| was.missed && was.content != content);
		// Glass over content that moves gets a new face every plan, under a
		// clip that moves another window onto it: only a raster the plan
		// before looked up too is worth keeping.
		let settled = seed.as_ref().is_none_or(|s| {
			s.complete
				&& unfiltered
				&& factor == 1.0
				&& self
					.bufs
					.prev_layers
					.get(&at)
					.is_some_and(|was| was.key == key)
		});
		self
			.bufs
			.layers
			.insert(at, LayerLookup { content, key, missed: !hit });
		if restless
			&& foldable_filters
			&& let Some(shift) = self.folded(cx, sh, parent, layer, &m, fold, at, usize::MAX)
			&& on_texels(need_src.origin(), shift, scale, parent)
		{
			self.plan_folded(cx, sh, cursor, parent, layer, &need_src, shift, opacity, glyph_scale);
			return;
		}
		// Where the layer's drawn items are read from: its cache entry, or
		// the planning scratch of its depth.
		let (out, atlas_origin, rect, [uw, uh], items_at, layer_complete, cached) =
			if let Some(cache_hit) = cache_hit {
				self.keep(sh, key);
				let found = match cache_hit {
					CacheHit::Standalone => {
						let e = &self.caches.cache[&key];
						(Tex::Cache(key), None, shift(e.rect, grid), e.ext, None, true, true)
					},
					CacheHit::Atlas { atlas, origin } => {
						let e = &self.caches.layer_entries[&key];
						(Tex::Cache(atlas), Some(origin), shift(e.rect, grid), e.ext, None, true, true)
					},
				};
				*cursor = self.damage.hashes.end[at];
				found
			} else {
				// A key already rendered or sampled this frame (the same content on
				// two layers) keeps its raster: replacing it would retarget every
				// planned reference to `Tex::Cache(key)`.
				let cacheable = !through
					&& settled
					&& self.caches.cache.get(&key).is_none_or(|e| e.used < frame)
					&& self
						.caches
						.layer_entries
						.get(&key)
						.is_none_or(|e| e.used < frame);
				// Cached rasters cover more than is visible so small pans and
				// scrolls keep hitting.
				let rect = if cacheable && !inline {
					expand(need, geom.full, max)
				} else {
					need
				};
				let (w, h) = (rect[2] as u32, rect[3] as u32);
				let origin = origin_of(rect);
				let rel = shift(rect, [-grid[0], -grid[1]]);
				// A see-through layer's passes run inside the parent's pass stream
				// (after the parent's content so far), so backdrops inside can read
				// the ancestors' content; a seeded one's, after its backdrop. Hold
				// before `insert_cache` so a seeded cache entry stays `ordered =
				// false`.
				let saved = inline.then(|| {
					self.surfaces.hold += 1;
					std::mem::take(&mut self.bufs.ops)
				});
				let direct = cacheable && unfiltered && factor == 1.0;
				let can_atlas = direct
					&& !inline
					&& !restless
					&& self.surfaces.hold == 0
					&& sh.pipes.passes().samples == 1
					&& can_composite_atlas
					&& !self.damage.hashes.backdrop_below[at]
					&& w > 0
					&& h > 0
					&& w <= LAYER_ATLAS_MAX_SIDE
					&& h <= LAYER_ATLAS_MAX_SIDE
					&& sh.max_dim >= LAYER_ATLAS_MAX_SIDE + 2 * LAYER_ATLAS_GUTTER;
				let (target, atlas_slot) = if can_atlas {
					if let Some((atlas_id, slot_origin)) = self.insert_atlas_cache(
						sh,
						cx.device,
						key,
						rel,
						scale,
						Vec2::new(fx, fy),
						factor,
						[w, h],
					) {
						(Tex::Cache(atlas_id), Some((atlas_id, slot_origin)))
					} else {
						self.insert_cache(sh, cx.device, key, rel, scale, Vec2::new(fx, fy), factor, [
							w, h,
						]);
						(Tex::Cache(key), None)
					}
				} else if direct {
					self.insert_cache(sh, cx.device, key, rel, scale, Vec2::new(fx, fy), factor, [w, h]);
					(Tex::Cache(key), None)
				} else {
					(Tex::Pool(self.acquire(sh, cx.device, w, h)), None)
				};
				// The surface plans relative to `base`, near its raster.
				let base = rebase(origin);
				let from_base = Mat4::from_translation(base.extend(0.0));
				let tile_origin = origin - base;
				let tile_bounds =
					Rect::from_origin_size(tile_origin, Size::new(w as f32, h as f32) / scale);
				let (surf_origin, surf_extent) = if let Some((_, [ox, oy])) = atlas_slot {
					(tile_origin - Vec2::new(ox as f32, oy as f32) / scale, self.dims_of(target))
				} else {
					(tile_origin, [w, h])
				};
				self.surfaces.chain.push(ChainSurf {
					target,
					origin: surf_origin,
					extent: surf_extent,
					scale,
					// As it composites (snapped): backdrops inside read where it
					// shows.
					to_parent: m * from_base,
					see_through: through,
					anchor: anchor - base,
				});
				let depth = self.surfaces.chain.len() - 1;
				if self.surfaces.items.len() <= depth {
					self.surfaces.items.resize_with(depth + 1, Vec::new);
				}
				self.surfaces.items[depth].clear();
				if self.surfaces.nested.len() <= depth {
					self.surfaces.nested.resize_with(depth + 1, Vec::new);
				}
				self.surfaces.nested[depth].clear();
				self.surfaces.read_mid.truncate(depth);
				self.surfaces.read_mid.resize(depth + 1, false);
				let missing = self.bufs.missing;
				let mut surf = self.new_surf(
					sh,
					target,
					surf_origin,
					surf_extent,
					scale,
					PremulRgba::default(),
					depth,
				);
				if atlas_slot.is_some() {
					// Keep every draw strictly inside the tile's texels so its
					// transparent gutter and neighboring tiles stay untouched.
					surf.bounds = tile_bounds;
					self.push_clip(&mut surf, tile_bounds, Radii::ZERO);
				}
				surf.glyph_scale = glyph_scale;
				surf.phase = Vec2::new(fx, fy);
				surf.through = through;
				surf.anchor = anchor - base;
				surf.offset = -base;
				// A graph's raster may extend past the layer's source bounds.
				// That extra area holds intermediate/output texels, not foreground
				// ink.
				if geom.graph_output.is_some()
					&& layer
						.clip
						.as_ref()
						.is_none_or(|(r, _)| !layer.bounds.contains_rect(r))
				{
					self.push_clip(&mut surf, layer.bounds - base, Radii::ZERO);
				}
				if let Some((r, radii)) = &layer.clip {
					self.push_clip(&mut surf, *r - base, *radii);
				}
				if let Some(shape) = &layer.shape {
					self.push_shape_clip(&mut surf, shape);
				}
				if let Some(seed) = &seed {
					let comp = Comp {
						m: Mat4::from_translation((-base).extend(0.0)),
						params: [1.0, 0.0, surf.packed_clip(), seed.comp.params[3]],
						..seed.comp
					};
					Self::place_seed(parent, seed, self.bufs.comps.len());
					self.push_comp(&mut surf, comp, Pipe::Comp(BlendMode::Normal), seed.tex);
					self.finish_item(sh, &mut surf, mix(seed.key, SEED_ITEM));
				}
				self.plan_cmds(cx, sh, cursor, &mut surf, false);
				self.flush_backdrops(cx, sh, &mut surf);
				// A culled or backdrop-only foreground would just clear its
				// raster to transparent. Some filters and compositing operators
				// can still use that transparent foreground to affect the parent.
				let empty = unfiltered && !clears_transparent && surf.segs.is_empty();
				if !empty {
					let ops_before = self.bufs.ops.len();
					self.emit(surf);
					if let Some((atlas_id, _)) = atlas_slot {
						let already_cleared = self
							.caches
							.layer_atlases
							.get_mut(&atlas_id)
							.is_some_and(|a| std::mem::replace(&mut a.cleared, true));
						if already_cleared {
							// Never clear an atlas that already holds earlier tiles:
							// its initial clear left every newly allocated slot and
							// its gutter transparent.
							let mut i = ops_before;
							while i < self.bufs.ops.len() {
								if let Op::Pass { target: pass_target, clear, draws, .. } =
									&mut self.bufs.ops[i]
									&& *pass_target == Tex::Cache(atlas_id)
								{
									*clear = None;
									if draws.is_empty() {
										self.bufs.ops.remove(i);
										continue;
									}
								}
								i += 1;
							}
						}
					}
				}
				self.surfaces.chain.pop();
				if let Some(saved) = saved {
					let mine = std::mem::replace(&mut self.bufs.ops, saved);
					if !mine.is_empty() {
						parent.segs.push(Seg::Ops(mine));
					}
					self.surfaces.hold -= 1;
				}
				if empty {
					if atlas_slot.is_some() {
						self.remove_atlas_entry(key, frame);
					} else if direct {
						if let Some(entry) = self.caches.cache.remove(&key) {
							self.give_back(entry.target, frame);
						}
					} else {
						self.release(target);
					}
					// Vibrant ink with nothing drawn shows nothing.
					if let Some((shape, radii)) =
						backdrop.filter(|_| seed.is_none() && layer.vibrancy.is_none())
					{
						let read = Read::Composite;
						self.plan_backdrop(cx, sh, parent, layer, &m, shape, radii, opacity, read);
					}
					return;
				}
				let mut ops = Vec::new();
				let filtered = if unfiltered {
					target
				} else {
					let space = DispSpace::identity(layer.bounds, origin);
					self.apply_filters(
						cx,
						sh,
						scale,
						target,
						[w, h],
						&layer.filters,
						false,
						&space,
						&[],
						&mut ops,
						!inline,
					)
				};
				if !inline && filtered != target {
					self.release(target);
				}
				let (small, ext) =
					self.minify(sh, cx.device, filtered, [w, h], factor, &mut ops, !inline);
				let out = if cacheable && atlas_slot.is_none() && small != Tex::Cache(key) {
					// The last pass writes the cache entry directly when it can.
					self.insert_cache(sh, cx.device, key, rel, scale, Vec2::new(fx, fy), factor, ext);
					if !retarget_last(&mut ops, small, Tex::Cache(key)) {
						ops.push(Op::Copy { src: small, dst: Tex::Cache(key), extent: ext });
					}
					if !inline {
						self.release(small);
					}
					Tex::Cache(key)
				} else {
					small
				};
				if inline {
					parent.segs.push(Seg::Ops(ops));
				} else {
					self.bufs.ops.extend(ops);
				}
				let complete = self.bufs.missing == missing;
				if cacheable {
					// Planned relative to `base`, cached relative to `lift`.
					let d = base - lift;
					if atlas_slot.is_some() {
						if let Some(e) = self
							.caches
							.layer_entries
							.get_mut(&key)
							.filter(|e| e.created == frame)
						{
							e.items.clear();
							e.items
								.extend(self.surfaces.items[depth].iter().map(|(b, h)| (*b + d, *h)));
							e.nested.clone_from(&self.surfaces.nested[depth]);
							// A raster missing glyphs is drawn again next frame, not
							// reused.
							e.complete = complete;
						}
					} else if let Some(e) = self
						.caches
						.cache
						.get_mut(&key)
						.filter(|e| e.created == frame)
					{
						e.items.clear();
						e.items
							.extend(self.surfaces.items[depth].iter().map(|(b, h)| (*b + d, *h)));
						e.nested.clone_from(&self.surfaces.nested[depth]);
						e.complete = complete;
					}
				}
				let cached = atlas_slot.is_some() || out == Tex::Cache(key);
				(out, atlas_slot.map(|(_, o)| o), rect, ext, Some(depth), complete, cached)
			};
		if cached && let Some(nested) = self.surfaces.nested.get_mut(parent.depth) {
			nested.push(key);
		}
		let origin = origin_of(rect);
		let src = Rect::from_origin_size(origin, Size::new(rect[2] as f32, rect[3] as f32) / scale);
		// The composite reads the raster relative to `base` too, so the GPU
		// never sees the layer's far coordinates.
		let base = rebase(origin);
		let near = Rect::from_origin_size(origin - base, src.size());
		let near_used = Rect { w: uw as f32 * factor / scale, h: uh as f32 * factor / scale, ..near };
		// Vibrant ink composites its pass over the backdrop instead of its
		// raster: where nothing is read, the raster as it is.
		let mut ink = None;
		let shown = match (layer.vibrancy, backdrop) {
			(Some(vibrancy), Some((shape, radii))) => {
				let step = factor / scale;
				let raster = (out, [uw, uh]);
				let (params, target, pass) =
					self.vibrant_pass(sh, cx.device, parent, &m, raster, origin, step, vibrancy);
				let late = inline && !hit;
				if late {
					// A batch waiting since before the raster runs before it, and
					// would run the pass with it.
					self.flush_backdrops(cx, sh, parent);
				}
				let read = Read::Vibrant { params, pass, late };
				if let Some(planned) =
					self.plan_backdrop(cx, sh, parent, layer, &m, shape, radii, opacity, read)
				{
					ink = Some(planned.key);
					target
				} else {
					self.release(target);
					out
				}
			},
			(None, Some((shape, radii))) if seed.is_none() => {
				let read = Read::Composite;
				self.plan_backdrop(cx, sh, parent, layer, &m, shape, radii, opacity, read);
				out
			},
			_ => out,
		};
		let (mask_kind, mask_geo, mask_base, mask_n) =
			self.push_mask(layer.mask.as_ref(), layer.bounds.origin() - base);
		let dims = self.dims_of(shown);
		let comp_at = self.bufs.comps.len();
		let quad = if clears_transparent {
			near
		} else {
			geom
				.graph_output
				.map_or(near, |region| (region - base).intersect(&near))
		};
		let comp_m = m * Mat4::from_translation(base.extend(0.0));
		let (comp_quad, comp_src, comp_uv, atlas_aligned) = if let Some([ox, oy]) = atlas_origin {
			let step = factor / scale;
			let atlas_src = Rect::new(
				near.x - ox as f32 * step,
				near.y - oy as f32 * step,
				dims[0] as f32 * step,
				dims[1] as f32 * step,
			);
			let shift = comp_m.w_axis.truncate().truncate();
			let aligned = layer.output_clip.is_none()
				&& !clears_transparent
				&& parent.single_sample
				&& (parent.scale - scale).abs() <= 1e-4 * scale
				&& comp_m == Mat4::from_translation(shift.extend(0.0))
				&& parent.near_pixel_aligned(quad + shift);
			let comp_quad = if aligned {
				quad
			} else {
				quad.outset(1.5 / scale)
			};
			(comp_quad, atlas_src, [1.0, 1.0], aligned)
		} else {
			(
				quad.outset(1.5 / scale),
				near_used,
				[uw as f32 / dims[0] as f32, uh as f32 / dims[1] as f32],
				false,
			)
		};
		let mut shape = if clears_transparent || (atlas_origin.is_some() && !atlas_aligned) {
			near
		} else {
			Rect::ZERO
		};
		let sr0 = if let Some(clip) = &layer.output_clip {
			let clip = self.composite_output_clip(clip, base, quad.outset(1.5 / scale), scale, NONE);
			let analytic = if clears_transparent || atlas_origin.is_some() {
				self.push_rrect_shape(near, Radii::ZERO)
			} else {
				NONE
			};
			shape.w = -1.0;
			[row_bits(analytic), row_bits(clip), 0.0, 0.0]
		} else {
			[0.0; 4]
		};
		let comp = Comp {
			m: comp_m,
			quad: comp_quad,
			src: comp_src,
			// Mask the entire texel footprint, not the geometric bounds:
			// fractional source edges already carry coverage in the parent.
			// Applying that edge coverage again leaves an unmasked fringe.
			shape,
			sr0,
			sr1: [0.0; 4],
			mask: mask_geo,
			params: [
				opacity,
				if layer.blend == BlendMode::DestinationIn {
					2.0
				} else {
					0.0
				},
				parent.packed_clip(),
				mask_kind,
			],
			extra: [comp_uv[0], comp_uv[1], mask_base, mask_n],
		};
		if layer.blend.needs_destination() {
			self.plan_blend(cx, sh, parent, comp, layer.blend, shown);
		} else {
			self.push_comp(parent, comp, Pipe::Comp(layer.blend), shown);
		}
		// The ink's pixels change with its backdrop.
		if let Some(read) = ink {
			let bounds = parent.pending;
			self.finish_item(sh, parent, mix(read, composite_params(layer, &sh.images)));
			parent.pending = bounds;
		}
		// A see-through (or seeded) layer's raster is produced among the
		// parent's segments, after any pending backdrop batch.
		if inline
			&& let Some(batch) = parent.batch.as_mut()
			&& let Some(bounds) = parent.pending
		{
			batch.late.push(bounds);
		}
		parent.pending = None;
		// The parent sees the layer's own items through the composite (so a
		// change inside damages and invalidates only around that item): each
		// spread by the filters and minification, clipped to the raster.
		// Filters can change the pixels without changing the raster extent
		// (brightness, shadow color/direction, ...). Include them here too,
		// not just in the raster cache key, so parents redraw those pixels.
		let placed = hash_of(&(((rect.map(|v| v as f32), anchor), [scale, fx, fy, factor]), m));
		let mut how = mix(placed, composite_look(layer, &sh.images));
		// When a deferred filter or custom paint inside this layer was skipped
		// while Direct3D 11 phase-2 warming runs, give its parent items a
		// frame-unique hash so the next frame's tile damage redraws them once
		// the shader finishes compiling.
		if !layer_complete {
			how = mix(how, frame);
		}
		let spread = margin + factor / scale;
		let clip = parent.clip_hash();
		if parent.depth >= self.surfaces.items.len() {
			return;
		}
		// A slotted layer composited at the top level: a replay patches its
		// opacity ([`Replay`]).
		let site = top && parent.depth == 0 && !inline && layer.slot.is_some();
		let graph_output = geom.graph_output;
		let first = self.surfaces.items[parent.depth].len();
		let inside = self.replay.hashes.len();
		// These effects can change transparent pixels. Track the full output
		// even when there are no child draw items.
		let affected = if clears_transparent {
			Some(src)
		} else if let Some(graph) = graph_output {
			(!graph.is_empty()).then(|| {
				graph
					.outset(factor / scale)
					.intersect(&src.outset(1.5 / scale))
			})
		} else {
			layer
				.filters
				.iter()
				.any(|f| matches!(f, Filter::ColorMatrix(rows) if rows[3][4] > 0.0))
				.then_some(src)
		}
		.filter(|r| !r.is_empty());
		if let Some(affected) = affected {
			let bounds = project_bounds(&m, &affected).unwrap_or(parent.bounds);
			self.surfaces.items[parent.depth].push((bounds, mix(key, mix(how, clip))));
		}
		// Planned items are relative to `base`; cached ones relative to the
		// texel its anchor fell in.
		let (items, child_items, delta) = match items_at {
			// The layer's chain depth is past its parent's.
			Some(depth) if depth > parent.depth => {
				let Ok([items, child]) = self.surfaces.items.get_disjoint_mut([parent.depth, depth])
				else {
					return;
				};
				(items, &*child, base)
			},
			Some(_) => return,
			None => match cache_hit {
				Some(CacheHit::Atlas { .. }) => match self.caches.layer_entries.get(&key) {
					Some(e) => (&mut self.surfaces.items[parent.depth], &e.items, lift),
					None => return,
				},
				_ => match self.caches.cache.get(&key) {
					Some(e) => (&mut self.surfaces.items[parent.depth], &e.items, lift),
					None => return,
				},
			},
		};
		for (b, h) in child_items.iter().filter(|_| graph_output.is_none()) {
			let local = (*b + delta).outset(spread);
			let local = filter_target
				.map_or(local, |target| local.union(&target))
				.intersect(&src);
			if local.is_empty() {
				continue;
			}
			let bounds = project_bounds(&m, &local).unwrap_or(parent.bounds);
			items.push((bounds, mix(mix(*h, how), clip)));
			if site {
				self.replay.hashes.push(*h);
			}
		}
		if let Some(slot) = layer.slot.filter(|_| site) {
			let end = self.surfaces.items[parent.depth].len();
			self.replay.sites.push(SlotSite {
				slot,
				cmd: at,
				comp: comp_at,
				transform: layer.transform,
				opacity,
				placed,
				clip,
				key: affected.map(|_| key),
				items: first..end,
				hashes: inside..self.replay.hashes.len(),
			});
		}
	}

	/// Moves a fresh target into the layer cache under `key` (returning any
	/// previous entry's target to the pool and removing any atlas-backed entry
	/// for `key`).
	pub(super) fn insert_cache(
		&mut self,
		sh: &Shared,
		device: &gpu::Device,
		key: u64,
		rect: [i64; 4],
		scale: f32,
		offset: Vec2,
		factor: f32,
		ext: [u32; 2],
	) {
		let target = self.take_target(sh, device, ext[0], ext[1]);
		let frame = sh.frame;
		let entry = CacheEntry {
			target,
			rect,
			scale,
			offset,
			factor,
			ext,
			created: frame,
			used: frame,
			ordered: self.surfaces.hold == 0,
			complete: true,
			items: Vec::new(),
			nested: Vec::new(),
			content: 0,
		};
		if let Some(old) = self.caches.layer_entries.remove(&key)
			&& let Some(a) = self.caches.layer_atlases.get_mut(&old.atlas)
		{
			a.release_entry(old.ext);
		}
		if let Some(old) = self.caches.cache.insert(key, entry) {
			self.give_back(old.target, frame);
		}
	}

	/// Packs a cached layer raster into a shared [`LayerAtlas`] (reusing an
	/// existing atlas with room that is not currently an active render target
	/// on the surface chain, else allocating a fresh atlas texture up to
	/// [`MAX_LAYER_ATLASES`]). Returns `(atlas_key, origin)` on success.
	pub(super) fn insert_atlas_cache(
		&mut self,
		sh: &Shared,
		device: &gpu::Device,
		key: u64,
		rect: [i64; 4],
		scale: f32,
		offset: Vec2,
		factor: f32,
		ext: [u32; 2],
	) -> Option<(u64, [u32; 2])> {
		let frame = sh.frame;
		let mut found = None;
		for &id in self.caches.layer_atlas_order.iter().rev() {
			if self
				.surfaces
				.chain
				.iter()
				.any(|s| s.target == Tex::Cache(id))
			{
				continue;
			}
			if let Some(atlas) = self.caches.layer_atlases.get_mut(&id)
				&& let Some(origin) = atlas.alloc(ext[0], ext[1])
			{
				atlas.add_entry(ext);
				atlas.used = frame;
				found = Some((id, origin));
				break;
			}
		}
		let (atlas_id, origin) = if let Some(hit) = found {
			hit
		} else {
			if self.caches.layer_atlases.len() >= MAX_LAYER_ATLASES {
				return None;
			}
			let preferred = if self.caches.layer_atlases.is_empty() {
				LAYER_ATLAS_FIRST_DIM
			} else {
				LAYER_ATLAS_DIM
			};
			let dim = preferred.min(sh.max_dim);
			let target = self.take_target(sh, device, dim, dim);
			let mut atlas = LayerAtlas::new(target, frame);
			let Some(origin) = atlas.alloc(ext[0], ext[1]) else {
				self.give_back(atlas.target, frame);
				return None;
			};
			atlas.add_entry(ext);
			let atlas_id = loop {
				let seq = self.caches.next_layer_atlas;
				self.caches.next_layer_atlas = seq.wrapping_add(1);
				let id = mix(LAYER_ATLAS_SALT, seq);
				if !self.caches.layer_atlases.contains_key(&id) && !self.caches.cache.contains_key(&id)
				{
					break id;
				}
			};
			self.caches.layer_atlases.insert(atlas_id, atlas);
			self.caches.layer_atlas_order.push(atlas_id);
			(atlas_id, origin)
		};
		let entry = LayerAtlasEntry {
			atlas: atlas_id,
			origin,
			rect,
			scale,
			offset,
			factor,
			ext,
			created: frame,
			used: frame,
			ordered: self.surfaces.hold == 0,
			complete: true,
			items: Vec::new(),
			nested: Vec::new(),
		};
		if let Some(old) = self.caches.cache.remove(&key) {
			self.give_back(old.target, frame);
		}
		if let Some(old) = self.caches.layer_entries.insert(key, entry)
			&& let Some(a) = self.caches.layer_atlases.get_mut(&old.atlas)
		{
			a.release_entry(old.ext);
		}
		Some((atlas_id, origin))
	}

	/// Removes a newly inserted atlas entry whose layer turned out to draw
	/// nothing, reclaiming a brand-new uncleared atlas back to the pool.
	fn remove_atlas_entry(&mut self, key: u64, frame: u64) {
		if let Some(entry) = self.caches.layer_entries.remove(&key) {
			let id = entry.atlas;
			let reclaim = self.caches.layer_atlases.get_mut(&id).is_some_and(|a| {
				a.release_entry(entry.ext);
				a.live == 0 && !a.cleared
			});
			if reclaim && let Some(a) = self.caches.layer_atlases.remove(&id) {
				self.caches.layer_atlas_order.retain(|&k| k != id);
				self.give_back(a.target, frame);
			}
		}
	}

	/// Marks the cache entry `key` and every entry its raster was drawn from
	/// used this frame, so a reused raster keeps its nested layers' rasters
	/// for when it is redrawn.
	pub(super) fn keep(&mut self, sh: &Shared, key: u64) {
		let frame = sh.frame;
		let mut stack: SmallVec<[u64; 8]> = smallvec![key];
		while let Some(k) = stack.pop() {
			if let Some(e) = self.caches.cache.get_mut(&k) {
				if e.used != frame {
					e.used = frame;
					stack.extend_from_slice(&e.nested);
				}
			} else if let Some(e) = self.caches.layer_entries.get_mut(&k)
				&& e.used != frame
			{
				e.used = frame;
				if let Some(a) = self.caches.layer_atlases.get_mut(&e.atlas) {
					a.used = frame;
				}
				stack.extend_from_slice(&e.nested);
			}
		}
	}

	/// Composites the canvas of `fragment` (planned before this canvas, with
	/// the newest version referenced this frame) with its local
	/// `[0, 0, size]` mapped onto `rect`, like a layer raster: snapped onto
	/// the surface's pixel grid when drawn 1:1, minified (and kept in the
	/// layer cache while the canvas is unchanged) when drawn smaller. The
	/// surface records one item per damage tile of the canvas, so while the
	/// reference stays put only the tiles the canvas redrew damage it. A
	/// reference that cannot show, to the canvas being planned or to one
	/// that drew nothing ([`Published::blank`]) draws nothing.
	/// `top` when the reference is in the root surface's walk (outside every
	/// layer): composited 1:1 there, a replay patches its items ([`Replay`]).
	pub(super) fn plan_fragment(
		&mut self,
		cx: &Cx<'_>,
		sh: &Shared,
		surf: &mut Surf,
		rect: Rect,
		fragment: &Fragment,
		top: bool,
	) {
		// Neither depends on what the canvas shows.
		if cx.me == Some(fragment.id) || !fragment_shows(&rect, &surf.visible()) {
			return;
		}
		let Some(f) = cx.frags.get(fragment.id).filter(|f| !f.blank) else {
			self.replay.forget();
			return;
		};
		let Size { w, h } = f.size;
		let (sx, sy) = (rect.w / w, rect.h / h);
		if f.scale <= 0.0 || !(sx.is_finite() && sy.is_finite() && sx != 0.0 && sy != 0.0) {
			self.replay.forget();
			return;
		}
		// The canvas holds a window of the fragment, `px` texels from `at`
		// (whole tiles: its texel grid is the fragment's).
		let (rs, px) = (f.scale, f.px);
		let origin = Vec2::from(f.at.map(|t| t as f32 / rs));
		let src = Rect::from_origin_size(origin, Size::new(px[0] as f32, px[1] as f32) / rs);
		let placed = Mat4::from_translation(rect.origin().extend(0.0))
			* Mat4::from_scale(Vec3::new(sx, sy, 1.0));
		let m = snap_transform(&placed, Vec2::splat(0.0), rs, surf);
		let factor = minify_factor(rs, surf.scale, &m, &src);
		let canvas = Tex::Fragment(fragment.id);
		let frame = sh.frame;
		let key = mix(mix(fragment.id.get(), f.generation), hash_of(&(factor, rs)));
		let (out, [uw, uh]) = if factor <= 1.0 {
			(canvas, px)
		} else if let Some(e) = self
			.caches
			.cache
			.get(&key)
			.filter(|e| (e.created < frame || e.ordered) && e.factor == factor)
		{
			let ext = e.ext;
			self.keep(sh, key);
			(Tex::Cache(key), ext)
		} else {
			let device = cx.device;
			let mut ops = Vec::new();
			let (small, ext) = self.minify(sh, device, canvas, px, factor, &mut ops, true);
			// A key already sampled this frame keeps its raster (see
			// `plan_layer`).
			let out = if self.caches.cache.get(&key).is_none_or(|e| e.used < frame) {
				let [x, y] = f.at.map(i64::from);
				let texels = [x, y, i64::from(px[0]), i64::from(px[1])];
				self.insert_cache(sh, device, key, texels, rs, Vec2::splat(0.0), factor, ext);
				if !retarget_last(&mut ops, small, Tex::Cache(key)) {
					ops.push(Op::Copy { src: small, dst: Tex::Cache(key), extent: ext });
				}
				self.release(small);
				Tex::Cache(key)
			} else {
				small
			};
			self.bufs.ops.extend(ops);
			(out, ext)
		};
		if out == Tex::Cache(key)
			&& let Some(nested) = self.surfaces.nested.get_mut(surf.depth)
		{
			nested.push(key);
		}
		// The canvas's frame target is a bucket holding `px`.
		let dims = if out == canvas {
			f.dims
		} else {
			self.dims_of(out)
		};
		let used = Rect::from_origin_size(
			origin,
			Size::new(uw as f32 * factor / rs, uh as f32 * factor / rs),
		);
		let comp = Comp {
			m,
			quad: src.outset(1.5 / rs),
			src: used,
			shape: Rect::ZERO,
			sr0: [0.0; 4],
			sr1: [0.0; 4],
			mask: [0.0; 4],
			params: [1.0, 0.0, surf.packed_clip(), 0.0],
			extra: [uw as f32 / dims[0] as f32, uh as f32 / dims[1] as f32, 0.0, 0.0],
		};
		self.push_raster(surf, comp, out);
		surf.pending = None;
		let direct = top && surf.depth == 0 && out == canvas;
		if !direct {
			self.replay.forget();
		}
		let Some(items) = self.surfaces.items.get_mut(surf.depth) else {
			return;
		};
		let first = items.len();
		let tiles = self.replay.tiles.len();
		// Where it lands relative to the surface's anchor, how it is sampled
		// and clipped: a change of any redraws the whole reference.
		let anchored = Mat4::from_translation((-surf.anchor).extend(0.0)) * m;
		let how = mix(hash_of(&(anchored, ((rs, factor), f.size))), surf.clip_hash());
		let tile = crate::damage::TILE;
		let nx = px[0].div_ceil(tile).max(1);
		let spread = factor / rs;
		// The canvas tiles a replay patches the items of ([`Replay`]).
		let used_tiles = &mut self.replay.tiles;
		if f.tiles.len() <= 4 {
			// A handful of axis-aligned rects cost less than a cache lookup.
			let layout = (tile as f32 / rs, spread, nx);
			for (i, &hash) in f.tiles.iter().enumerate() {
				if let Some(bounds) = project_fragment_tile(&m, origin, src, surf.bounds, layout, i) {
					items.push((bounds, mix(hash, how)));
					if direct {
						used_tiles.push(i as u32);
					}
				}
			}
		} else {
			for (i, bounds, hash) in self.damage.fragment_tiles.items(
				frame,
				&m,
				origin,
				src,
				surf.bounds,
				(rs, spread, nx),
				&f.tiles,
			) {
				items.push((bounds, mix(hash, how)));
				if direct {
					used_tiles.push(i as u32);
				}
			}
		}
		if direct {
			let end = self.surfaces.items[0].len();
			self.replay.uses.push(FragUse {
				id: fragment.id,
				items: first..end,
				tiles: tiles..self.replay.tiles.len(),
				how,
				seen: Composited::of(f),
			});
		}
	}

	/// Plans `layer` without a raster of its own when its only content is one
	/// fragment reference drawn 1:1 and its only effects are opacity, a mask
	/// and spatial filters confined to an area ([`crate::Spatial::area`]): the
	/// fragment's canvas composites straight into `parent` under the layer's
	/// mask outside the blurred band, and only the band gets a raster,
	/// filtered from the canvas with the blurs' reach on both sides and kept
	/// while the canvas tiles it reads are unchanged. So a change elsewhere
	/// in the fragment redraws its canvas tile and nothing more, and the
	/// parent records the canvas per damage tile as [`Self::plan_fragment`]
	/// does. False, with nothing planned, for any other layer, or a fragment
	/// drawn smaller than its canvas or not yet drawn. `to_parent` maps the
	/// layer's px into the parent's.
	pub(super) fn plan_fragment_layer(
		&mut self,
		cx: &Cx<'_>,
		sh: &Shared,
		cursor: &mut usize,
		parent: &mut Surf,
		layer: &Layer,
		to_parent: &Mat4,
	) -> bool {
		let at = *cursor - 1;
		let Some(&end) = self.damage.hashes.end.get(at) else {
			return false;
		};
		if end != at + 3 {
			return false;
		}
		let Some((scene, Cmd::Fragment { rect, fragment })) = cx.scene.get_command(at + 1) else {
			return false;
		};
		let fragment = scene.data.fragment(*fragment);
		let plain = layer.backdrop.is_empty()
			&& layer.shape.is_none()
			&& layer.clip.is_none()
			&& layer.output_clip.is_none()
			&& layer.blend == BlendMode::Normal
			&& layer.opacity.is_finite()
			&& layer.filters.iter().all(|f| f.area().is_some());
		if !plain || cx.me == Some(fragment.id) {
			return false;
		}
		let Some(f) = cx.frags.get(fragment.id) else {
			return false;
		};
		let (rs, px) = (f.scale, f.px);
		if rs <= 0.0 || (rect.w - f.size.w).abs() > 1e-3 || (rect.h - f.size.h).abs() > 1e-3 {
			return false;
		}
		// Canvas-local px: the layer's local px less the reference's origin;
		// the canvas holds its window from `origin`.
		let origin = Vec2::from(f.at.map(|t| t as f32 / rs));
		let src = Rect::from_origin_size(origin, Size::new(px[0] as f32, px[1] as f32) / rs);
		let placed = *to_parent * Mat4::from_translation(rect.origin().extend(0.0));
		let m = snap_transform(&placed, Vec2::splat(0.0), rs, parent);
		if minify_factor(rs, parent.scale, &m, &src) > 1.0 {
			return false;
		}
		*cursor = end;
		let opacity = layer.opacity.clamp(0.0, 1.0);
		let shown = project_bounds(&m, &src).is_some_and(|b| fragment_shows(&b, &parent.visible()));
		if opacity <= 0.0 || !shown {
			return true;
		}
		let to_canvas = |r: &Rect| *r - rect.origin();
		// Round both ends outward to whole texels so the filtered strip
		// and the canvas on either side meet on the texel grid.
		let band = layer
			.filters
			.iter()
			.filter_map(Filter::area)
			.map(|area| to_canvas(&area))
			.reduce(|a, b| a.union(&b))
			.map(|area| area.intersect(&src))
			.filter(|area| !area.is_empty())
			.map(|area| {
				let top = ((area.y * rs).floor() / rs).max(src.y);
				let bottom = ((area.bottom() * rs).ceil() / rs).min(src.bottom());
				Rect::new(src.x, top, src.w, bottom - top)
			});
		let (mask_kind, mask_geo, mask_base, mask_n) =
			self.push_mask(layer.mask.as_ref(), layer.bounds.origin() - rect.origin());
		let comp = |quad: Rect, src: Rect, extra: Vec2, clip: f32| Comp {
			m,
			quad,
			src,
			shape: Rect::ZERO,
			sr0: [0.0; 4],
			sr1: [0.0; 4],
			mask: mask_geo,
			params: [opacity, 0.0, clip, mask_kind],
			extra: [extra.x, extra.y, mask_base, mask_n],
		};
		// Pad only the outer edges for anti-aliasing, never a shared seam.
		let pad = 1.5 / rs;
		let outer = src.outset(pad);
		let strip = |top, bottom| Rect::new(outer.x, top, outer.w, bottom - top);
		let above = strip(outer.y, band.map_or_else(|| outer.bottom(), |b| b.y));
		let below = band
			.filter(|b| b.bottom() < src.bottom())
			.map(|b| strip(b.bottom(), outer.bottom()));
		let direct = [Some(above), below].into_iter().flatten();
		let canvas = Tex::Fragment(fragment.id);
		// The canvas's frame target is a bucket holding `px`.
		let ratio = Vec2::new(px[0] as f32 / f.dims[0] as f32, px[1] as f32 / f.dims[1] as f32);
		for quad in direct.clone() {
			let c = comp(quad, src, ratio, parent.packed_clip());
			self.push_raster(parent, c, canvas);
		}
		let banded = band.map(|band| {
			let b = self.band_raster(cx, sh, layer, rect, (fragment.id, f), band);
			let dims = self.dims_of(b.tex);
			let ext = [b.read.w * rs, b.read.h * rs];
			let quad = strip(band.y, below.map_or_else(|| outer.bottom(), |b| b.y));
			let extra = Vec2::new(ext[0] / dims[0] as f32, ext[1] / dims[1] as f32);
			let c = comp(quad, b.read, extra, parent.packed_clip());
			self.push_comp(parent, c, Pipe::Comp(BlendMode::Normal), b.tex);
			if b.tex == Tex::Cache(b.key)
				&& let Some(nested) = self.surfaces.nested.get_mut(parent.depth)
			{
				nested.push(b.key);
			}
			(band, b.shows)
		});
		parent.pending = None;
		let Some(items) = self.surfaces.items.get_mut(parent.depth) else {
			return true;
		};
		// As `plan_fragment`: one item per canvas tile outside the band, and the
		// band as one, each under where and how the whole composites.
		let anchored = Mat4::from_translation((-parent.anchor).extend(0.0)) * m;
		let how = mix(
			hash_of(&(anchored, (rs, f.size))),
			mix(composite_params(layer, &sh.images), parent.clip_hash()),
		);
		let tile = crate::damage::TILE;
		let nx = px[0].div_ceil(tile).max(1);
		let t = tile as f32 / rs;
		for quad in direct {
			let shown = quad.intersect(&src);
			let first = ((shown.y - origin.y) / t).floor() as usize * nx as usize;
			let end = ((shown.bottom() - origin.y) / t).ceil() as usize * nx as usize;
			for (i, hash) in f.tiles.iter().enumerate().take(end).skip(first) {
				let (tx, ty) = ((i as u32 % nx) as f32, (i as u32 / nx) as f32);
				let local = Rect::from_origin_size(origin + Vec2::new(tx, ty) * t, Size::new(t, t))
					.intersect(&shown);
				if !local.is_empty() {
					items.push((project_bounds(&m, &local).unwrap_or(parent.bounds), mix(*hash, how)));
				}
			}
		}
		if let Some((band, shows)) = banded {
			items.push((project_bounds(&m, &band).unwrap_or(parent.bounds), mix(shows, how)));
		}
		true
	}

	/// The raster of `band` (canvas-local px, on whole texels) of fragment
	/// `id`'s canvas `f`, referenced at `rect` in `layer`, put through the
	/// layer's filters: read from the canvas with the filters' reach around
	/// it. Cached under where it lies and the filters, it is reused while the
	/// canvas tiles it reads are unchanged and filtered again into the same
	/// target when they change, so a band refreshed every frame allocates
	/// nothing.
	pub(super) fn band_raster(
		&mut self,
		cx: &Cx<'_>,
		sh: &Shared,
		layer: &Layer,
		rect: &Rect,
		(id, f): (FragmentId, &Published),
		band: Rect,
	) -> BandRaster {
		let (rs, px) = (f.scale, f.px);
		let reach = filter_margin(&layer.filters);
		let texel = |v: f32, up: bool| {
			let t = v * rs;
			(if up { t.ceil() } else { t.floor() }) as i64
		};
		// Texels of the fragment's full raster, within the canvas's window
		// (`px` of them from `at`).
		let [ax, ay] = f.at.map(i64::from);
		let read = band.outset(reach);
		let x0 = texel(read.x, false).max(ax);
		let y0 = texel(read.y, false).max(ay);
		let x1 = texel(read.right(), true).min(ax + i64::from(px[0]));
		let y1 = texel(read.bottom(), true).min(ay + i64::from(px[1]));
		let ext = [(x1 - x0).max(1) as u32, (y1 - y0).max(1) as u32];
		let origin = Vec2::new(x0 as f32 / rs, y0 as f32 / rs);
		let read = Rect::from_origin_size(origin, Size::new(ext[0] as f32, ext[1] as f32) / rs);
		// The band's identity: the canvas, the texels it covers and the
		// filters; and what it shows: the canvas tiles it reads.
		let mut h = stencil_hash::hasher();
		h.write_u64(id.get());
		for v in [x0, y0, x1, y1] {
			h.write_i64(v);
		}
		h.write_u64(filters_hash(&layer.filters, &sh.images));
		[layer.bounds.x - rect.x, layer.bounds.y - rect.y, rs].feed(&mut h);
		let key = h.finish();
		let tile = i64::from(crate::damage::TILE);
		let nx = i64::from(px[0].div_ceil(crate::damage::TILE).max(1));
		let mut h = stencil_hash::hasher();
		for ty in (y0 - ay).div_euclid(tile)..=(y1 - 1 - ay).div_euclid(tile) {
			for tx in (x0 - ax).div_euclid(tile)..=(x1 - 1 - ax).div_euclid(tile) {
				let i = usize::try_from(ty * nx + tx).unwrap_or(usize::MAX);
				h.write_u64(f.tiles.get(i).copied().unwrap_or(0));
			}
		}
		// Never 0, which marks other rasters.
		let content = h.finish() | 1;
		let frame = sh.frame;
		let entry = self.caches.cache.get(&key);
		if entry.is_some_and(|e| {
			e.content == content && e.ext == ext && e.complete && (e.created < frame || e.ordered)
		}) {
			self.keep(sh, key);
			return BandRaster { tex: Tex::Cache(key), read, key, shows: content };
		}
		// A target this frame has not sampled yet takes the new pixels.
		let refill =
			entry.is_some_and(|e| e.used < frame && e.target.w >= ext[0] && e.target.h >= ext[1]);
		let device = cx.device;
		let mut ops = Vec::new();
		let map = layer.bounds - rect.origin();
		let mut space = DispSpace::identity(map, origin);
		// The first filter pass reads the band's texels straight from the
		// canvas (every filter here has an area and reads crops in place,
		// see `plan_fragment_layer`), so no copy of them is made first.
		space.src_at = Vec2::new((x0 - ax) as f32, (y0 - ay) as f32);
		let canvas = Tex::Fragment(id);
		let missing_before = self.bufs.missing;
		let mut filtered = self.apply_filters(
			cx,
			sh,
			rs,
			canvas,
			ext,
			&layer.filters,
			false,
			&space,
			&[],
			&mut ops,
			true,
		);
		let complete = self.bufs.missing == missing_before;
		if filtered == canvas {
			// No filter ran (masks not uploaded): the band is the canvas's
			// texels, copied out.
			let target = Tex::Pool(self.acquire(sh, device, ext[0], ext[1]));
			let mut surf = self.new_surf(
				sh,
				target,
				origin,
				ext,
				rs,
				PremulRgba::default(),
				self.surfaces.chain.len(),
			);
			let copy = Comp {
				m:      Mat4::IDENTITY,
				quad:   read,
				src:    Rect::new(ax as f32 / rs, ay as f32 / rs, px[0] as f32 / rs, px[1] as f32 / rs),
				shape:  Rect::ZERO,
				sr0:    [0.0; 4],
				sr1:    [0.0; 4],
				mask:   [0.0; 4],
				params: [1.0, 0.0, surf.packed_clip(), 0.0],
				extra:  [px[0] as f32 / f.dims[0] as f32, px[1] as f32 / f.dims[1] as f32, 0.0, 0.0],
			};
			self.push_comp(&mut surf, copy, Pipe::Comp(BlendMode::Normal), canvas);
			self.emit(surf);
			filtered = target;
		}
		let texels = [x0, y0, i64::from(ext[0]), i64::from(ext[1])];
		let ordered = self.surfaces.hold == 0;
		let cached = if refill {
			true
		} else if self.caches.cache.get(&key).is_none_or(|e| e.used < frame) {
			self.insert_cache(sh, device, key, texels, rs, Vec2::splat(0.0), 1.0, ext);
			true
		} else {
			false
		};
		let out = if cached {
			if !retarget_last(&mut ops, filtered, Tex::Cache(key)) {
				ops.push(Op::Copy { src: filtered, dst: Tex::Cache(key), extent: ext });
			}
			self.release(filtered);
			if let Some(e) = self.caches.cache.get_mut(&key) {
				e.rect = texels;
				e.ext = ext;
				e.created = frame;
				e.used = frame;
				e.ordered = ordered;
				e.complete = complete;
				e.content = content;
			}
			Tex::Cache(key)
		} else {
			filtered
		};
		self.bufs.ops.extend(ops);
		let shows = if complete {
			content
		} else {
			mix(content, frame) | 1
		};
		BandRaster { tex: out, read, key, shows }
	}

	/// Vibrant ink's pass ([`Read::Vibrant`]) over its raster `src` (`ext`
	/// texels, texel 0 at local px `origin`, `step` local px per texel),
	/// composited by `m` into `parent`: the index of its parameters in
	/// `bufs.fparams`, its target, and the pass (`aux` set once the backdrop's
	/// atlas is known, the parameters' backdrop placement once its slot is).
	fn vibrant_pass(
		&mut self,
		sh: &Shared,
		device: &gpu::Device,
		parent: &Surf,
		m: &Mat4,
		(src, ext): (Tex, [u32; 2]),
		origin: Vec2,
		step: f32,
		vibrancy: Vibrancy,
	) -> (usize, Tex, Op) {
		let target = Tex::Pool(self.acquire(sh, device, ext[0], ext[1]));
		// Parent device px of local px `p`; affine across the raster (a
		// projective `m` is followed at texel 0's neighbours).
		let dev = |p: Vec2| {
			let h = *m * p.extend(0.0).extend(1.0);
			(h.project().truncate() - parent.origin) * parent.scale
		};
		let c0 = origin + Vec2::splat(0.5 * step);
		let d0 = dev(c0);
		let dx = dev(c0 + Vec2::new(step, 0.0)) - d0;
		let dy = dev(c0 + Vec2::new(0.0, step)) - d0;
		let mut p = FParams::new(fmode::VIBRANT);
		p.v[0] = [dx.x, dx.y, dy.x, dy.y];
		p.v[1] = [d0.x, d0.y, 0.0, 0.0];
		p.v[4] = [vibrancy.bias(), 0.0, 0.0, 0.0];
		let index = self.bufs.fparams.len();
		let params = self.push_fparams(p);
		let pass = Op::Filter { target, extent: ext, params, src, aux: Tex::Dummy, kind: None };
		(index, target, pass)
	}

	/// A shader blend reads only the portion of the parent it can write.
	/// Its destination is a snapshot of the resolved target, while the
	/// source-over compositing still uses the parent's samples when MSAA is on.
	fn plan_blend(
		&mut self,
		cx: &Cx<'_>,
		sh: &Shared,
		parent: &mut Surf,
		mut comp: Comp,
		mode: BlendMode,
		src: Tex,
	) {
		let mut globals = self.bufs.globals[parent.globals as usize / SLOT as usize];
		// The parent's clip can extend past its bounds by its coverage ramp.
		let pad = if globals.edge > 0.0 {
			0.5 / globals.edge + 1.0
		} else {
			1.0
		};
		let bounds = project_bounds(&comp.m, &comp.quad)
			.unwrap_or(parent.bounds)
			.intersect(&parent.visible().outset(pad / parent.scale));
		let lo = ((bounds.origin() - parent.origin) * parent.scale).floor();
		let hi = ((bounds.max() - parent.origin) * parent.scale).ceil();
		let [w, h] = parent.extent;
		let x = lo.x.clamp(0.0, w as f32) as u32;
		let y = lo.y.clamp(0.0, h as f32) as u32;
		let w = (hi.x.clamp(0.0, w as f32) as u32).saturating_sub(x);
		let h = (hi.y.clamp(0.0, h as f32) as u32).saturating_sub(y);
		if bounds.is_empty() || w == 0 || h == 0 {
			return;
		}
		self.flush_backdrops(cx, sh, parent);
		// These operations don't overlap in time, so one bounded snapshot
		// buffer can serve any surface whose region fits.
		let scratch = self
			.surfaces
			.blend_scratch
			.filter(|&t| {
				let [tw, th] = self.dims_of(t);
				tw >= w && th >= h
			})
			.unwrap_or_else(|| {
				let t = Tex::Pool(self.acquire(sh, cx.device, w, h));
				self.surfaces.blend_scratch = Some(t);
				t
			});
		comp.params[0] *= parent.alpha;
		comp.params[1] = f32::from(mode as u8) + 4.0;
		let at = self.bufs.comps.len() as u32;
		self.bufs.comps.push(comp);
		globals.viewport = Vec2::new(x as f32, y as f32);
		let globals = self.push_globals(globals);
		let op = Op::Blend {
			target: parent.target,
			extent: parent.extent,
			globals,
			scratch,
			rect: [x, y, w, h],
			source: src,
			mode,
			comp: at,
		};
		parent.segs.push(Seg::Ops(vec![op]));
		parent.touch(bounds);
		parent.blended = true;
		parent.opaque_pixels = false;
		// This surface must also keep the blend in paint order when it is
		// see-through for backdrop filters.
		if parent.through
			&& let Some(read_mid) = self.surfaces.read_mid.get_mut(parent.depth)
		{
			*read_mid = true;
		}
	}

	/// The backdrop root's chain index and, per surface from it up to the top
	/// of the chain, the map from that surface's px to the top surface's px.
	pub(super) fn chain_maps(&self) -> (usize, Vec<Mat4>) {
		let n = self.surfaces.chain.len() - 1;
		let mut root = n;
		while root > 0 && self.surfaces.chain[root].see_through {
			root -= 1;
		}
		let mut maps = vec![Mat4::IDENTITY; n - root + 1];
		for i in (root..n).rev() {
			maps[i - root] = maps[i + 1 - root] * self.surfaces.chain[i + 1].to_parent.inverse();
		}
		(root, maps)
	}
}

#[cfg(all(test, native))]
mod tests {
	use std::f32::consts::FRAC_PI_4;

	use super::*;
	use crate::{GlyphImage, GlyphKey, GlyphSource, Gpu, Renderer};

	struct NoGlyphs;

	impl GlyphSource for NoGlyphs {
		fn rasterize(&mut self, _: GlyphKey) -> Option<GlyphImage> {
			None
		}
	}

	/// Appends a small cacheable layer (`> MOST_DRAWS` draws so neither
	/// `folded` nor `affine_folded` folds it) filled solidly with `color`
	/// across `bounds` and transformed by `transform`.
	fn push_cached_tile(scene: &mut Scene, bounds: Rect, transform: Mat4, color: Rgba) {
		let mut layer = Layer::new(bounds);
		layer.transform = transform;
		scene.push_layer(layer);
		scene.fill(bounds, Radii::ZERO, &Paint::Solid(color));
		// Extra interior fills keep the layer past `FOLD_UNITS` (8) and
		// `affine::MOST_DRAWS` (32) without changing its color.
		for i in 0..33 {
			let x = bounds.x + 2.0 + (i % 12) as f32 * 2.0;
			let y = bounds.y + 2.0 + (i / 12) as f32 * 2.0;
			scene.fill(Rect::new(x, y, 2.0, 2.0), Radii::ZERO, &Paint::Solid(color));
		}
		scene.pop_layer();
	}

	/// Reads RGBA8 pixel `(x, y)` from `Renderer::offscreen_texels` (BGRA8).
	const fn rgba_at(texels: &[u8], width: usize, x: usize, y: usize) -> [u8; 4] {
		let i = (y * width + x) * 4;
		[texels[i + 2], texels[i + 1], texels[i], texels[i + 3]]
	}

	#[test]
	fn layer_atlas_shelf_packing_respects_gutter_and_overflow() {
		let gpu = Gpu::new().unwrap();
		let renderer = Renderer::new(&gpu);
		let sh = &renderer.sh;
		let mut canvas = Canvas::new(&gpu.device);
		let target = canvas.take_target(sh, &gpu.device, 128, 128);
		let (aw, ah) = (target.w, target.h);
		let mut atlas = LayerAtlas::new(target, 1);

		assert_eq!(atlas.alloc(0, 16), None);
		assert_eq!(atlas.alloc(16, 0), None);

		let mut placed: Vec<([u32; 2], [u32; 2])> = Vec::new();
		let sizes = [[32, 32], [40, 28], [48, 24], [32, 48], [24, 24], [56, 56], [40, 40]];
		for [w, h] in sizes {
			if let Some(origin) = atlas.alloc(w, h) {
				placed.push((origin, [w, h]));
			}
		}
		assert!(placed.len() >= 4, "several tiles pack into one atlas: {placed:?}");
		// Second tile `[40, 28]` fits tightly on the first `h = 32` shelf.
		assert_eq!(placed[0].0, [LAYER_ATLAS_GUTTER, LAYER_ATLAS_GUTTER]);
		assert_eq!(placed[1].0[1], LAYER_ATLAS_GUTTER);
		assert_eq!(placed[1].0[0], LAYER_ATLAS_GUTTER + 32 + LAYER_ATLAS_GUTTER);

		// Keep allocating until the atlas overflows cleanly.
		let mut overflowed = false;
		for _ in 0..64 {
			if let Some(origin) = atlas.alloc(24, 24) {
				placed.push((origin, [24, 24]));
			} else {
				overflowed = true;
				break;
			}
		}
		assert!(overflowed, "bounded atlas eventually returns None");

		// Every tile stays inset from all borders and separated from every other
		// tile by at least `LAYER_ATLAS_GUTTER` transparent texels.
		for (i, &([x, y], [w, h])) in placed.iter().enumerate() {
			assert!(x >= LAYER_ATLAS_GUTTER && y >= LAYER_ATLAS_GUTTER);
			assert!(x + w + LAYER_ATLAS_GUTTER <= aw);
			assert!(y + h + LAYER_ATLAS_GUTTER <= ah);
			for &([ox, oy], [ow, oh]) in &placed[i + 1..] {
				let sep_x = x + w + LAYER_ATLAS_GUTTER <= ox || ox + ow + LAYER_ATLAS_GUTTER <= x;
				let sep_y = y + h + LAYER_ATLAS_GUTTER <= oy || oy + oh + LAYER_ATLAS_GUTTER <= y;
				assert!(sep_x || sep_y, "tiles {i} overlap or violate gutter");
			}
		}
	}

	#[test]
	fn layer_atlas_packs_subrect_uvs_batches_draws_and_never_clears_existing_tiles() {
		let gpu = Gpu::new().unwrap();
		let mut renderer = Renderer::new(&gpu);
		let red = Rgba::new(1.0, 0.0, 0.0, 1.0);
		let green = Rgba::new(0.0, 1.0, 0.0, 1.0);
		let blue = Rgba::new(0.0, 0.0, 1.0, 1.0);
		let yellow = Rgba::new(1.0, 1.0, 0.0, 1.0);
		let cyan = Rgba::new(0.0, 1.0, 1.0, 1.0);
		let tile = Rect::new(0.0, 0.0, 32.0, 32.0);
		let rot_tile = Rect::new(-16.0, -16.0, 32.0, 32.0);

		let build_scene = |dx: f32, with_fifth: bool| {
			let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			push_cached_tile(
				&mut scene,
				tile,
				Mat4::from_translation(Vec3::new(10.0 + dx, 10.0, 0.0)),
				red,
			);
			push_cached_tile(
				&mut scene,
				tile,
				Mat4::from_translation(Vec3::new(60.0 + dx, 10.0, 0.0)),
				green,
			);
			push_cached_tile(
				&mut scene,
				tile,
				Mat4::from_translation(Vec3::new(110.0 + dx, 10.0, 0.0)),
				blue,
			);
			push_cached_tile(
				&mut scene,
				rot_tile,
				Mat4::from_translation(Vec3::new(176.0 + dx, 26.0, 0.0))
					* Mat4::from_rotation_z(FRAC_PI_4),
				yellow,
			);
			if with_fifth {
				push_cached_tile(
					&mut scene,
					tile,
					Mat4::from_translation(Vec3::new(10.0 + dx, 60.0, 0.0)),
					cyan,
				);
			}
			scene
		};

		// Frame 1 (cold): all 4 layers pack into one shared atlas; only the first
		// pass targeting the atlas clears it.
		renderer.render_offscreen(
			&gpu,
			&build_scene(0.0, false),
			&mut NoGlyphs,
			256,
			128,
			1.0,
			Rgba::BLACK,
		);
		let texels1 = renderer.offscreen_texels(&gpu);
		assert_eq!(renderer.root.caches.layer_entries.len(), 4);
		assert_eq!(renderer.root.caches.layer_atlases.len(), 1);
		assert!(renderer.root.caches.cache.is_empty());
		assert!(renderer.root.memory().cache > 0);
		let (&atlas_id, atlas) = renderer.root.caches.layer_atlases.iter().next().unwrap();
		assert!(atlas.cleared);
		assert_eq!(atlas.live, 4);
		let atlas_passes: Vec<_> = renderer
			.root
			.bufs
			.ops
			.iter()
			.filter_map(|op| match op {
				Op::Pass { target, clear, .. } if *target == Tex::Cache(atlas_id) => {
					Some(clear.is_some())
				},
				_ => None,
			})
			.collect();
		assert_eq!(atlas_passes, vec![true, false, false, false]);
		assert_eq!(rgba_at(&texels1, 256, 26, 26), [255, 0, 0, 255]);
		assert_eq!(rgba_at(&texels1, 256, 76, 26), [0, 255, 0, 255]);
		assert_eq!(rgba_at(&texels1, 256, 126, 26), [0, 0, 255, 255]);
		assert_eq!(rgba_at(&texels1, 256, 176, 26), [255, 255, 0, 255]);
		assert_eq!(rgba_at(&texels1, 256, 50, 26), [0, 0, 0, 255]);

		// Frame 2 (warm, shifted): zero cache passes, pixel-aligned layers batch
		// into one instanced draw, and Comp::src carries exact atlas sub-rect
		// UVs.
		renderer.render_offscreen(
			&gpu,
			&build_scene(8.0, false),
			&mut NoGlyphs,
			256,
			128,
			1.0,
			Rgba::BLACK,
		);
		let texels2 = renderer.offscreen_texels(&gpu);
		let warm_cache_passes = renderer
			.root
			.bufs
			.ops
			.iter()
			.filter(|op| matches!(op, Op::Pass { target: Tex::Cache(_), .. }))
			.count();
		assert_eq!(warm_cache_passes, 0, "all 4 layers hit the atlas cache");
		let atlas_draws: Vec<_> = renderer
			.root
			.bufs
			.ops
			.iter()
			.filter_map(|op| match op {
				Op::Pass { target: Tex::Frame, draws, .. } => Some(draws.as_slice()),
				_ => None,
			})
			.flatten()
			.filter(|d| d.tex == Tex::Cache(atlas_id))
			.collect();
		assert!(
			atlas_draws.iter().any(|d| d.range.len() == 3),
			"the 3 aligned layers batch into one instanced draw: {atlas_draws:?}"
		);
		let dims = renderer.root.dims_of(Tex::Cache(atlas_id));
		for d in &atlas_draws {
			for idx in d.range.clone() {
				let c = &renderer.root.bufs.comps[idx as usize];
				assert_eq!([c.extra[0], c.extra[1]], [1.0, 1.0]);
				assert_eq!(c.src.w, dims[0] as f32);
				assert_eq!(c.src.h, dims[1] as f32);
				assert!(
					c.src.x <= -(LAYER_ATLAS_GUTTER as f32) || c.src.y <= -(LAYER_ATLAS_GUTTER as f32)
				);
			}
		}
		assert_eq!(rgba_at(&texels2, 256, 34, 26), [255, 0, 0, 255]);
		assert_eq!(rgba_at(&texels2, 256, 84, 26), [0, 255, 0, 255]);
		assert_eq!(rgba_at(&texels2, 256, 134, 26), [0, 0, 255, 255]);
		assert_eq!(rgba_at(&texels2, 256, 184, 26), [255, 255, 0, 255]);

		// Frame 3 (incremental addition): adding a 5th tile to the warm atlas
		// must use `clear: None` so the 4 earlier tiles remain intact.
		renderer.render_offscreen(
			&gpu,
			&build_scene(8.0, true),
			&mut NoGlyphs,
			256,
			128,
			1.0,
			Rgba::BLACK,
		);
		let texels3 = renderer.offscreen_texels(&gpu);
		assert_eq!(renderer.root.caches.layer_atlases.len(), 1);
		assert_eq!(renderer.root.caches.layer_entries.len(), 5);
		let added_passes: Vec<_> = renderer
			.root
			.bufs
			.ops
			.iter()
			.filter_map(|op| match op {
				Op::Pass { target, clear, .. } if *target == Tex::Cache(atlas_id) => {
					Some(clear.is_some())
				},
				_ => None,
			})
			.collect();
		assert_eq!(added_passes, vec![false], "new tile never clears an existing atlas");
		assert_eq!(rgba_at(&texels3, 256, 34, 26), [255, 0, 0, 255]);
		assert_eq!(rgba_at(&texels3, 256, 84, 26), [0, 255, 0, 255]);
		assert_eq!(rgba_at(&texels3, 256, 134, 26), [0, 0, 255, 255]);
		assert_eq!(rgba_at(&texels3, 256, 184, 26), [255, 255, 0, 255]);
		assert_eq!(rgba_at(&texels3, 256, 34, 76), [0, 255, 255, 255]);
	}

	#[test]
	fn layer_atlas_eviction_and_drop_rasters_reclaim_atlases_cleanly() {
		let gpu = Gpu::new().unwrap();
		let mut renderer = Renderer::new(&gpu);
		let red = Rgba::new(1.0, 0.0, 0.0, 1.0);
		let green = Rgba::new(0.0, 1.0, 0.0, 1.0);
		let tile = Rect::new(0.0, 0.0, 32.0, 32.0);

		let mut two = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		push_cached_tile(&mut two, tile, Mat4::from_translation(Vec3::new(8.0, 8.0, 0.0)), red);
		push_cached_tile(&mut two, tile, Mat4::from_translation(Vec3::new(56.0, 8.0, 0.0)), green);
		renderer.render_offscreen(&gpu, &two, &mut NoGlyphs, 128, 64, 1.0, Rgba::BLACK);
		assert_eq!(renderer.root.caches.layer_entries.len(), 2);
		assert_eq!(renderer.root.caches.layer_atlases.len(), 1);
		assert_eq!(
			renderer
				.root
				.caches
				.layer_atlases
				.values()
				.next()
				.unwrap()
				.live,
			2
		);

		// Dropping one layer evicts its entry and decrements live count.
		let mut one = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		push_cached_tile(&mut one, tile, Mat4::from_translation(Vec3::new(8.0, 8.0, 0.0)), red);
		renderer.render_offscreen(&gpu, &one, &mut NoGlyphs, 128, 64, 1.0, Rgba::BLACK);
		assert_eq!(renderer.root.caches.layer_entries.len(), 1);
		assert_eq!(renderer.root.caches.layer_atlases.len(), 1);
		assert_eq!(
			renderer
				.root
				.caches
				.layer_atlases
				.values()
				.next()
				.unwrap()
				.live,
			1
		);

		// Dropping the last layer evicts the atlas back to the pool.
		let empty = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		renderer.render_offscreen(&gpu, &empty, &mut NoGlyphs, 128, 64, 1.0, Rgba::BLACK);
		assert!(renderer.root.caches.layer_entries.is_empty());
		assert!(renderer.root.caches.layer_atlases.is_empty());
		assert!(renderer.root.caches.layer_atlas_order.is_empty());
		assert_eq!(renderer.root.memory().cache, 0);

		// Re-creating a cached layer reuses the pooled target with a fresh clear,
		// and `drop_rasters` reclaims everything cleanly.
		renderer.render_offscreen(&gpu, &one, &mut NoGlyphs, 128, 64, 1.0, Rgba::BLACK);
		let texels = renderer.offscreen_texels(&gpu);
		assert_eq!(renderer.root.caches.layer_atlases.len(), 1);
		assert_eq!(rgba_at(&texels, 128, 24, 24), [255, 0, 0, 255]);
		let frame = renderer.sh.frame;
		renderer.root.drop_rasters(frame);
		assert!(renderer.root.caches.layer_entries.is_empty());
		assert!(renderer.root.caches.layer_atlases.is_empty());
		assert!(renderer.root.caches.layer_atlas_order.is_empty());
		assert_eq!(renderer.root.memory().cache, 0);
	}

	#[test]
	fn layer_atlas_fragmentation_compaction_sizing_and_cap_fallback() {
		let gpu = Gpu::new().unwrap();
		let mut renderer = Renderer::new(&gpu);
		crate::renderer::shared_mut(&mut renderer.sh).frame = 1;
		let mut canvas = Canvas::new(&gpu.device);
		let now = web_time::Instant::now();

		// First atlas starts at 1024x1024 (bucketed), not 2048x2048.
		let (first_id, _) = canvas
			.insert_atlas_cache(
				&renderer.sh,
				&gpu.device,
				1,
				[0, 0, 200, 200],
				1.0,
				Vec2::ZERO,
				1.0,
				[200, 200],
			)
			.unwrap();
		let first = &canvas.caches.layer_atlases[&first_id];
		assert!(first.target.w <= 1025 && first.target.h <= 1025);
		assert_eq!(first.live, 1);
		assert_eq!(first.live_area, 200 * 200);
		assert_eq!(first.dead_area, 0);

		// Pack enough 200x200 tiles so `next_y >= target.h / 2` (> 512) while
		// still staying in the first atlas (5 per shelf, 3 shelves = 15 tiles).
		for key in 2..=15u64 {
			let (id, _) = canvas
				.insert_atlas_cache(
					&renderer.sh,
					&gpu.device,
					key,
					[0, 0, 200, 200],
					1.0,
					Vec2::ZERO,
					1.0,
					[200, 200],
				)
				.unwrap();
			assert_eq!(id, first_id);
		}
		let first = &canvas.caches.layer_atlases[&first_id];
		assert!(first.next_y >= first.target.h / 2);
		assert_eq!(first.live, 15);
		assert_eq!(first.live_area, 15 * 200 * 200);

		// Frame 2: only 3 tiles remain live (live_area = 120_000, < 25% of
		// 1024^2, dead_area = 480_000). `end_frame` must evict the fragmented
		// atlas and prune its orphaned entries so survivors repack on the next
		// frame.
		crate::renderer::shared_mut(&mut renderer.sh).frame = 2;
		for key in 1..=3u64 {
			canvas.keep(&renderer.sh, key);
		}
		canvas.end_frame(&renderer.sh, 2, now);
		assert!(
			canvas.caches.layer_atlases.is_empty(),
			"fragmented atlas must be evicted in end_frame"
		);
		assert!(
			canvas.caches.layer_entries.is_empty(),
			"orphaned entries from fragmented atlas must be pruned"
		);
		assert!(canvas.caches.layer_atlas_order.is_empty());

		// Frame 3: repacking the 3 surviving tiles puts them on the top shelf
		// (`next_y < target.h / 2`) in a fresh (reused) 1024x1024 atlas.
		crate::renderer::shared_mut(&mut renderer.sh).frame = 3;
		for key in 1..=3u64 {
			canvas
				.insert_atlas_cache(
					&renderer.sh,
					&gpu.device,
					key,
					[0, 0, 200, 200],
					1.0,
					Vec2::ZERO,
					1.0,
					[200, 200],
				)
				.unwrap();
		}
		assert_eq!(canvas.caches.layer_atlases.len(), 1);
		let repacked = canvas.caches.layer_atlases.values().next().unwrap();
		assert!(repacked.next_y < repacked.target.h / 2);
		assert_eq!(repacked.live, 3);
		assert_eq!(repacked.live_area, 3 * 200 * 200);
		assert_eq!(repacked.dead_area, 0);

		// Cap fallback: fill all MAX_LAYER_ATLASES atlases completely using
		// 256x256 tiles; subsequent atlases use LAYER_ATLAS_DIM (2048), and
		// once all 4 atlases are full, `insert_atlas_cache` returns `None` so
		// callers fall back to standalone `insert_cache`.
		let mut key = 100u64;
		let mut hit_cap = false;
		for _ in 0..512 {
			key += 1;
			if canvas
				.insert_atlas_cache(
					&renderer.sh,
					&gpu.device,
					key,
					[0, 0, 256, 256],
					1.0,
					Vec2::ZERO,
					1.0,
					[256, 256],
				)
				.is_none()
			{
				hit_cap = true;
				break;
			}
		}
		assert!(hit_cap, "atlas cap must eventually trigger fallback");
		assert_eq!(canvas.caches.layer_atlases.len(), MAX_LAYER_ATLASES);
		let second_id = canvas.caches.layer_atlas_order[1];
		let second = &canvas.caches.layer_atlases[&second_id];
		let expected_second = LAYER_ATLAS_DIM.min(renderer.sh.max_dim);
		assert!(
			second.target.w >= expected_second && second.target.h >= expected_second,
			"subsequent atlases use LAYER_ATLAS_DIM"
		);
		// Fallback standalone cache insertion works cleanly without growing
		// atlases.
		canvas.insert_cache(
			&renderer.sh,
			&gpu.device,
			key,
			[0, 0, 256, 256],
			1.0,
			Vec2::ZERO,
			1.0,
			[256, 256],
		);
		assert_eq!(canvas.caches.layer_atlases.len(), MAX_LAYER_ATLASES);
		assert!(canvas.caches.cache.contains_key(&key));
		assert!(!canvas.caches.layer_entries.contains_key(&key));
	}

	#[test]
	fn cache_and_layer_entries_enforce_single_map_ownership() {
		let gpu = Gpu::new().unwrap();
		let mut renderer = Renderer::new(&gpu);
		crate::renderer::shared_mut(&mut renderer.sh).frame = 1;
		let mut canvas = Canvas::new(&gpu.device);
		let key = 0xdead_beef_u64;

		// Start in standalone `cache`.
		canvas.insert_cache(&renderer.sh, &gpu.device, key, [0, 0, 64, 64], 1.0, Vec2::ZERO, 1.0, [
			64, 64,
		]);
		assert!(canvas.caches.cache.contains_key(&key));
		assert!(!canvas.caches.layer_entries.contains_key(&key));
		let pool_before = canvas.targets.pool.iter().flatten().count();

		// Promoting the same key into an atlas must evict the standalone entry
		// and return its GPU target to the pool.
		let (atlas_id, _) = canvas
			.insert_atlas_cache(
				&renderer.sh,
				&gpu.device,
				key,
				[0, 0, 48, 32],
				1.0,
				Vec2::ZERO,
				1.0,
				[48, 32],
			)
			.unwrap();
		assert!(!canvas.caches.cache.contains_key(&key));
		assert!(canvas.caches.layer_entries.contains_key(&key));
		assert_eq!(canvas.targets.pool.iter().flatten().count(), pool_before + 1);
		assert_eq!(canvas.caches.layer_atlases[&atlas_id].live, 1);
		assert_eq!(canvas.caches.layer_atlases[&atlas_id].live_area, 48 * 32);

		// Overwriting the same key in `layer_entries` with a different size
		// updates `live` and `live_area` cleanly.
		let (atlas_id2, _) = canvas
			.insert_atlas_cache(
				&renderer.sh,
				&gpu.device,
				key,
				[0, 0, 80, 40],
				1.0,
				Vec2::ZERO,
				1.0,
				[80, 40],
			)
			.unwrap();
		assert_eq!(atlas_id2, atlas_id);
		assert_eq!(canvas.caches.layer_atlases[&atlas_id].live, 1);
		assert_eq!(canvas.caches.layer_atlases[&atlas_id].live_area, 80 * 40);
		assert_eq!(canvas.caches.layer_atlases[&atlas_id].dead_area, 48 * 32);

		// Moving the same key back to standalone `cache` must remove it from
		// `layer_entries` and decrement the atlas's `live` and `live_area`.
		canvas.insert_cache(
			&renderer.sh,
			&gpu.device,
			key,
			[0, 0, 300, 300],
			1.0,
			Vec2::ZERO,
			1.0,
			[300, 300],
		);
		assert!(canvas.caches.cache.contains_key(&key));
		assert!(!canvas.caches.layer_entries.contains_key(&key));
		assert_eq!(canvas.caches.layer_atlases[&atlas_id].live, 0);
		assert_eq!(canvas.caches.layer_atlases[&atlas_id].live_area, 0);

		// `keep` marks standalone `key` and any nested atlas entry used without
		// touching evicted entries.
		let nested_key = 0xcafe_babe_u64;
		let (nested_atlas, _) = canvas
			.insert_atlas_cache(
				&renderer.sh,
				&gpu.device,
				nested_key,
				[0, 0, 32, 32],
				1.0,
				Vec2::ZERO,
				1.0,
				[32, 32],
			)
			.unwrap();
		canvas
			.caches
			.cache
			.get_mut(&key)
			.unwrap()
			.nested
			.push(nested_key);
		crate::renderer::shared_mut(&mut renderer.sh).frame = 2;
		canvas.keep(&renderer.sh, key);
		assert_eq!(canvas.caches.cache[&key].used, 2);
		assert_eq!(canvas.caches.layer_entries[&nested_key].used, 2);
		assert_eq!(canvas.caches.layer_atlases[&nested_atlas].used, 2);
	}

	#[test]
	fn uniform_2d_transform_preserves_scale_invariance_at_tiny_scales() {
		// Conformal tiny scales, rotations, and reflections are accepted.
		assert!(uniform_2d_transform(&Mat4::from_scale(Vec3::new(0.01, 0.01, 1.0))));
		assert!(uniform_2d_transform(&Mat4::from_scale(Vec3::new(-0.01, 0.01, 1.0))));
		assert!(uniform_2d_transform(
			&(Mat4::from_scale(Vec3::new(0.005, 0.005, 1.0)) * Mat4::from_rotation_z(FRAC_PI_4))
		));

		// Non-uniform tiny scales must be rejected.
		assert!(!uniform_2d_transform(&Mat4::from_scale(Vec3::new(0.01, 0.001, 1.0))));
		assert!(!uniform_2d_transform(&Mat4::from_scale(Vec3::new(0.01, 0.011, 1.0))));

		// Sheared tiny scales must be rejected.
		let sheared = Mat4::from_cols(
			Vec4::new(0.01, 0.0, 0.0, 0.0),
			Vec4::new(0.005, 0.01, 0.0, 0.0),
			Vec4::new(0.0, 0.0, 1.0, 0.0),
			Vec4::new(0.0, 0.0, 0.0, 1.0),
		);
		assert!(!uniform_2d_transform(&sheared));

		// Singular (zero), non-finite, and perspective transforms are rejected.
		assert!(!uniform_2d_transform(&Mat4::from_scale(Vec3::new(0.0, 0.0, 1.0))));
		assert!(!uniform_2d_transform(&Mat4::from_scale(Vec3::new(
			f32::INFINITY,
			f32::INFINITY,
			1.0
		))));
		assert!(!uniform_2d_transform(&Mat4::from_scale(Vec3::new(f32::NAN, f32::NAN, 1.0))));
		let mut persp = Mat4::IDENTITY;
		persp.x_axis.w = 0.001;
		assert!(!uniform_2d_transform(&persp));
	}
}

//! Reuse one pair of intermediate targets per output. Each pass only writes
//! the requested rectangle plus the filter footprint of subsequent passes.
use super::Scanout;
use crate::material::Placement;
use meniscus_core::theme::{BlurCapability, Preferences, SurfaceTag};
use smithay::reexports::wayland_server::{
	Resource, backend::ObjectId, protocol::wl_surface::WlSurface,
};
use std::hash::{Hash, Hasher};
use wgpu::*;

const OPTICS_SLOT_BYTES: usize = 256;
const OPTICS_SLOTS: usize = 64;

pub(super) struct Pyramid {
	start: RenderPipeline,
	down: RenderPipeline,
	up: RenderPipeline,
	finish: RenderPipeline,
	finish_layout: BindGroupLayout,
	sampler: Sampler,
	optics: Buffer,
	scratch: Option<Scratch>,
}
struct Scratch {
	extent: [u32; 2],
	views: [TextureView; 3],
	sources: [BindGroup; 3],
	finish: BindGroup,
}
impl Pyramid {
	fn new(device: &Device, output: &Texture) -> Self {
		let shader = device.create_shader_module(include_wgsl!("kawase.wgsl"));
		let pipeline = |entry, format: TextureFormat, layout: Option<&PipelineLayout>| {
			device.create_render_pipeline(&RenderPipelineDescriptor {
				label: Some("Meniscus backdrop"),
				layout,
				vertex: VertexState {
					module: &shader,
					entry_point: Some("vertex"),
					compilation_options: Default::default(),
					buffers: &[],
				},
				fragment: Some(FragmentState {
					module: &shader,
					entry_point: Some(entry),
					compilation_options: Default::default(),
					targets: &[Some(ColorTargetState {
						format,
						blend: (entry == "finish")
							.then_some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
						write_mask: ColorWrites::ALL,
					})],
				}),
				primitive: Default::default(),
				multisample: Default::default(),
				depth_stencil: None,
				multiview_mask: None,
				cache: None,
			})
		};
		let finish_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
			label: Some("Backdrop finish layout"),
			entries: &[
				BindGroupLayoutEntry {
					binding: 0,
					visibility: ShaderStages::FRAGMENT,
					ty: BindingType::Texture {
						sample_type: TextureSampleType::Float { filterable: true },
						view_dimension: TextureViewDimension::D2,
						multisampled: false,
					},
					count: None,
				},
				BindGroupLayoutEntry {
					binding: 1,
					visibility: ShaderStages::FRAGMENT,
					ty: BindingType::Sampler(SamplerBindingType::Filtering),
					count: None,
				},
				BindGroupLayoutEntry {
					binding: 2,
					visibility: ShaderStages::FRAGMENT,
					ty: BindingType::Buffer {
						ty: BufferBindingType::Uniform,
						has_dynamic_offset: true,
						min_binding_size: std::num::NonZeroU64::new(48),
					},
					count: None,
				},
			],
		});
		let finish_pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
			label: Some("Backdrop finish pipeline layout"),
			bind_group_layouts: &[Some(&finish_layout)],
			immediate_size: 0,
		});
		let intermediate = TextureFormat::Rgba16Float;
		let start = pipeline("start", intermediate, None);
		let down = pipeline("down", intermediate, None);
		let up = pipeline("up", intermediate, None);
		let finish = pipeline("finish", output.format(), Some(&finish_pipeline_layout));
		let sampler = device.create_sampler(&SamplerDescriptor {
			mag_filter: FilterMode::Linear,
			min_filter: FilterMode::Linear,
			..Default::default()
		});
		let optics = device.create_buffer(&BufferDescriptor {
			label: Some("Meniscus optics ring"),
			size: (OPTICS_SLOT_BYTES * OPTICS_SLOTS) as u64,
			usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		Self {
			start,
			down,
			up,
			finish,
			finish_layout,
			sampler,
			optics,
			scratch: None,
		}
	}
	fn bind(&self, device: &Device, pipeline: &RenderPipeline, view: &TextureView) -> BindGroup {
		device.create_bind_group(&BindGroupDescriptor {
			label: Some("Backdrop input"),
			layout: &pipeline.get_bind_group_layout(0),
			entries: &[
				BindGroupEntry {
					binding: 0,
					resource: BindingResource::TextureView(view),
				},
				BindGroupEntry {
					binding: 1,
					resource: BindingResource::Sampler(&self.sampler),
				},
			],
		})
	}
	fn allocate(&self, device: &Device, output: &Texture, extent: [u32; 2]) -> Scratch {
		let intermediate = TextureFormat::Rgba16Float;
		let sampler = &self.sampler;
		let level = |divisor| {
			device
				.create_texture(&TextureDescriptor {
					label: Some("Meniscus backdrop level"),
					size: Extent3d {
						width: extent[0].div_ceil(divisor),
						height: extent[1].div_ceil(divisor),
						depth_or_array_layers: 1,
					},
					mip_level_count: 1,
					sample_count: 1,
					dimension: TextureDimension::D2,
					format: intermediate,
					usage: TextureUsages::TEXTURE_BINDING | TextureUsages::RENDER_ATTACHMENT,
					texture_binding_view_dimension: None,
					view_formats: &[],
				})
				.create_view(&Default::default())
		};
		let views = [output.create_view(&Default::default()), level(2), level(4)];
		let bind = |pipeline, index: usize| self.bind(device, pipeline, &views[index]);
		let sources = [bind(&self.start, 0), bind(&self.down, 1), bind(&self.up, 2)];
		// One finish bind group backed by a 64-slot dynamic-offset optics
		// buffer so all regions in a cluster draw in a single render pass
		// with their own isolated uniforms.
		let finish = device.create_bind_group(&BindGroupDescriptor {
			label: Some("Backdrop finish"),
			layout: &self.finish_layout,
			entries: &[
				BindGroupEntry {
					binding: 0,
					resource: BindingResource::TextureView(&views[1]),
				},
				BindGroupEntry {
					binding: 1,
					resource: BindingResource::Sampler(sampler),
				},
				BindGroupEntry {
					binding: 2,
					resource: BindingResource::Buffer(BufferBinding {
						buffer: &self.optics,
						offset: 0,
						size: std::num::NonZeroU64::new(48),
					}),
				},
			],
		});
		Scratch {
			extent,
			views,
			sources,
			finish,
		}
	}
}

/// Intersect a placement's finish clip with output-pixel damage clips.
/// Returns `None` when no clip touches the placement rect.
fn intersect_clip(
	clip: Option<[i32; 4]>,
	rect: [i32; 4],
	clips: &[super::region::Region],
) -> Vec<[i32; 4]> {
	let base: [i32; 4] = clip.unwrap_or(rect);
	clips
		.iter()
		.filter_map(|d| {
			let left = base[0].max(d.x as i32);
			let top = base[1].max(d.y as i32);
			let right = base[2].min(d.right as i32);
			let bottom = base[3].min(d.bottom as i32);
			(right > left && bottom > top).then_some([left, top, right, bottom])
		})
		.collect()
}

// Keep the half and quarter grids aligned with the output, even at the far
// edge of an odd-sized display. Grow in buckets to absorb small resizes.
fn span(start: u32, end: u32, limit: u32, previous: u32, pad: u32) -> (u32, u32) {
	let first = start.saturating_sub(pad) & !3;
	let needed = (end + pad).min(limit) - first;
	let extent = (needed.next_multiple_of(128) + limit % 4)
		.min(limit)
		.max(previous);
	(first.min(limit - extent), extent)
}

fn bytes([w, h]: [u32; 2]) -> u64 {
	[2, 4]
		.into_iter()
		.map(|d| u64::from(w.div_ceil(d)) * u64::from(h.div_ceil(d)) * 8)
		.sum()
}

fn surface_optics(tag: SurfaceTag, prefs: Preferences) -> (f32, f32) {
	if prefs.high_contrast {
		return (0.0, 0.0);
	}
	match tag.effective(prefs) {
		SurfaceTag::Glass => (18.0, 0.28),
		SurfaceTag::Frost | SurfaceTag::DarkFrost => (6.0, 0.12),
		SurfaceTag::None | SurfaceTag::Paper => (0.0, 0.0),
	}
}

#[derive(Clone, Copy)]
struct FxOverride {
	optics: Option<(f32, f32)>,
	absorption: f32,
	rim_opacity: f32,
}

fn optics_params(
	tag: SurfaceTag,
	[l, t, r, b]: [i32; 4],
	scale: f64,
	prefs: Preferences,
	cursor_light: Option<(f64, f64)>,
	radius: f32,
	override_fx: Option<FxOverride>,
) -> [f32; 12] {
	let (default_refraction, default_fringe) = surface_optics(tag, prefs);
	let (refraction_px, chromatic_fringe, absorption, rim_opacity) = match override_fx {
		Some(fx) if tag.effective(prefs).wants_blur() => {
			let (refr, fringe) = fx.optics.unwrap_or((default_refraction, default_fringe));
			(refr, fringe, fx.absorption, fx.rim_opacity)
		}
		_ => (default_refraction, default_fringe, 0.0, 0.0),
	};
	let scale_f = scale as f32;
	let width = r.saturating_sub(l) as f32;
	let height = b.saturating_sub(t) as f32;
	let radius = (radius * scale_f).min(width.min(height) * 0.5);
	let (lx, ly, active) = match cursor_light {
		Some((x, y)) => ((x * scale) as f32, (y * scale) as f32, 1.0),
		None => (0.0, 0.0, 0.0),
	};
	[
		l as f32,
		t as f32,
		r as f32,
		b as f32,
		refraction_px * scale_f,
		chromatic_fringe,
		radius,
		absorption,
		lx,
		ly,
		active,
		rim_opacity,
	]
}

// The outermost channel in finish() adds one quarter of the fringe
// factor to the refracted offset. Extend every source pass in output
// pixels before rounding to its grid. Never expand the final write.
fn filter_padding(glass: bool, params: &[f32; 12]) -> [u32; 4] {
	let shift = (params[4] * (1.0 + params[5] * 0.25)).ceil() as u32;
	let half = 6 + shift;
	if glass {
		[half, 0, 0, 0]
	} else {
		[20 + shift, 16 + shift, half, 0]
	}
}

/// Maximum blur halo, in output pixels, past a panel rect.
///
/// Derived from the pads `filter_padding` actually produces for every
/// surface tag and blur depth at `scale`, so callers that restore or
/// repaint around a previous panel bounds cover the full footprint.
/// The rect size does not affect the pads, so a fixed probe rect is used.
pub(super) fn max_blur_halo_margin(scale: f64) -> u32 {
	let prefs = Preferences {
		compositor_blur: BlurCapability::Supported,
		..Default::default()
	};
	[
		SurfaceTag::Glass,
		SurfaceTag::Frost,
		SurfaceTag::DarkFrost,
		SurfaceTag::None,
		SurfaceTag::Paper,
	]
	.into_iter()
	.flat_map(|tag| [true, false].into_iter().map(move |glass| (tag, glass)))
	.map(|(tag, glass)| {
		let params = optics_params(tag, [0, 0, 100, 100], scale, prefs, None, 12.0, None);
		*filter_padding(glass, &params).iter().max().unwrap_or(&0)
	})
	.max()
	.unwrap_or(0)
}

fn optics_bytes(values: [f32; 12]) -> [u8; 48] {
	let mut out = [0u8; 48];
	for (chunk, value) in out.as_chunks_mut::<4>().0.iter_mut().zip(values) {
		chunk.copy_from_slice(&value.to_le_bytes());
	}
	out
}

/// Hash the filter parameters so the cache can key on them without comparing
/// floating point directly.
fn params_hash(params: [f32; 12]) -> u64 {
	let mut hasher = std::collections::hash_map::DefaultHasher::new();
	for value in params {
		value.to_le_bytes().hash(&mut hasher);
	}
	hasher.finish()
}

/// Key for one cached backdrop region. Every field that changes the
/// rendered result or its painter order is part of the key, so a hit
/// only skips a pass whose output is already in the retained frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BackdropCacheKey {
	region_id: u32,
	z_order: i32,
	rect: [i32; 4],
	clip: Option<[i32; 4]>,
	glass: bool,
	pads: [u32; 4],
	scale_bits: u64,
	params_hash: u64,
}

impl BackdropCacheKey {
	#[expect(
		clippy::too_many_arguments,
		reason = "One argument per key field keeps call sites explicit."
	)]
	fn new(
		region_id: u32,
		z_order: i32,
		rect: [i32; 4],
		clip: Option<[i32; 4]>,
		glass: bool,
		pads: [u32; 4],
		scale: f64,
		params_hash: u64,
	) -> Self {
		Self {
			region_id,
			z_order,
			rect,
			clip,
			glass,
			pads,
			scale_bits: scale.to_bits(),
			params_hash,
		}
	}
}

/// Group items into consecutive runs sharing the same blur depth. Runs
/// never regroup across a depth change, so painter's order matches the
/// input (sorted z_order) strictly.
fn blur_runs<T>(items: Vec<(bool, T)>) -> Vec<(bool, Vec<T>)> {
	let mut runs: Vec<(bool, Vec<T>)> = Vec::new();
	for (glass, item) in items {
		match runs.last_mut() {
			Some((last_glass, members)) if *last_glass == glass => members.push(item),
			_ => runs.push((glass, vec![item])),
		}
	}
	runs
}

/// Small cache keyed by surface and `BackdropCacheKey`. Current callers
/// still pass `retained = false`, so the skip path is inactive: no
/// caller yet proves damage, `z_order` and clip coverage for the
/// retained tile. The cache is therefore only populated, never used
/// to skip a pass, until a caller proves that coverage. The cache is
/// cleared on output resize, preference or lock changes and on any
/// damage that overlaps a region's filter margin. Entries are kept in
/// least-recently-used order and the total is bounded, so moving or
/// re-clipping regions cannot grow it unboundedly.
#[derive(Default)]
pub(super) struct BackdropCache {
	entries: Vec<(ObjectId, BackdropCacheKey)>,
}

const MAX_BACKDROP_CACHE_ENTRIES: usize = 64;

impl BackdropCache {
	fn has(&mut self, surface: ObjectId, key: BackdropCacheKey) -> bool {
		if let Some(pos) = self
			.entries
			.iter()
			.position(|(id, entry)| *id == surface && *entry == key)
		{
			let entry = self.entries.remove(pos);
			self.entries.push(entry);
			true
		} else {
			false
		}
	}

	fn store(&mut self, surface: ObjectId, key: BackdropCacheKey) {
		if let Some(pos) = self
			.entries
			.iter()
			.position(|(id, entry)| *id == surface && *entry == key)
		{
			let entry = self.entries.remove(pos);
			self.entries.push(entry);
			return;
		}
		self.entries.push((surface, key));
		while self.entries.len() > MAX_BACKDROP_CACHE_ENTRIES {
			let _ = self.entries.remove(0);
		}
	}

	/// Drop the cached entry matching `key` exactly, including clip,
	/// region_id and z_order, so unrelated clips of the same rect stay.
	fn drop_entry(&mut self, surface: ObjectId, key: BackdropCacheKey) {
		self.entries
			.retain(|(id, entry)| !(*id == surface && *entry == key));
	}

	/// Drop every cached entry for `region_id` on `surface`.
	#[cfg_attr(
		not(test),
		expect(
			dead_code,
			reason = "Reserved for region-removal invalidation; exercised by tests."
		)
	)]
	fn invalidate_region(&mut self, surface: ObjectId, region_id: u32) {
		self.entries
			.retain(|(id, entry)| !(*id == surface && entry.region_id == region_id));
	}

	/// Clear every cached backdrop, e.g. on output resize, preference or lock
	/// change.
	fn clear(&mut self) {
		self.entries.clear();
	}
}

impl Scanout {
	pub(super) fn backdrop(
		&mut self,
		encoder: &mut CommandEncoder,
		surface: &WlSurface,
		blit: crate::scale::Blit,
		scale: f64,
		tiled: bool,
		context: (
			bool,
			Option<&[super::region::Region]>,
			Option<&[super::region::Region]>,
		),
	) {
		self.backdrop_filtered(encoder, surface, blit, (scale, tiled), context, |_| true);
	}

	pub(super) fn backdrop_filtered(
		&mut self,
		encoder: &mut CommandEncoder,
		surface: &WlSurface,
		blit: crate::scale::Blit,
		(scale, tiled): (f64, bool),
		context: (
			bool,
			Option<&[super::region::Region]>,
			Option<&[super::region::Region]>,
		),
		keep: impl Fn(&Placement) -> bool,
	) {
		let placements: Vec<Placement> =
			crate::material::regions(surface, blit, scale, self.preferences)
				.into_iter()
				.filter(|placement| keep(placement))
				.collect();
		if placements.is_empty() {
			return;
		}
		self.draw_backdrop(encoder, &placements, Some(surface), scale, tiled, context);
	}

	/// Paint every pending region bottom-to-top.
	///
	/// Regions sharing a blur depth (half-res only for glass, half plus
	/// quarter-res for frost) and overlapping filter footprints share one
	/// Kawase pyramid: `start`/`down`/`up` run once over the cluster's
	/// union footprint, then each region gets its own scissored `finish`
	/// with its own optics. Distinct depths keep distinct results, and
	/// footprints that do not overlap form separate clusters, so empty
	/// gaps between sparse regions are never blurred. Only consecutive
	/// runs of the same blur depth are batched, so painter's order
	/// matches the sorted z_order strictly.
	fn draw_backdrop(
		&mut self,
		encoder: &mut CommandEncoder,
		placements: &[Placement],
		surface: Option<&WlSurface>,
		scale: f64,
		tiled: bool,
		context: (
			bool,
			Option<&[super::region::Region]>,
			Option<&[super::region::Region]>,
		),
	) {
		let (retained, damage, clips) = context;
		let size = self.image.size();
		let pyramid = self
			.pyramid
			.get_or_insert_with(|| Pyramid::new(&self.device, &self.image));
		#[derive(Clone, Copy)]
		struct Prepared {
			index: usize,
			rect: [i32; 4],
			/// Optional clip rectangle in output pixels, already
			/// intersected with `rect` by the resolver.
			clip: Option<[i32; 4]>,
			l: u32,
			t: u32,
			r: u32,
			b: u32,
			glass: bool,
			params: [f32; 12],
			pads: [u32; 4],
			hash: u64,
			region_id: u32,
			z_order: i32,
		}
		let mut prepared: Vec<Prepared> = Vec::new();
		for (index, placement) in placements.iter().enumerate() {
			let [l, t, r, b] = placement.rect.map(|edge| edge.max(0) as u32);
			let (r, b) = (r.min(size.width), b.min(size.height));
			if l >= r || t >= b {
				continue;
			}
			let glass = placement.tag == SurfaceTag::Glass || placement.blur_half_only;
			let params = optics_params(
				if placement.optics {
					placement.tag
				} else {
					SurfaceTag::None
				},
				placement.rect,
				scale,
				self.preferences,
				self.cursor_light,
				placement.radius,
				Some(FxOverride {
					optics: placement.optics_override,
					absorption: placement.absorption,
					rim_opacity: placement.rim_opacity,
				}),
			);
			let pads = filter_padding(glass, &params);
			let hash = params_hash(params);
			// Already intersected with the rect by the resolver
			// (`resolve_managed`). When the caller only repainted part of
			// the panel, intersect with those clips so the blur never
			// re-blends over content that was not redrawn.
			let clip_list: Vec<Option<[i32; 4]>> = match clips {
				Some(clips) => intersect_clip(placement.clip_rect, placement.rect, clips)
					.into_iter()
					.map(Some)
					.collect(),
				_ => vec![placement.clip_rect],
			};
			if clip_list.is_empty() {
				continue;
			}
			// `retained` stays false for every current caller: no caller
			// yet proves the retained tile still holds this backdrop
			// (damage/z_order/clip changes are not fully covered), so
			// never enable it until that invariant is established.
			// Damage invalidation and the retained check are per clip:
			// disjoint clips have independent cache entries.
			for clip in clip_list {
				if let Some(surface) = &surface
					&& damage.is_some_and(|d| {
						let [cl, ct, cr, cb] =
							clip.unwrap_or([l as i32, t as i32, r as i32, b as i32]);
						let footprint = super::region::Region {
							x: (cl.max(0) as u32).saturating_sub(pads[0]),
							y: (ct.max(0) as u32).saturating_sub(pads[0]),
							right: (cr.max(0) as u32).saturating_add(pads[0]),
							bottom: (cb.max(0) as u32).saturating_add(pads[0]),
						};
						d.iter().any(|rect| footprint.intersects(*rect))
					}) {
					self.backdrop_cache.drop_entry(
						surface.id(),
						BackdropCacheKey::new(
							placement.region_id,
							placement.z_order,
							placement.rect,
							clip,
							glass,
							pads,
							scale,
							hash,
						),
					);
				}
				if retained
					&& surface.is_some_and(|surface| {
						self.backdrop_cache.has(
							surface.id(),
							BackdropCacheKey::new(
								placement.region_id,
								placement.z_order,
								placement.rect,
								clip,
								glass,
								pads,
								scale,
								hash,
							),
						)
					}) {
					continue;
				}
				prepared.push(Prepared {
					index,
					rect: placement.rect,
					clip,
					l,
					t,
					r,
					b,
					glass,
					params,
					pads,
					hash,
					region_id: placement.region_id,
					z_order: placement.z_order,
				});
			}
		}
		if prepared.is_empty() {
			return;
		}
		let mut blur_passes: usize = 0;
		let mut optics_cursor: usize = 0;
		let region_count = prepared.len();
		let groups = blur_runs(
			prepared
				.into_iter()
				.map(|item| (item.glass, item))
				.collect(),
		);
		for (glass, members) in groups {
			let mut clusters: Vec<Vec<Prepared>> = Vec::new();
			for member in members {
				let mut placed = false;
				for cluster in clusters.iter_mut() {
					let overlaps = cluster.iter().any(|other| {
						member.l.saturating_sub(member.pads[0])
							< other.r.saturating_add(other.pads[0])
							&& other.l.saturating_sub(other.pads[0])
								< member.r.saturating_add(member.pads[0])
							&& member.t.saturating_sub(member.pads[0])
								< other.b.saturating_add(other.pads[0])
							&& other.t.saturating_sub(other.pads[0])
								< member.b.saturating_add(member.pads[0])
					});
					if overlaps {
						cluster.push(member);
						placed = true;
						break;
					}
				}
				if !placed {
					clusters.push(vec![member]);
				}
			}
			for cluster in clusters {
				let l = cluster.iter().map(|m| m.l).min().unwrap_or(0);
				let t = cluster.iter().map(|m| m.t).min().unwrap_or(0);
				let r = cluster.iter().map(|m| m.r).max().unwrap_or(0);
				let b = cluster.iter().map(|m| m.b).max().unwrap_or(0);
				let pad = cluster.iter().map(|m| m.pads[0]).max().unwrap_or(0);
				let old = pyramid.scratch.as_ref().map_or([0; 2], |s| s.extent);
				let (ox, w) = span(l, r, size.width, old[0], pad);
				let (oy, h) = span(t, b, size.height, old[1], pad);
				if old != [w, h] {
					pyramid.scratch = Some(pyramid.allocate(&self.device, &self.image, [w, h]));
					if self.stats {
						eprintln!("KMS blur_scratch_bytes={}", bytes([w, h]));
					}
				}
				let Some(scratch) = &pyramid.scratch else {
					return;
				};
				let start = if tiled && let Some(lower) = &mut self.lower {
					&*lower.source.get_or_insert_with(|| {
						let view = lower.texture.create_view(&Default::default());
						pyramid.bind(&self.device, &pyramid.start, &view)
					})
				} else {
					&scratch.sources[0]
				};
				let origin = (ox / 4) | ((oy / 4) << 16);
				for (i, target) in [1, 2, 1].into_iter().enumerate() {
					if glass && i != 0 {
						continue;
					}
					let div = 1 << target;
					let (mut x, mut y, mut right, mut bottom) = (u32::MAX, u32::MAX, 0, 0);
					for member in &cluster {
						let p = member.pads[i];
						x = x.min(member.l.saturating_sub(p) / div);
						y = y.min(member.t.saturating_sub(p) / div);
						right = right.max((member.r + p).min(size.width).div_ceil(div));
						bottom = bottom.max((member.b + p).min(size.height).div_ceil(div));
					}
					let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
						color_attachments: &[Some(RenderPassColorAttachment {
							view: &scratch.views[target],
							depth_slice: None,
							resolve_target: None,
							ops: Operations {
								load: LoadOp::Load,
								store: StoreOp::Store,
							},
						})],
						..Default::default()
					});
					pass.set_pipeline(match i {
						0 => &pyramid.start,
						1 => &pyramid.down,
						_ => &pyramid.up,
					});
					pass.set_bind_group(0, if i == 0 { start } else { &scratch.sources[i] }, &[]);
					let (dx, dy) = (ox / div, oy / div);
					pass.set_scissor_rect(x - dx, y - dy, right - x, bottom - y);
					pass.draw(0..3, origin..origin + 1);
					blur_passes += 1;
				}

				if let Some(wl_surface) = surface {
					let coarsest = if glass { 1 } else { 2 };
					let (fw, fh) = (w as f32, h as f32);
					if fw > 0.0 && fh > 0.0 {
						for member in &cluster {
							if member.region_id == u32::MAX {
								continue;
							}
							let u0 = (member.l.saturating_sub(ox) as f32 / fw).clamp(0.0, 1.0);
							let v0 = (member.t.saturating_sub(oy) as f32 / fh).clamp(0.0, 1.0);
							let u1 = (member.r.saturating_sub(ox) as f32 / fw).clamp(0.0, 1.0);
							let v1 = (member.b.saturating_sub(oy) as f32 / fh).clamp(0.0, 1.0);
							if u1 > u0 && v1 > v0 {
								self.tone_sampler.encode_region(
									(&self.device, &self.queue),
									encoder,
									&scratch.views[coarsest],
									[u0, v0, u1, v1],
									(wl_surface.clone(), member.region_id),
								);
							}
						}
					}
				}

				let mut ordered = cluster;
				ordered.sort_by_key(|m| m.index);
				for chunk in ordered.chunks(OPTICS_SLOTS) {
					if optics_cursor + chunk.len() > OPTICS_SLOTS {
						// Do not wrap and overwrite optics slots already referenced
						// by earlier draws in this unsubmitted encoder.
						break;
					}
					let base_slot = optics_cursor;
					optics_cursor += chunk.len();
					let mut packed = vec![0u8; chunk.len() * OPTICS_SLOT_BYTES];
					for (slot, member) in chunk.iter().enumerate() {
						let bytes = optics_bytes(member.params);
						let start = slot * OPTICS_SLOT_BYTES;
						packed[start..start + bytes.len()].copy_from_slice(&bytes);
					}
					self.queue.write_buffer(
						&pyramid.optics,
						(base_slot * OPTICS_SLOT_BYTES) as u64,
						&packed,
					);
					let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
						color_attachments: &[Some(RenderPassColorAttachment {
							view: &scratch.views[0],
							depth_slice: None,
							resolve_target: None,
							ops: Operations {
								load: LoadOp::Load,
								store: StoreOp::Store,
							},
						})],
						..Default::default()
					});
					pass.set_pipeline(&pyramid.finish);
					for (slot, member) in chunk.iter().enumerate() {
						pass.set_bind_group(
							0,
							&scratch.finish,
							&[((base_slot + slot) * OPTICS_SLOT_BYTES) as u32],
						);
						let clip = member.clip.unwrap_or([
							member.l as i32,
							member.t as i32,
							member.r as i32,
							member.b as i32,
						]);
						let Some([cx, cy, cw, ch]) = clamp_clip_rect(clip, size.width, size.height)
						else {
							continue;
						};
						pass.set_scissor_rect(cx, cy, cw, ch);
						pass.draw(0..3, origin..origin + 1);
					}
					blur_passes += 1;
					if let Some(surface) = &surface {
						for member in chunk {
							self.backdrop_cache.store(
								surface.id(),
								BackdropCacheKey::new(
									member.region_id,
									member.z_order,
									member.rect,
									member.clip,
									member.glass,
									member.pads,
									scale,
									member.hash,
								),
							);
						}
					}
				}
			}
		}
		if self.stats {
			eprintln!("KMS blur_passes={blur_passes} regions={region_count}");
		}
	}
	pub fn release_blur(&mut self) {
		if let Some(pyramid) = &mut self.pyramid
			&& pyramid.scratch.take().is_some()
			&& self.stats
		{
			eprintln!("KMS blur_scratch_bytes=0");
		}
		self.backdrop_cache.clear();
	}
	pub fn set_preferences(&mut self, prefs: Preferences) {
		if prefs.power_saver || prefs.reduced_transparency {
			self.release_blur();
		}
		self.preferences = prefs;
	}
	pub fn set_cursor_light(&mut self, light: Option<(f64, f64)>) {
		self.cursor_light = light;
	}
}

#[test]
fn test_kawase_intersect_clip_clamps_to_damage_and_misses_outside() {
	use super::region::Region;
	let clip = [10, 10, 110, 60];
	let clips = [Region {
		x: 50,
		y: 20,
		right: 200,
		bottom: 200,
	}];
	assert_eq!(
		intersect_clip(Some(clip), clip, &clips),
		vec![[50, 20, 110, 60]]
	);
	let outside = [Region {
		x: 200,
		y: 200,
		right: 300,
		bottom: 300,
	}];
	assert!(intersect_clip(Some(clip), clip, &outside).is_empty());
	assert_eq!(intersect_clip(None, clip, &clips), vec![[50, 20, 110, 60]]);
}

#[test]
fn test_kawase_span_preserves_filter_grid_and_padding() {
	for pad in [6, 20, 31, 39, 45] {
		for limit in [1, 127, 128, 129, 130, 131, 799, 1280, 3841] {
			let mut previous = 0;
			for start in 0..limit {
				let end = (start + 37).min(limit);
				let (origin, extent) = span(start, end, limit, previous, pad);
				assert_eq!(origin % 4, 0);
				assert!(origin <= start.saturating_sub(pad));
				assert!(origin + extent >= (end + pad).min(limit));
				assert!(origin + extent <= limit);
				assert!(extent >= previous);
				previous = extent;
			}
		}
	}
	assert_eq!(span(267, 400, 1280, 0, 20), (244, 256));
	assert_eq!(span(10, 50, 800, 0, 20), (0, 128));
	assert_eq!(bytes([256, 128]), 81920);
}

#[test]
fn test_kawase_filter_padding_includes_outer_channel() {
	let params = |tag| {
		optics_params(
			tag,
			[0, 0, 133, 40],
			200. / 120.,
			Preferences {
				compositor_blur: BlurCapability::Supported,
				..Default::default()
			},
			None,
			12.0,
			None,
		)
	};
	assert_eq!(
		filter_padding(true, &params(SurfaceTag::Glass)),
		[39, 0, 0, 0]
	);
	assert_eq!(
		filter_padding(false, &params(SurfaceTag::Frost)),
		[31, 27, 17, 0]
	);
	assert_eq!(
		filter_padding(true, &params(SurfaceTag::None)),
		[6, 0, 0, 0]
	);
	assert_eq!(
		filter_padding(false, &params(SurfaceTag::None)),
		[20, 16, 6, 0]
	);
}

#[test]
fn test_kawase_max_blur_halo_margin_covers_pads_and_scales() {
	// Worst case is non-glass at Glass refraction (18 px, fringe 0.28):
	// shift = ceil(18 * scale * 1.07), margin = 20 + shift.
	assert_eq!(max_blur_halo_margin(0.5), 30);
	assert_eq!(max_blur_halo_margin(1.0), 40);
	assert_eq!(max_blur_halo_margin(1.5), 49);
	assert_eq!(max_blur_halo_margin(2.0), 59);
	assert!(max_blur_halo_margin(3.0) > max_blur_halo_margin(2.0));
	assert!(max_blur_halo_margin(2.0) > max_blur_halo_margin(1.0));

	// The derived margin covers every pad `filter_padding` produces.
	let prefs = Preferences {
		compositor_blur: BlurCapability::Supported,
		..Default::default()
	};
	for scale in [0.5, 1.0, 1.5, 2.0, 3.0] {
		let margin = max_blur_halo_margin(scale);
		for tag in [
			SurfaceTag::Glass,
			SurfaceTag::Frost,
			SurfaceTag::DarkFrost,
			SurfaceTag::None,
			SurfaceTag::Paper,
		] {
			for glass in [true, false] {
				let params = optics_params(tag, [0, 0, 100, 100], scale, prefs, None, 12.0, None);
				for pad in filter_padding(glass, &params) {
					assert!(
						pad <= margin,
						"pad {pad} exceeds margin {margin} for {tag:?} glass={glass} scale={scale}"
					);
				}
			}
		}
	}
}

#[test]
fn test_kawase_optics_params_respects_role_and_preferences() {
	let normal = Preferences {
		compositor_blur: BlurCapability::Supported,
		..Default::default()
	};
	let glass = optics_params(
		SurfaceTag::Glass,
		[10, 20, 110, 60],
		2.0,
		normal,
		Some((50.0, 25.0)),
		20.0,
		None,
	);
	assert_eq!(&glass[0..4], &[10.0, 20.0, 110.0, 60.0]);
	assert_eq!(glass[4], 36.0);
	assert_eq!(glass[5], 0.28);
	assert_eq!(glass[6], 20.0);
	assert_eq!(&glass[8..11], &[100.0, 50.0, 1.0]);

	let frost = optics_params(
		SurfaceTag::Frost,
		[0, 0, 200, 100],
		1.0,
		normal,
		None,
		12.0,
		None,
	);
	assert_eq!(frost[4], 6.0);
	assert_eq!(frost[5], 0.12);
	assert_eq!(frost[6], 12.0);
	assert_eq!(frost[10], 0.0);

	let clipped = optics_params(
		SurfaceTag::Glass,
		[-20, -8, 8, 24],
		1.0,
		normal,
		None,
		12.0,
		None,
	);
	assert_eq!(&clipped[..4], &[-20.0, -8.0, 8.0, 24.0]);
	assert_eq!(clipped[6], 12.0);

	let reduced = Preferences {
		reduced_transparency: true,
		..normal
	};
	let disabled = optics_params(
		SurfaceTag::Glass,
		[0, 0, 200, 100],
		1.0,
		reduced,
		Some((10.0, 10.0)),
		12.0,
		None,
	);
	assert_eq!(disabled[4], 0.0);
	assert_eq!(disabled[5], 0.0);

	let power = Preferences {
		power_saver: true,
		..normal
	};
	let saved = optics_params(
		SurfaceTag::DarkFrost,
		[0, 0, 200, 100],
		1.0,
		power,
		Some((10.0, 10.0)),
		12.0,
		None,
	);
	assert_eq!(saved[4], 0.0);
	assert_eq!(saved[5], 0.0);
}

#[test]
fn test_kawase_rounded_coverage_preserves_sharp_corners() -> crate::Result<()> {
	let Ok(mut output) = Scanout::new(32, 32) else {
		return Ok(());
	};
	// Alternating columns converge to mid-gray under either blur kernel.
	let stripes = (32, 32, [0, 0, 0, 255, 255, 255, 255, 255].repeat(512));
	for tag in [SurfaceTag::Glass, SurfaceTag::Frost] {
		for optics in [false, true] {
			output.upload(Some(&stripes), None);
			let mut encoder = output.device.create_command_encoder(&Default::default());
			let placement = crate::material::Placement {
				tag,
				rect: [0, 0, 32, 32],
				clip_rect: None,
				z_order: 0,
				region_id: u32::MAX,
				motion_id: String::new(),
				radius: 12.0,
				optics,
				optics_override: None,
				absorption: 0.0,
				rim_opacity: 0.0,
				blur_half_only: false,
			};
			output.draw_backdrop(
				&mut encoder,
				&[placement],
				None,
				1.0,
				false,
				(false, None, None),
			);
			output.queue.submit([encoder.finish()]);
			let mut pixels = [0; 32 * 32 * 4];
			output.render(None, None, &mut pixels, 128, None, false)?;
			let pixel = |x: usize, y: usize| pixels[(y * 32 + x) * 4];
			assert!((120..=136).contains(&pixel(16, 16)));
			if optics {
				assert_eq!(pixel(0, 0), 0);
				assert_eq!(pixel(31, 31), 255);
				assert!((150..230).contains(&pixel(3, 3)));
			} else {
				assert_eq!(pixel(0, 0), 0);
			}
		}
	}
	Ok(())
}

#[test]
fn test_kawase_mixed_roles_filter_the_composed_backdrop() -> crate::Result<()> {
	let Ok(mut output) = Scanout::new(64, 64) else {
		return Ok(());
	};
	let row = [[0, 0, 0, 255].repeat(32), [255; 128].to_vec()].concat();
	let edge = (64, 64, row.repeat(64));
	let placement = |tag: SurfaceTag, optics: bool| crate::material::Placement {
		tag,
		rect: [0, 0, 64, 64],
		clip_rect: None,
		z_order: 0,
		region_id: u32::MAX,
		motion_id: String::new(),
		radius: 12.0,
		optics,
		optics_override: None,
		absorption: 0.0,
		rim_opacity: 0.0,
		blur_half_only: false,
	};
	let mut sample = |tags: &[SurfaceTag]| -> crate::Result<u8> {
		output.upload(Some(&edge), None);
		let mut encoder = output.device.create_command_encoder(&Default::default());
		let placements: Vec<_> = tags.iter().map(|&tag| placement(tag, true)).collect();
		output.draw_backdrop(
			&mut encoder,
			&placements,
			None,
			1.0,
			false,
			(false, None, None),
		);
		output.queue.submit([encoder.finish()]);
		let mut pixels = [0; 64 * 64 * 4];
		output.render(None, None, &mut pixels, 256, None, false)?;
		// Sample the dark side of the step, well away from the bevel.
		Ok(pixels[(32 * 64 + 27) * 4])
	};
	let glass = sample(&[SurfaceTag::Glass])?;
	let frost = sample(&[SurfaceTag::Frost])?;
	let stacked = sample(&[SurfaceTag::Glass, SurfaceTag::Frost])?;
	assert!(
		glass < frost && frost < stacked,
		"{glass} {frost} {stacked}"
	);
	Ok(())
}

#[test]
fn test_kawase_disjoint_regions_blur_independently() -> crate::Result<()> {
	let Ok(mut output) = Scanout::new(128, 128) else {
		return Ok(());
	};
	let stripes = (128, 128, [0, 0, 0, 255, 255, 255, 255, 255].repeat(8192));
	output.upload(Some(&stripes), None);
	let mut encoder = output.device.create_command_encoder(&Default::default());
	let placement = |rect: [i32; 4]| crate::material::Placement {
		tag: SurfaceTag::Frost,
		rect,
		clip_rect: None,
		z_order: 0,
		region_id: u32::MAX,
		motion_id: String::new(),
		radius: 12.0,
		optics: true,
		optics_override: None,
		absorption: 0.0,
		rim_opacity: 0.0,
		blur_half_only: false,
	};
	// Footprints are separated by 96 px, well past the filter pad, so
	// these must not merge into one pyramid over the gap.
	output.draw_backdrop(
		&mut encoder,
		&[placement([0, 0, 16, 128]), placement([112, 0, 128, 128])],
		None,
		1.0,
		false,
		(false, None, None),
	);
	output.queue.submit([encoder.finish()]);
	let mut pixels = [0; 128 * 128 * 4];
	output.render(None, None, &mut pixels, 512, None, false)?;
	let pixel = |x: usize, y: usize| pixels[(y * 128 + x) * 4];
	assert!((120..=136).contains(&pixel(8, 64)), "left {}", pixel(8, 64));
	assert!(
		(120..=136).contains(&pixel(120, 64)),
		"right {}",
		pixel(120, 64)
	);
	Ok(())
}

#[test]
fn test_kawase_clip_rect_keeps_pixels_outside_clip() -> crate::Result<()> {
	let Ok(mut output) = Scanout::new(64, 64) else {
		return Ok(());
	};
	// Left half black, right half white.
	let black = [0u8, 0, 0, 255];
	let white = [255u8, 255, 255, 255];
	let mut row = Vec::with_capacity(64 * 4);
	for _ in 0..32 {
		row.extend_from_slice(&black);
	}
	for _ in 0..32 {
		row.extend_from_slice(&white);
	}
	let frame = (64, 64, row.repeat(64));
	output.upload(Some(&frame), None);
	let mut encoder = output.device.create_command_encoder(&Default::default());
	let placement = crate::material::Placement {
		tag: SurfaceTag::Frost,
		rect: [0, 0, 64, 64],
		clip_rect: Some([16, 16, 48, 48]),
		z_order: 0,
		region_id: u32::MAX,
		motion_id: String::new(),
		radius: 0.0,
		optics: false,
		optics_override: None,
		absorption: 0.0,
		rim_opacity: 0.0,
		blur_half_only: false,
	};
	// Only the clipped footprint may be written; the rest of the output
	// must keep the uploaded pixels untouched.
	output.draw_backdrop(
		&mut encoder,
		&[placement],
		None,
		1.0,
		false,
		(false, None, None),
	);
	output.queue.submit([encoder.finish()]);
	let mut pixels = [0u8; 64 * 64 * 4];
	output.render(None, None, &mut pixels, 256, None, false)?;
	let px = |x: usize, y: usize| -> [u8; 4] {
		let i = (y * 64 + x) * 4;
		[pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
	};
	assert_eq!(px(8, 8), [0, 0, 0, 255]);
	assert_eq!(px(56, 8), [255, 255, 255, 255]);
	assert_eq!(px(8, 40), [0, 0, 0, 255]);
	assert_eq!(px(40, 56), [255, 255, 255, 255]);
	// Inside the clip rect the backdrop is blurred: neither source extreme.
	let inside = px(32, 32);
	assert!(inside[0] > 0 && inside[0] < 255);
	Ok(())
}

#[test]
fn test_kawase_blur_runs_preserve_interleaved_depth_order() {
	// Input is sorted z_order: frost, glass, frost, glass, glass, frost.
	let items: Vec<(bool, usize)> = vec![
		(false, 0),
		(true, 1),
		(false, 2),
		(true, 3),
		(true, 4),
		(false, 5),
	];
	let runs = blur_runs(items);
	let flattened: Vec<usize> = runs
		.iter()
		.flat_map(|(_, members)| members.iter())
		.copied()
		.collect();
	assert_eq!(flattened, [0, 1, 2, 3, 4, 5]);
	assert_eq!(
		runs,
		vec![
			(false, vec![0]),
			(true, vec![1]),
			(false, vec![2]),
			(true, vec![3, 4]),
			(false, vec![5]),
		]
	);
	assert!(blur_runs(Vec::<(bool, usize)>::new()).is_empty());
}

/// Clamp a signed `[l, t, r, b]` clip rectangle to `[0..width, 0..height]`
/// before casting to `u32` so negative coordinates cannot wrap around.
/// Returns `None` when the clamped rectangle is empty.
fn clamp_clip_rect(clip: [i32; 4], width: u32, height: u32) -> Option<[u32; 4]> {
	let max_w = i32::try_from(width).unwrap_or(i32::MAX);
	let max_h = i32::try_from(height).unwrap_or(i32::MAX);
	let l = clip[0].clamp(0, max_w);
	let t = clip[1].clamp(0, max_h);
	let r = clip[2].clamp(0, max_w);
	let b = clip[3].clamp(0, max_h);
	if l >= r || t >= b {
		return None;
	}
	Some([l as u32, t as u32, (r - l) as u32, (b - t) as u32])
}

#[test]
fn test_kawase_clamp_clip_rect_negative_and_out_of_bounds() {
	assert_eq!(
		clamp_clip_rect([-10, -20, 30, 40], 100, 80),
		Some([0, 0, 30, 40])
	);
	assert_eq!(
		clamp_clip_rect([50, 60, 150, 120], 100, 80),
		Some([50, 60, 50, 20])
	);
	assert_eq!(clamp_clip_rect([-50, -50, 0, 40], 100, 80), None);
	assert_eq!(clamp_clip_rect([120, 10, 140, 40], 100, 80), None);
	assert_eq!(clamp_clip_rect([20, 40, 20, 60], 100, 80), None);
}

#[cfg(test)]
fn test_backdrop_cache_key(
	region_id: u32,
	z_order: i32,
	clip: Option<[i32; 4]>,
) -> BackdropCacheKey {
	BackdropCacheKey::new(
		region_id,
		z_order,
		[0, 0, 64, 64],
		clip,
		false,
		[20, 16, 6, 0],
		1.0,
		42,
	)
}

#[cfg(test)]
fn test_backdrop_cache_key_full(
	region_id: u32,
	glass: bool,
	pads: [u32; 4],
	params_hash: u64,
) -> BackdropCacheKey {
	BackdropCacheKey::new(
		region_id,
		0,
		[0, 0, 64, 64],
		None,
		glass,
		pads,
		1.0,
		params_hash,
	)
}

#[test]
fn test_kawase_backdrop_cache_key_hits_identical_and_misses_single_field_changes() {
	let mut cache = BackdropCache::default();
	let surface = ObjectId::null();
	let key = test_backdrop_cache_key(1, 0, Some([16, 16, 48, 48]));
	cache.store(surface.clone(), key);
	assert!(cache.has(surface.clone(), key));
	assert!(!cache.has(
		surface.clone(),
		test_backdrop_cache_key(1, 0, Some([8, 8, 56, 56]))
	));
	assert!(!cache.has(surface.clone(), test_backdrop_cache_key(1, 0, None)));
	assert!(!cache.has(
		surface.clone(),
		test_backdrop_cache_key(1, 1, Some([16, 16, 48, 48]))
	));
	assert!(!cache.has(
		surface.clone(),
		test_backdrop_cache_key(2, 0, Some([16, 16, 48, 48]))
	));
}

#[test]
fn test_kawase_backdrop_cache_drop_entry_matches_clip_exactly() {
	let mut cache = BackdropCache::default();
	let surface = ObjectId::null();
	let first = test_backdrop_cache_key(1, 0, Some([16, 16, 48, 48]));
	let second = test_backdrop_cache_key(1, 0, Some([8, 8, 56, 56]));
	cache.store(surface.clone(), first);
	cache.store(surface.clone(), second);
	cache.drop_entry(surface.clone(), first);
	assert!(!cache.has(surface.clone(), first));
	assert!(cache.has(surface.clone(), second));
	cache.invalidate_region(surface.clone(), 1);
	assert!(!cache.has(surface.clone(), second));
}

#[test]
fn test_kawase_backdrop_cache_evicts_oldest_when_full() {
	let mut cache = BackdropCache::default();
	let surface = ObjectId::null();
	for region_id in 0..=MAX_BACKDROP_CACHE_ENTRIES as u32 {
		cache.store(surface.clone(), test_backdrop_cache_key(region_id, 0, None));
	}
	assert_eq!(cache.entries.len(), MAX_BACKDROP_CACHE_ENTRIES);
	assert!(!cache.has(surface.clone(), test_backdrop_cache_key(0, 0, None)));
	assert!(cache.has(
		surface.clone(),
		test_backdrop_cache_key(MAX_BACKDROP_CACHE_ENTRIES as u32, 0, None)
	));
}

#[test]
fn test_kawase_backdrop_cache_has_promotes_recency() {
	let mut cache = BackdropCache::default();
	let surface = ObjectId::null();
	for region_id in 0..MAX_BACKDROP_CACHE_ENTRIES as u32 {
		cache.store(surface.clone(), test_backdrop_cache_key(region_id, 0, None));
	}
	// Hit the oldest entry; it must move to the most-recent end.
	assert!(cache.has(surface.clone(), test_backdrop_cache_key(0, 0, None)));
	cache.store(
		surface.clone(),
		test_backdrop_cache_key(MAX_BACKDROP_CACHE_ENTRIES as u32, 0, None),
	);
	assert_eq!(cache.entries.len(), MAX_BACKDROP_CACHE_ENTRIES);
	assert!(cache.has(surface.clone(), test_backdrop_cache_key(0, 0, None)));
	assert!(!cache.has(surface.clone(), test_backdrop_cache_key(1, 0, None)));
}

#[test]
fn test_kawase_backdrop_cache_duplicate_store_promotes_recency() {
	let mut cache = BackdropCache::default();
	let surface = ObjectId::null();
	for region_id in 0..MAX_BACKDROP_CACHE_ENTRIES as u32 {
		cache.store(surface.clone(), test_backdrop_cache_key(region_id, 0, None));
	}
	cache.store(surface.clone(), test_backdrop_cache_key(0, 0, None));
	cache.store(
		surface.clone(),
		test_backdrop_cache_key(MAX_BACKDROP_CACHE_ENTRIES as u32, 0, None),
	);
	assert_eq!(cache.entries.len(), MAX_BACKDROP_CACHE_ENTRIES);
	assert!(cache.has(surface.clone(), test_backdrop_cache_key(0, 0, None)));
	assert!(!cache.has(surface.clone(), test_backdrop_cache_key(1, 0, None)));
}

#[test]
fn test_kawase_backdrop_cache_key_misses_on_glass_pads_and_params_hash() {
	let mut cache = BackdropCache::default();
	let surface = ObjectId::null();
	let base = test_backdrop_cache_key_full(1, false, [20, 16, 6, 0], 42);
	cache.store(surface.clone(), base);
	assert!(cache.has(surface.clone(), base));
	assert!(!cache.has(
		surface.clone(),
		test_backdrop_cache_key_full(1, true, [20, 16, 6, 0], 42)
	));
	assert!(!cache.has(
		surface.clone(),
		test_backdrop_cache_key_full(1, false, [39, 0, 0, 0], 42)
	));
	assert!(!cache.has(
		surface.clone(),
		test_backdrop_cache_key_full(1, false, [20, 16, 6, 0], 43)
	));
}

//! Reuse one pair of intermediate targets per output. Each pass only writes
//! the requested rectangle plus the filter footprint of subsequent passes.
use super::Scanout;
use crate::material::Placement;
use meniscus_core::theme::{Preferences, SurfaceTag};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use std::num::NonZeroU64;
use wgpu::*;

const MAX_REGIONS: usize = 64;

pub(super) struct Pyramid {
	start: RenderPipeline,
	down: RenderPipeline,
	up: RenderPipeline,
	finish: RenderPipeline,
	optics: Buffer,
	optics_stride: u64,
	scratch: Option<Scratch>,
}
struct Scratch {
	extent: [u32; 2],
	views: [TextureView; 3],
	sources: [BindGroup; 3],
	finish_groups: Vec<BindGroup>,
}
struct RenderRegion {
	placement: Placement,
	params: [f32; 12],
	pads: [u32; 4],
	l: u32,
	t: u32,
	r: u32,
	b: u32,
}
impl Pyramid {
	fn new(device: &Device, output: &Texture) -> Self {
		let shader = device.create_shader_module(include_wgsl!("kawase.wgsl"));
		let pipeline = |entry, format: TextureFormat| {
			device.create_render_pipeline(&RenderPipelineDescriptor {
				label: Some("Meniscus backdrop"),
				layout: None,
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
					targets: &[Some(format.into())],
				}),
				primitive: Default::default(),
				multisample: Default::default(),
				depth_stencil: None,
				multiview_mask: None,
				cache: None,
			})
		};
		let intermediate = TextureFormat::Rgba16Float;
		let start = pipeline("start", intermediate);
		let down = pipeline("down", intermediate);
		let up = pipeline("up", intermediate);
		let finish = pipeline("finish", output.format());
		let optics_stride = u64::from(device.limits().min_uniform_buffer_offset_alignment)
			.max(48)
			.next_multiple_of(4);
		let optics = device.create_buffer(&BufferDescriptor {
			label: Some("Meniscus optics"),
			size: optics_stride * MAX_REGIONS as u64,
			usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		Self {
			start,
			down,
			up,
			finish,
			optics,
			optics_stride,
			scratch: None,
		}
	}
	fn allocate(&self, device: &Device, output: &Texture, extent: [u32; 2]) -> Scratch {
		let intermediate = TextureFormat::Rgba16Float;
		let sampler = device.create_sampler(&SamplerDescriptor {
			mag_filter: FilterMode::Linear,
			min_filter: FilterMode::Linear,
			..Default::default()
		});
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
					view_formats: &[],
				})
				.create_view(&Default::default())
		};
		let views = [output.create_view(&Default::default()), level(2), level(4)];
		let bind = |pipeline: &RenderPipeline, view: &TextureView| {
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
						resource: BindingResource::Sampler(&sampler),
					},
				],
			})
		};
		let sources = [
			bind(&self.start, &views[0]),
			bind(&self.down, &views[1]),
			bind(&self.up, &views[2]),
		];
		let finish_layout = self.finish.get_bind_group_layout(0);
		let finish_groups = (0..MAX_REGIONS)
			.map(|index| {
				device.create_bind_group(&BindGroupDescriptor {
					label: Some("Backdrop finish"),
					layout: &finish_layout,
					entries: &[
						BindGroupEntry {
							binding: 0,
							resource: BindingResource::TextureView(&views[1]),
						},
						BindGroupEntry {
							binding: 1,
							resource: BindingResource::Sampler(&sampler),
						},
						BindGroupEntry {
							binding: 2,
							resource: BindingResource::Buffer(BufferBinding {
								buffer: &self.optics,
								offset: index as u64 * self.optics_stride,
								size: NonZeroU64::new(48),
							}),
						},
					],
				})
			})
			.collect();
		Scratch {
			extent,
			views,
			sources,
			finish_groups,
		}
	}
}

// Keep the half and quarter grids aligned with the output, even at the far
// edge of an odd-sized display. Grow in buckets to absorb small resizes.
fn span(start: u32, end: u32, limit: u32, previous: u32, pad: u32) -> (u32, u32) {
	let first = start.saturating_sub(pad) & !3;
	let needed = (end.saturating_add(pad)).min(limit) - first;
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

fn surface_optics(tag: SurfaceTag, prefs: Preferences, optics: bool) -> (f32, f32) {
	if !optics || prefs.high_contrast {
		return (0.0, 0.0);
	}
	match tag.effective(prefs) {
		SurfaceTag::Glass => (18.0, 0.28),
		SurfaceTag::Frost | SurfaceTag::DarkFrost => (6.0, 0.12),
		SurfaceTag::None | SurfaceTag::Paper => (0.0, 0.0),
	}
}

#[derive(Clone, Copy)]
struct RegionOptics {
	radius: f32,
	boost: f32,
	enabled: bool,
}
impl Default for RegionOptics {
	fn default() -> Self {
		Self {
			radius: 12.,
			boost: 1.,
			enabled: true,
		}
	}
}

fn optics_params(
	tag: SurfaceTag,
	[l, t, r, b]: [u32; 4],
	scale: f64,
	prefs: Preferences,
	cursor_light: Option<(f64, f64)>,
	region: RegionOptics,
) -> [f32; 12] {
	let (refraction_px, chromatic_fringe) = surface_optics(tag, prefs, region.enabled);
	let scale_f = scale as f32;
	let width = r.saturating_sub(l) as f32;
	let height = b.saturating_sub(t) as f32;
	let radius = (region.radius.max(0.0) * scale_f).min(width.min(height) * 0.5);
	let (lx, ly, active) = match cursor_light {
		Some((x, y)) => ((x * scale) as f32, (y * scale) as f32, 1.0),
		None => (0.0, 0.0, 0.0),
	};
	[
		l as f32,
		t as f32,
		r as f32,
		b as f32,
		refraction_px * region.boost * scale_f,
		(chromatic_fringe * region.boost).min(0.6),
		radius,
		0.0,
		lx,
		ly,
		active,
		0.0,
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

fn optics_bytes(values: [f32; 12]) -> [u8; 48] {
	let mut out = [0u8; 48];
	for (chunk, value) in out.as_chunks_mut::<4>().0.iter_mut().zip(values) {
		chunk.copy_from_slice(&value.to_le_bytes());
	}
	out
}

fn nested_boost(placements: &[Placement], index: usize) -> f32 {
	let area = |p: &Placement| {
		u64::from((p.rect[2] - p.rect[0]).max(0) as u32)
			* u64::from((p.rect[3] - p.rect[1]).max(0) as u32)
	};
	let current = &placements[index];
	let current_area = area(current);
	let cx = (current.rect[0] + current.rect[2]) / 2;
	let cy = (current.rect[1] + current.rect[3]) / 2;
	let nested = placements[..index].iter().any(|outer| {
		area(outer) > current_area.saturating_mul(5) / 4
			&& cx >= outer.rect[0]
			&& cx <= outer.rect[2]
			&& cy >= outer.rect[1]
			&& cy <= outer.rect[3]
	});
	if nested { 1.5 } else { 1.0 }
}

impl Scanout {
	pub(super) fn backdrop(&mut self, surface: &WlSurface, blit: crate::scale::Blit, scale: f64) {
		let placements = crate::material::regions(surface, blit, scale, self.preferences);
		if placements.is_empty() {
			return;
		}
		let started = std::time::Instant::now();
		let size = self.image.size();
		let mut regions = Vec::new();
		for (index, placement) in placements.iter().cloned().enumerate() {
			let [l, t, r, b] = placement.rect.map(|edge| edge.max(0) as u32);
			let (r, b) = (r.min(size.width), b.min(size.height));
			if l >= r || t >= b {
				continue;
			}
			let boost = nested_boost(&placements, index);
			let params = optics_params(
				if placement.optics {
					placement.tag
				} else {
					SurfaceTag::None
				},
				[l, t, r, b],
				scale,
				self.preferences,
				self.cursor_light,
				RegionOptics {
					radius: placement.radius,
					boost,
					enabled: placement.optics,
				},
			);
			regions.push(RenderRegion {
				placement,
				params,
				pads: [0; 4],
				l,
				t,
				r,
				b,
			});
		}
		if regions.is_empty() {
			return;
		}
		let full = regions
			.iter()
			.any(|region| region.placement.tag != SurfaceTag::Glass);
		for region in &mut regions {
			region.pads = filter_padding(!full, &region.params);
		}
		let mut min_l = u32::MAX;
		let mut min_t = u32::MAX;
		let mut max_r = 0;
		let mut max_b = 0;
		let mut max_pad = [0u32; 4];
		for region in &regions {
			min_l = min_l.min(region.l);
			min_t = min_t.min(region.t);
			max_r = max_r.max(region.r);
			max_b = max_b.max(region.b);
			for (pad, value) in max_pad.iter_mut().zip(region.pads) {
				*pad = (*pad).max(value);
			}
		}
		let pyramid = self
			.pyramid
			.get_or_insert_with(|| Pyramid::new(&self.device, &self.image));
		let old = pyramid.scratch.as_ref().map_or([0; 2], |s| s.extent);
		let (ox, w) = span(min_l, max_r, size.width, old[0], max_pad[0]);
		let (oy, h) = span(min_t, max_b, size.height, old[1], max_pad[0]);
		if old != [w, h] {
			pyramid.scratch = Some(pyramid.allocate(&self.device, &self.image, [w, h]));
			if self.stats {
				eprintln!("KMS blur_scratch_bytes={}", bytes([w, h]));
			}
		}
		let Some(scratch) = &pyramid.scratch else {
			return;
		};
		for (index, region) in regions.iter().enumerate() {
			self.queue.write_buffer(
				&pyramid.optics,
				index as u64 * pyramid.optics_stride,
				&optics_bytes(region.params),
			);
		}
		// The instance index carries the aligned origin in quarter pixels.
		let origin = (ox / 4) | ((oy / 4) << 16);
		let mut encoder = self.device.create_command_encoder(&Default::default());
		let passes: [(usize, usize); 3] = [(1, 0), (2, 1), (1, 2)];
		let count = if full { 3 } else { 1 };
		for &(target, i) in &passes[..count] {
			let div = 1u32 << target;
			let pad = max_pad[i];
			let x = min_l.saturating_sub(pad) / div;
			let y = min_t.saturating_sub(pad) / div;
			let right = max_r.saturating_add(pad).min(size.width).div_ceil(div);
			let bottom = max_b.saturating_add(pad).min(size.height).div_ceil(div);
			let (dx, dy) = if target == 0 {
				(0, 0)
			} else {
				(ox / div, oy / div)
			};
			let width = right.saturating_sub(x).max(1);
			let height = bottom.saturating_sub(y).max(1);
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
			pass.set_bind_group(0, &scratch.sources[i], &[]);
			pass.set_scissor_rect(x.saturating_sub(dx), y.saturating_sub(dy), width, height);
			pass.draw(0..3, origin..origin + 1);
		}
		// Apply optics once per region over the shared blurred source. The
		// finish pass samples the raw blur scratch, never the output already
		// written by another region.
		{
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
			for (index, region) in regions.iter().enumerate() {
				pass.set_bind_group(0, &scratch.finish_groups[index], &[]);
				if !region.placement.mask.is_empty() {
					for part in &region.placement.mask {
						let [x, y, end_x, end_y] = part.map(|v| v.max(0) as u32);
						let right = end_x.min(region.r);
						let bottom = end_y.min(region.b);
						let left = x.max(region.l);
						let top = y.max(region.t);
						if right > left && bottom > top {
							pass.set_scissor_rect(left, top, right - left, bottom - top);
							pass.draw(0..3, origin..origin + 1);
						}
					}
					continue;
				}
				pass.set_scissor_rect(region.l, region.t, region.r - region.l, region.b - region.t);
				pass.draw(0..3, origin..origin + 1);
			}
		}
		self.queue.submit([encoder.finish()]);
		if self.stats {
			for region in &regions {
				eprintln!(
					"KMS material={} bounds={},{},{},{} radius={}",
					region.placement.tag.as_str(),
					region.l,
					region.t,
					region.r,
					region.b,
					region.params[6]
				);
			}
			eprintln!(
				"KMS material_time_us={} regions={}",
				started.elapsed().as_micros(),
				regions.len()
			);
		}
	}
	pub fn release_blur(&mut self) {
		if let Some(pyramid) = &mut self.pyramid
			&& pyramid.scratch.take().is_some()
			&& self.stats
		{
			eprintln!("KMS blur_scratch_bytes=0");
		}
	}
	pub fn set_preferences(&mut self, prefs: Preferences) {
		if prefs.power_saver || prefs.reduced_transparency || prefs.high_contrast {
			self.release_blur();
		}
		self.preferences = prefs;
	}
	pub fn set_cursor_light(&mut self, light: Option<(f64, f64)>) {
		self.cursor_light = light;
	}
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

#[cfg(test)]
fn params(tag: SurfaceTag, rect: [u32; 4], scale: f64, prefs: Preferences) -> [f32; 12] {
	optics_params(tag, rect, scale, prefs, None, RegionOptics::default())
}

#[test]
fn test_kawase_filter_padding_includes_outer_channel() {
	let prefs = Preferences::default();
	assert_eq!(
		filter_padding(
			true,
			&params(SurfaceTag::Glass, [0, 0, 133, 40], 200. / 120., prefs)
		),
		[39, 0, 0, 0]
	);
	assert_eq!(
		filter_padding(
			false,
			&params(SurfaceTag::Frost, [0, 0, 133, 40], 200. / 120., prefs)
		),
		[31, 27, 17, 0]
	);
	assert_eq!(
		filter_padding(
			true,
			&params(SurfaceTag::None, [0, 0, 133, 40], 200. / 120., prefs)
		),
		[6, 0, 0, 0]
	);
	assert_eq!(
		filter_padding(
			false,
			&params(SurfaceTag::None, [0, 0, 133, 40], 200. / 120., prefs)
		),
		[20, 16, 6, 0]
	);
}

#[test]
fn test_kawase_optics_params_use_region_radius_and_preferences() {
	let normal = Preferences::default();
	let glass = optics_params(
		SurfaceTag::Glass,
		[10, 20, 110, 60],
		2.0,
		normal,
		Some((50.0, 25.0)),
		RegionOptics::default(),
	);
	assert_eq!(&glass[0..4], &[10.0, 20.0, 110.0, 60.0]);
	assert_eq!(glass[4], 36.0);
	assert_eq!(glass[5], 0.28);
	assert_eq!(glass[6], 20.0);
	assert_eq!(&glass[8..11], &[100.0, 50.0, 1.0]);

	let region = |radius, boost, enabled| RegionOptics {
		radius,
		boost,
		enabled,
	};
	let custom = optics_params(
		SurfaceTag::Frost,
		[0, 0, 400, 400],
		2.0,
		normal,
		None,
		region(44.0, 1.0, true),
	);
	assert_eq!(custom[6], 88.0);
	let clamped = optics_params(
		SurfaceTag::Frost,
		[0, 0, 200, 60],
		2.0,
		normal,
		None,
		region(44.0, 1.0, true),
	);
	assert_eq!(clamped[6], 30.0);
	let nested = optics_params(
		SurfaceTag::Frost,
		[0, 0, 200, 100],
		2.0,
		normal,
		None,
		region(20.0, 1.5, true),
	);
	assert_eq!(nested[4], 18.0);
	assert!((nested[5] - 0.18).abs() < 1e-6);

	for prefs in [
		Preferences {
			reduced_transparency: true,
			..normal
		},
		Preferences {
			high_contrast: true,
			..normal
		},
		Preferences {
			power_saver: true,
			..normal
		},
	] {
		let disabled = optics_params(
			SurfaceTag::Glass,
			[0, 0, 200, 100],
			1.0,
			prefs,
			Some((10.0, 10.0)),
			RegionOptics::default(),
		);
		assert_eq!(disabled[4], 0.0);
		assert_eq!(disabled[5], 0.0);
	}
	let plain = optics_params(
		SurfaceTag::Glass,
		[0, 0, 200, 100],
		1.0,
		normal,
		None,
		region(12.0, 1.0, false),
	);
	assert_eq!(plain[4], 0.0);
	assert_eq!(plain[5], 0.0);
}

#[test]
fn test_kawase_nested_boost_marks_inner_region() {
	let outer = Placement {
		tag: SurfaceTag::Glass,
		rect: [0, 0, 400, 100],
		radius: 32.,
		optics: true,
		mask: Vec::new(),
	};
	let inner = Placement {
		tag: SurfaceTag::Glass,
		rect: [20, 20, 100, 60],
		radius: 20.,
		optics: true,
		mask: Vec::new(),
	};
	let placements = vec![outer, inner];
	assert_eq!(nested_boost(&placements, 0), 1.0);
	assert_eq!(nested_boost(&placements, 1), 1.5);
}

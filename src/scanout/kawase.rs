//! Reuse one pair of intermediate targets per output. Each pass only writes
//! the requested rectangle plus the filter footprint of subsequent passes.
use super::Scanout;
use crate::material::Placement;
use meniscus_core::theme::{Preferences, SurfaceTag};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use wgpu::*;

pub(super) struct Pyramid {
	start: RenderPipeline,
	down: RenderPipeline,
	up: RenderPipeline,
	finish: RenderPipeline,
	sampler: Sampler,
	optics: Buffer,
	last_optics: Option<[u8; 48]>,
	scratch: Option<Scratch>,
}
struct Scratch {
	extent: [u32; 2],
	views: [TextureView; 3],
	sources: [BindGroup; 4],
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
		let intermediate = TextureFormat::Rgba16Float;
		let start = pipeline("start", intermediate);
		let down = pipeline("down", intermediate);
		let up = pipeline("up", intermediate);
		let finish = pipeline("finish", output.format());
		let sampler = device.create_sampler(&SamplerDescriptor {
			mag_filter: FilterMode::Linear,
			min_filter: FilterMode::Linear,
			..Default::default()
		});
		let optics = device.create_buffer(&BufferDescriptor {
			label: Some("Meniscus optics"),
			size: (std::mem::size_of::<f32>() * 12) as u64,
			usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		Self {
			start,
			down,
			up,
			finish,
			sampler,
			optics,
			last_optics: None,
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
					view_formats: &[],
				})
				.create_view(&Default::default())
		};
		let views = [output.create_view(&Default::default()), level(2), level(4)];
		let bind = |pipeline, index: usize| self.bind(device, pipeline, &views[index]);
		let sources = [
			bind(&self.start, 0),
			bind(&self.down, 1),
			bind(&self.up, 2),
			device.create_bind_group(&BindGroupDescriptor {
				label: Some("Backdrop finish"),
				layout: &self.finish.get_bind_group_layout(0),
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
						resource: self.optics.as_entire_binding(),
					},
				],
			}),
		];
		Scratch {
			extent,
			views,
			sources,
		}
	}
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
	match tag.effective(prefs) {
		SurfaceTag::Glass => (18.0, 0.28),
		SurfaceTag::Frost | SurfaceTag::DarkFrost => (6.0, 0.12),
		SurfaceTag::None | SurfaceTag::Paper => (0.0, 0.0),
	}
}

fn optics_params(
	tag: SurfaceTag,
	[l, t, r, b]: [i32; 4],
	scale: f64,
	prefs: Preferences,
	cursor_light: Option<(f64, f64)>,
	radius: f32,
) -> [f32; 12] {
	let (refraction_px, chromatic_fringe) = surface_optics(tag, prefs);
	let scale_f = scale as f32;
	let width = r.saturating_sub(l) as f32;
	let height = b.saturating_sub(t) as f32;
	let radius = radius.min(width.min(height) * 0.5);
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

impl Scanout {
	pub(super) fn backdrop(
		&mut self,
		encoder: &mut CommandEncoder,
		surface: &WlSurface,
		blit: crate::scale::Blit,
		scale: f64,
		tiled: bool,
	) {
		let placements = crate::material::regions(surface, blit, scale, self.preferences);
		if placements.is_empty() {
			return;
		}
		self.draw_backdrop(encoder, &placements, scale, tiled);
	}

	/// Paint every pending region bottom-to-top. Each region renders its own
	/// Kawase pyramid over the current output (glass: half-res only, frost:
	/// half plus quarter-res) and blends into it, so mixed Glass/Frost roles
	/// keep distinct blur results per region.
	fn draw_backdrop(
		&mut self,
		encoder: &mut CommandEncoder,
		placements: &[Placement],
		scale: f64,
		tiled: bool,
	) {
		let size = self.image.size();
		let pyramid = self
			.pyramid
			.get_or_insert_with(|| Pyramid::new(&self.device, &self.image));
		for placement in placements {
			let [l, t, r, b] = placement.rect.map(|edge| edge.max(0) as u32);
			let (r, b) = (r.min(size.width), b.min(size.height));
			if l >= r || t >= b {
				continue;
			}
			let glass = placement.tag == SurfaceTag::Glass;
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
			);
			let pads = filter_padding(glass, &params);
			// Clip the scissor to the output without moving the rounded corners.
			let old = pyramid.scratch.as_ref().map_or([0; 2], |s| s.extent);
			let (ox, w) = span(l, r, size.width, old[0], pads[0]);
			let (oy, h) = span(t, b, size.height, old[1], pads[0]);
			if old != [w, h] {
				pyramid.scratch = Some(pyramid.allocate(&self.device, &self.image, [w, h]));
				if self.stats {
					eprintln!("KMS blur_scratch_bytes={}", bytes([w, h]));
				}
			}
			let Some(scratch) = &pyramid.scratch else {
				return;
			};
			// Filter taps outside the tile must also see the clean wallpaper.
			let start = if tiled && let Some(lower) = &mut self.lower {
				&*lower.source.get_or_insert_with(|| {
					let view = lower.texture.create_view(&Default::default());
					pyramid.bind(&self.device, &pyramid.start, &view)
				})
			} else {
				&scratch.sources[0]
			};
			let bytes = optics_bytes(params);
			if pyramid.last_optics != Some(bytes) {
				self.queue.write_buffer(&pyramid.optics, 0, &bytes);
				pyramid.last_optics = Some(bytes);
			}
			// The instance index carries the aligned origin in quarter pixels.
			let origin = (ox / 4) | ((oy / 4) << 16);
			for (i, (target, pad)) in [1, 2, 1, 0].into_iter().zip(pads).enumerate() {
				if glass && (i == 1 || i == 2) {
					continue;
				}
				let div = 1 << target;
				let x = l.saturating_sub(pad) / div;
				let y = t.saturating_sub(pad) / div;
				let right = (r + pad).min(size.width).div_ceil(div);
				let bottom = (b + pad).min(size.height).div_ceil(div);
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
					2 => &pyramid.up,
					_ => &pyramid.finish,
				});
				pass.set_bind_group(0, if i == 0 { start } else { &scratch.sources[i] }, &[]);
				let (dx, dy) = if target == 0 {
					(0, 0)
				} else {
					(ox / div, oy / div)
				};
				if target == 0 && !placement.mask.is_empty() {
					for part in &placement.mask {
						let [x, y, end_x, end_y] = part.map(|v| v.max(0) as u32);
						let w = end_x.min(r).saturating_sub(x);
						let h = end_y.min(b).saturating_sub(y);
						if w > 0 && h > 0 {
							pass.set_scissor_rect(x, y, w, h);
							pass.draw(0..3, origin..origin + 1);
						}
					}
					continue;
				}
				pass.set_scissor_rect(x - dx, y - dy, right - x, bottom - y);
				pass.draw(0..3, origin..origin + 1);
			}
			if self.stats {
				eprintln!(
					"KMS material={} bounds={l},{t},{r},{b}",
					placement.tag.as_str()
				);
			}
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
			Preferences::default(),
			None,
			12.0,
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
fn test_kawase_optics_params_respects_role_and_preferences() {
	let normal = Preferences::default();
	let glass = optics_params(
		SurfaceTag::Glass,
		[10, 20, 110, 60],
		2.0,
		normal,
		Some((50.0, 25.0)),
		20.0,
	);
	assert_eq!(&glass[0..4], &[10.0, 20.0, 110.0, 60.0]);
	assert_eq!(glass[4], 36.0);
	assert_eq!(glass[5], 0.28);
	assert_eq!(glass[6], 20.0);
	assert_eq!(&glass[8..11], &[100.0, 50.0, 1.0]);

	let frost = optics_params(SurfaceTag::Frost, [0, 0, 200, 100], 1.0, normal, None, 12.0);
	assert_eq!(frost[4], 6.0);
	assert_eq!(frost[5], 0.12);
	assert_eq!(frost[6], 12.0);
	assert_eq!(frost[10], 0.0);

	let clipped = optics_params(SurfaceTag::Glass, [-20, -8, 8, 24], 1.0, normal, None, 12.0);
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
				radius: 12.0,
				optics,
				mask: Vec::new(),
			};
			output.draw_backdrop(&mut encoder, &[placement], 1.0, false);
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
				assert!(pixel(0, 0) > 0);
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
		radius: 12.0,
		optics,
		mask: Vec::new(),
	};
	let mut sample = |tags: &[SurfaceTag]| -> crate::Result<u8> {
		output.upload(Some(&edge), None);
		let mut encoder = output.device.create_command_encoder(&Default::default());
		let placements: Vec<_> = tags.iter().map(|&tag| placement(tag, true)).collect();
		output.draw_backdrop(&mut encoder, &placements, 1.0, false);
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

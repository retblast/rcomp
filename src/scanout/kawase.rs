//! Reuse one pair of intermediate targets per output. Each pass only writes
//! the requested rectangle plus the filter footprint of subsequent passes.
use super::Scanout;
use meniscus_core::theme::{Preferences, SurfaceTag};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use wgpu::*;

pub(super) struct Pyramid {
	start: RenderPipeline,
	down: RenderPipeline,
	up: RenderPipeline,
	finish: RenderPipeline,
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
						width: output.width().div_ceil(divisor),
						height: output.height().div_ceil(divisor),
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
		let bind = |pipeline: &RenderPipeline, index: usize| {
			device.create_bind_group(&BindGroupDescriptor {
				label: Some("Backdrop input"),
				layout: &pipeline.get_bind_group_layout(0),
				entries: &[
					BindGroupEntry {
						binding: 0,
						resource: BindingResource::TextureView(&views[index]),
					},
					BindGroupEntry {
						binding: 1,
						resource: BindingResource::Sampler(&sampler),
					},
				],
			})
		};
		let sources = [
			bind(&start, 0),
			bind(&down, 1),
			bind(&up, 2),
			bind(&finish, 1),
		];
		Self {
			start,
			down,
			up,
			finish,
			views,
			sources,
		}
	}
}
impl Scanout {
	pub(super) fn backdrop(&mut self, surface: &WlSurface, blit: crate::scale::Blit, scale: f64) {
		let Some((rect, tag)) = crate::material::region(surface, blit, scale, self.preferences)
		else {
			return;
		};
		let size = self.image.size();
		let [l, t, r, b] = rect.map(|edge| edge.max(0) as u32);
		let (r, b) = (r.min(size.width), b.min(size.height));
		if l >= r || t >= b {
			return;
		}
		let pyramid = self
			.pyramid
			.get_or_insert_with(|| Pyramid::new(&self.device, &self.image));
		let mut encoder = self.device.create_command_encoder(&Default::default());
		let glass = tag == SurfaceTag::Glass;
		// A linear sample extends half a texel past the outermost tap.
		// Round outwards at every level, including odd output dimensions.
		for (i, (target, pad)) in [(1, 20), (2, 16), (1, 6), (0, 0)].into_iter().enumerate() {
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
					view: &pyramid.views[target],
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
			pass.set_bind_group(0, &pyramid.sources[i], &[]);
			pass.set_scissor_rect(x, y, right - x, bottom - y);
			pass.draw(0..3, 0..1);
		}
		self.queue.submit([encoder.finish()]);
		if self.stats {
			eprintln!("KMS material={} bounds={l},{t},{r},{b}", tag.as_str());
		}
	}
	pub fn set_preferences(&mut self, prefs: Preferences) {
		self.preferences = prefs;
	}
}

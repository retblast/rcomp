//! Profile-driven compositor SDF shadow pass for floating and tiled windows.
use crate::material::ShadowProfile;
use wgpu::*;

pub(super) struct ShadowPass {
	pipeline: RenderPipeline,
	uniform: Buffer,
	group: BindGroup,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Params {
	pub rect: [f32; 4],
	pub offset: [f32; 2],
	pub sigma: f32,
	pub spread: f32,
	pub color_rgb: [f32; 3],
	pub opacity: f32,
	pub radius: f32,
}

impl Params {
	pub(super) fn from_profile(
		profile: &ShadowProfile,
		rect: [i32; 4],
		scale: f64,
		focused: bool,
		radius: f32,
	) -> Self {
		let s = scale as f32;
		Self {
			rect: rect.map(|v| v as f32),
			offset: [profile.offset_x * s, profile.offset_y * s],
			sigma: profile.sigma * s,
			spread: profile.spread * s,
			color_rgb: profile.color_rgb,
			opacity: if focused {
				profile.focused_opacity
			} else {
				profile.unfocused_opacity
			},
			radius,
		}
	}

	fn pack(self) -> [u8; 64] {
		let values = [
			self.rect[0],
			self.rect[1],
			self.rect[2],
			self.rect[3],
			self.offset[0],
			self.offset[1],
			self.sigma,
			self.spread,
			self.color_rgb[0],
			self.color_rgb[1],
			self.color_rgb[2],
			self.opacity,
			self.radius,
			0.0,
			0.0,
			0.0,
		];
		let mut out = [0u8; 64];
		for (chunk, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(values) {
			chunk.copy_from_slice(&v.to_le_bytes());
		}
		out
	}

	fn scissor(self, target_size: (u32, u32)) -> Option<[u32; 4]> {
		let pad = (self.sigma * 2.0 + self.spread.max(0.0)).ceil();
		let x0 = (self.rect[0] + self.offset[0] - pad).floor().max(0.0) as u32;
		let y0 = (self.rect[1] + self.offset[1] - pad).floor().max(0.0) as u32;
		let x1 = (self.rect[2] + self.offset[0] + pad)
			.ceil()
			.min(target_size.0 as f32) as u32;
		let y1 = (self.rect[3] + self.offset[1] + pad)
			.ceil()
			.min(target_size.1 as f32) as u32;
		(x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
	}
}

impl ShadowPass {
	pub(super) fn new(device: &Device, format: TextureFormat) -> Self {
		let shader = device.create_shader_module(include_wgsl!("shadow.wgsl"));
		let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
			label: Some("Meniscus window shadow"),
			layout: None,
			vertex: VertexState {
				module: &shader,
				entry_point: Some("vertex"),
				compilation_options: Default::default(),
				buffers: &[],
			},
			fragment: Some(FragmentState {
				module: &shader,
				entry_point: Some("fragment"),
				compilation_options: Default::default(),
				targets: &[Some(ColorTargetState {
					format,
					blend: Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
					write_mask: ColorWrites::ALL,
				})],
			}),
			primitive: Default::default(),
			multisample: Default::default(),
			depth_stencil: None,
			multiview_mask: None,
			cache: None,
		});
		let uniform = device.create_buffer(&BufferDescriptor {
			label: Some("Window shadow uniform"),
			size: 64,
			usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		let group = device.create_bind_group(&BindGroupDescriptor {
			label: Some("Window shadow group"),
			layout: &pipeline.get_bind_group_layout(0),
			entries: &[BindGroupEntry {
				binding: 0,
				resource: uniform.as_entire_binding(),
			}],
		});
		Self {
			pipeline,
			uniform,
			group,
		}
	}

	pub(super) fn draw(
		&self,
		encoder: &mut CommandEncoder,
		queue: &Queue,
		target_view: &TextureView,
		target_size: (u32, u32),
		params: Params,
	) {
		if params.opacity <= 0.001 {
			return;
		}
		let Some([x, y, w, h]) = params.scissor(target_size) else {
			return;
		};
		queue.write_buffer(&self.uniform, 0, &params.pack());
		let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
			color_attachments: &[Some(RenderPassColorAttachment {
				view: target_view,
				depth_slice: None,
				resolve_target: None,
				ops: Operations {
					load: LoadOp::Load,
					store: StoreOp::Store,
				},
			})],
			..Default::default()
		});
		pass.set_pipeline(&self.pipeline);
		pass.set_bind_group(0, &self.group, &[]);
		pass.set_scissor_rect(x, y, w, h);
		pass.draw(0..3, 0..1);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_shadow_wgsl_parses_and_packs_params() {
		let profile = ShadowProfile::new(1, 0.0, 8.0, 12.0, 2.0, "#102030", 0.45, 0.2);
		let focused = Params::from_profile(&profile, [100, 100, 500, 400], 2.0, true, 12.0);
		assert_eq!(focused.offset, [0.0, 16.0]);
		assert_eq!(focused.sigma, 24.0);
		assert_eq!(focused.spread, 4.0);
		assert_eq!(focused.opacity, 0.45);
		assert!(focused.scissor((1920, 1080)).is_some());
		let packed = focused.pack();
		assert_eq!(packed.len(), 64);

		let unfocused = Params::from_profile(&profile, [100, 100, 500, 400], 1.0, false, 8.0);
		assert_eq!(unfocused.opacity, 0.2);
	}
}

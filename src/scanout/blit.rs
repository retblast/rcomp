use crate::scale::Blit;
use wgpu::*;

pub struct Scaler {
	overlay: bool,
	pipeline: RenderPipeline,
	sampler: Sampler,
	uniform: Buffer,
	input: Option<(Texture, BindGroup)>,
	// Last source-rectangle uniform uploaded; identical blits across clipped
	// draws skip the redundant queue.write_buffer.
	last_uniform: Option<[[u8; 4]; 12]>,
}
impl Scaler {
	pub fn new(device: &Device, overlay: bool) -> Self {
		let shader = device.create_shader_module(include_wgsl!("blit.wgsl"));
		let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
			label: Some("Surface viewport"),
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
					format: TextureFormat::Bgra8Unorm,
					blend: overlay.then_some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
					write_mask: ColorWrites::ALL,
				})],
			}),
			primitive: Default::default(),
			multisample: Default::default(),
			depth_stencil: None,
			multiview_mask: None,
			cache: None,
		});
		let sampler = device.create_sampler(&SamplerDescriptor {
			mag_filter: FilterMode::Linear,
			min_filter: FilterMode::Linear,
			..Default::default()
		});
		let uniform = device.create_buffer(&BufferDescriptor {
			label: Some("Source rectangle"),
			size: 48,
			usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		Self {
			overlay,
			pipeline,
			sampler,
			uniform,
			input: None,
			last_uniform: None,
		}
	}
	/// Uploads `frame` and records a draw. Callers must submit before calling
	/// `draw` or `paint` again on the same `Scaler` because `uniform` and
	/// `input` are updated through `queue.write_*`.
	pub fn draw(
		&mut self,
		encoder: &mut CommandEncoder,
		device: &Device,
		queue: &Queue,
		target: (&TextureView, (u32, u32)),
		frame: &(u32, u32, Vec<u8>),
		blit: Blit,
	) {
		self.draw_rounded(encoder, device, queue, target, frame, blit, None);
	}
	#[expect(
		clippy::too_many_arguments,
		reason = "keeps draw_rounded aligned with draw without allocating"
	)]
	pub(super) fn draw_rounded(
		&mut self,
		encoder: &mut CommandEncoder,
		device: &Device,
		queue: &Queue,
		target: (&TextureView, (u32, u32)),
		frame: &(u32, u32, Vec<u8>),
		blit: Blit,
		rounding: Option<(super::region::Region, f32)>,
	) {
		self.upload(device, queue, frame);
		if let Some((_, group)) = self.input.as_ref().map(|(_, g)| ((), g.clone())) {
			self.paint_rounded(
				encoder, queue, target.0, target.1, &group, blit, None, rounding,
			);
		}
	}
	pub(super) fn take_group(&mut self) -> Option<BindGroup> {
		self.input.take().map(|(_, group)| group)
	}
	pub(super) fn bind_view(&self, device: &Device, view: &TextureView) -> BindGroup {
		device.create_bind_group(&BindGroupDescriptor {
			label: Some("DMA-BUF input"),
			layout: &self.pipeline.get_bind_group_layout(0),
			entries: &[
				BindGroupEntry {
					binding: 0,
					resource: BindingResource::TextureView(view),
				},
				BindGroupEntry {
					binding: 1,
					resource: BindingResource::Sampler(&self.sampler),
				},
				BindGroupEntry {
					binding: 2,
					resource: self.uniform.as_entire_binding(),
				},
			],
		})
	}
	pub(super) fn upload(&mut self, device: &Device, queue: &Queue, frame: &(u32, u32, Vec<u8>)) {
		let (w, h, pixels) = frame;
		let size = Extent3d {
			width: *w,
			height: *h,
			depth_or_array_layers: 1,
		};
		if self.input.as_ref().is_some_and(|(t, _)| t.size() != size) {
			self.input = None;
		}
		let (texture, _) = self.input.get_or_insert_with(|| {
			let texture = device.create_texture(&TextureDescriptor {
				label: Some("Viewport input"),
				size,
				mip_level_count: 1,
				sample_count: 1,
				dimension: TextureDimension::D2,
				format: TextureFormat::Bgra8Unorm,
				usage: TextureUsages::COPY_DST | TextureUsages::TEXTURE_BINDING,
				texture_binding_view_dimension: None,
				view_formats: &[],
			});
			let view = texture.create_view(&Default::default());
			let group = device.create_bind_group(&BindGroupDescriptor {
				label: None,
				layout: &self.pipeline.get_bind_group_layout(0),
				entries: &[
					BindGroupEntry {
						binding: 0,
						resource: BindingResource::TextureView(&view),
					},
					BindGroupEntry {
						binding: 1,
						resource: BindingResource::Sampler(&self.sampler),
					},
					BindGroupEntry {
						binding: 2,
						resource: self.uniform.as_entire_binding(),
					},
				],
			});
			(texture, group)
		});
		queue.write_texture(
			texture.as_image_copy(),
			pixels,
			TexelCopyBufferLayout {
				offset: 0,
				bytes_per_row: Some(w * 4),
				rows_per_image: None,
			},
			size,
		);
	}
	pub(super) fn paint(
		&mut self,
		encoder: &mut CommandEncoder,
		queue: &Queue,
		target_view: &TextureView,
		target_size: (u32, u32),
		group: &BindGroup,
		blit: Blit,
	) {
		self.paint_clipped(encoder, queue, target_view, target_size, group, blit, None);
	}
	#[expect(
		clippy::too_many_arguments,
		reason = "keeps paint_clipped allocation-free alongside paint"
	)]
	pub(super) fn paint_clipped(
		&mut self,
		encoder: &mut CommandEncoder,
		queue: &Queue,
		target_view: &TextureView,
		target_size: (u32, u32),
		group: &BindGroup,
		blit: Blit,
		clip_rect: Option<super::region::Region>,
	) {
		self.paint_rounded(
			encoder,
			queue,
			target_view,
			target_size,
			group,
			blit,
			clip_rect,
			None,
		);
	}
	/// Source-rectangle uniform values for `blit`, resolved against optional
	/// SDF rounding bounds. Pure in `blit`/`rounding`; no device state needed.
	fn uniform_values(blit: Blit, rounding: Option<(super::region::Region, f32)>) -> [f32; 12] {
		let [x, y, width, height] = blit.src;
		let [dw, dh] = blit.dst;
		let [left, top] = blit.origin.map(i64::from);
		let dx = width / dw as f32;
		let dy = height / dh as f32;
		let (frame, radius) = match rounding {
			Some((bounds, r)) if r > 0.0 => (
				[
					bounds.x as f32,
					bounds.y as f32,
					bounds.right as f32,
					bounds.bottom as f32,
				],
				r,
			),
			_ => ([0.0; 4], 0.0),
		};
		[
			x - left as f32 * dx,
			y - top as f32 * dy,
			dx,
			dy,
			frame[0],
			frame[1],
			frame[2],
			frame[3],
			f32::from(blit.opaque),
			radius,
			0.0,
			0.0,
		]
	}
	/// Upload the source-rectangle uniform only when it differs from the last
	/// one sent, avoiding redundant `queue.write_buffer` calls across clipped
	/// draws of the same blit.
	fn prepare_uniform(&mut self, queue: &Queue, values: [f32; 12]) {
		let bytes = values.map(f32::to_ne_bytes);
		if self.last_uniform.as_ref() != Some(&bytes) {
			queue.write_buffer(&self.uniform, 0, bytes.as_flattened());
			self.last_uniform = Some(bytes);
		}
	}
	#[expect(
		clippy::too_many_arguments,
		reason = "keeps paint_rounded aligned with paint without allocating"
	)]
	pub(super) fn paint_rounded(
		&mut self,
		encoder: &mut CommandEncoder,
		queue: &Queue,
		target_view: &TextureView,
		target_size: (u32, u32),
		group: &BindGroup,
		blit: Blit,
		clip_rect: Option<super::region::Region>,
		rounding: Option<(super::region::Region, f32)>,
	) {
		let values = Self::uniform_values(blit, rounding);
		self.prepare_uniform(queue, values);
		let [left, top] = blit.origin.map(i64::from);
		let [dw, dh] = blit.dst;
		let mut x0 = left.max(0);
		let mut y0 = top.max(0);
		let mut x1 = (left + i64::from(dw.min(blit.clip[0]))).min(i64::from(target_size.0));
		let mut y1 = (top + i64::from(dh.min(blit.clip[1]))).min(i64::from(target_size.1));
		if let Some(clip) = clip_rect {
			x0 = x0.max(i64::from(clip.x));
			y0 = y0.max(i64::from(clip.y));
			x1 = x1.min(i64::from(clip.right));
			y1 = y1.min(i64::from(clip.bottom));
		}
		if x0 >= x1 || y0 >= y1 {
			return;
		}
		let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
			color_attachments: &[Some(RenderPassColorAttachment {
				view: target_view,
				depth_slice: None,
				resolve_target: None,
				ops: Operations {
					load: if self.overlay {
						LoadOp::Load
					} else {
						LoadOp::Clear(Color::BLACK)
					},
					store: StoreOp::Store,
				},
			})],
			..Default::default()
		});
		pass.set_pipeline(&self.pipeline);
		pass.set_bind_group(0, group, &[]);
		pass.set_scissor_rect(x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32);
		pass.draw(0..3, 0..1);
	}
}

pub(super) struct Clear(RenderPipeline);
impl Clear {
	pub fn new(device: &Device) -> Self {
		let shader = device.create_shader_module(include_wgsl!("blit.wgsl"));
		Self(device.create_render_pipeline(&RenderPipelineDescriptor {
			label: Some("Clear damaged tile"),
			layout: None,
			vertex: VertexState {
				module: &shader,
				entry_point: Some("vertex"),
				compilation_options: Default::default(),
				buffers: &[],
			},
			fragment: Some(FragmentState {
				module: &shader,
				entry_point: Some("clear_tile"),
				compilation_options: Default::default(),
				targets: &[Some(TextureFormat::Bgra8Unorm.into())],
			}),
			primitive: Default::default(),
			multisample: Default::default(),
			depth_stencil: None,
			multiview_mask: None,
			cache: None,
		}))
	}
	pub fn draw(
		&self,
		encoder: &mut CommandEncoder,
		target_view: &TextureView,
		rect: super::region::Region,
	) {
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
		pass.set_pipeline(&self.0);
		pass.set_scissor_rect(rect.x, rect.y, rect.size().width, rect.size().height);
		pass.draw(0..3, 0..1);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::scanout::{Scanout, region::Region};

	#[test]
	fn test_blit_rounded_corner_clips_outside_sdf() -> crate::Result<()> {
		let Ok(mut output) = Scanout::new(32, 32) else {
			return Ok(());
		};
		let bg = (32, 32, [0, 0, 200, 255].repeat(32 * 32));
		let fg = (32, 32, [255, 255, 255, 255].repeat(32 * 32));
		let bounds = Region {
			x: 0,
			y: 0,
			right: 32,
			bottom: 32,
		};
		let blit = Blit {
			opaque: true,
			src: [0.0, 0.0, 32.0, 32.0],
			dst: [32, 32],
			origin: [0, 0],
			clip: [32, 32],
		};

		// Rounded blit keeps outer corner equal to background with no dark halo.
		output.upload(Some(&bg), None);
		let mut scaler = Scaler::new(&output.device, true);
		let mut encoder = output.device.create_command_encoder(&Default::default());
		scaler.draw_rounded(
			&mut encoder,
			&output.device,
			&output.queue,
			(&output.image_view, (32, 32)),
			&fg,
			blit,
			Some((bounds, 12.0)),
		);
		output.queue.submit([encoder.finish()]);
		let mut pixels = [0u8; 32 * 32 * 4];
		output.render(None, None, &mut pixels, 128, None, false)?;
		let px = |x: usize, y: usize| {
			let i = (y * 32 + x) * 4;
			[pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
		};
		assert_eq!(px(0, 0), [0, 0, 200, 255]);
		assert_eq!(px(16, 16), [255, 255, 255, 255]);
		// Every pixel must have monotonic red/blue blend (no black fringe).
		for p in pixels.as_chunks::<4>().0 {
			assert!(p[2] >= 200, "unexpected dark corner fringe: {p:?}");
		}

		// radius = 0 leaves the entire rect filled bit-identically.
		output.upload(Some(&bg), None);
		let mut encoder = output.device.create_command_encoder(&Default::default());
		scaler.draw_rounded(
			&mut encoder,
			&output.device,
			&output.queue,
			(&output.image_view, (32, 32)),
			&fg,
			blit,
			None,
		);
		output.queue.submit([encoder.finish()]);
		let mut square = [0u8; 32 * 32 * 4];
		output.render(None, None, &mut square, 128, None, false)?;
		assert_eq!(&square[0..4], &[255, 255, 255, 255]);
		Ok(())
	}

	#[test]
	fn test_blit_paint_rounded_updates_uniform_across_origins() -> crate::Result<()> {
		let Ok(mut output) = Scanout::new(32, 32) else {
			return Ok(());
		};
		let bg = (32, 32, [0, 0, 200, 255].repeat(32 * 32));
		// 12x12 image split vertically: left half green, right half red (BGRA).
		let mut fg_pixels = Vec::with_capacity(12 * 12 * 4);
		for _y in 0..12 {
			for x in 0..12 {
				if x < 6 {
					fg_pixels.extend_from_slice(&[0, 255, 0, 255]);
				} else {
					fg_pixels.extend_from_slice(&[0, 0, 255, 255]);
				}
			}
		}
		let fg = (12, 12, fg_pixels);
		let mut scaler = Scaler::new(&output.device, true);
		scaler.upload(&output.device, &output.queue, &fg);
		let group = scaler.take_group().ok_or("missing scaler bind group")?;

		// Draw once at origin (0, 0).
		let blit_a = Blit {
			opaque: true,
			src: [0.0, 0.0, 12.0, 12.0],
			dst: [12, 12],
			origin: [0, 0],
			clip: [12, 12],
		};
		let bounds_a = Region {
			x: 0,
			y: 0,
			right: 12,
			bottom: 12,
		};
		output.upload(Some(&bg), None);
		let mut encoder = output.device.create_command_encoder(&Default::default());
		scaler.paint_rounded(
			&mut encoder,
			&output.queue,
			&output.image_view,
			(32, 32),
			&group,
			blit_a,
			None,
			Some((bounds_a, 4.0)),
		);
		output.queue.submit([encoder.finish()]);

		// Move to (12, 8) using the same Scaler via paint_rounded directly.
		let blit_b = Blit {
			origin: [12, 8],
			..blit_a
		};
		let bounds_b = Region {
			x: 12,
			y: 8,
			right: 24,
			bottom: 20,
		};
		output.upload(Some(&bg), None);
		let mut encoder = output.device.create_command_encoder(&Default::default());
		scaler.paint_rounded(
			&mut encoder,
			&output.queue,
			&output.image_view,
			(32, 32),
			&group,
			blit_b,
			None,
			Some((bounds_b, 4.0)),
		);
		output.queue.submit([encoder.finish()]);

		let mut pixels = [0u8; 32 * 32 * 4];
		output.render(None, None, &mut pixels, 128, None, false)?;
		let px = |x: usize, y: usize| {
			let i = (y * 32 + x) * 4;
			[pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
		};
		// Old origin stays background; moved interior shows green on left, red on right.
		assert_eq!(px(6, 6), [0, 0, 200, 255]);
		assert_eq!(px(15, 14), [0, 255, 0, 255]);
		assert_eq!(px(21, 14), [0, 0, 255, 255]);
		// Outer corner of moved window stays background.
		assert_eq!(px(12, 8), [0, 0, 200, 255]);
		Ok(())
	}
}

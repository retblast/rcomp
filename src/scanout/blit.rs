use crate::scale::Blit;
use wgpu::*;

pub struct Scaler {
	pipeline: RenderPipeline,
	sampler: Sampler,
	uniform: Buffer,
	input: Option<(Texture, BindGroup)>,
}
impl Scaler {
	pub fn new(device: &Device) -> Self {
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
				targets: &[Some(TextureFormat::Bgra8Unorm.into())],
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
			size: 16,
			usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		Self {
			pipeline,
			sampler,
			uniform,
			input: None,
		}
	}
	pub fn draw(
		&mut self,
		device: &Device,
		queue: &Queue,
		target: &Texture,
		frame: &(u32, u32, Vec<u8>),
		blit: Blit,
	) {
		let (w, h, pixels) = frame;
		let size = Extent3d {
			width: *w,
			height: *h,
			depth_or_array_layers: 1,
		};
		if self.input.as_ref().is_some_and(|(t, _)| t.size() != size) {
			self.input = None;
		}
		let (texture, group) = self.input.get_or_insert_with(|| {
			let texture = device.create_texture(&TextureDescriptor {
				label: Some("Viewport input"),
				size,
				mip_level_count: 1,
				sample_count: 1,
				dimension: TextureDimension::D2,
				format: TextureFormat::Bgra8Unorm,
				usage: TextureUsages::COPY_DST | TextureUsages::TEXTURE_BINDING,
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
		let [x, y, width, height] = blit.src;
		let [dw, dh] = blit.dst;
		let values = [x, y, width / dw as f32, height / dh as f32].map(f32::to_ne_bytes);
		queue.write_buffer(&self.uniform, 0, values.as_flattened());
		let mut encoder = device.create_command_encoder(&Default::default());
		let view = target.create_view(&Default::default());
		{
			let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
				color_attachments: &[Some(RenderPassColorAttachment {
					view: &view,
					depth_slice: None,
					resolve_target: None,
					ops: Operations {
						load: LoadOp::Clear(Color::BLACK),
						store: StoreOp::Store,
					},
				})],
				..Default::default()
			});
			pass.set_pipeline(&self.pipeline);
			pass.set_bind_group(0, &*group, &[]);
			pass.set_scissor_rect(0, 0, dw.min(target.width()), dh.min(target.height()));
			pass.draw(0..3, 0..1);
		}
		queue.submit([encoder.finish()]);
	}
}

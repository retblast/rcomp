//! Vulkan staging path for KMS devices without shared render buffers.
mod blit;
use crate::Result;
use wgpu::{self as gpu, TextureUsages as Usage};

pub struct Scanout {
	scaler: Option<blit::Scaler>,
	device: gpu::Device,
	queue: gpu::Queue,
	image: gpu::Texture,
	staging: gpu::Buffer,
	stride: u32,
}

impl Scanout {
	pub fn new(width: u32, height: u32) -> Result<Self> {
		let mut desc = gpu::InstanceDescriptor::new_without_display_handle();
		desc.backends = gpu::Backends::VULKAN;
		let instance = gpu::Instance::new(desc);
		let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
		eprintln!("Vulkan: {}", adapter.get_info().name);
		let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
		let image = device.create_texture(&gpu::TextureDescriptor {
			label: Some("KMS output"),
			size: gpu::Extent3d {
				width,
				height,
				depth_or_array_layers: 1,
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: gpu::TextureDimension::D2,
			format: gpu::TextureFormat::Bgra8Unorm,
			usage: Usage::COPY_SRC | Usage::COPY_DST | Usage::RENDER_ATTACHMENT,
			view_formats: &[],
		});
		let stride = (width * 4).next_multiple_of(gpu::COPY_BYTES_PER_ROW_ALIGNMENT);
		let staging = device.create_buffer(&gpu::BufferDescriptor {
			label: Some("KMS readback"),
			size: u64::from(stride) * u64::from(height),
			usage: gpu::BufferUsages::MAP_READ | gpu::BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		Ok(Self {
			scaler: None,
			device,
			queue,
			image,
			staging,
			stride,
		})
	}

	pub fn render(
		&mut self,
		frame: Option<&(u32, u32, Vec<u8>)>,
		blit: Option<crate::scale::Blit>,
		target: &mut [u8],
		pitch: usize,
	) -> Result<()> {
		let size = self.image.size();
		if let (Some(frame), Some(blit)) = (frame, blit) {
			self.scaler
				.get_or_insert_with(|| blit::Scaler::new(&self.device))
				.draw(&self.device, &self.queue, &self.image, frame, blit);
		} else {
			if frame.is_none_or(|(w, h, _)| *w < size.width || *h < size.height) {
				let mut clear = self.device.create_command_encoder(&Default::default());
				let view = self.image.create_view(&Default::default());
				clear.begin_render_pass(&gpu::RenderPassDescriptor {
					color_attachments: &[Some(gpu::RenderPassColorAttachment {
						view: &view,
						resolve_target: None,
						depth_slice: None,
						ops: gpu::Operations {
							load: gpu::LoadOp::Clear(gpu::Color::BLACK),
							store: gpu::StoreOp::Store,
						},
					})],
					..Default::default()
				});
				self.queue.submit([clear.finish()]);
			}
			if let Some((w, h, pixels)) = frame {
				self.queue.write_texture(
					self.image.as_image_copy(),
					pixels,
					gpu::TexelCopyBufferLayout {
						offset: 0,
						bytes_per_row: Some(w * 4),
						rows_per_image: None,
					},
					gpu::Extent3d {
						width: size.width.min(*w),
						height: size.height.min(*h),
						depth_or_array_layers: 1,
					},
				);
			}
		}
		let mut encoder = self.device.create_command_encoder(&Default::default());
		encoder.copy_texture_to_buffer(
			self.image.as_image_copy(),
			gpu::TexelCopyBufferInfo {
				buffer: &self.staging,
				layout: gpu::TexelCopyBufferLayout {
					offset: 0,
					bytes_per_row: Some(self.stride),
					rows_per_image: None,
				},
			},
			size,
		);
		self.queue.submit([encoder.finish()]);
		let slice = self.staging.slice(..);
		let (tx, rx) = std::sync::mpsc::sync_channel(1);
		slice.map_async(gpu::MapMode::Read, move |outcome| {
			let _ = tx.send(outcome);
		});
		self.device.poll(gpu::PollType::wait_indefinitely())?;
		rx.recv()??;
		let pixels = slice.get_mapped_range()?;
		let row = size.width as usize * 4;
		for (dst, src) in target
			.chunks_exact_mut(pitch)
			.zip(pixels.chunks_exact(self.stride as usize))
		{
			dst[..row].copy_from_slice(&src[..row]);
		}
		drop(pixels);
		self.staging.unmap();
		Ok(())
	}
}

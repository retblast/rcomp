use crate::Result;
use std::sync::Arc;
use wgpu::{self as gpu, CurrentSurfaceTexture as Frame};
use winit::window::Window;
pub struct Gpu {
	pub window: Arc<Window>,
	surface: gpu::Surface<'static>,
	pub config: gpu::SurfaceConfiguration,
	device: gpu::Device,
	queue: gpu::Queue,
	stats: bool,
}
impl Gpu {
	pub fn new(window: Arc<Window>) -> Result<Self> {
		let mut desc = gpu::InstanceDescriptor::new_without_display_handle();
		desc.backends = gpu::Backends::VULKAN;
		let instance = gpu::Instance::new(desc);
		let surface = instance.create_surface(window.clone())?;
		let adapter = pollster::block_on(instance.request_adapter(&gpu::RequestAdapterOptions {
			compatible_surface: Some(&surface),
			..Default::default()
		}))?;
		eprintln!("Vulkan: {}", adapter.get_info().name);
		let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
		let s = window.inner_size();
		let mut config = surface
			.get_default_config(&adapter, s.width.max(1), s.height.max(1))
			.ok_or("no Vulkan surface configuration")?;
		let caps = surface.get_capabilities(&adapter);
		if !caps.usages.contains(gpu::TextureUsages::COPY_DST) {
			return Err("Vulkan surface lacks transfer destination support".into());
		}
		config.format = caps
			.formats
			.into_iter()
			.find(|f| {
				matches!(
					f,
					gpu::TextureFormat::Bgra8Unorm | gpu::TextureFormat::Bgra8UnormSrgb
				)
			})
			.ok_or("no BGRA swapchain")?;
		config.usage |= gpu::TextureUsages::COPY_DST;
		surface.configure(&device, &config);
		Ok(Self {
			window,
			surface,
			config,
			device,
			queue,
			stats: std::env::var_os("RCOMP_FRAME_STATS").is_some(),
		})
	}
	pub fn resize(&mut self, w: u32, h: u32) {
		self.config.width = w;
		self.config.height = h;
		self.surface.configure(&self.device, &self.config);
	}
	pub fn draw(&self, pixels: Option<&(u32, u32, Vec<u8>)>) -> Result<bool> {
		let start = std::time::Instant::now();
		let frame = match self.surface.get_current_texture() {
			Frame::Success(f) | Frame::Suboptimal(f) => f,
			Frame::Outdated | Frame::Lost => {
				self.surface.configure(&self.device, &self.config);
				return Ok(false);
			}
			Frame::Occluded => return Ok(true),
			Frame::Timeout => return Ok(false),
			Frame::Validation => return Err("Vulkan surface validation failed".into()),
		};
		let mut bytes = 0;
		let (width, height) = (self.config.width, self.config.height);
		if pixels.is_none_or(|(w, h, _)| *w < width || *h < height) {
			let mut encoder = self.device.create_command_encoder(&Default::default());
			let view = frame.texture.create_view(&Default::default());
			encoder.begin_render_pass(&gpu::RenderPassDescriptor {
				color_attachments: &[Some(gpu::RenderPassColorAttachment {
					view: &view,
					depth_slice: None,
					resolve_target: None,
					ops: gpu::Operations {
						load: gpu::LoadOp::Clear(gpu::Color::BLACK),
						store: gpu::StoreOp::Store,
					},
				})],
				..Default::default()
			});
			self.queue.submit([encoder.finish()]);
		}
		if let Some((w, h, data)) = pixels {
			let size = gpu::Extent3d {
				width: width.min(*w),
				height: height.min(*h),
				depth_or_array_layers: 1,
			};
			bytes = size.width * size.height * 4;
			self.queue.write_texture(
				frame.texture.as_image_copy(),
				data,
				gpu::TexelCopyBufferLayout {
					offset: 0,
					bytes_per_row: Some(w * 4),
					rows_per_image: None,
				},
				size,
			);
			self.queue.submit([]);
		}
		self.window.pre_present_notify();
		self.queue.present(frame);
		if self.stats {
			eprintln!(
				"present upload_bytes={bytes} submit_us={}",
				start.elapsed().as_micros()
			)
		}
		Ok(true)
	}
}

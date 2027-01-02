//! Vulkan staging path for KMS devices without shared render buffers.
mod blit;
mod color_pass;
pub(crate) mod dmabuf;
mod ink_hint;
mod kawase;
mod panels;
mod region;
mod rim;
mod shadow;
pub(crate) mod slide;
mod tone;
use crate::Result;
use std::time::{Duration, Instant};
use wgpu::{self as gpu, TextureUsages as Usage};

// A lost GPU fence must not block the compositor thread forever.
const COPY_TIMEOUT: Duration = Duration::from_secs(2);

fn remaining_wait(deadline: Instant, now: Instant) -> Option<Duration> {
	deadline
		.checked_duration_since(now)
		.filter(|wait| !wait.is_zero())
}

fn needs_clear_for_direct(blit: crate::scale::Blit, size: (u32, u32)) -> bool {
	if !blit.opaque {
		// Clear stale content before blending a translucent frame; never
		// blend over the previous frame's pixels.
		return true;
	}
	let covers_x = blit.origin[0] <= 0
		&& i64::from(blit.origin[0]) + i64::from(blit.dst[0]) >= i64::from(size.0);
	let covers_y = blit.origin[1] <= 0
		&& i64::from(blit.origin[1]) + i64::from(blit.dst[1]) >= i64::from(size.1);
	!(covers_x && covers_y)
}

/// Fit `blit` inside `tile` preserving aspect ratio, centering it
/// within `blit.origin`..`blit.origin + tile`. Used to render collapsed
/// shrinkable tiles as filtered thumbnails instead of cropping them.
fn fit_blit_to_tile(blit: &mut crate::scale::Blit, tile: [u32; 2]) {
	let [dst_w, dst_h] = blit.dst;
	let [tile_w, tile_h] = tile;
	if dst_w == 0 || dst_h == 0 || tile_w == 0 || tile_h == 0 {
		return;
	}
	let scale = (f64::from(tile_w) / f64::from(dst_w))
		.min(f64::from(tile_h) / f64::from(dst_h))
		.min(1.0);
	let fit_w = ((f64::from(dst_w) * scale).round() as u32)
		.max(1)
		.min(tile_w);
	let fit_h = ((f64::from(dst_h) * scale).round() as u32)
		.max(1)
		.min(tile_h);
	blit.dst = [fit_w, fit_h];
	blit.origin[0] = blit.origin[0].saturating_add(((tile_w - fit_w) / 2) as i32);
	blit.origin[1] = blit.origin[1].saturating_add(((tile_h - fit_h) / 2) as i32);
}

pub struct Overlay {
	pub frame: (u32, u32, Vec<u8>),
	pub origin: (i32, i32),
}

struct LowerLayer {
	texture: gpu::Texture,
	source: Option<gpu::BindGroup>,
}

pub struct Scanout {
	pub previews: slide::Cache,
	panels: panels::Cache,
	dmabufs: dmabuf::Cache,
	pyramid: Option<kawase::Pyramid>,
	rim_pass: rim::RimPass,
	shadow_pass: shadow::ShadowPass,
	tone_sampler: tone::ToneSampler,
	ink_hint_sampler: ink_hint::InkHintSampler,
	color_pass: color_pass::ColorPass,
	color_source: crate::color::SourceColorState,
	color_output: crate::color::OutputColorState,
	color_bpc: u8,
	color_dither: crate::color::DitherMode,
	last_apply_color: bool,
	preferences: meniscus_core::theme::Preferences,
	cursor_light: Option<(f64, f64)>,
	history: region::History,
	backdrop_cache: kawase::BackdropCache,
	lower: Option<LowerLayer>,
	tile_images: Vec<Option<region::Region>>,
	last_rim_boxes: Vec<Option<region::Region>>,
	last_panel_bounds: Vec<(
		smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
		region::Region,
	)>,
	clear: Option<blit::Clear>,
	pub(crate) stats: bool,
	overlay: Option<blit::Scaler>,
	underlay: Option<gpu::Texture>,
	saved: Option<(gpu::Origin3d, gpu::Extent3d)>,
	scaler: Option<blit::Scaler>,
	device: gpu::Device,
	queue: gpu::Queue,
	image: gpu::Texture,
	image_view: gpu::TextureView,
	staging: gpu::Buffer,
	stride: u32,
}

impl Scanout {
	pub fn new(width: u32, height: u32) -> Result<Self> {
		let mut desc = gpu::InstanceDescriptor::new_without_display_handle();
		desc.backends = gpu::Backends::VULKAN;
		let instance = gpu::Instance::new(desc);
		let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
		// wgpu 0.31 has no DMA-BUF feature flag; import availability is
		// reported by the Vulkan backend at import time.
		eprintln!("Vulkan: {}", adapter.get_info().name);
		let required_features = gpu::Features::empty();
		let (device, queue) = pollster::block_on(adapter.request_device(&gpu::DeviceDescriptor {
			required_features,
			..Default::default()
		}))?;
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
			usage: Usage::COPY_SRC
				| Usage::COPY_DST
				| Usage::RENDER_ATTACHMENT
				| Usage::TEXTURE_BINDING,
			texture_binding_view_dimension: None,
			view_formats: &[],
		});
		let image_view = image.create_view(&Default::default());
		let stride = (width * 4).next_multiple_of(gpu::COPY_BYTES_PER_ROW_ALIGNMENT);
		let staging = device.create_buffer(&gpu::BufferDescriptor {
			label: Some("KMS readback"),
			size: u64::from(stride) * u64::from(height),
			usage: gpu::BufferUsages::MAP_READ | gpu::BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		let color_pass = color_pass::ColorPass::new(
			&device,
			&queue,
			width,
			height,
			gpu::TextureFormat::Bgra8Unorm,
		);
		let rim_pass = rim::RimPass::new(&device, gpu::TextureFormat::Bgra8Unorm);
		let shadow_pass = shadow::ShadowPass::new(&device, gpu::TextureFormat::Bgra8Unorm);
		let tone_sampler = tone::ToneSampler::new(&device);
		let ink_hint_sampler = ink_hint::InkHintSampler::new(&device);
		Ok(Self {
			scaler: None,
			previews: Default::default(),
			panels: Default::default(),
			dmabufs: Default::default(),
			pyramid: None,
			rim_pass,
			shadow_pass,
			tone_sampler,
			ink_hint_sampler,
			color_pass,
			color_source: crate::color::SourceColorState::srgb_default(),
			color_output: crate::color::OutputColorState::sdr_default(),
			color_bpc: 8,
			color_dither: crate::color::DitherMode::None,
			last_apply_color: false,
			preferences: meniscus_core::theme::Preferences {
				compositor_blur: meniscus_core::theme::BlurCapability::Supported,
				..Default::default()
			},
			cursor_light: None,
			history: Default::default(),
			backdrop_cache: Default::default(),
			lower: None,
			tile_images: Vec::new(),
			last_rim_boxes: Vec::new(),
			last_panel_bounds: Vec::new(),
			clear: None,
			stats: std::env::var_os("RCOMP_FRAME_STATS").is_some_and(|v| v != "0" && !v.is_empty()),
			overlay: None,
			underlay: None,
			saved: None,
			device,
			queue,
			image,
			image_view,
			staging,
			stride,
		})
	}

	pub fn set_color_state(
		&mut self,
		source: crate::color::SourceColorState,
		output: crate::color::OutputColorState,
		target_bpc: u8,
		dither: crate::color::DitherMode,
	) {
		self.color_source = source;
		self.color_output = output;
		self.color_bpc = target_bpc;
		self.color_dither = dither;
	}

	fn wait_device(&self, deadline: Instant, operation: &str) -> Result<()> {
		loop {
			let Some(wait) = remaining_wait(deadline, Instant::now()) else {
				return Err(format!(
					"{operation} timed out after {} ms",
					COPY_TIMEOUT.as_millis()
				)
				.into());
			};
			match self.device.poll(gpu::PollType::Wait {
				submission_index: None,
				timeout: Some(wait),
			}) {
				Ok(_) => return Ok(()),
				Err(gpu::PollError::Timeout) => {}
				Err(error) => {
					return Err(format!("{operation} poll failed: {error}").into());
				}
			}
		}
	}

	fn mapped_pixels(&self) -> Result<gpu::BufferView> {
		let slice = self.staging.slice(..);
		let (tx, rx) = std::sync::mpsc::sync_channel(1);
		slice.map_async(gpu::MapMode::Read, move |outcome| {
			let _ = tx.send(outcome);
		});
		let deadline = Instant::now() + COPY_TIMEOUT;
		self.wait_device(deadline, "GPU readback")?;
		match rx.try_recv() {
			Ok(outcome) => outcome?,
			// The map callback runs during the successful poll. Bound the wait
			// anyway so an unexpected driver ordering cannot block the thread.
			Err(std::sync::mpsc::TryRecvError::Empty) => {
				let wait = remaining_wait(deadline, Instant::now())
					.ok_or("GPU readback timed out waiting for map callback")?;
				rx.recv_timeout(wait)??;
			}
			Err(std::sync::mpsc::TryRecvError::Disconnected) => {
				return Err("GPU readback map callback dropped".into());
			}
		}
		let pixels = slice.get_mapped_range()?;
		Ok(pixels)
	}

	// Read only the saved software cursor footprint. The full KMS buffer
	// remains untouched, and normal presentation needs no extra copies.
	pub fn saved_underlay(&self, region: crate::screencopy::Region) -> Result<Option<Overlay>> {
		let Some((origin, size)) = self.saved else {
			return Ok(None);
		};
		if region.x >= origin.x + size.width
			|| region.y >= origin.y + size.height
			|| region.x + region.w <= origin.x
			|| region.y + region.h <= origin.y
		{
			return Ok(None);
		}
		let texture = self
			.underlay
			.as_ref()
			.ok_or("missing software cursor background")?;
		let mut encoder = self.device.create_command_encoder(&Default::default());
		encoder.copy_texture_to_buffer(
			texture.as_image_copy(),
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
		let pixels = self.mapped_pixels()?;
		let mut data = Vec::with_capacity((size.width * size.height * 4) as usize);
		for row in pixels
			.chunks_exact(self.stride as usize)
			.take(size.height as usize)
		{
			data.extend_from_slice(&row[..size.width as usize * 4]);
		}
		drop(pixels);
		self.staging.unmap();
		for pixel in data.as_chunks_mut::<4>().0 {
			pixel[3] = 255;
		}
		Ok(Some(Overlay {
			origin: (origin.x as i32, origin.y as i32),
			frame: (size.width, size.height, data),
		}))
	}

	pub fn import_scanout_target(
		&self,
		fd: std::os::unix::io::OwnedFd,
		width: u32,
		height: u32,
		stride: u64,
	) -> Result<gpu::Texture> {
		dmabuf::import_target(&self.device, fd, width, height, stride)
	}

	pub fn render(
		&mut self,
		frame: Option<&(u32, u32, Vec<u8>)>,
		blit: Option<crate::scale::Blit>,
		target: &mut [u8],
		pitch: usize,
		overlay: Option<&Overlay>,
		refresh: bool,
	) -> Result<()> {
		self.render_with_target(frame, blit, Some((target, pitch)), None, overlay, refresh)
	}

	pub fn render_to_dmabuf(
		&mut self,
		frame: Option<&(u32, u32, Vec<u8>)>,
		blit: Option<crate::scale::Blit>,
		target_tex: &gpu::Texture,
		overlay: Option<&Overlay>,
		refresh: bool,
	) -> Result<()> {
		self.render_with_target(frame, blit, None, Some(target_tex), overlay, refresh)
	}

	fn render_with_target(
		&mut self,
		frame: Option<&(u32, u32, Vec<u8>)>,
		blit: Option<crate::scale::Blit>,
		cpu_target: Option<(&mut [u8], usize)>,
		gpu_target: Option<&gpu::Texture>,
		overlay: Option<&Overlay>,
		refresh: bool,
	) -> Result<()> {
		let size = self.image.size();
		if refresh {
			// A lock frame or standalone upload replaces the composed scene.
			self.lower = None;
			self.tile_images.clear();
			self.upload(frame, blit);
			self.history.add(region::Region::full(size));
		}
		// Save only the covered rectangle. Restore it after the staging copy so
		// cursor-only frames can reuse the clean application texture.
		let mut encoder = self.device.create_command_encoder(&Default::default());
		let covered = overlay.and_then(|layer| {
			let (x, y) = layer.origin;
			let (w, h, _) = &layer.frame;
			let origin = gpu::Origin3d {
				x: x.max(0) as u32,
				y: y.max(0) as u32,
				z: 0,
			};
			let width = (x.saturating_add(*w as i32).max(0) as u32)
				.min(size.width)
				.saturating_sub(origin.x);
			let height = (y.saturating_add(*h as i32).max(0) as u32)
				.min(size.height)
				.saturating_sub(origin.y);
			if width == 0 || height == 0 {
				return None;
			}
			let rect = gpu::Extent3d {
				width,
				height,
				depth_or_array_layers: 1,
			};
			if self
				.underlay
				.as_ref()
				.is_some_and(|tex| tex.width() < *w || tex.height() < *h)
			{
				self.underlay = None;
			}
			let backup = self.underlay.get_or_insert_with(|| {
				self.device.create_texture(&gpu::TextureDescriptor {
					label: Some("Cursor background"),
					size: gpu::Extent3d {
						width: *w,
						height: *h,
						depth_or_array_layers: 1,
					},
					mip_level_count: 1,
					sample_count: 1,
					dimension: gpu::TextureDimension::D2,
					format: gpu::TextureFormat::Bgra8Unorm,
					usage: Usage::COPY_SRC | Usage::COPY_DST,
					texture_binding_view_dimension: None,
					view_formats: &[],
				})
			});
			let mut region = self.image.as_image_copy();
			region.origin = origin;
			encoder.copy_texture_to_texture(region, backup.as_image_copy(), rect);
			Some((region, backup.as_image_copy(), rect))
		});
		self.saved = covered
			.as_ref()
			.map(|(region, _, size)| (region.origin, *size));
		if let Some(layer) = overlay {
			let (w, h, _) = &layer.frame;
			let (x, y) = layer.origin;
			let blit = crate::scale::Blit {
				opaque: false,
				src: [0., 0., *w as f32, *h as f32],
				origin: [x, y],
				clip: [*w, *h],
				dst: [*w, *h],
			};
			self.overlay
				.get_or_insert_with(|| blit::Scaler::new(&self.device, true))
				.draw(
					&mut encoder,
					&self.device,
					&self.queue,
					(&self.image_view, (size.width, size.height)),
					&layer.frame,
					blit,
				);
		}

		let overlay_rect = covered
			.as_ref()
			.map(|(origin_copy, _, extent)| region::Region {
				x: origin_copy.origin.x,
				y: origin_copy.origin.y,
				right: origin_copy.origin.x + extent.width,
				bottom: origin_copy.origin.y + extent.height,
			});
		let apply_color = self.color_source.primaries != self.color_output.primaries
			|| self.color_source.transfer != self.color_output.transfer
			|| self.color_output.night_light_kelvin != 6500
			|| (self.color_output.brightness.get() - 1.0).abs() > 1e-4
			|| self.color_output.calibration.enabled
			|| self.color_dither.uses_shader_dither();
		if self.last_apply_color != apply_color {
			self.history.invalidate();
			self.last_apply_color = apply_color;
		}
		let mut rect = self.history.advance(size, overlay_rect);
		let readback_tex = if apply_color {
			let full = region::Region::full(size);
			if self.color_dither == crate::color::DitherMode::ShaderTemporal {
				rect = full;
			}
			let scissor = (rect != full).then_some(rect);
			self.color_pass.encode_to_output(
				&mut encoder,
				&self.device,
				&self.queue,
				&self.image_view,
				scissor,
				color_pass::EncodeRequest {
					source_state: &self.color_source,
					output_state: &self.color_output,
					target_bpc: self.color_bpc,
					dither: self.color_dither,
				},
			)
		} else {
			&self.image
		};
		let mut source = readback_tex.as_image_copy();
		source.origin = rect.origin();
		let extent = rect.size();
		if let Some(dst_tex) = gpu_target {
			let mut dst = dst_tex.as_image_copy();
			dst.origin = rect.origin();
			encoder.copy_texture_to_texture(source, dst, extent);
			if let Some((region, backup, rect)) = covered {
				encoder.copy_texture_to_texture(backup, region, rect);
			}
			self.queue.submit([encoder.finish()]);
			// Wait for the DMA-BUF copy to finish before handing the dumb buffer
			// to KMS page_flip; imported external images are not guaranteed to
			// carry an implicit write fence on every driver. Fail the frame on
			// timeout instead of flipping an unfinished copy or tearing.
			self.wait_device(Instant::now() + COPY_TIMEOUT, "DMA-BUF copy sync")?;
			if self.stats {
				eprintln!(
					"KMS present=dmabuf_copy readback_bytes=0 rect={}x{}",
					extent.width, extent.height
				);
			}
			return Ok(());
		}
		let (target, pitch) = cpu_target.ok_or("missing scanout target")?;
		if self.stats {
			eprintln!(
				"KMS readback_bytes={}",
				u64::from(extent.width) * u64::from(extent.height) * 4
			);
		}
		encoder.copy_texture_to_buffer(
			source,
			gpu::TexelCopyBufferInfo {
				buffer: &self.staging,
				layout: gpu::TexelCopyBufferLayout {
					offset: 0,
					bytes_per_row: Some(self.stride),
					rows_per_image: None,
				},
			},
			extent,
		);
		if let Some((region, backup, rect)) = covered {
			encoder.copy_texture_to_texture(backup, region, rect);
		}
		self.queue.submit([encoder.finish()]);
		let pixels = self.mapped_pixels()?;
		let row = extent.width as usize * 4;
		let start = rect.x as usize * 4;
		for (dst, src) in target
			.chunks_exact_mut(pitch)
			.skip(rect.y as usize)
			.take(extent.height as usize)
			.zip(pixels.chunks_exact(self.stride as usize))
		{
			dst[start..start + row].copy_from_slice(&src[..row]);
		}
		drop(pixels);
		self.staging.unmap();
		Ok(())
	}
}

impl Scanout {
	fn upload(&mut self, frame: Option<&(u32, u32, Vec<u8>)>, blit: Option<crate::scale::Blit>) {
		let size = self.image.size();
		if let (Some(frame), Some(blit)) = (frame, blit) {
			let mut encoder = self.device.create_command_encoder(&Default::default());
			self.scaler
				.get_or_insert_with(|| blit::Scaler::new(&self.device, false))
				.draw(
					&mut encoder,
					&self.device,
					&self.queue,
					(&self.image_view, (size.width, size.height)),
					frame,
					blit,
				);
			self.queue.submit([encoder.finish()]);
		} else {
			if frame.is_none_or(|(w, h, _)| *w < size.width || *h < size.height) {
				let mut clear = self.device.create_command_encoder(&Default::default());
				clear.begin_render_pass(&gpu::RenderPassDescriptor {
					color_attachments: &[Some(gpu::RenderPassColorAttachment {
						view: &self.image_view,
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
	}
}

impl Scanout {
	pub fn can_import_dmabuf(&self, dmabuf: &smithay::backend::allocator::dmabuf::Dmabuf) -> bool {
		dmabuf::device_supports(&self.device) && dmabuf::can_import(dmabuf)
	}

	/// Import a standalone (fullscreen) DMA-BUF straight into `self.image`
	/// without CPU staging readback. Returns `false` if Vulkan import fails
	/// so the caller can fall back to `frame.copy()`.
	///
	/// This mutates `self.image` safely during triple-buffer `prepare_next`
	/// only because `render_to_dmabuf` waits for the prior DMA-BUF copy
	/// before returning.
	pub fn upload_direct(
		&mut self,
		direct: &std::rc::Rc<crate::direct::Frame>,
		blit: Option<crate::scale::Blit>,
	) -> bool {
		self.dmabufs.prune();
		let size = self.image.size();
		let scaler = self
			.overlay
			.get_or_insert_with(|| blit::Scaler::new(&self.device, true));
		let (tex_w, tex_h, opaque, group) =
			match self
				.dmabufs
				.get_or_import(&self.device, direct, |v| scaler.bind_view(&self.device, v))
			{
				Ok((tex, group)) => (tex.texture.width(), tex.texture.height(), tex.opaque, group),
				Err(err) => {
					if self.stats {
						eprintln!("KMS fullscreen dmabuf_import failed: {err}");
					}
					return false;
				}
			};
		let mut blit = blit.unwrap_or(crate::scale::Blit {
			opaque,
			src: [0., 0., tex_w as f32, tex_h as f32],
			dst: [tex_w, tex_h],
			origin: [0, 0],
			clip: [size.width, size.height],
		});
		blit.opaque = opaque;
		if blit.opaque {
			self.lower = None;
		}
		self.tile_images.clear();
		self.last_rim_boxes.clear();
		let mut encoder = self.device.create_command_encoder(&Default::default());
		// Clear only if the blitted frame does not cover the full output
		// or is transparent.
		if needs_clear_for_direct(blit, (size.width, size.height)) {
			encoder.begin_render_pass(&gpu::RenderPassDescriptor {
				color_attachments: &[Some(gpu::RenderPassColorAttachment {
					view: &self.image_view,
					resolve_target: None,
					depth_slice: None,
					ops: gpu::Operations {
						load: gpu::LoadOp::Clear(gpu::Color::BLACK),
						store: gpu::StoreOp::Store,
					},
				})],
				..Default::default()
			});
		}
		scaler.paint(
			&mut encoder,
			&self.queue,
			&self.image_view,
			(size.width, size.height),
			group,
			blit,
		);
		self.queue.submit([encoder.finish()]);
		self.history.add(region::Region::full(size));
		if self.stats {
			eprintln!("KMS fullscreen dmabuf_import=1 {tex_w}x{tex_h} upload_bytes=0");
		}
		true
	}
	fn retain_lower(&mut self, visible: bool) {
		if !visible {
			self.lower = None;
			return;
		}
		// Each output owns a fixed-size Scanout. Reuse its texture on full repaints.
		let lower = self.lower.get_or_insert_with(|| LowerLayer {
			texture: self.device.create_texture(&gpu::TextureDescriptor {
				label: Some("KMS lower layers"),
				size: self.image.size(),
				mip_level_count: 1,
				sample_count: 1,
				dimension: gpu::TextureDimension::D2,
				format: self.image.format(),
				usage: Usage::COPY_SRC | Usage::COPY_DST | Usage::TEXTURE_BINDING,
				texture_binding_view_dimension: None,
				view_formats: &[],
			}),
			source: None,
		});
		let mut encoder = self.device.create_command_encoder(&Default::default());
		encoder.copy_texture_to_texture(
			self.image.as_image_copy(),
			lower.texture.as_image_copy(),
			self.image.size(),
		);
		self.queue.submit([encoder.finish()]);
	}

	fn restore_tile(&mut self, encoder: &mut gpu::CommandEncoder, rect: region::Region) {
		self.history.add(rect);
		if let Some(lower) = &self.lower {
			let mut src = lower.texture.as_image_copy();
			let mut dst = self.image.as_image_copy();
			src.origin = rect.origin();
			dst.origin = rect.origin();
			encoder.copy_texture_to_texture(src, dst, rect.size());
		} else {
			self.clear
				.get_or_insert_with(|| blit::Clear::new(&self.device))
				.draw(encoder, &self.image_view, rect);
		}
	}

	pub fn compose_tiles(
		&mut self,
		scene: &crate::outputs::Scene,
		parked: &mut [crate::outputs::Parked],
		children: &crate::layers::WindowChildren,
	) {
		self.compose_tiles_inner(scene, parked, children, false);
	}

	/// Repaint only the border-glint tiles recorded in `scene.rim_tiles`.
	///
	/// Skips wallpaper clears, lower panels, drop shadows, and any upper
	/// panel (and its Kawase blur passes) that does not intersect a repainted
	/// tile. Returns `false` when the scene cannot be updated partially
	/// (for example in floating mode, with open popups, or before the first
	/// full composition), so the caller can fall back to `compose_tiles`.
	pub fn repaint_rim_only(
		&mut self,
		scene: &crate::outputs::Scene,
		parked: &mut [crate::outputs::Parked],
		children: &crate::layers::WindowChildren,
	) -> bool {
		let has_panel_popups = scene.panels.iter().any(|p| !p.popups.is_empty());
		if scene.floating
			|| scene.has_window_popups()
			|| has_panel_popups
			|| !scene.x11_overlays.is_empty()
			|| scene.rim_tiles.is_empty()
		{
			return false;
		}
		self.compose_tiles_inner(scene, parked, children, true)
	}

	pub fn drain_tone_samples(
		&mut self,
	) -> Vec<(
		smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
		u32,
		crate::material::ToneSample,
	)> {
		self.tone_sampler
			.drain(&self.device)
			.into_iter()
			.map(|p| (p.surface, p.region_id, p.sample))
			.collect()
	}

	fn finish_tone_frame(&mut self) {
		let mut encoder = self.device.create_command_encoder(&Default::default());
		self.tone_sampler.finish_encode(&mut encoder);
		self.queue.submit([encoder.finish()]);
		self.tone_sampler.after_submit();
	}

	pub fn drain_ink_hints(
		&mut self,
	) -> (
		Vec<crate::material::InkHintEvent>,
		Vec<crate::material::InkCoverageEvent>,
	) {
		let (hints, coverage) = self.ink_hint_sampler.drain(&self.device);
		let hints = hints
			.into_iter()
			.map(|p| (p.surface, p.region_id, p.sample))
			.collect();
		let coverage = coverage
			.into_iter()
			.map(|c| (c.surface, c.revision, c.sampled_count, c.requested_count))
			.collect();
		(hints, coverage)
	}

	fn finish_ink_hint_frame(&mut self) {
		let mut encoder = self.device.create_command_encoder(&Default::default());
		if self.ink_hint_sampler.finish_encode(&mut encoder) {
			self.queue.submit([encoder.finish()]);
			self.ink_hint_sampler.after_submit();
		}
	}

	/// Encode on-demand v8 ink hint samples for `surface` directly from the
	/// effective backdrop on `self.image_view` *before* the surface paints its
	/// own text/glyphs, preventing ink feedback loops.
	fn record_ink_hints_for_surface(
		&mut self,
		encoder: &mut gpu::CommandEncoder,
		surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
		blit: crate::scale::Blit,
		scale: f64,
	) {
		let (resolved, requested_count) = crate::material::ink_hint_requests(surface, blit, scale);
		if requested_count == 0 {
			return;
		}
		let (img_w, img_h) = (self.image.width(), self.image.height());
		if img_w == 0 || img_h == 0 {
			return;
		}
		let max_rev = resolved.iter().map(|r| r.revision).max().unwrap_or(0);
		let mut sampled_count = 0u32;
		let wf = img_w as f32;
		let hf = img_h as f32;
		for req in resolved {
			let [l, t, r, b] = req.rect;
			let uv = [
				(l as f32 / wf).clamp(0.0, 1.0),
				(t as f32 / hf).clamp(0.0, 1.0),
				(r as f32 / wf).clamp(0.0, 1.0),
				(b as f32 / hf).clamp(0.0, 1.0),
			];
			if self.ink_hint_sampler.encode_region(
				(&self.device, &self.queue),
				encoder,
				&self.image_view,
				uv,
				ink_hint::SlotKey {
					surface: req.surface,
					region_id: req.region_id,
					revision: req.revision,
				},
			) {
				sampled_count += 1;
			}
		}
		self.ink_hint_sampler.record_coverage(
			surface.clone(),
			max_rev,
			sampled_count,
			requested_count,
		);
	}

	fn compose_tiles_inner(
		&mut self,
		scene: &crate::outputs::Scene,
		parked: &mut [crate::outputs::Parked],
		children: &crate::layers::WindowChildren,
		rim_only: bool,
	) -> bool {
		self.dmabufs.prune();
		// Use the same cropped parent and GPU import path for a lone overlay.
		let lone = scene
			.lone_overlay(children)
			.map(|root| (root.clone(), scene.full_area()));
		let tiles = if scene.tiles.is_empty() {
			lone.as_slice()
		} else {
			&scene.tiles
		};
		let lower_layer = scene
			.panels
			.iter()
			.any(|p| !p.above() && scene.visible_panel(p));
		let reusable = self.tile_images.len() == tiles.len() && self.lower.is_some() == lower_layer;
		if rim_only && !reusable {
			return false;
		}
		let changed_panel_rects = if rim_only {
			None
		} else {
			self.scoped_panel_rects(scene)
		};
		let _ = self.tone_sampler.begin_frame();
		let _ = self.ink_hint_sampler.begin_frame();
		let panel_only = !rim_only
			&& !scene.floating
			&& !scene.has_window_popups()
			&& scene.x11_overlays.is_empty()
			&& scene.changed_tiles.is_empty()
			&& changed_panel_rects.is_some()
			&& reusable;
		if panel_only && let Some(panel_rects) = changed_panel_rects.as_deref() {
			self.repaint_panels_only(scene, panel_rects);
			if self.stats {
				eprintln!("KMS panels_only={} app_upload_bytes=0", panel_rects.len());
			}
			self.finish_tone_frame();
			self.finish_ink_hint_frame();
			return true;
		}
		let target_tiles = if rim_only {
			&scene.rim_tiles
		} else {
			&scene.changed_tiles
		};
		let partial = if rim_only {
			true
		} else {
			reusable
				&& !scene.floating
				&& !scene.has_window_popups()
				&& scene.x11_overlays.is_empty()
				&& !scene.changed_tiles.is_empty()
				&& scene.changed_tiles.len() < tiles.len()
				&& (scene.changed_panels.is_empty() || changed_panel_rects.is_some())
		};
		// Layout changes invalidate the scene. Tile order is stable between
		// full repaints, even when keyboard focus moves to another client.
		if !partial {
			self.history.add(region::Region::full(self.image.size()));
			self.tile_images.clear();
			self.tile_images.resize(tiles.len(), None);
			self.last_rim_boxes.clear();
			self.last_rim_boxes.resize(tiles.len(), None);
			self.last_panel_bounds.clear();
		} else if self.last_rim_boxes.len() != tiles.len() {
			self.last_rim_boxes.resize(tiles.len(), None);
		}
		if tiles.is_empty()
			&& (scene.has_window_popups() || scene.has_panels() || !scene.x11_overlays.is_empty())
		{
			// A lone window has no tile. Draw it as the base for popups or overlay panels.
			let frame = scene.frame.as_ref();
			let blit = frame.and_then(|(w, h, _)| scene.blit(*w, *h));
			self.upload(frame, blit);
		} else if !partial {
			self.upload(None, None);
		}
		if !partial {
			self.paint_panels(scene, false, None);
			self.retain_lower(lower_layer);
		}
		let mut uploads = 0;
		let mut has_backdrop = lower_layer;
		let mut bytes = 0usize;
		let mut dirty_rects: Vec<region::Region> = Vec::new();
		for (index, (surface, rect)) in tiles.iter().enumerate() {
			if partial && !target_tiles.contains(surface) {
				continue;
			}
			let area = scene.scale.tile_bounds(*rect);
			let (x, y) = (area.loc.x, area.loc.y);
			let bounds = region::Region {
				x: x as u32,
				y: y as u32,
				right: ((x + area.size.w) as u32).min(self.image.width()),
				bottom: ((y + area.size.h) as u32).min(self.image.height()),
			};
			if bounds.right <= bounds.x || bounds.bottom <= bounds.y {
				continue;
			}
			let previous = self.tile_images[index].take();
			let mut cached_meta: Option<(u32, u32, bool)> = None;
			let mut cached_direct: Option<std::rc::Rc<crate::direct::Frame>> = None;
			let mut fallback_frame = None;
			let scaler = self
				.overlay
				.get_or_insert_with(|| blit::Scaler::new(&self.device, true));
			let frame = if scene.mapped.as_ref() == Some(surface) {
				if let Some(direct) = scene.direct.as_ref() {
					match self
						.dmabufs
						.get_or_import(&self.device, direct, |v| scaler.bind_view(&self.device, v))
					{
						Ok((tex, _)) => {
							cached_meta =
								Some((tex.texture.width(), tex.texture.height(), tex.opaque));
							cached_direct = Some(direct.clone());
						}
						Err(err) => {
							eprintln!("Tile DMA-BUF import failed, falling back to CPU: {err}");
							fallback_frame = match direct.copy() {
								Ok(frame) => Some(frame),
								Err(copy_err) => {
									eprintln!("Tile DMA-BUF read failed: {copy_err}");
									None
								}
							};
						}
					}
				}
				fallback_frame.as_ref().or(scene.frame.as_ref())
			} else if let Some(window) = parked.iter_mut().find(|w| w.surface == *surface) {
				if let Some(direct) = window.direct.as_ref() {
					if let Ok((tex, _)) = self
						.dmabufs
						.get_or_import(&self.device, direct, |v| scaler.bind_view(&self.device, v))
					{
						cached_meta = Some((tex.texture.width(), tex.texture.height(), tex.opaque));
						cached_direct = Some(direct.clone());
					} else {
						window.frame = match direct.copy() {
							Ok(frame) => Some(frame),
							Err(err) => {
								eprintln!("Tile DMA-BUF read failed: {err}");
								None
							}
						};
						window.direct = None;
					}
				}
				window.frame.as_ref()
			} else {
				None
			};
			let (w, h, opaque_override) = if let Some((w, h, opaque)) = cached_meta {
				(w, h, Some(opaque))
			} else if let Some(frame) = frame {
				(frame.0, frame.1, None)
			} else {
				if partial && let Some(old) = previous {
					let mut encoder = self.device.create_command_encoder(&Default::default());
					self.restore_tile(&mut encoder, old);
					dirty_rects.push(old);
					self.queue.submit([encoder.finish()]);
				}
				continue;
			};
			let mut blit = scene
				.surface_blit(surface, w, h)
				.unwrap_or(crate::scale::Blit {
					opaque: false,
					src: [0., 0., w as f32, h as f32],
					dst: [w, h],
					origin: [0, 0],
					clip: [w, h],
				});
			if let Some(opaque) = opaque_override {
				blit.opaque = opaque;
			}
			crate::scale::apply_window_geometry(&mut blit, surface, scene.scale.factor(), w, h);
			blit.origin = [x, y];
			blit.clip = [bounds.size().width, bounds.size().height];
			if scene.is_shrunk(surface) {
				let tile = blit.clip;
				fit_blit_to_tile(&mut blit, tile);
			}
			// A child can extend past the parent buffer, up to the tile edges.
			let overlays = children.get(surface);
			let overlay_base = overlays.map(|_| {
				let (gx, gy) = crate::scale::window_geometry_origin(surface);
				(rect.x.saturating_sub(gx), rect.y.saturating_sub(gy))
			});
			let image = if overlays.is_some() {
				bounds
			} else {
				bounds.footprint(blit.dst)
			};
			self.tile_images[index] = Some(image);
			let is_fullscreen = scene.fullscreen && scene.tiles.len() == 1;
			// Fallback rim only: surfaces that opt into the meniscus
			// material manager draw their own rim, so compositing one
			// here would double-rim them. Use the window footprint
			// (`image`), not the tile `bounds`, so a window smaller
			// than its tile gets a rim on the window, not the tile.
			let rim_params = (!is_fullscreen && !crate::material::has_hint_tree(surface))
				.then(|| {
					rim::Params::from_tokens(
						&meniscus_core::theme::Meniscus::default(),
						[
							image.x as i32,
							image.y as i32,
							image.right as i32,
							image.bottom as i32,
						],
						scene.scale.factor(),
						self.cursor_light,
						self.preferences,
					)
				})
				.flatten();
			let target_size = (self.image.width(), self.image.height());
			let curr_rim_box = rim_params.and_then(|p| p.scissor_region(target_size));
			let prev_rim_box = self.last_rim_boxes[index];
			self.last_rim_boxes[index] = curr_rim_box;
			let rim_dirty = rim::Params::dirty_box(prev_rim_box, curr_rim_box);
			let rim_fast_path = rim_only
				&& cached_direct.is_some()
				&& overlays.is_none()
				&& (!has_backdrop || blit.opaque);
			let rim_clip = if rim_fast_path {
				// Only the rim band changes; restore just the union of
				// the old and new scissor regions and repaint clipped.
				let Some(dirty) = rim_dirty else {
					continue;
				};
				Some(dirty)
			} else {
				None
			};
			let mut encoder = self.device.create_command_encoder(&Default::default());
			if partial {
				// Non-fast partial repaints redraw the whole tile, so
				// restore the tile footprint unioned with the rim band:
				// the rim draws up to 1.5 px outside the footprint, and
				// restoring the footprint alone leaves a stale rim
				// behind when the cursor moves or the rim disappears.
				let dirty = if let Some(rim) = rim_clip {
					rim
				} else {
					let base = previous.map_or(image, |old| old.union(image));
					rim_dirty.map_or(base, |r| base.union(r))
				};
				self.restore_tile(&mut encoder, dirty);
				dirty_rects.push(dirty);
			}
			if has_backdrop && !(rim_only && blit.opaque) {
				// `restore_tile` above overwrote the tile area with the clean
				// lower layer, so the previous blur is no longer on `image`.
				// Always re-run the backdrop pass instead of skipping via cache.
				self.backdrop(
					&mut encoder,
					surface,
					blit,
					scene.scale.factor(),
					!scene.floating,
					(false, None, None),
				);
				if !blit.opaque
					&& let (Some(overlays), Some(base)) = (overlays, overlay_base)
				{
					for sub in overlays {
						if let Some(sub_blit) = self.overlay_backdrop_blit(scene, sub, base, bounds)
						{
							self.backdrop_filtered(
								&mut encoder,
								&sub.surface,
								sub_blit,
								(scene.scale.factor(), !scene.floating),
								(false, None, None),
								|placement| hoisted_overlay_backdrop_tag(placement.tag),
							);
						}
					}
				}
			}
			// Sample the effective post-blur backdrop before the tile paints its own text.
			self.record_ink_hints_for_surface(&mut encoder, surface, blit, scene.scale.factor());
			// Invariant: drop shadows are drawn only for floating windows.
			// Floating repaints are full and back-to-front, so a shadow
			// never accumulates over an unrestored neighbor and never
			// paints over an already-drawn window. Tiled partial repaints
			// restore only the dirty tile's own bounds, not the shadow
			// padding outside them, so a tiled shadow drawn in the tile
			// loop would stack on neighbors every frame and flicker.
			if scene.floating && !is_fullscreen {
				// Size the shadow to the committed buffer footprint so it never
				// jumps ahead of a window that is still catching up during resize.
				let shadow_bounds = bounds.footprint(blit.dst);
				let rect = [
					shadow_bounds.x as i32,
					shadow_bounds.y as i32,
					shadow_bounds.right as i32,
					shadow_bounds.bottom as i32,
				];
				let focused = scene.front_surface().as_ref() == Some(surface);
				let params = crate::material::window_shadow_tree(surface).map_or_else(
					|| {
						shadow::Params::from_meniscus_tokens(
							&meniscus_core::theme::Meniscus::default(),
							rect,
							scene.scale.factor(),
							focused,
							self.preferences,
						)
					},
					|(profile, radius)| {
						Some(shadow::Params::from_profile(
							&profile,
							rect,
							scene.scale.factor(),
							focused,
							radius * scene.scale.factor() as f32,
						))
					},
				);
				if let Some(params) = params {
					let params = params
						.with_cursor_light(self.cursor_light, scene.scale.factor())
						.with_opaque(blit.opaque);
					self.shadow_pass.draw(
						&mut encoder,
						&self.queue,
						&self.image_view,
						(self.image.width(), self.image.height()),
						params,
					);
				}
			}
			let window_radius = if is_fullscreen {
				0.0
			} else {
				meniscus_core::theme::Meniscus::default().radii.container
					* scene.scale.factor() as f32
			};
			let tile_rounding =
				tile_rounding_region(bounds, blit.dst, window_radius, is_fullscreen);
			let scaler = self
				.overlay
				.get_or_insert_with(|| blit::Scaler::new(&self.device, true));
			if let Some(direct) = &cached_direct {
				if let Ok((_, group)) = self
					.dmabufs
					.get_or_import(&self.device, direct, |v| scaler.bind_view(&self.device, v))
				{
					scaler.paint_rounded(
						&mut encoder,
						&self.queue,
						&self.image_view,
						(self.image.width(), self.image.height()),
						group,
						blit,
						rim_clip,
						tile_rounding,
					);
					has_backdrop |= scene.floating;
					if self.stats {
						eprintln!("KMS tile dmabuf_import=1 {w}x{h} upload_bytes=0");
					}
				}
			} else if let Some(frame) = frame {
				uploads += 1;
				has_backdrop |= scene.floating;
				bytes += frame.2.len();
				scaler.draw_rounded(
					&mut encoder,
					&self.device,
					&self.queue,
					(&self.image_view, (self.image.width(), self.image.height())),
					frame,
					blit,
					tile_rounding,
				);
			}
			if overlays.is_none()
				&& let Some(params) = rim_params
			{
				self.rim_pass.draw(
					&mut encoder,
					&self.queue,
					&self.image_view,
					(self.image.width(), self.image.height()),
					params,
				);
			}
			self.queue.submit([encoder.finish()]);
			if let (Some(overlays), Some(base)) = (overlays, overlay_base) {
				for sub in overlays {
					self.paint_subsurface(scene, sub, base, Some(bounds), tile_rounding, None);
				}
				if let Some(params) = rim_params {
					let mut encoder = self.device.create_command_encoder(&Default::default());
					self.rim_pass.draw(
						&mut encoder,
						&self.queue,
						&self.image_view,
						(self.image.width(), self.image.height()),
						params,
					);
					self.queue.submit([encoder.finish()]);
				}
			}
		}
		self.paint_window_popups(scene, children);
		self.paint_x11_overlays(scene);
		if partial && let Some(panel_rects) = changed_panel_rects.as_deref() {
			self.repaint_panels_only(scene, panel_rects);
			// Also repaint any other upper panel touched by a changed tile.
			let remaining: Vec<region::Region> = dirty_rects
				.iter()
				.copied()
				.filter(|d| !panel_rects.iter().any(|p| p.intersects(*d)))
				.collect();
			if !remaining.is_empty() {
				self.paint_panels(scene, true, Some(&remaining));
			}
		} else {
			self.paint_panels(scene, true, partial.then_some(dirty_rects.as_slice()));
		}
		if self.stats {
			if rim_only {
				eprintln!(
					"KMS rim_only={} app_upload_bytes={bytes}",
					dirty_rects.len()
				);
			} else {
				eprintln!("KMS tiles uploaded={uploads} app_upload_bytes={bytes}");
			}
		}
		self.finish_tone_frame();
		self.finish_ink_hint_frame();
		true
	}
	fn scoped_panel_rects(&self, scene: &crate::outputs::Scene) -> Option<Vec<region::Region>> {
		if scene.changed_panels.is_empty() {
			return None;
		}
		let px = |n: i32| (f64::from(n) * scene.scale.factor()).round() as i32;
		let (img_w, img_h) = (self.image.width(), self.image.height());
		let mut rects = Vec::with_capacity(scene.changed_panels.len());
		for surface in &scene.changed_panels {
			let panel = scene.panels.iter().find(|p| p.surface() == surface)?;
			if !panel.above() || !scene.visible_panel(panel) || !panel.popups.is_empty() {
				return None;
			}
			let r = panel.rect;
			let mut bounds = region::Region {
				x: px(r.x).max(0) as u32,
				y: px(r.y).max(0) as u32,
				right: (px(r.x + r.w).max(0) as u32).min(img_w),
				bottom: (px(r.y + r.h).max(0) as u32).min(img_h),
			};
			for sub in &panel.subsurfaces {
				if sub.location != (0, 0) {
					return None;
				}
			}
			if bounds.right <= bounds.x || bounds.bottom <= bounds.y {
				return None;
			}
			// Restoring the lower layers would erase any tile behind the panel.
			let hits_tile = self
				.tile_images
				.iter()
				.flatten()
				.any(|tile| tile.intersects(bounds));
			if hits_tile {
				return None;
			}
			let margin = kawase::max_blur_halo_margin(scene.scale.factor());
			let expanded_prev = self
				.last_panel_bounds
				.iter()
				.find(|(surf, _)| surf == surface)
				.filter(|(_, prev)| *prev != bounds)
				.map(|(_, prev)| region::Region {
					x: prev.x.saturating_sub(margin),
					y: prev.y.saturating_sub(margin),
					right: (prev.right + margin).min(img_w),
					bottom: (prev.bottom + margin).min(img_h),
				});
			// The saved lower image covers lower panels. Overlapping upper
			// panels still require a full repaint.
			let hits_other_panel = scene.panels.iter().any(|other| {
				other.surface() != surface
					&& scene.visible_panel(other)
					&& (other.above() || self.lower.is_none())
					&& {
						let or = other.rect;
						let ob = region::Region {
							x: px(or.x).max(0) as u32,
							y: px(or.y).max(0) as u32,
							right: (px(or.x + or.w).max(0) as u32).min(img_w),
							bottom: (px(or.y + or.h).max(0) as u32).min(img_h),
						};
						ob.intersects(bounds) || expanded_prev.is_some_and(|e| ob.intersects(e))
					}
			});
			if hits_other_panel {
				return None;
			}
			bounds = region::Region {
				x: bounds.x.min(img_w),
				y: bounds.y.min(img_h),
				right: bounds.right.min(img_w),
				bottom: bounds.bottom.min(img_h),
			};
			if let Some(expanded) = expanded_prev {
				if self
					.tile_images
					.iter()
					.flatten()
					.any(|tile| tile.intersects(expanded))
				{
					return None;
				}
				rects.push(expanded);
			}
			// Narrow to committed buffer damage rects when safe (no subsurfaces
			// and no material backdrop that would double-blend outside the rect).
			let sub_rects = if panel.subsurfaces.is_empty() && !crate::material::has_hint(surface) {
				scene
					.pending_damage
					.iter()
					.find(|(s, _)| s == surface)
					.map(|(_, d)| d)
					.filter(|d| !d.is_empty())
			} else {
				None
			};
			if let Some(damage_rects) = sub_rects {
				rects.extend(Self::damage_scoped_rects(
					px(r.x),
					px(r.y),
					bounds,
					damage_rects,
				));
			} else {
				rects.push(bounds);
			}
		}
		Some(rects)
	}

	/// Narrow a panel's output-pixel `bounds` by committed buffer-pixel damage
	/// rects. `ox, oy` is the panel origin already converted to output pixels;
	/// damage rects are buffer pixels and are added directly - they must not be
	/// multiplied by the scale again. Returns one rect per damage clip,
	/// falling back to `bounds` when no damage rect survives clipping.
	fn damage_scoped_rects(
		ox: i32,
		oy: i32,
		bounds: region::Region,
		damage: &[crate::damage::Rect],
	) -> Vec<region::Region> {
		let mut rects = Vec::with_capacity(damage.len());
		let mut pushed = false;
		for d in damage {
			let left = ox.saturating_add(d.0).max(bounds.x as i32) as u32;
			let top = oy.saturating_add(d.1).max(bounds.y as i32) as u32;
			let right = ox
				.saturating_add(d.0)
				.saturating_add(d.2)
				.max(0)
				.min(bounds.right as i32) as u32;
			let bottom = oy
				.saturating_add(d.1)
				.saturating_add(d.3)
				.max(0)
				.min(bounds.bottom as i32) as u32;
			if right > left && bottom > top {
				rects.push(region::Region {
					x: left,
					y: top,
					right,
					bottom,
				});
				pushed = true;
			}
		}
		if !pushed {
			rects.push(bounds);
		}
		rects
	}
	fn repaint_panels_only(
		&mut self,
		scene: &crate::outputs::Scene,
		panel_rects: &[region::Region],
	) {
		let mut encoder = self.device.create_command_encoder(&Default::default());
		for rect in region::Region::disjoint(panel_rects) {
			self.restore_tile(&mut encoder, rect);
		}
		self.queue.submit([encoder.finish()]);
		self.paint_panels(scene, true, Some(panel_rects));
	}
}

impl Scanout {
	fn paint_panels(
		&mut self,
		scene: &crate::outputs::Scene,
		above: bool,
		dirty: Option<&[region::Region]>,
	) {
		let px = |n: i32| (f64::from(n) * scene.scale.factor()).round() as i32;
		for panel in scene
			.panels
			.iter()
			.filter(|p| p.above() == above && scene.visible_panel(p))
		{
			let r = panel.rect;
			let panel_clips: Vec<region::Region> = if let Some(rects) = dirty {
				let pr = region::Region {
					x: px(r.x).max(0) as u32,
					y: px(r.y).max(0) as u32,
					right: px(r.x + r.w).max(0) as u32,
					bottom: px(r.y + r.h).max(0) as u32,
				};
				let matching: Vec<region::Region> = rects
					.iter()
					.copied()
					.filter(|d| {
						d.x < pr.right && d.right > pr.x && d.y < pr.bottom && d.bottom > pr.y
					})
					.collect();
				if matching.is_empty() {
					continue;
				}
				region::Region::disjoint(&matching)
					.into_iter()
					.filter(|d| d.intersects(pr))
					.collect()
			} else {
				Vec::new()
			};
			let scaler = self
				.overlay
				.get_or_insert_with(|| blit::Scaler::new(&self.device, true));
			let mut cached_direct: Option<std::rc::Rc<crate::direct::Frame>> = None;
			let mut cached_meta: Option<(u32, u32, bool)> = None;
			if let Some(direct) = panel.direct.as_ref() {
				match self
					.dmabufs
					.get_or_import(&self.device, direct, |v| scaler.bind_view(&self.device, v))
				{
					Ok((tex, _)) => {
						cached_meta = Some((tex.texture.width(), tex.texture.height(), tex.opaque));
						cached_direct = Some(direct.clone());
					}
					Err(err) => {
						if self.stats {
							eprintln!("KMS panel DMA-BUF import fallback: {err}");
						}
					}
				}
			}
			let cpu_frame: Option<(u32, u32, Vec<u8>)>;
			let (w, h, opaque_override) = if let Some((w, h, opaque)) = cached_meta {
				cpu_frame = None;
				(w, h, Some(opaque))
			} else if let Some(frame) = panel.frame.as_ref() {
				cpu_frame = Some(frame.clone());
				(frame.0, frame.1, None)
			} else if let Some(direct) = panel.direct.as_ref() {
				match direct.copy() {
					Ok(frame) => {
						let (w, h) = (frame.0, frame.1);
						cpu_frame = Some(frame);
						(w, h, None)
					}
					Err(err) => {
						eprintln!("KMS panel DMA-BUF copy failed: {err}");
						continue;
					}
				}
			} else {
				continue;
			};
			let mut blit =
				scene
					.surface_blit(panel.surface(), w, h)
					.unwrap_or(crate::scale::Blit {
						opaque: false,
						src: [0., 0., w as f32, h as f32],
						dst: [w, h],
						origin: [0, 0],
						clip: [w, h],
					});
			if let Some(opaque) = opaque_override {
				blit.opaque = opaque;
			}
			let r = panel.rect;
			blit.origin = [px(r.x), px(r.y)];
			if above {
				let pr = region::Region {
					x: px(r.x).max(0) as u32,
					y: px(r.y).max(0) as u32,
					right: px(r.x + r.w).max(0) as u32,
					bottom: px(r.y + r.h).max(0) as u32,
				};
				self.last_panel_bounds
					.retain(|(surf, _)| surf != panel.surface());
				self.last_panel_bounds.push((panel.surface().clone(), pr));
			}

			blit.clip = [
				(px(r.x + r.w) - px(r.x)) as u32,
				(px(r.y + r.h) - px(r.y)) as u32,
			];
			let mut encoder = self.device.create_command_encoder(&Default::default());
			// Panels are repainted every frame; never reuse a cached blur.
			self.backdrop(
				&mut encoder,
				panel.surface(),
				blit,
				scene.scale.factor(),
				false,
				(
					false,
					None,
					(!panel_clips.is_empty()).then_some(panel_clips.as_slice()),
				),
			);
			// Sample the effective post-blur backdrop before the panel paints its own text.
			self.record_ink_hints_for_surface(
				&mut encoder,
				panel.surface(),
				blit,
				scene.scale.factor(),
			);
			let scaler = self
				.overlay
				.get_or_insert_with(|| blit::Scaler::new(&self.device, true));
			if let Some(direct) = &cached_direct {
				if let Ok((_, group)) = self
					.dmabufs
					.get_or_import(&self.device, direct, |v| scaler.bind_view(&self.device, v))
				{
					if panel_clips.is_empty() {
						scaler.paint(
							&mut encoder,
							&self.queue,
							&self.image_view,
							(self.image.width(), self.image.height()),
							group,
							blit,
						);
					} else {
						for clip in &panel_clips {
							scaler.paint_clipped(
								&mut encoder,
								&self.queue,
								&self.image_view,
								(self.image.width(), self.image.height()),
								group,
								blit,
								Some(*clip),
							);
						}
					}
					if self.stats {
						eprintln!("KMS panel dmabuf_import=1 {w}x{h} upload_bytes=0");
					}
				}
			} else if let Some(frame) = &cpu_frame {
				let source = panels::Source {
					surface: panel.surface(),
					frame,
					revision: panel.revision,
				};
				if let Some(group) =
					self.panels
						.texture(source, scaler, &self.device, &self.queue, self.stats)
				{
					if panel_clips.is_empty() {
						scaler.paint(
							&mut encoder,
							&self.queue,
							&self.image_view,
							(self.image.width(), self.image.height()),
							&group,
							blit,
						);
					} else {
						for clip in &panel_clips {
							scaler.paint_clipped(
								&mut encoder,
								&self.queue,
								&self.image_view,
								(self.image.width(), self.image.height()),
								&group,
								blit,
								Some(*clip),
							);
						}
					}
				}
			}
			self.queue.submit([encoder.finish()]);
			// Composite child subsurfaces (e.g. Meniscus/GPUI overlay layer) above the panel base.
			for sub in &panel.subsurfaces {
				self.paint_subsurface(
					scene,
					sub,
					(panel.rect.x, panel.rect.y),
					None,
					None,
					if panel_clips.is_empty() {
						None
					} else {
						Some(panel_clips.as_slice())
					},
				);
			}
			// Popups draw right after their panel. They are not clipped to it.
			for popup in crate::layers::popups::placed(panel.surface(), &panel.popups, (0, 0))
				.iter()
				.rev()
			{
				self.paint_popup(scene, popup, (panel.rect.x, panel.rect.y));
			}
		}
	}
	fn overlay_backdrop_blit(
		&mut self,
		scene: &crate::outputs::Scene,
		sub: &crate::layers::Subsurface,
		base: (i32, i32),
		bounds: region::Region,
	) -> Option<crate::scale::Blit> {
		let px = |n: i32| (f64::from(n) * scene.scale.factor()).round() as i32;
		let (w, h, opaque_override) = if let Some(direct) = sub.direct.as_ref() {
			let scaler = self
				.overlay
				.get_or_insert_with(|| blit::Scaler::new(&self.device, true));
			match self
				.dmabufs
				.get_or_import(&self.device, direct, |v| scaler.bind_view(&self.device, v))
			{
				Ok((tex, _)) => (tex.texture.width(), tex.texture.height(), Some(tex.opaque)),
				Err(_) => {
					let frame = sub.frame.as_ref()?;
					(frame.0, frame.1, None)
				}
			}
		} else {
			let frame = sub.frame.as_ref()?;
			(frame.0, frame.1, None)
		};
		let mut blit = scene
			.surface_blit(&sub.surface, w, h)
			.unwrap_or(crate::scale::Blit {
				opaque: false,
				src: [0., 0., w as f32, h as f32],
				dst: [w, h],
				origin: [0, 0],
				clip: [w, h],
			});
		if let Some(opaque) = opaque_override {
			blit.opaque = opaque;
		}
		blit.origin = [
			px(base.0.saturating_add(sub.location.0)),
			px(base.1.saturating_add(sub.location.1)),
		];
		bounds.clip_child(blit)
	}
	fn paint_subsurface(
		&mut self,
		scene: &crate::outputs::Scene,
		sub: &crate::layers::Subsurface,
		base: (i32, i32),
		tile: Option<region::Region>,
		rounding: Option<(region::Region, f32)>,
		clips: Option<&[region::Region]>,
	) {
		let px = |n: i32| (f64::from(n) * scene.scale.factor()).round() as i32;
		let scaler = self
			.overlay
			.get_or_insert_with(|| blit::Scaler::new(&self.device, true));
		let mut cached_direct: Option<std::rc::Rc<crate::direct::Frame>> = None;
		let mut cached_meta: Option<(u32, u32, bool)> = None;
		if let Some(direct) = sub.direct.as_ref()
			&& let Ok((tex, _)) = self
				.dmabufs
				.get_or_import(&self.device, direct, |v| scaler.bind_view(&self.device, v))
		{
			cached_meta = Some((tex.texture.width(), tex.texture.height(), tex.opaque));
			cached_direct = Some(direct.clone());
		}
		let fallback;
		let cpu_frame;
		let (w, h, opaque_override) = if let Some((w, h, opaque)) = cached_meta {
			cpu_frame = None;
			(w, h, Some(opaque))
		} else if let Some(frame) = sub.frame.as_ref() {
			cpu_frame = Some(frame);
			(frame.0, frame.1, None)
		} else if let Some(direct) = sub.direct.as_ref() {
			match direct.copy() {
				Ok(frame) => {
					let (w, h) = (frame.0, frame.1);
					fallback = frame;
					cpu_frame = Some(&fallback);
					(w, h, None)
				}
				Err(err) => {
					eprintln!("KMS subsurface DMA-BUF copy failed: {err}");
					return;
				}
			}
		} else {
			return;
		};
		let mut blit = scene
			.surface_blit(&sub.surface, w, h)
			.unwrap_or(crate::scale::Blit {
				opaque: false,
				src: [0., 0., w as f32, h as f32],
				dst: [w, h],
				origin: [0, 0],
				clip: [w, h],
			});
		if let Some(opaque) = opaque_override {
			blit.opaque = opaque;
		}
		blit.origin = [
			px(base.0.saturating_add(sub.location.0)),
			px(base.1.saturating_add(sub.location.1)),
		];
		if let Some(bounds) = tile {
			let Some(clipped) = bounds.clip_child(blit) else {
				return;
			};
			blit = clipped;
		}
		let mut encoder = self.device.create_command_encoder(&Default::default());
		self.backdrop_filtered(
			&mut encoder,
			&sub.surface,
			blit,
			(scene.scale.factor(), false),
			(false, None, clips),
			|placement| subsurface_backdrop_tag(tile, placement.tag),
		);
		// Sample the effective post-blur backdrop before the subsurface paints its own text.
		self.record_ink_hints_for_surface(&mut encoder, &sub.surface, blit, scene.scale.factor());
		let scaler = self
			.overlay
			.get_or_insert_with(|| blit::Scaler::new(&self.device, true));
		if let Some(direct) = &cached_direct {
			if let Ok((_, group)) = self
				.dmabufs
				.get_or_import(&self.device, direct, |v| scaler.bind_view(&self.device, v))
			{
				scaler.paint_rounded(
					&mut encoder,
					&self.queue,
					&self.image_view,
					(self.image.width(), self.image.height()),
					group,
					blit,
					None,
					rounding,
				);
				if self.stats {
					eprintln!("KMS subsurface dmabuf_import=1 {w}x{h} upload_bytes=0");
				}
			}
		} else if let Some(frame) = cpu_frame {
			let source = panels::Source {
				surface: &sub.surface,
				frame,
				revision: sub.revision,
			};
			if let Some(group) =
				self.panels
					.texture(source, scaler, &self.device, &self.queue, self.stats)
			{
				scaler.paint_rounded(
					&mut encoder,
					&self.queue,
					&self.image_view,
					(self.image.width(), self.image.height()),
					&group,
					blit,
					None,
					rounding,
				);
			}
		}
		self.queue.submit([encoder.finish()]);
	}
	fn paint_x11_overlays(&mut self, scene: &crate::outputs::Scene) {
		let px = |n: i32| (f64::from(n) * scene.scale.factor()).round() as i32;
		let mut encoder = None;
		for overlay in &scene.x11_overlays {
			let Some(frame) = overlay.frame.as_ref() else {
				continue;
			};
			let (w, h, _) = *frame;
			let mut blit =
				scene
					.surface_blit(&overlay.surface, w, h)
					.unwrap_or(crate::scale::Blit {
						opaque: false,
						src: [0., 0., w as f32, h as f32],
						dst: [w, h],
						origin: [0, 0],
						clip: [w, h],
					});
			blit.origin = [px(overlay.rect.x), px(overlay.rect.y)];
			let scaler = self
				.overlay
				.get_or_insert_with(|| blit::Scaler::new(&self.device, true));
			let source = panels::Source {
				surface: &overlay.surface,
				frame,
				revision: overlay.revision,
			};
			if let Some(group) =
				self.panels
					.texture(source, scaler, &self.device, &self.queue, self.stats)
			{
				let enc = encoder
					.get_or_insert_with(|| self.device.create_command_encoder(&Default::default()));
				scaler.paint(
					enc,
					&self.queue,
					&self.image_view,
					(self.image.width(), self.image.height()),
					&group,
					blit,
				);
			}
		}
		if let Some(encoder) = encoder {
			self.queue.submit([encoder.finish()]);
		}
	}
	/// Toplevel popups draw above every window and below the upper panels.
	/// They are not clipped to the parent tile.
	fn paint_window_popups(
		&mut self,
		scene: &crate::outputs::Scene,
		children: &crate::layers::WindowChildren,
	) {
		for popup in scene.window_popups(children).iter().rev() {
			self.paint_popup(scene, popup, (0, 0));
		}
	}
	/// Draw one popup at `base` plus its own origin, in logical pixels.
	fn paint_popup(
		&mut self,
		scene: &crate::outputs::Scene,
		popup: &crate::layers::popups::Placed<'_>,
		base: (i32, i32),
	) {
		let px = |n: i32| (f64::from(n) * scene.scale.factor()).round() as i32;
		let Some(frame) = popup.frame.frame.as_ref() else {
			return;
		};
		let (w, h, _) = *frame;
		let surface = &popup.frame.surface;
		let mut blit = scene
			.surface_blit(surface, w, h)
			.unwrap_or(crate::scale::Blit {
				opaque: false,
				src: [0., 0., w as f32, h as f32],
				dst: [w, h],
				origin: [0, 0],
				clip: [w, h],
			});
		blit.origin = [px(base.0 + popup.origin.0), px(base.1 + popup.origin.1)];
		let mut encoder = self.device.create_command_encoder(&Default::default());
		// Popups are transient; never reuse a cached blur.
		self.backdrop(
			&mut encoder,
			surface,
			blit,
			scene.scale.factor(),
			false,
			(false, None, None),
		);
		let scaler = self
			.overlay
			.get_or_insert_with(|| blit::Scaler::new(&self.device, true));
		let source = panels::Source {
			surface,
			frame,
			revision: popup.frame.revision,
		};
		if let Some(group) =
			self.panels
				.texture(source, scaler, &self.device, &self.queue, self.stats)
		{
			scaler.paint(
				&mut encoder,
				&self.queue,
				&self.image_view,
				(self.image.width(), self.image.height()),
				&group,
				blit,
			);
		}
		self.queue.submit([encoder.finish()]);
	}
	pub fn prune_panels(
		&mut self,
		scene: &crate::outputs::Scene,
		children: &crate::layers::WindowChildren,
	) {
		self.panels.prune(scene, children);
		let live: std::collections::HashSet<_> =
			scene.panels.iter().map(|p| p.surface().clone()).collect();
		self.last_panel_bounds
			.retain(|(surf, _)| live.contains(surf));
	}
}

/// Whether a subsurface backdrop placement may be drawn on top of the
/// content already composited beneath it. Standalone subsurfaces (`tile`
/// is `None`, e.g. panel children) keep every placement. Tiled window
/// overlay subsurfaces (`tile` is `Some`) skip `SurfaceTag::Glass` because
/// GPUI routes all `set_compositor_regions` hints (including the root
/// `window_shell` `Glass` hint) to the overlay subsurface when
/// `overlay_split` is enabled; blurring `Glass` after the base window
/// draws would blur base window text. Floating `Frost`/`DarkFrost` hints
/// still receive their backdrop pass.
fn subsurface_backdrop_tag(
	tile: Option<region::Region>,
	tag: meniscus_core::theme::SurfaceTag,
) -> bool {
	tile.is_none() || tag != meniscus_core::theme::SurfaceTag::Glass
}

/// Whether a subsurface backdrop placement is hoisted before the base
/// window draw. Only `SurfaceTag::Glass` is hoisted so translucent
/// `overlay_split` window shells blur the wallpaper behind the window,
/// while `Frost`/`DarkFrost` menus still blur on top of the base window.
fn hoisted_overlay_backdrop_tag(tag: meniscus_core::theme::SurfaceTag) -> bool {
	tag == meniscus_core::theme::SurfaceTag::Glass
}

#[test]
fn test_scanout_subsurface_backdrop_tag_filters_tiled_glass() {
	use meniscus_core::theme::SurfaceTag;
	for tag in [SurfaceTag::Glass, SurfaceTag::Frost, SurfaceTag::DarkFrost] {
		assert!(subsurface_backdrop_tag(None, tag));
	}
	let tile = Some(region::Region {
		x: 0,
		y: 0,
		right: 1920,
		bottom: 1200,
	});
	assert!(!subsurface_backdrop_tag(tile, SurfaceTag::Glass));
	assert!(subsurface_backdrop_tag(tile, SurfaceTag::Frost));
	assert!(subsurface_backdrop_tag(tile, SurfaceTag::DarkFrost));
	for tag in [SurfaceTag::Glass, SurfaceTag::Frost, SurfaceTag::DarkFrost] {
		assert_eq!(
			!subsurface_backdrop_tag(tile, tag),
			hoisted_overlay_backdrop_tag(tag)
		);
	}
}

#[test]
fn test_scanout_remaining_wait_expires_at_deadline() {
	let now = Instant::now();
	let deadline = now + COPY_TIMEOUT;
	assert_eq!(remaining_wait(deadline, now), Some(COPY_TIMEOUT));
	assert_eq!(remaining_wait(deadline, deadline), None);
	assert_eq!(
		remaining_wait(deadline, deadline + Duration::from_millis(1)),
		None
	);
}

#[test]
fn test_scanout_needs_clear_for_direct() {
	let blit = |opaque: bool, origin: [i32; 2], dst: [u32; 2]| crate::scale::Blit {
		opaque,
		origin,
		clip: dst,
		src: [0., 0., dst[0] as f32, dst[1] as f32],
		dst,
	};
	let size = (1920, 1080);
	assert!(!needs_clear_for_direct(
		blit(true, [0, 0], [1920, 1080]),
		size
	));
	assert!(needs_clear_for_direct(
		blit(false, [0, 0], [1920, 1080]),
		size
	));
	assert!(needs_clear_for_direct(blit(true, [0, 0], [960, 540]), size));
	assert!(needs_clear_for_direct(
		blit(true, [10, 0], [1910, 1080]),
		size
	));
	assert!(!needs_clear_for_direct(
		blit(true, [-10, -10], [1930, 1090]),
		size
	));
	assert!(needs_clear_for_direct(
		blit(true, [-10, 0], [1920, 1080]),
		size
	));
}

#[test]
fn test_scanout_fit_blit_to_tile_preserves_aspect_and_centers() {
	let mut wide = crate::scale::Blit {
		opaque: false,
		src: [0., 0., 1000., 500.],
		dst: [1000, 500],
		origin: [7, 11],
		clip: [1000, 500],
	};
	fit_blit_to_tile(&mut wide, [200, 200]);
	assert_eq!(wide.dst, [200, 100]);
	assert_eq!(wide.origin, [7, 61]);

	// A source smaller than the tile is not upscaled; it is centered.
	let mut small = crate::scale::Blit {
		opaque: false,
		src: [0., 0., 100., 100.],
		dst: [100, 100],
		origin: [3, 4],
		clip: [100, 100],
	};
	fit_blit_to_tile(&mut small, [200, 200]);
	assert_eq!(small.dst, [100, 100]);
	assert_eq!(small.origin, [53, 54]);
}

#[test]
fn test_scanout_restore_tile_reuses_clean_lower_pixels() -> Result<()> {
	let Ok(mut output) = Scanout::new(4, 2) else {
		return Ok(());
	};
	let tile = region::Region {
		x: 1,
		y: 1,
		right: 4,
		bottom: 2,
	};
	let mut pixels = [0; 32];
	for value in [42, 87] {
		let wallpaper = (4, 2, [value, 0, 0, 255].repeat(8));
		output.upload(Some(&wallpaper), None);
		output.retain_lower(true);
		output.upload(None, None);
		let mut encoder = output.device.create_command_encoder(&Default::default());
		output.restore_tile(&mut encoder, tile);
		output.queue.submit([encoder.finish()]);
		output.render(None, None, &mut pixels, 16, None, false)?;
		assert_eq!(&pixels[..20], &[0, 0, 0, 255].repeat(5));
		assert_eq!(&pixels[20..], &wallpaper.2[20..]);
	}
	output.retain_lower(false);
	assert!(output.lower.is_none());
	Ok(())
}

#[test]
fn test_scanout_repaint_panels_only_restores_lower_pixels() -> Result<()> {
	use smithay::reexports::wayland_server::Display;

	let Ok(mut output) = Scanout::new(4, 2) else {
		return Ok(());
	};
	let display = Display::<crate::server::App>::new()?;
	let scene = crate::outputs::Scene::new(&display.handle(), "test");
	let wallpaper = (4, 2, [42, 0, 0, 255].repeat(8));
	let dirty = region::Region {
		x: 1,
		y: 1,
		right: 4,
		bottom: 2,
	};
	output.upload(Some(&wallpaper), None);
	output.retain_lower(true);
	output.upload(None, None);
	output.repaint_panels_only(&scene, &[dirty]);
	let mut pixels = [0; 32];
	output.render(None, None, &mut pixels, 16, None, false)?;
	assert_eq!(&pixels[..20], &[0, 0, 0, 255].repeat(5));
	assert_eq!(&pixels[20..], &wallpaper.2[20..]);
	Ok(())
}

#[test]
fn test_damage_scoped_rects_fractional_scale() {
	// Panel at logical (3, 2) with size 60x40 at 5/3x scale:
	// origin -> output pixels (5, 3), extent -> (105, 70).
	let bounds = region::Region {
		x: 5,
		y: 3,
		right: 105,
		bottom: 70,
	};
	// Buffer-pixel damage rect added directly to the output-pixel origin.
	let damage = [crate::damage::Rect(2, 3, 10, 8)];
	let rects = Scanout::damage_scoped_rects(5, 3, bounds, &damage);
	assert_eq!(
		rects,
		[region::Region {
			x: 7,
			y: 6,
			right: 17,
			bottom: 14
		}]
	);

	// Damage beyond the panel edges is clamped to bounds.
	let damage = [crate::damage::Rect(100, 100, 10, 10)];
	let rects = Scanout::damage_scoped_rects(5, 3, bounds, &damage);
	assert_eq!(rects, [bounds]);

	// Empty damage falls back to the full panel bounds.
	let rects = Scanout::damage_scoped_rects(5, 3, bounds, &[]);
	assert_eq!(rects, [bounds]);
}

fn tile_rounding_region(
	bounds: region::Region,
	blit_dst: [u32; 2],
	window_radius: f32,
	is_fullscreen: bool,
) -> Option<(region::Region, f32)> {
	(!is_fullscreen && window_radius > 0.0).then_some((bounds.footprint(blit_dst), window_radius))
}

#[test]
fn test_scanout_tile_rounding_tracks_buffer_footprint_during_resize() {
	let tile = region::Region {
		x: 10,
		y: 20,
		right: 1010,
		bottom: 820,
	};
	// Growing tile: committed buffer is smaller than the allocated tile slot.
	// Rounding must follow the buffer footprint so corners stay rounded.
	assert_eq!(
		tile_rounding_region(tile, [800, 600], 12.0, false),
		Some((
			region::Region {
				x: 10,
				y: 20,
				right: 810,
				bottom: 620,
			},
			12.0
		))
	);
	// Shrinking tile: committed buffer exceeds the tile slot and clamps to it.
	assert_eq!(
		tile_rounding_region(tile, [1200, 900], 12.0, false),
		Some((tile, 12.0))
	);
	// Fullscreen and zero-radius windows skip rounding.
	assert_eq!(tile_rounding_region(tile, [800, 600], 12.0, true), None);
	assert_eq!(tile_rounding_region(tile, [800, 600], 0.0, false), None);
}

#[test]
fn test_scanout_repaint_rim_only_rejects_unreusable_scene() -> Result<()> {
	use smithay::reexports::wayland_server::Display;

	let Ok(mut output) = Scanout::new(4, 2) else {
		return Ok(());
	};
	let display = Display::<crate::server::App>::new()?;
	let mut scene = crate::outputs::Scene::new(&display.handle(), "test");
	let children = crate::layers::WindowChildren::default();
	assert!(!output.repaint_rim_only(&scene, &mut [], &children));
	scene.floating = true;
	assert!(!output.repaint_rim_only(&scene, &mut [], &children));
	Ok(())
}

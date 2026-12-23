//! Vulkan staging path for KMS devices without shared render buffers.
mod blit;
mod kawase;
mod panels;
mod region;
pub(crate) mod slide;
use crate::Result;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use wgpu::{self as gpu, TextureUsages as Usage};

pub struct Overlay {
	pub frame: (u32, u32, Vec<u8>),
	pub origin: (i32, i32),
}

pub struct Scanout {
	pub previews: slide::Cache,
	panels: panels::Cache,
	pyramid: Option<kawase::Pyramid>,
	preferences: meniscus_core::theme::Preferences,
	cursor_light: Option<(f64, f64)>,
	history: region::History,
	tile_images: Vec<Option<region::Region>>,
	clear: Option<blit::Clear>,
	stats: bool,
	overlay: Option<blit::Scaler>,
	underlay: Option<gpu::Texture>,
	saved: Option<(gpu::Origin3d, gpu::Extent3d)>,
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
			usage: Usage::COPY_SRC
				| Usage::COPY_DST
				| Usage::RENDER_ATTACHMENT
				| Usage::TEXTURE_BINDING,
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
			previews: Default::default(),
			panels: Default::default(),
			pyramid: None,
			preferences: Default::default(),
			cursor_light: None,
			history: Default::default(),
			tile_images: Vec::new(),
			clear: None,
			stats: std::env::var_os("RCOMP_FRAME_STATS").is_some(),
			overlay: None,
			underlay: None,
			saved: None,
			device,
			queue,
			image,
			staging,
			stride,
		})
	}

	fn mapped_pixels(&self) -> Result<gpu::BufferView> {
		let slice = self.staging.slice(..);
		let (tx, rx) = std::sync::mpsc::sync_channel(1);
		slice.map_async(gpu::MapMode::Read, move |outcome| {
			let _ = tx.send(outcome);
		});
		self.device.poll(gpu::PollType::wait_indefinitely())?;
		rx.recv()??;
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

	pub fn render(
		&mut self,
		frame: Option<&(u32, u32, Vec<u8>)>,
		blit: Option<crate::scale::Blit>,
		target: &mut [u8],
		pitch: usize,
		overlay: Option<&Overlay>,
		refresh: bool,
	) -> Result<()> {
		let size = self.image.size();
		if refresh {
			self.upload(frame, blit);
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
		if covered.is_some() {
			self.queue.submit([encoder.finish()]);
			encoder = self.device.create_command_encoder(&Default::default());
		}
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
				.draw(&self.device, &self.queue, &self.image, &layer.frame, blit);
		}

		let rect = self.history.advance(size, overlay.is_some());
		let mut source = self.image.as_image_copy();
		source.origin = rect.origin();
		let extent = rect.size();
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
			self.scaler
				.get_or_insert_with(|| blit::Scaler::new(&self.device, false))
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
	}
}

impl Scanout {
	pub fn compose_tiles(
		&mut self,
		scene: &crate::outputs::Scene,
		parked: &mut [crate::outputs::Parked],
	) {
		let partial = !scene.floating
			&& !scene.has_panels()
			&& !scene.has_window_popups()
			&& !scene.has_subsurfaces()
			&& !scene.has_material()
			&& !scene.changed_tiles.is_empty()
			&& scene.changed_tiles.len() < scene.tiles.len()
			&& self.tile_images.len() == scene.tiles.len();
		// Layout changes invalidate the scene. Tile order is stable between
		// full repaints, even when keyboard focus moves to another client.
		if !partial {
			self.tile_images.clear();
			self.tile_images.resize(scene.tiles.len(), None);
			self.upload(None, None);
		}
		self.paint_panels(scene, false);
		if scene.tiles.is_empty()
			&& let Some(surface) = scene.mapped.clone()
			&& let Some(frame) = scene.frame.as_ref()
		{
			// A lone window has no tile. Draw it as the base for popups,
			// overlays, or material effects.
			let (w, h, _) = frame;
			let mut blit = scene
				.surface_blit(&surface, *w, *h)
				.unwrap_or(crate::scale::Blit {
					opaque: false,
					src: [0., 0., *w as f32, *h as f32],
					dst: [*w, *h],
					origin: [0, 0],
					clip: [*w, *h],
				});
			blit.origin = [0, 0];
			let scale = scene.scale.factor();
			self.backdrop(&surface, blit, scale);
			self.overlay
				.get_or_insert_with(|| blit::Scaler::new(&self.device, true))
				.draw(&self.device, &self.queue, &self.image, frame, blit);
			self.paint_children(scene, &surface, blit, scale);
		}
		// Non-overlapping tiles without a lower layer only cover the clear color.
		let lower_layer = scene
			.panels
			.iter()
			.any(|p| !p.above() && scene.visible_panel(p));
		let mut uploads = 0;
		let mut bytes = 0usize;
		for (index, (surface, rect)) in scene.tiles.iter().enumerate() {
			if partial && !scene.changed_tiles.contains(surface) {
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
			if partial {
				let old = self.tile_images[index].take().unwrap_or(bounds);
				self.history.add(old);
				self.clear
					.get_or_insert_with(|| blit::Clear::new(&self.device))
					.draw(&self.device, &self.queue, &self.image, old);
			}
			let frame = if scene.mapped.as_ref() == Some(surface) {
				scene.frame.as_ref()
			} else if let Some(window) = parked.iter_mut().find(|w| w.surface == *surface) {
				if let Some(direct) = window.direct.take() {
					window.frame = match direct.copy() {
						Ok(frame) => Some(frame),
						Err(err) => {
							eprintln!("Tile DMA-BUF read failed: {err}");
							None
						}
					};
				}
				window.frame.as_ref()
			} else {
				None
			};
			let Some(frame) = frame else {
				continue;
			};
			let (w, h, _) = frame;
			let mut blit = scene
				.surface_blit(surface, *w, *h)
				.unwrap_or(crate::scale::Blit {
					opaque: false,
					src: [0., 0., *w as f32, *h as f32],
					dst: [*w, *h],
					origin: [0, 0],
					clip: [*w, *h],
				});
			blit.origin = [x, y];
			blit.clip = [bounds.size().width, bounds.size().height];
			let image = bounds.footprint(blit.dst);
			self.tile_images[index] = Some(image);
			if partial {
				self.history.add(image);
			}
			if lower_layer || (scene.floating && uploads > 0) {
				self.backdrop(surface, blit, scene.scale.factor());
			}
			uploads += 1;
			bytes += frame.2.len();
			self.overlay
				.get_or_insert_with(|| blit::Scaler::new(&self.device, true))
				.draw(&self.device, &self.queue, &self.image, frame, blit);
			self.paint_children(scene, surface, blit, scene.scale.factor());
		}
		self.paint_window_popups(scene);
		self.paint_panels(scene, true);
		if self.stats {
			eprintln!("KMS tiles uploaded={uploads} app_upload_bytes={bytes}");
		}
	}
}

impl Scanout {
	fn paint_panels(&mut self, scene: &crate::outputs::Scene, above: bool) {
		let px = |n: i32| (f64::from(n) * scene.scale.factor()).round() as i32;
		for panel in scene
			.panels
			.iter()
			.filter(|p| p.above() == above && scene.visible_panel(p))
		{
			let Some(frame) = panel.frame.as_ref() else {
				continue;
			};
			let (w, h, _) = *frame;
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
			let r = panel.rect;
			blit.origin = [px(r.x), px(r.y)];
			blit.clip = [
				(px(r.x + r.w) - px(r.x)) as u32,
				(px(r.y + r.h) - px(r.y)) as u32,
			];
			self.backdrop(panel.surface(), blit, scene.scale.factor());
			let scaler = self
				.overlay
				.get_or_insert_with(|| blit::Scaler::new(&self.device, true));
			let source = panels::Source {
				surface: panel.surface(),
				frame,
				revision: panel.revision,
			};
			if let Some(group) =
				self.panels
					.texture(source, scaler, &self.device, &self.queue, self.stats)
			{
				scaler.paint(&self.device, &self.queue, &self.image, &group, blit);
			}
			self.paint_children(scene, panel.surface(), blit, scene.scale.factor());
			// Popups draw right after their panel. They are not clipped to it.
			for popup in crate::layers::popups::placed(panel.surface(), &panel.popups, (0, 0))
				.iter()
				.rev()
			{
				self.paint_popup(scene, popup, (panel.rect.x, panel.rect.y));
			}
		}
	}
	/// Toplevel popups draw above every window and below the upper panels.
	/// They are not clipped to the parent tile.
	fn paint_window_popups(&mut self, scene: &crate::outputs::Scene) {
		for popup in scene.window_popups().iter().rev() {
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
		self.backdrop(surface, blit, scene.scale.factor());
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
			scaler.paint(&self.device, &self.queue, &self.image, &group, blit);
		}
		self.paint_children(scene, surface, blit, scene.scale.factor());
	}
	fn paint_children(
		&mut self,
		scene: &crate::outputs::Scene,
		root: &WlSurface,
		root_blit: crate::scale::Blit,
		scale: f64,
	) {
		let px = |n: i32| (f64::from(n) * scale).round() as i32;
		for (surface, offset) in crate::subsurface::children(root) {
			let Some(entry) = scene.subsurfaces.get(&surface) else {
				continue;
			};
			let Some(frame) = entry.frame.as_ref() else {
				continue;
			};
			let (w, h, _) = frame;
			let mut blit = scene
				.surface_blit(&surface, *w, *h)
				.unwrap_or(crate::scale::Blit {
					opaque: false,
					src: [0., 0., *w as f32, *h as f32],
					dst: [*w, *h],
					origin: [0, 0],
					clip: [*w, *h],
				});
			blit.origin = [
				root_blit.origin[0] + px(offset.0),
				root_blit.origin[1] + px(offset.1),
			];
			blit.clip = root_blit.clip;
			// The backdrop source already contains the base surface drawn
			// immediately below this overlay surface.
			self.backdrop(&surface, blit, scale);
			self.overlay
				.get_or_insert_with(|| blit::Scaler::new(&self.device, true))
				.draw(&self.device, &self.queue, &self.image, frame, blit);
		}
	}
	pub fn prune_panels(&mut self, scene: &crate::outputs::Scene) {
		self.panels.prune(scene);
	}
}

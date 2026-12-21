//! Cache small cursor images on their surface, including commits before set_cursor.
use smithay::{
	backend::allocator::Buffer as _,
	input::pointer::{CursorImageStatus, CursorImageSurfaceData},
	reexports::wayland_server::{
		Resource,
		protocol::{wl_buffer::WlBuffer, wl_shm::Format, wl_surface::WlSurface},
	},
	utils::{Buffer, Logical, Rectangle, Size, Transform},
	wayland::{
		compositor::{SurfaceAttributes, with_states},
		dmabuf::get_dmabuf,
		shm::with_buffer_contents,
		viewporter::{ViewportCachedState, ensure_viewport_valid},
	},
};
use std::{cell::RefCell, rc::Rc};

pub struct Bitmap {
	pub width: usize,
	pub height: usize,
	pub pixels: Vec<u8>,
}
type Cache = RefCell<Option<Rc<Bitmap>>>;

pub fn commit(surface: &WlSurface, buffer: Option<&WlBuffer>) {
	let bitmap = buffer.and_then(|buffer| {
		let (frame, opaque) = if let Ok(dma) = get_dmabuf(buffer) {
			if dma.width() > 256 || dma.height() > 256 {
				return None;
			}
			(
				crate::direct::copy_pixels(dma).ok()?,
				dma.format() == crate::direct::FORMAT,
			)
		} else {
			let format = with_buffer_contents(buffer, |_, _, d| {
				((1..=256).contains(&d.width)
					&& (1..=256).contains(&d.height)
					&& matches!(d.format, Format::Xrgb8888 | Format::Argb8888))
				.then_some(d.format)
			})
			.ok()??;
			(
				crate::server::copy_shm(buffer, None)?,
				format == Format::Xrgb8888,
			)
		};
		let (w, h, mut pixels) = frame;
		if opaque {
			for pixel in pixels.as_chunks_mut::<4>().0 {
				pixel[3] = 255;
			}
		}
		Some(Rc::new(Bitmap {
			width: w as usize,
			height: h as usize,
			pixels,
		}))
	});
	with_states(surface, |s| {
		s.data_map.insert_if_missing(Cache::default);
		if let Some(cache) = s.data_map.get::<Cache>() {
			cache.replace(bitmap);
		}
	});
}

#[derive(Clone)]
pub struct Image {
	pub bitmap: Rc<Bitmap>,
	pub scale: i32,
	pub transform: Transform,
	pub source: Rectangle<f64, Logical>,
	pub destination: Size<i32, Logical>,
	pub hotspot: (i32, i32),
}
impl PartialEq for Image {
	fn eq(&self, other: &Self) -> bool {
		Rc::ptr_eq(&self.bitmap, &other.bitmap)
			&& self.scale == other.scale
			&& self.transform == other.transform
			&& self.source == other.source
			&& self.destination == other.destination
			&& self.hotspot == other.hotspot
	}
}
pub struct Pointer {
	pub position: Option<(f64, f64)>,
	pub image: Option<Image>,
}
impl Pointer {
	pub fn new(status: &CursorImageStatus, position: (f64, f64)) -> Self {
		let mut pointer = Self {
			position: Some(position),
			image: None,
		};
		match status {
			CursorImageStatus::Hidden => pointer.position = None,
			CursorImageStatus::Surface(surface) if surface.is_alive() => {
				pointer.image = with_states(surface, |s| {
					let bitmap = s.data_map.get::<Cache>()?.borrow().clone()?;
					let hotspot = s
						.data_map
						.get::<CursorImageSurfaceData>()?
						.lock()
						.ok()?
						.hotspot;
					let (scale, transform) = {
						let mut attributes = s.cached_state.get::<SurfaceAttributes>();
						let attrs = attributes.current();
						(
							attrs.buffer_scale.max(1),
							Transform::from(attrs.buffer_transform),
						)
					};
					let size =
						Size::<i32, Buffer>::from((bitmap.width as i32, bitmap.height as i32))
							.to_logical(scale, transform);
					let viewport = *s.cached_state.get::<ViewportCachedState>().current();
					if viewport.src.is_some() && !ensure_viewport_valid(s, size) {
						return None;
					}
					Some(Image {
						bitmap,
						scale,
						transform,
						source: viewport
							.src
							.unwrap_or_else(|| Rectangle::from_size(size.to_f64())),
						destination: viewport.size().unwrap_or(size),
						hotspot: hotspot.into(),
					})
				});
			}
			_ => {}
		}
		pointer
	}
}

// Cursor commits do not flip the desktop. Wake the event loop only while the
// active cursor requests a frame, including on a static direct-scanout client.
#[derive(Default)]
pub struct Animation {
	deadline: Option<std::time::Instant>,
}
impl Animation {
	pub fn timeout(&self) -> Option<rustix::event::Timespec> {
		self.deadline.map(|deadline| {
			let wait = deadline.saturating_duration_since(std::time::Instant::now());
			rustix::event::Timespec {
				tv_sec: wait.as_secs() as i64,
				tv_nsec: wait.subsec_nanos().into(),
			}
		})
	}
	pub fn advance(&mut self, status: &CursorImageStatus, time: u32, refresh: u32) {
		let CursorImageStatus::Surface(surface) = status else {
			self.deadline = None;
			return;
		};
		if !surface.is_alive()
			|| !with_states(surface, |s| {
				!s.cached_state
					.get::<SurfaceAttributes>()
					.current()
					.frame_callbacks
					.is_empty()
			}) {
			self.deadline = None;
			return;
		}
		let now = std::time::Instant::now();
		let deadline = self.deadline.get_or_insert_with(|| {
			now + std::time::Duration::from_secs_f64(1. / f64::from(refresh.max(1)))
		});
		if now >= *deadline {
			let mut callbacks = crate::server::FrameCallbacks::default();
			callbacks.collect(surface);
			callbacks.complete(time);
			self.deadline = None;
		}
	}
}

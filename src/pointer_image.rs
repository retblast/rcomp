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
			CursorImageStatus::Named(icon) => pointer.image = named_image(*icon),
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

fn named_image(icon: smithay::input::pointer::CursorIcon) -> Option<Image> {
	use std::collections::HashMap;
	thread_local! {
		static CACHE: RefCell<HashMap<smithay::input::pointer::CursorIcon, Option<Image>>> =
			RefCell::new(HashMap::new());
	}
	CACHE.with(|cache| {
		let mut cache = cache.borrow_mut();
		if let Some(entry) = cache.get(&icon) {
			return entry.clone();
		}
		let loaded = load_named_cursor(icon);
		cache.insert(icon, loaded.clone());
		loaded
	})
}

fn load_named_cursor(icon: smithay::input::pointer::CursorIcon) -> Option<Image> {
	let target_size = std::env::var("XCURSOR_SIZE")
		.ok()
		.and_then(|s| s.parse::<u32>().ok())
		.filter(|s| *s > 0)
		.unwrap_or(24);
	let env_theme = std::env::var("XCURSOR_THEME")
		.ok()
		.filter(|s| !s.is_empty());
	let mut themes: Vec<&str> = Vec::new();
	if let Some(name) = env_theme.as_deref() {
		themes.push(name);
	}
	for fallback in [
		"default",
		"Adwaita",
		"breeze_cursors",
		"Bibata-Modern-Classic",
	] {
		if !themes.contains(&fallback) {
			themes.push(fallback);
		}
	}
	for theme_name in themes {
		let theme = xcursor::CursorTheme::load(theme_name);
		for name in std::iter::once(icon.name()).chain(icon.alt_names().iter().copied()) {
			let Some(path) = theme.load_icon(name) else {
				continue;
			};
			let Ok(bytes) = std::fs::read(path) else {
				continue;
			};
			let Some(images) = xcursor::parser::parse_xcursor(&bytes) else {
				continue;
			};
			let Some(best) = images
				.into_iter()
				.min_by_key(|img| (img.size.abs_diff(target_size), img.delay))
			else {
				continue;
			};
			if best.width == 0
				|| best.height == 0
				|| best.pixels_rgba.len() < (best.width * best.height * 4) as usize
			{
				continue;
			}
			// Convert RGBA (xcursor) to ARGB/BGRA little-endian expected by DRM/KMS cursor plane.
			let mut pixels = best.pixels_rgba;
			for px in pixels.as_chunks_mut::<4>().0 {
				px.swap(0, 2);
			}
			let (w, h) = (best.width as usize, best.height as usize);
			let bitmap = Rc::new(Bitmap {
				width: w,
				height: h,
				pixels,
			});
			let size = Size::<i32, Logical>::from((best.width as i32, best.height as i32));
			return Some(Image {
				bitmap,
				scale: 1,
				transform: Transform::Normal,
				source: Rectangle::from_size(size.to_f64()),
				destination: size,
				hotspot: (best.xhot as i32, best.yhot as i32),
			});
		}
	}
	None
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

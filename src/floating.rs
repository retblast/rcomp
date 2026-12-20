//! Floating geometry is in output-local logical coordinates, in paint order.
use crate::{server::App, tiling::Rect};
use smithay::{
	reexports::wayland_server::protocol::wl_surface::WlSurface,
	utils::SERIAL_COUNTER,
	wayland::{
		compositor::{SurfaceAttributes, with_states},
		shell::xdg::SurfaceCachedState,
		viewporter::ViewportCachedState,
	},
};

#[derive(Default)]
pub struct Floating {
	windows: Vec<(WlSurface, Rect)>,
	drag: Option<Drag>,
}
struct Drag {
	surface: WlSurface,
	button: u32,
	start: (f64, f64),
	rect: Rect,
}

fn limit(n: i32, min: i32, max: i32) -> i32 {
	let low = min.max(1);
	n.clamp(low, if max > 0 { max.max(low) } else { i32::MAX })
}
impl Rect {
	fn constrained(mut self, surface: &WlSurface) -> Self {
		with_states(surface, |s| {
			let hints = *s.cached_state.get::<SurfaceCachedState>().current();
			self.w = limit(self.w, hints.min_size.w, hints.max_size.w);
			self.h = limit(self.h, hints.min_size.h, hints.max_size.h);
		});
		self
	}
	fn fit(mut self, (w, h): (i32, i32)) -> Self {
		self.w = self.w.clamp(1, w.max(1));
		self.h = self.h.clamp(1, h.max(1));
		self.x = self.x.clamp(0, (w - self.w).max(0));
		self.y = self.y.clamp(0, (h - self.h).max(0));
		self
	}
	fn dragged(mut self, resize: bool, delta: (i32, i32), size: (i32, i32)) -> Self {
		if resize {
			self.w = (self.w + delta.0).max(64).min(size.0 - self.x);
			self.h = (self.h + delta.1).max(48).min(size.1 - self.y);
		} else {
			self.x += delta.0;
			self.y += delta.1;
		}
		self.fit(size)
	}
}

impl Floating {
	pub fn forget(&mut self, surface: &WlSurface) {
		self.windows.retain(|(s, _)| s != surface);
	}
	pub fn remember(
		&mut self,
		surface: &WlSurface,
		index: usize,
		size: (i32, i32),
		buffer: Option<(i32, i32)>,
	) {
		if self.windows.iter().any(|(s, _)| s == surface) {
			return;
		}
		let (w, h) = with_states(surface, |states| {
			let scale = states
				.cached_state
				.get::<SurfaceAttributes>()
				.current()
				.buffer_scale
				.max(1);
			let viewport = *states.cached_state.get::<ViewportCachedState>().current();
			viewport
				.size()
				.map(|v| (v.w, v.h))
				.or_else(|| buffer.map(|(w, h)| (w / scale, h / scale)))
		})
		.unwrap_or((size.0 * 2 / 3, size.1 * 2 / 3));
		let offset = 16 + 32 * (index % 6) as i32;
		self.windows.push((
			surface.clone(),
			Rect {
				x: offset,
				y: offset,
				w: w.min(size.0 * 2 / 3),
				h: h.min(size.1 * 2 / 3),
			}
			.constrained(surface)
			.fit(size),
		));
	}
	pub fn ordered(&self, surfaces: &[WlSurface], size: (i32, i32)) -> Vec<(WlSurface, Rect)> {
		self.windows
			.iter()
			.filter(|(s, _)| surfaces.contains(s))
			.map(|(s, r)| (s.clone(), r.fit(size)))
			.collect()
	}
	fn raise(&mut self, surface: &WlSurface) {
		if let Some(i) = self.windows.iter().position(|(s, _)| s == surface) {
			let window = self.windows.remove(i);
			self.windows.push(window);
		}
	}
}

impl App {
	pub fn toggle_floating(&mut self) {
		if self.stacked {
			return;
		}
		let focus = self.seat.get_keyboard().and_then(|k| k.current_focus());
		let index = focus
			.as_ref()
			.map(|s| self.scene_index(s))
			.unwrap_or_else(|| {
				let x = self.pointer_position().0;
				self.scenes
					.iter()
					.rposition(|s| x >= f64::from(s.output.current_location().x))
					.unwrap_or_default()
			});
		let id = self.strip.at(index);
		if !self.strip.floating.remove(&id) {
			self.strip.floating.insert(id);
		}
		self.configure_windows();
		if self.scenes[index].floating
			&& let Some(s) = focus
		{
			self.floating.raise(&s);
			self.reflow();
		}
		self.refresh_pointer();
	}
	pub fn raise_float(&mut self, surface: &WlSurface) {
		self.floating.raise(surface);
		self.reflow();
		if let Some(k) = self.seat.get_keyboard() {
			k.set_focus(self, Some(surface.clone()), SERIAL_COUNTER.next_serial());
		}
		self.refresh_pointer();
	}
	pub fn float_button(&mut self, button: u32, pressed: bool) -> bool {
		if !pressed {
			if self
				.floating
				.drag
				.as_ref()
				.is_some_and(|d| d.button == button)
			{
				self.floating.drag = None;
				self.refresh_pointer();
				return true;
			}
			return false;
		}
		if self.floating.drag.is_some() || !matches!(button, 272 | 273) {
			return false;
		}
		let start = self.pointer_position();
		let scene = self.at_x(start.0);
		if !scene.floating {
			return false;
		}
		let Some((surface, _)) = scene.hit(start.0, start.1) else {
			return false;
		};
		let Some((_, rect)) = scene.tiles.iter().find(|(s, _)| *s == surface) else {
			return false;
		};
		let rect = *rect;
		let grab = self.seat.get_keyboard().is_some_and(|k| {
			let m = k.modifier_state();
			m.logo && !m.ctrl && !m.alt && !m.shift
		}) && self.seat.get_pointer().is_some_and(|p| !p.is_grabbed());
		self.raise_float(&surface);
		if grab {
			self.floating.drag = Some(Drag {
				surface,
				button,
				start,
				rect,
			});
		}
		grab
	}
	pub fn float_motion(&mut self, position: (f64, f64)) -> bool {
		let Some(drag) = &self.floating.drag else {
			return false;
		};
		let i = self.scene_index(&drag.surface);
		let scene = &self.scenes[i];
		if !scene.floating || !scene.contains(&drag.surface) {
			return true;
		}
		let delta = (
			(position.0 - drag.start.0).round() as i32,
			(position.1 - drag.start.1).round() as i32,
		);
		let resize = drag.button == 273;
		let mut next = drag.rect.dragged(resize, delta, scene.size);
		if resize {
			next = next.constrained(&drag.surface);
			next.w = next.w.min(scene.size.0 - next.x);
			next.h = next.h.min(scene.size.1 - next.y);
		}
		if let Some((_, rect)) = self
			.floating
			.windows
			.iter_mut()
			.find(|(s, _)| *s == drag.surface)
			&& *rect != next
		{
			*rect = next;
			if resize {
				self.configure_windows();
			} else {
				self.reflow();
			}
		}
		true
	}
}

#[test]
fn test_floating_move_resize_clamps_to_output() {
	let r = Rect {
		x: 16,
		y: 16,
		w: 200,
		h: 200,
	};
	let moved = r.dragged(false, (900, 600), (768, 480));
	assert_eq!((moved.x, moved.y), (568, 280));
	let small = moved.dragged(true, (-900, -600), (768, 480));
	assert_eq!((small.w, small.h), (64, 48));
	assert_eq!(moved.dragged(true, (200, 200), (768, 480)), moved);
	assert_eq!(
		moved.fit((80, 60)),
		Rect {
			x: 0,
			y: 0,
			w: 80,
			h: 60
		}
	);
}

#[test]
fn test_floating_size_hints() {
	assert_eq!(limit(100, 160, 0), 160);
	assert_eq!(limit(300, 0, 250), 250);
	assert_eq!(limit(300, 0, 0), 300);
	assert_eq!(limit(120, 125, 125), 125);
}

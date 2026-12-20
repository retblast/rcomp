//! Paint the moving strip without changing surface ownership or input focus.
use super::{Scanout, blit};
use crate::{
	scale::Blit,
	server::App,
	tiling::{Rect, layout},
	workspace::Id,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

impl App {
	fn preview_windows(&self, id: Id, size: (i32, i32)) -> Vec<(WlSurface, Rect)> {
		let full = Rect {
			x: 0,
			y: 0,
			w: size.0,
			h: size.1,
		};
		if let Some((_, scene)) = self
			.scenes
			.iter()
			.enumerate()
			.find(|(i, _)| self.strip.at(*i) == id)
		{
			if !scene.tiles.is_empty() {
				return scene.tiles.clone();
			}
			return scene.mapped.iter().map(|s| (s.clone(), full)).collect();
		}
		let mut windows: Vec<_> = self
			.parked
			.iter()
			.filter(|p| p.workspace == id)
			.map(|p| p.surface.clone())
			.collect();
		let Some(top) = windows.last() else {
			return vec![];
		};
		if self.stacked || self.fullscreen.contains(top) {
			return vec![(top.clone(), full)];
		}
		if self.strip.floating.contains(&id) {
			return self.floating.ordered(&windows, size);
		}
		if windows.len() == 1 {
			return vec![(top.clone(), full)];
		}
		windows.sort_by_cached_key(|s| {
			self.xdg_shell_state
				.toplevel_surfaces()
				.iter()
				.position(|t| t.wl_surface() == s)
		});
		let slots = layout(size, windows.len());
		windows.into_iter().zip(slots).collect()
	}
}

impl Scanout {
	pub fn slide(&mut self, app: &App, index: usize, progress: f64) {
		self.upload(None, None);
		let target = &app.scenes[index];
		let width = self.image.width() as i32;
		let offset = (progress * f64::from(width)).round() as i32;
		if self.stats {
			eprintln!("KMS slide output={index} offset={offset}");
		}
		let step = if progress < 0. { 1 } else { -1 };
		let physical = |n: i32| (f64::from(n) * target.scale.factor()).round() as i32;
		for delta in [0, step] {
			let Some(id) = app.strip.relative(index, delta) else {
				continue;
			};
			let base = offset + delta as i32 * width;
			for (surface, rect) in app.preview_windows(id, target.size) {
				let x = base + physical(rect.x);
				let right = (base + physical(rect.x + rect.w)).min(base + width);
				if x >= width || right <= 0 || right <= x {
					continue;
				}
				let source = app
					.scenes
					.iter()
					.find(|s| s.mapped.as_ref() == Some(&surface));
				let (frame, direct) = if let Some(s) = source {
					(&s.frame, &s.direct)
				} else if let Some(w) = app.parked.iter().find(|w| w.surface == surface) {
					(&w.frame, &w.direct)
				} else {
					continue;
				};
				let copied = direct.as_ref().and_then(|d| {
					d.copy()
						.map_err(|e| eprintln!("Swipe DMA-BUF read failed: {e}"))
						.ok()
				});
				let Some(frame) = copied.as_ref().or(frame.as_ref()) else {
					continue;
				};
				let (w, h, _) = *frame;
				let mut blit = target.surface_blit(&surface, w, h).unwrap_or(Blit {
					src: [0., 0., w as f32, h as f32],
					dst: [w, h],
					origin: [0, 0],
					clip: [w, h],
				});
				let y = physical(rect.y);
				blit.origin = [x, y];
				blit.clip = [(right - x) as u32, (physical(rect.y + rect.h) - y) as u32];
				self.overlay
					.get_or_insert_with(|| blit::Scaler::new(&self.device, true))
					.draw(&self.device, &self.queue, &self.image, frame, blit);
			}
		}
	}
}

//! Paint the moving strip without changing surface ownership or input focus.
use super::{Scanout, blit};
use crate::{
	scale::Blit,
	server::App,
	tiling::{Rect, layout},
	workspace::Id,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

use smithay::wayland::compositor::with_states;
use std::{cell::Cell, collections::HashMap};

#[derive(Default)]
struct Revision(Cell<u64>);

pub(crate) fn new_buffer(surface: &WlSurface) -> u64 {
	with_states(surface, |s| {
		s.data_map.insert_if_missing(Revision::default);
		s.data_map.get::<Revision>().map_or(0, |r| {
			let next = r.0.get().wrapping_add(1);
			r.0.set(next);
			next
		})
	})
}

struct Preview {
	revision: u64,
	size: (u32, u32),
	group: wgpu::BindGroup,
}
impl Preview {
	fn bytes(&self) -> u64 {
		u64::from(self.size.0) * u64::from(self.size.1) * 4
	}
}

#[derive(Default)]
pub struct Cache {
	entries: HashMap<WlSurface, Preview>,
	bytes: u64,
}
impl Cache {
	pub fn clear(&mut self) {
		self.entries.clear();
		self.bytes = 0;
	}
	fn lookup(&mut self, surface: &WlSurface, revision: u64) -> Option<&Preview> {
		if self
			.entries
			.get(surface)
			.is_some_and(|p| p.revision != revision)
			&& let Some(old) = self.entries.remove(surface)
		{
			self.bytes -= old.bytes();
		}
		self.entries.get(surface)
	}
	fn retain(&mut self, surface: WlSurface, entry: Preview) {
		if self.entries.len() < 64 && self.bytes + entry.bytes() <= 64 * 1024 * 1024 {
			self.bytes += entry.bytes();
			self.entries.insert(surface, entry);
		}
	}
}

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
		let positions: HashMap<_, _> = self
			.xdg_shell_state
			.toplevel_surfaces()
			.iter()
			.enumerate()
			.map(|(i, t)| (t.wl_surface(), i))
			.collect();
		windows.sort_by_cached_key(|s| positions.get(s).copied());
		let slots = layout(
			size,
			&windows,
			self.strip.splits.get(&id).map_or(&[], Vec::as_slice),
		);
		windows.into_iter().zip(slots).collect()
	}
}

impl Scanout {
	pub fn slide(&mut self, app: &App, index: usize, progress: f64) {
		self.upload(None, None);
		let target = &app.scenes[index];
		self.tile_images.clear();
		self.lower = None;
		self.prune_panels(target, &app.window_children);
		self.paint_panels(target, false, None);
		let width = self.image.width() as i32;
		let offset = (progress * f64::from(width)).round() as i32;
		let mut uploaded = 0;
		let mut reused = 0;
		let scaler = self
			.overlay
			.get_or_insert_with(|| blit::Scaler::new(&self.device, true));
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
				let revision = with_states(&surface, |s| {
					s.data_map.get::<Revision>().map_or(0, |r| r.0.get())
				});
				let mut fresh = None;
				let preview = if let Some(hit) = self.previews.lookup(&surface, revision) {
					reused += hit.bytes();
					hit
				} else {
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
					scaler.upload(&self.device, &self.queue, frame);
					let Some(group) = scaler.take_group() else {
						continue;
					};
					let entry = fresh.insert(Preview {
						revision,
						group,
						size: (frame.0, frame.1),
					});
					uploaded += entry.bytes();
					entry
				};
				let (w, h) = preview.size;
				let mut blit = target.surface_blit(&surface, w, h).unwrap_or(Blit {
					opaque: false,
					src: [0., 0., w as f32, h as f32],
					dst: [w, h],
					origin: [0, 0],
					clip: [w, h],
				});
				let y = physical(rect.y);
				blit.origin = [x, y];
				blit.clip = [(right - x) as u32, (physical(rect.y + rect.h) - y) as u32];
				let mut encoder = self.device.create_command_encoder(&Default::default());
				scaler.paint(
					&mut encoder,
					&self.queue,
					&self.image_view,
					(self.image.width(), self.image.height()),
					&preview.group,
					blit,
				);
				self.queue.submit([encoder.finish()]);
				if let Some(entry) = fresh {
					self.previews.retain(surface, entry);
				}
			}
		}
		self.paint_panels(target, true, None);
		if self.stats {
			eprintln!(
				"KMS slide output={index} uploaded={uploaded} reused={reused} offset={offset}"
			);
		}
	}
}

//! Logical tile rectangles drive XDG configure, input and Vulkan clipping.
use crate::{outputs::Scene, server::App};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct Rect {
	pub x: i32,
	pub y: i32,
	pub w: i32,
	pub h: i32,
}
impl Rect {
	fn contains(self, x: f64, y: f64) -> bool {
		(self.x as f64..(self.x + self.w) as f64).contains(&x)
			&& (self.y as f64..(self.y + self.h) as f64).contains(&y)
	}
	fn split(self) -> Option<(Self, Self)> {
		let horizontal = self.w >= self.h;
		let length = if horizontal { self.w } else { self.h };
		if length < 2 {
			return None;
		}
		let gap = 8.min(length - 2);
		let start = (length - gap) / 2;
		let end = length - gap - start;
		Some(if horizontal {
			(
				Self { w: start, ..self },
				Self {
					x: self.x + start + gap,
					w: end,
					..self
				},
			)
		} else {
			(
				Self { h: start, ..self },
				Self {
					y: self.y + start + gap,
					h: end,
					..self
				},
			)
		})
	}
}

pub(crate) fn layout((w, h): (i32, i32), count: usize) -> Vec<Rect> {
	let mut slots = Vec::new();
	if count < 2 {
		return slots;
	}
	let gap = 8.min((w.min(h) - 1) / 2);
	slots.push(Rect {
		x: gap,
		y: gap,
		w: w - 2 * gap,
		h: h - 2 * gap,
	});
	while slots.len() < count {
		let Some((index, (a, b))) = slots
			.iter()
			.enumerate()
			.rev()
			.find_map(|(i, r)| r.split().map(|pair| (i, pair)))
		else {
			return Vec::new();
		};
		slots[index] = a;
		slots.insert(index + 1, b);
	}
	slots
}

impl Scene {
	pub fn contains(&self, surface: &WlSurface) -> bool {
		self.mapped.as_ref() == Some(surface) || self.tiles.iter().any(|(s, _)| s == surface)
	}
	pub fn hit(&self, x: f64, y: f64) -> Option<(WlSurface, (f64, f64))> {
		self.panel_hit(x, y, true)
			.or_else(|| self.window_popup_hit(x, y))
			.or_else(|| self.window_hit(x, y))
			.or_else(|| self.panel_hit(x, y, false))
	}
	fn window_hit(&self, x: f64, y: f64) -> Option<(WlSurface, (f64, f64))> {
		let offset = f64::from(self.output.current_location().x);
		if self.tiles.is_empty() {
			let surface = self.mapped.as_ref()?;
			if let Some((w, h, _)) = &self.frame
				&& self.direct.is_none()
			{
				let (lw, lh) = self.surface_blit(surface, *w, *h).map_or(
					(
						*w as f64 / self.scale.factor(),
						*h as f64 / self.scale.factor(),
					),
					|b| {
						(
							f64::from(b.dst[0]) / self.scale.factor(),
							f64::from(b.dst[1]) / self.scale.factor(),
						)
					},
				);
				let local = (x - offset, y);
				if local.0 < 0. || local.1 < 0. || local.0 >= lw || local.1 >= lh {
					return None;
				}
			}
			return Some((surface.clone(), (offset, 0.)));
		}
		self.tiles
			.iter()
			.rev()
			.find(|(_, r)| r.contains(x - offset, y))
			.map(|(s, r)| (s.clone(), (offset + f64::from(r.x), f64::from(r.y))))
	}
}

impl App {
	pub fn reflow(&mut self) {
		if !self.standalone {
			return;
		}
		for (i, scene) in self.scenes.iter_mut().enumerate() {
			let id = self.strip.at(i);
			let mut surfaces: Vec<_> = self
				.parked
				.iter()
				.filter(|p| p.workspace == id)
				.map(|p| p.surface.clone())
				.collect();
			if let Some(main) = &scene.mapped {
				if self.stacked || self.fullscreen.contains(main) {
					surfaces.clear();
				}
				surfaces.push(main.clone());
			}
			// Fullscreen changes which buffer owns the primary slot. Keep the
			// tile order independent of that temporary change in ownership.
			surfaces.sort_by_cached_key(|surface| {
				self.xdg_shell_state
					.toplevel_surfaces()
					.iter()
					.position(|t| t.wl_surface() == surface)
			});
			let full = scene
				.mapped
				.as_ref()
				.is_some_and(|s| self.fullscreen.contains(s));
			if scene.fullscreen != full {
				scene.invalidate();
				scene.fullscreen = full;
			}
			scene.floating = self.strip.floating.contains(&id) && !full;
			let area = if full {
				scene.full_area()
			} else {
				scene.work_area()
			};
			let available = (area.w, area.h);
			let mut next: Vec<_> = if scene.floating {
				for (index, surface) in surfaces.iter().enumerate() {
					let frame = if scene.mapped.as_ref() == Some(surface) {
						scene.frame.as_ref()
					} else {
						self.parked
							.iter()
							.find(|p| p.surface == *surface)
							.and_then(|p| p.frame.as_ref())
					};
					self.floating.remember(
						surface,
						index,
						scene.size,
						frame.map(|(w, h, _)| (*w as i32, *h as i32)),
					);
				}
				self.floating.ordered(&surfaces, available)
			} else {
				let slots = if surfaces.len() == 1 && scene.has_panels() {
					vec![Rect {
						x: 0,
						y: 0,
						w: area.w,
						h: area.h,
					}]
				} else {
					layout(available, surfaces.len())
				};
				surfaces.into_iter().zip(slots).collect()
			};
			for (_, r) in &mut next {
				r.x += area.x;
				r.y += area.y;
			}
			if next == scene.tiles {
				continue;
			}
			for (old, _) in &scene.tiles {
				if scene.mapped.as_ref() != Some(old) && !next.iter().any(|(s, _)| s == old) {
					scene.output.leave(old);
				}
			}
			for (s, _) in &next {
				scene.output.enter(s);
				scene.scale.notify(s);
			}
			scene.tiles = next;
			scene.invalidate();
		}
	}
	pub fn cycle_tile(&mut self, index: usize) -> bool {
		let scene = &self.scenes[index];
		if scene.tiles.len() < 2 {
			return false;
		}

		if scene.floating {
			let next = scene.tiles[0].0.clone();
			self.raise_float(&next);
			return true;
		}
		let focus = self.window_focus();
		let i = scene
			.tiles
			.iter()
			.position(|(s, _)| Some(s) == focus.as_ref())
			.map_or(0, |i| (i + 1) % scene.tiles.len());
		let next = scene.tiles[i].0.clone();
		self.focus_window(Some(next));
		true
	}
}

#[test]
fn test_tiling_fractional_output_and_odd_splits() {
	let slots = layout((768, 480), 3);
	assert_eq!(
		slots,
		[
			Rect {
				x: 8,
				y: 8,
				w: 372,
				h: 464
			},
			Rect {
				x: 388,
				y: 8,
				w: 372,
				h: 228
			},
			Rect {
				x: 388,
				y: 244,
				w: 372,
				h: 228
			}
		]
	);
	for (w, h) in [(769, 481), (481, 769), (1920, 1080)] {
		for n in 2..=9 {
			let slots = layout((w, h), n);
			assert_eq!(slots.len(), n);
			for (i, a) in slots.iter().enumerate() {
				assert!(
					a.x >= 8
						&& a.y >= 8 && a.x + a.w <= w - 8
						&& a.y + a.h <= h - 8
						&& a.w > 0 && a.h > 0
				);
				assert!(slots[..i].iter().all(|b| a.x + a.w <= b.x
					|| b.x + b.w <= a.x
					|| a.y + a.h <= b.y
					|| b.y + b.h <= a.y));
			}
		}
	}
}

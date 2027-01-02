//! Logical tile rectangles drive XDG configure, input and Vulkan clipping.
use crate::{layers::WindowChildren, outputs::Scene, server::App};
use smithay::{
	reexports::wayland_server::protocol::wl_surface::WlSurface,
	wayland::{
		compositor::{SurfaceAttributes, with_states},
		shell::xdg::{SurfaceCachedState, XDG_TOPLEVEL_ROLE},
	},
};
use std::cell::Cell;

#[derive(Default)]
struct CustomInput(Cell<bool>);

impl App {
	// A region-only commit can change the target without physical motion.
	// Check the first reset to the default region too.
	pub fn refresh_window_input(&mut self, surface: &WlSurface) {
		let custom = with_states(surface, |s| {
			if s.role != Some(XDG_TOPLEVEL_ROLE)
				&& s.role != Some(smithay::wayland::xwayland_shell::XWAYLAND_SHELL_ROLE)
			{
				return false;
			}
			let explicit = s
				.cached_state
				.get::<SurfaceAttributes>()
				.current()
				.input_region
				.is_some();
			if explicit {
				s.data_map.insert_if_missing(CustomInput::default);
			}
			s.data_map
				.get::<CustomInput>()
				.is_some_and(|v| v.0.replace(explicit) || explicit)
		});
		if !custom || self.is_locked() {
			return;
		}
		let (x, y) = self.pointer_position();
		let scene = self.at_x(x);
		if scene.contains(surface)
			&& let Some(p) = self.seat.get_pointer()
			&& p.current_focus() != scene.hit(x, y, &self.window_children).map(|(s, _)| s)
		{
			self.refresh_pointer();
		}
	}
}

#[derive(Default)]
struct Minimum(Cell<[i32; 2]>);

pub fn minimum_changed(surface: &WlSurface) -> bool {
	with_states(surface, |s| {
		if s.role != Some(XDG_TOPLEVEL_ROLE) {
			return false;
		}
		let min = s
			.cached_state
			.get::<SurfaceCachedState>()
			.current()
			.min_size;
		let value = [min.w.max(0), min.h.max(0)];
		if value != [0, 0] {
			s.data_map.insert_if_missing(Minimum::default);
		}
		s.data_map
			.get::<Minimum>()
			.is_some_and(|m| m.0.replace(value) != value)
	})
}

fn minimums(surfaces: &[WlSurface]) -> Vec<[i32; 2]> {
	surfaces
		.iter()
		.map(|surface| {
			with_states(surface, |s| {
				s.data_map.get::<Minimum>().map_or([0, 0], |m| m.0.get())
			})
		})
		.collect()
}

pub const SHRUNK_FRACTION: f64 = 0.15;
pub const SHRUNK_MIN_W: i32 = 160;
pub const SHRUNK_MIN_H: i32 = 120;

pub(crate) fn layout(size: (i32, i32), surfaces: &[WlSurface], offsets: &[i32]) -> Vec<Rect> {
	solve(size, minimums(surfaces), offsets, &[], None)
}

pub(crate) fn layout_with_shrink(
	size: (i32, i32),
	surfaces: &[WlSurface],
	offsets: &[i32],
	shrunk: &[bool],
) -> Vec<Rect> {
	solve(size, minimums(surfaces), offsets, shrunk, None)
}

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
	fn divide(self, horizontal: bool, gap: i32, start: i32) -> (Self, Self) {
		let offset = start + gap;
		if horizontal {
			(
				Self { w: start, ..self },
				Self {
					x: self.x + offset,
					w: self.w - offset,
					..self
				},
			)
		} else {
			(
				Self { h: start, ..self },
				Self {
					y: self.y + offset,
					h: self.h - offset,
					..self
				},
			)
		}
	}
}

struct Split {
	index: usize,
	axis: usize,
	gap: i32,
	limits: [i32; 2],
	pair_shrunk: [bool; 2],
}

#[cfg(test)]
fn slots(size: (i32, i32), minimums: Vec<[i32; 2]>) -> Vec<Rect> {
	solve(size, minimums, &[], &[], None)
}

#[derive(Clone, Copy)]
pub(crate) struct Divider {
	pub index: usize,
	pub axis: usize,
	pub offset: i32,
	pub range: [i32; 2],
	rect: Rect,
	edge: i32,
	gap: i32,
}

impl Divider {
	fn distance(self, tile: Rect, point: [f64; 2]) -> Option<f64> {
		let axis = self.axis;
		let start = [tile.x, tile.y][axis];
		let end = start + [tile.w, tile.h][axis];
		let other = 1 - axis;
		let origin = [self.rect.x, self.rect.y][other];
		if !(f64::from(origin)..f64::from(origin + [self.rect.w, self.rect.h][other]))
			.contains(&point[other])
		{
			return None;
		}
		let edge = if end == self.edge {
			end
		} else if start == self.edge + self.gap {
			start
		} else {
			return None;
		};
		Some((point[axis] - f64::from(edge)).abs())
	}
}

pub(crate) fn nearest(
	scene: &Scene,
	tile: Rect,
	point: (f64, f64),
	offsets: &[i32],
) -> Option<Divider> {
	let area = scene.work_area();
	let local = Rect {
		x: tile.x - area.x,
		y: tile.y - area.y,
		..tile
	};
	let pos = [
		point.0 - f64::from(scene.output.current_location().x + area.x),
		point.1 - f64::from(area.y),
	];
	let surfaces: Vec<_> = scene.tiles.iter().map(|(s, _)| s.clone()).collect();
	let mut dividers = Vec::new();
	solve(
		(area.w, area.h),
		minimums(&surfaces),
		offsets,
		&[],
		Some(&mut dividers),
	);
	dividers
		.into_iter()
		.filter_map(|d| d.distance(local, pos).map(|dist| (dist, d)))
		.min_by(|a, b| a.0.total_cmp(&b.0))
		.map(|(_, d)| d)
}

fn solve(
	(w, h): (i32, i32),
	mut minimums: Vec<[i32; 2]>,
	offsets: &[i32],
	shrunk: &[bool],
	mut dividers: Option<&mut Vec<Divider>>,
) -> Vec<Rect> {
	let count = minimums.len();
	if count < 2 || w < 1 || h < 1 {
		return Vec::new();
	}
	let gap = 8.min((w.min(h) - 1) / 2);
	let root = Rect {
		x: gap,
		y: gap,
		w: w - 2 * gap,
		h: h - 2 * gap,
	};
	let mut tiles = Vec::with_capacity(count);
	tiles.push(root);
	let mut splits = Vec::with_capacity(count - 1);
	// Choose axes from the original geometry so a hint cannot reorder the tree.
	while tiles.len() < count {
		let Some(index) = tiles.iter().rposition(|r| r.w.max(r.h) >= 2) else {
			return Vec::new();
		};
		let rect = tiles[index];
		let axis = usize::from(rect.h > rect.w);
		let length = rect.w.max(rect.h);
		let gap = 8.min(length - 2);
		let (a, b) = rect.divide(axis == 0, gap, (length - gap) / 2);
		tiles[index] = a;
		tiles.insert(index + 1, b);
		splits.push(Split {
			index,
			axis,
			gap,
			limits: [0; 2],
			pair_shrunk: [false; 2],
		});
	}
	let has_shrink = shrunk.iter().any(|&s| s);
	if offsets.is_empty()
		&& dividers.is_none()
		&& !has_shrink
		&& tiles
			.iter()
			.zip(&minimums)
			.all(|(r, m)| r.w >= m[0] && r.h >= m[1])
	{
		return tiles;
	}
	// Fold sibling requirements into their parent, including the original gap.
	for m in &mut minimums {
		*m = m.map(|n| n.max(1));
	}
	let mut subtree_shrunk: Vec<bool> = (0..count)
		.map(|i| shrunk.get(i).copied().unwrap_or(false))
		.collect();
	for split in splits.iter_mut().rev() {
		let i = split.index;
		let axis = split.axis;
		let right = minimums.remove(i + 1);
		let right_shrunk = subtree_shrunk.remove(i + 1);
		let left = &mut minimums[i];
		let left_shrunk = subtree_shrunk[i];
		split.limits = [left[axis], right[axis]];
		split.pair_shrunk = [left_shrunk, right_shrunk];
		left[axis] = left[axis]
			.saturating_add(split.gap)
			.saturating_add(right[axis]);
		left[1 - axis] = left[1 - axis].max(right[1 - axis]);
		subtree_shrunk[i] = left_shrunk && right_shrunk;
	}
	let fits = [minimums[0][0] <= root.w, minimums[0][1] <= root.h];
	tiles.truncate(1);
	tiles[0] = root;
	for (
		ordinal,
		Split {
			index,
			axis,
			gap,
			limits,
			pair_shrunk,
		},
	) in splits.into_iter().enumerate()
	{
		let r = tiles[index];
		let available = [r.w, r.h][axis] - gap;
		let mut start = available / 2;
		if fits[axis] {
			let half = start;
			let floor = [64, 48][axis].min(half);
			let low = limits[0].max(floor.min(available - limits[1]));
			let high = (available - limits[1]).min((available - floor).max(limits[0]));
			let target = (([root.w, root.h][axis] as f64 * SHRUNK_FRACTION).round() as i32)
				.max([SHRUNK_MIN_W, SHRUNK_MIN_H][axis]);
			let min_s = floor.min(available - limits[1]).max(1);
			let max_s = (available - limits[1]).min(available - floor).max(min_s);
			start = match pair_shrunk {
				[true, false] => target.clamp(min_s, max_s),
				[false, true] => available.saturating_sub(target).clamp(min_s, max_s),
				_ => half
					.saturating_add(offsets.get(ordinal).copied().unwrap_or_default())
					.clamp(low, high),
			};
			if let Some(out) = dividers.as_deref_mut()
				&& low < high
			{
				out.push(Divider {
					index: ordinal,
					axis,
					offset: start - half,
					range: [low - half, high - half],
					rect: r,
					edge: [r.x, r.y][axis] + start,
					gap,
				});
			}
		} else if pair_shrunk[0] != pair_shrunk[1] {
			let target = (([root.w, root.h][axis] as f64 * SHRUNK_FRACTION).round() as i32)
				.max([SHRUNK_MIN_W, SHRUNK_MIN_H][axis]);
			let max_s = (available - 1).max(1);
			start = if pair_shrunk[0] {
				target.clamp(1, max_s)
			} else {
				available.saturating_sub(target).clamp(1, max_s)
			};
		}
		let (a, b) = r.divide(axis == 0, gap, start);
		tiles[index] = a;
		tiles.insert(index + 1, b);
	}
	tiles
}

// Floating windows paint from back to front. Raising a parent must not
// cover its dialog. Keep unrelated windows in their existing order.
fn above_parent<T: PartialEq>(stack: &mut [(T, Rect)], child: &T, parent: &T) {
	if let Some(i) = stack.iter().position(|(s, _)| s == child)
		&& let Some(j) = stack.iter().position(|(s, _)| s == parent)
		&& i < j
	{
		stack[i..=j].rotate_left(1);
	}
}

fn child_point(
	point: (f64, f64),
	origin: (f64, f64),
	dst: [u32; 2],
	scale: f64,
) -> Option<(i32, i32)> {
	let (x, y) = (point.0 - origin.0, point.1 - origin.1);
	((0.0..f64::from(dst[0]) / scale).contains(&x) && (0.0..f64::from(dst[1]) / scale).contains(&y))
		.then(|| (x.floor() as i32, y.floor() as i32))
}

impl Scene {
	pub fn contains(&self, surface: &WlSurface) -> bool {
		self.mapped.as_ref() == Some(surface) || self.tiles.iter().any(|(s, _)| s == surface)
	}
	pub fn hit(
		&self,
		x: f64,
		y: f64,
		children: &WindowChildren,
	) -> Option<(WlSurface, (f64, f64))> {
		self.panel_hit(x, y, true)
			.or_else(|| self.x11_overlay_hit(x, y))
			.or_else(|| self.window_popup_hit(x, y, children))
			.or_else(|| self.window_hit(x, y, children))
			.or_else(|| self.panel_hit(x, y, false))
	}
	fn x11_overlay_hit(&self, x: f64, y: f64) -> Option<(WlSurface, (f64, f64))> {
		let location = self.output.current_location();
		let output_x = f64::from(location.x);
		let output_y = f64::from(location.y);
		self.x11_overlays.iter().rev().find_map(|overlay| {
			let local_x = x - output_x;
			let local_y = y - output_y;
			if !overlay.rect.contains(local_x, local_y) {
				return None;
			}
			let origin = (
				output_x + f64::from(overlay.rect.x),
				output_y + f64::from(overlay.rect.y),
			);
			let point = ((x - origin.0).floor() as i32, (y - origin.1).floor() as i32);
			crate::layers::popups::accepts(&overlay.surface, point)
				.then(|| (overlay.surface.clone(), origin))
		})
	}
	// The root input region does not constrain a child's input region.
	fn child_hit(
		&self,
		subs: &[crate::layers::Subsurface],
		base: (f64, f64),
		position: (f64, f64),
	) -> Option<(WlSurface, (f64, f64))> {
		use smithay::backend::allocator::Buffer;
		let scale = self.scale.factor();
		subs.iter().rev().find_map(|sub| {
			let (w, h) = sub
				.frame
				.as_ref()
				.map(|(w, h, _)| (*w, *h))
				.or_else(|| sub.direct.as_ref().map(|f| (f.dma.width(), f.dma.height())))?;
			let blit = self.surface_blit(&sub.surface, w, h)?;
			let origin = (
				base.0 + f64::from(sub.location.0),
				base.1 + f64::from(sub.location.1),
			);
			let point = child_point(position, origin, blit.dst, scale)?;
			crate::layers::popups::accepts(&sub.surface, point)
				.then(|| (sub.surface.clone(), origin))
		})
	}
	fn window_hit(
		&self,
		x: f64,
		y: f64,
		children: &WindowChildren,
	) -> Option<(WlSurface, (f64, f64))> {
		let offset = f64::from(self.output.current_location().x);
		let lone = self
			.lone_overlay(children)
			.map(|s| (s.clone(), self.full_area()));
		if self.tiles.is_empty() && lone.is_none() {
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
			let local = ((x - offset).floor() as i32, y.floor() as i32);
			return crate::layers::popups::accepts(surface, local)
				.then(|| (surface.clone(), (offset, 0.)));
		}
		self.tiles
			.iter()
			.chain(lone.iter())
			.rev()
			.find_map(|(s, r)| {
				if !r.contains(x - offset, y) {
					return None;
				}
				let (gx, gy) = crate::scale::window_geometry_origin(s);
				let ox = offset + f64::from(r.x) - f64::from(gx);
				let oy = f64::from(r.y) - f64::from(gy);
				if let Some(hit) = children
					.get(s)
					.and_then(|subs| self.child_hit(subs, (ox, oy), (x, y)))
				{
					return Some(hit);
				}
				let local = ((x - ox).floor() as i32, (y - oy).floor() as i32);
				crate::layers::popups::accepts(s, local).then(|| (s.clone(), (ox, oy)))
			})
	}
}

impl App {
	pub fn reflow(&mut self) {
		if !self.standalone {
			return;
		}
		let order: std::collections::HashMap<_, _> = self
			.window_surfaces()
			.into_iter()
			.enumerate()
			.map(|(idx, s)| (s, idx))
			.collect();
		let parents: Vec<_> = self
			.window_surfaces()
			.into_iter()
			.filter_map(|surface| self.window_parent(&surface).map(|parent| (surface, parent)))
			.collect();
		let parked_frames: std::collections::HashMap<_, _> = self
			.parked
			.iter()
			.map(|p| (&p.surface, p.frame.as_ref()))
			.collect();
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
			surfaces.sort_by_cached_key(|surface| order.get(surface).copied());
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
			let mut shrunk_changed = !scene.shrunk.is_empty();
			let mut next_shrunk = Vec::new();
			let mut next: Vec<_> = if scene.floating {
				for (index, surface) in surfaces.iter().enumerate() {
					let frame = if scene.mapped.as_ref() == Some(surface) {
						scene.frame.as_ref()
					} else {
						parked_frames.get(surface).copied().flatten()
					};
					self.floating.remember(
						surface,
						index,
						scene.size,
						frame.map(|(w, h, _)| (*w as i32, *h as i32)),
					);
				}
				let mut stack = self.floating.ordered(&surfaces, available);
				for (surface, parent) in &parents {
					above_parent(&mut stack, surface, parent);
				}
				stack
			} else {
				let shrunk_flags: Vec<bool> = surfaces
					.iter()
					.map(|s| {
						!scene.floating
							&& !scene.fullscreen && surfaces.len() >= 2
							&& self.windows.is_shrinkable(s)
							&& self.focus.window.as_ref() != Some(s)
					})
					.collect();
				let slots = if surfaces.len() == 1 && (scene.has_panels() || scene.fullscreen) {
					vec![Rect {
						x: 0,
						y: 0,
						w: area.w,
						h: area.h,
					}]
				} else {
					layout_with_shrink(
						available,
						&surfaces,
						self.strip.splits.get(&id).map_or(&[], Vec::as_slice),
						&shrunk_flags,
					)
				};
				next_shrunk = if scene.floating || surfaces.len() < 2 {
					Vec::new()
				} else {
					surfaces
						.iter()
						.zip(&shrunk_flags)
						.filter_map(|(s, &f)| if f { Some(s.clone()) } else { None })
						.collect()
				};
				shrunk_changed = next_shrunk != scene.shrunk;
				surfaces.into_iter().zip(slots).collect()
			};
			for (_, r) in &mut next {
				r.x += area.x;
				r.y += area.y;
			}
			if !(next != scene.tiles || shrunk_changed) {
				continue;
			}
			if shrunk_changed {
				scene.shrunk = next_shrunk;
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
fn test_tiling_child_point_fractional_viewport_edges() {
	let origin = (1010., -4.);
	assert_eq!(
		child_point((1012.5, 2.), origin, [30, 15], 1.5),
		Some((2, 6))
	);
	assert_eq!(child_point((1009.9, 2.), origin, [30, 15], 1.5), None);
	assert_eq!(child_point((1012., 6.), origin, [30, 15], 1.5), None);
}

#[test]
fn test_tiling_raise_parent_keeps_dialog_on_top() {
	let r = Rect {
		x: 0,
		y: 0,
		w: 100,
		h: 100,
	};
	let mut stack = [(2, r), (3, r), (1, r)];
	above_parent(&mut stack, &2, &1);
	assert_eq!(stack.map(|(id, _)| id), [3, 1, 2]);
}

#[test]
fn test_tiling_fractional_output_and_odd_splits() {
	let initial = slots((768, 480), vec![[0, 0]; 3]);
	assert_eq!(
		initial,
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
			let slots = slots((w, h), vec![[0, 0]; n]);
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

#[test]
fn test_tiling_nested_minimum_and_impossible_axis() {
	let tiles = slots((768, 480), vec![[0, 0], [480, 300], [0, 0]]);
	assert_eq!(tiles[0].w, 264);
	assert_eq!(
		tiles[1],
		Rect {
			x: 280,
			y: 8,
			w: 480,
			h: 300
		}
	);
	assert_eq!(
		tiles[2],
		Rect {
			x: 280,
			y: 316,
			w: 480,
			h: 156
		}
	);
	let fallback = slots((768, 480), vec![[i32::MAX, 0], [480, 300], [0, 0]]);
	assert_eq!(
		(fallback[0].w, fallback[1].w, fallback[1].h),
		(372, 372, 300)
	);
}

#[test]
fn test_tiling_drag_nested_edges_and_minimums() {
	let mut edges = Vec::new();
	let tiles = solve(
		(768, 480),
		vec![[0, 0], [120, 0], [0, 0]],
		&[900, 40],
		&[],
		Some(&mut edges),
	);
	assert_eq!(tiles[0].w, 624);
	assert_eq!(tiles[1].w, 120);
	assert_eq!(tiles[1].h, 268);
	assert_eq!(edges[0].distance(tiles[1], [641., 10.]), Some(1.));
	assert_eq!(edges[1].distance(tiles[0], [40., 276.]), None);
	assert_eq!(edges[1].distance(tiles[2], [650., 285.]), Some(1.));
	assert_eq!(
		solve((768, 480), vec![[0, 0]; 2], &[i32::MAX], &[], None)[1].w,
		64
	);
}

#[test]
fn test_tiling_shrink_two_windows_one_collapsed() {
	let tiles = solve((1000, 600), vec![[0, 0]; 2], &[], &[true, false], None);
	assert_eq!(tiles.len(), 2);
	assert_eq!(tiles[0].w, SHRUNK_MIN_W);
	assert_eq!(tiles[1].x, tiles[0].x + tiles[0].w + 8);
	assert_eq!(tiles[1].x + tiles[1].w, 992);
}

#[test]
fn test_tiling_shrink_two_windows_fraction_exceeds_floor() {
	let tiles = solve((2000, 1000), vec![[0, 0]; 2], &[], &[false, true], None);
	let expected = (((2000 - 16) as f64) * SHRUNK_FRACTION).round() as i32;
	assert_eq!(tiles[1].w, expected);
	assert_eq!(tiles[0].x + tiles[0].w + 8, tiles[1].x);
}

#[test]
fn test_tiling_shrink_all_shrunk_keeps_equal_split() {
	let normal = slots((1000, 600), vec![[0, 0]; 2]);
	let all_shrunk = solve((1000, 600), vec![[0, 0]; 2], &[], &[true, true], None);
	assert_eq!(all_shrunk, normal);
}

#[test]
fn test_tiling_shrink_small_output_stays_positive() {
	let tiles = solve((240, 200), vec![[0, 0]; 2], &[], &[true, false], None);
	assert_eq!(tiles.len(), 2);
	assert!(tiles.iter().all(|r| r.w >= 1 && r.h >= 1));
	assert!(tiles[0].x + tiles[0].w <= tiles[1].x);
}

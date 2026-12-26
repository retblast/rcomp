//! Standalone pointer capture follows both keyboard and pointer focus.
use crate::server::App;
use smithay::{
	input::pointer::{PointerHandle, RelativeMotionEvent},
	reexports::wayland_server::protocol::wl_surface::WlSurface,
	utils::{Logical, Point},
	wayland::pointer_constraints::{
		PointerConstraint, PointerConstraintsHandler, with_pointer_constraint,
	},
};

smithay::delegate_pointer_constraints!(App);

impl PointerConstraintsHandler for App {
	fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
		if pointer.current_focus().as_ref() == Some(surface) {
			self.activate_constraint(pointer, surface);
		}
	}

	// Cursor hints are optional. Keep the last real position on release.
	fn cursor_position_hint(
		&mut self,
		_: &WlSurface,
		_: &PointerHandle<Self>,
		_: Point<f64, Logical>,
	) {
	}
}

type Position = (f64, f64);

impl App {
	pub fn release_constraint(&mut self) {
		if let Some(surface) = self.captured.take()
			&& let Some(p) = self.seat.get_pointer()
		{
			with_pointer_constraint(&surface, &p, |c| {
				if let Some(c) = c.filter(|c| c.is_active()) {
					c.deactivate();
				}
			});
		}
	}

	pub fn activate_constraint(&mut self, p: &PointerHandle<Self>, surface: &WlSurface) {
		if !with_pointer_constraint(surface, p, |c| c.is_some_and(|c| !c.is_active())) {
			return;
		}
		if self
			.seat
			.get_keyboard()
			.and_then(|k| k.current_focus())
			.as_ref() != Some(surface)
		{
			return;
		}
		self.capture_focused(p, surface);
	}

	pub fn capture_focused(&mut self, p: &PointerHandle<Self>, surface: &WlSurface) {
		if self.is_locked() || self.floating.dragging() {
			return;
		}
		let (x, y) = self.pointer_position();
		let Some((target, (ox, oy))) = self.at_x(x).hit(x, y, &self.window_children) else {
			return;
		};
		if target != *surface {
			return;
		}
		with_pointer_constraint(surface, p, |c| {
			if let Some(c) = c
				&& !c.is_active()
				&& c.region()
					.is_none_or(|r| r.contains(((x - ox).floor() as i32, (y - oy).floor() as i32)))
			{
				c.activate();
				self.captured = Some(surface.clone());
			}
		});
	}

	pub fn constrain_motion(
		&mut self,
		next: Position,
		delta: Option<&RelativeMotionEvent>,
	) -> Option<Position> {
		let Some(surface) = self.captured.clone() else {
			return Some(next);
		};
		let p = self.seat.get_pointer()?;
		let old = self.pointer_position();
		let Some((target, origin)) = self.at_x(old.0).hit(old.0, old.1, &self.window_children)
		else {
			self.release_constraint();
			return Some(next);
		};
		if target != surface || p.current_focus().as_ref() != Some(&surface) {
			self.release_constraint();
			return Some(next);
		}
		let mode = with_pointer_constraint(&surface, &p, |c| {
			let c = c.filter(|c| c.is_active())?;
			let inside = |pos: Position| {
				c.region().is_none_or(|region| {
					region.contains((
						(pos.0 - origin.0).floor() as i32,
						(pos.1 - origin.1).floor() as i32,
					))
				})
			};
			if !inside(old) {
				return None;
			}
			Some(match &*c {
				PointerConstraint::Locked(_) => None,
				PointerConstraint::Confined(_) => {
					Some(if c.region().is_some_and(|r| r.rects.len() > 1) {
						connected(old, next, inside)
					} else {
						limit(old, next, inside)
					})
				}
			})
		});
		let Some(mode) = mode else {
			self.release_constraint();
			return Some(next);
		};
		if let Some(pos) = mode {
			let clipped = limit(old, pos, |pt| {
				self.at_x(pt.0)
					.hit(pt.0, pt.1, &self.window_children)
					.is_some_and(|(s, _)| s == surface)
			});
			// Clipping against the surface can move a point into a region hole.
			if clipped != pos
				&& !with_pointer_constraint(&surface, &p, |c| {
					c.is_some_and(|c| {
						c.region().is_none_or(|region| {
							region.contains((
								(clipped.0 - origin.0).floor() as i32,
								(clipped.1 - origin.1).floor() as i32,
							))
						})
					})
				}) {
				return Some(old);
			}
			return Some(clipped);
		}
		if let Some(delta) = delta {
			p.relative_motion(self, Some((surface, origin.into())), delta);
			p.frame(self);
		}
		None
	}
}

// Region boundaries use integer surface coordinates. Check each crossed
// pixel on each axis so a fast motion cannot jump over a one-pixel gap.
fn connected(old: Position, next: Position, inside: impl Fn(Position) -> bool) -> Position {
	let mut point = old;
	for horizontal in [true, false] {
		let target = if horizontal { next.0 } else { next.1 };
		loop {
			let start = if horizontal { point.0 } else { point.1 };
			let step = start + (target - start).clamp(-1., 1.);
			let end = if horizontal {
				(step, point.1)
			} else {
				(point.0, step)
			};
			if !inside(end) {
				point = limit(point, end, &inside);
				break;
			}
			point = end;
			if (target - start).abs() <= 1. {
				break;
			}
		}
	}
	point
}

#[test]
fn test_constraints_disconnected_region_does_not_skip_gap() {
	let (x, y) = connected((1.75, 2.), (13., 7.), |(x, _)| !(5.0..6.0).contains(&x));
	assert!((4.99..5.).contains(&x));
	assert_eq!(y, 7.);
}

// Slide along an edge when only one component can move.
fn limit(old: Position, next: Position, inside: impl Fn(Position) -> bool) -> Position {
	if inside(next) {
		return next;
	}
	let mut point = old;
	for horizontal in [true, false] {
		let mut end = if horizontal {
			(next.0, point.1)
		} else {
			(point.0, next.1)
		};
		if inside(end) {
			point = end;
			continue;
		}
		for _ in 0..16 {
			let mid = ((point.0 + end.0) * 0.5, (point.1 + end.1) * 0.5);
			if inside(mid) {
				point = mid;
			} else {
				end = mid;
			}
		}
	}
	point
}

#[test]
fn test_constraints_slide_at_fractional_edge() {
	let (x, y) = limit((5., 5.), (100., 7.), |(x, y)| x < 10. && y < 10.);
	assert!((9.99..10.).contains(&x));
	assert_eq!(y, 7.);
}

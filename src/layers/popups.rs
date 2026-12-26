//! XDG popups attached to layer surfaces and to toplevel windows. Smithay
//! tracks the popup tree. The compositor places each popup, stages its buffer
//! and routes input.
use super::{Panel, WindowChildren};
use crate::{outputs::Scene, server::App, tiling::Rect};
use smithay::{
	desktop::{
		PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, PopupUngrabStrategy,
		find_popup_root_surface,
	},
	input::{Seat, pointer::Focus},
	reexports::wayland_server::{
		Resource,
		protocol::{wl_buffer::WlBuffer, wl_seat::WlSeat, wl_surface::WlSurface},
	},
	utils::{IsAlive, Logical, Rectangle, Serial},
	wayland::{
		compositor::{BufferAssignment, SurfaceAttributes, with_states},
		shell::xdg::{PopupSurface, PositionerState, XDG_POPUP_ROLE},
		viewporter::ViewportCachedState,
	},
};

type Pixels = (u32, u32, Vec<u8>);

/// Staged pixels of one mapped popup. The owning panel keeps the list.
pub struct Frame {
	pub surface: WlSurface,
	pub frame: Option<Pixels>,
	pub revision: u64,
	/// Surface size in logical pixels.
	pub size: (i32, i32),
}

/// A mapped popup in draw order. The origin is relative to the root surface
/// for a panel and relative to the output for a toplevel window.
pub struct Placed<'a> {
	pub frame: &'a Frame,
	pub origin: (i32, i32),
}

/// Offset of a popup surface origin from its root surface origin.
/// `location` is the popup geometry origin in the root geometry. `own` is the
/// geometry origin inside the popup surface. `shift` is the geometry origin
/// inside the root surface.
fn surface_origin(location: (i32, i32), own: (i32, i32), shift: (i32, i32)) -> (i32, i32) {
	(location.0 - own.0 + shift.0, location.1 - own.1 + shift.1)
}

/// Mapped popups of one root surface. The first item is the topmost popup.
/// Draw the list in reverse and hit test it in order. `shift` is the window
/// geometry origin of the root surface.
pub fn placed<'a>(root: &WlSurface, frames: &'a [Frame], shift: (i32, i32)) -> Vec<Placed<'a>> {
	if frames.is_empty() {
		return Vec::new();
	}
	PopupManager::popups_for_surface(root)
		.filter_map(|(kind, location)| {
			let frame = frames
				.iter()
				.find(|f| f.surface == *kind.wl_surface() && f.frame.is_some())?;
			let own = kind.geometry().loc;
			Some(Placed {
				frame,
				origin: surface_origin((location.x, location.y), (own.x, own.y), shift),
			})
		})
		.collect()
}

/// Origin of a window tile. A lone window without tiles covers the output.
fn tile_origin<T: PartialEq>(
	tiles: &[(T, Rect)],
	mapped: Option<&T>,
	root: &T,
) -> Option<(i32, i32)> {
	if tiles.is_empty() {
		return (mapped == Some(root)).then_some((0, 0));
	}
	tiles
		.iter()
		.find(|(s, _)| s == root)
		.map(|(_, r)| (r.x, r.y))
}

/// Roots that no scene shows. Their popups must go away.
fn hidden<T>(roots: &[T], visible: impl Fn(&T) -> bool) -> Vec<&T> {
	roots.iter().filter(|r| !visible(r)).collect()
}

fn anchor_shift(cropped: bool, geometry: (i32, i32)) -> (i32, i32) {
	if cropped { (0, 0) } else { geometry }
}

impl Scene {
	fn popup_anchor_shift(&self, root: &WlSurface, children: &WindowChildren) -> (i32, i32) {
		let cropped = !self.tiles.is_empty() || self.lone_overlay(children).is_some();
		anchor_shift(cropped, crate::scale::window_geometry_origin(root))
	}
	/// Origin of a mapped toplevel surface inside the output, in logical pixels.
	pub fn window_origin(&self, root: &WlSurface) -> Option<(i32, i32)> {
		tile_origin(&self.tiles, self.mapped.as_ref(), root)
	}
	pub fn has_window_popups(&self) -> bool {
		self.popups.iter().any(|f| f.frame.is_some())
	}
	/// True when the surface is a popup of a toplevel window on this output.
	pub fn owns_window_popup(&self, surface: &WlSurface) -> bool {
		self.popups.iter().any(|f| f.surface == *surface)
	}
	/// Popups of toplevel windows, topmost first. Origins are logical pixels
	/// inside the output.
	pub fn window_popups(&self, children: &WindowChildren) -> Vec<Placed<'_>> {
		if self.popups.is_empty() {
			return Vec::new();
		}
		let collect = |root: &WlSurface| {
			let at = self.window_origin(root)?;
			Some(
				placed(root, &self.popups, self.popup_anchor_shift(root, children))
					.into_iter()
					.map(move |p| Placed {
						frame: p.frame,
						origin: (p.origin.0 + at.0, p.origin.1 + at.1),
					}),
			)
		};
		if self.tiles.is_empty() {
			self.mapped
				.iter()
				.rev()
				.filter_map(collect)
				.flatten()
				.collect()
		} else {
			self.tiles
				.iter()
				.rev()
				.filter_map(|(s, _)| collect(s))
				.flatten()
				.collect()
		}
	}
	/// Topmost toplevel popup under the point and its origin in global logical
	/// coordinates.
	pub fn window_popup_hit(
		&self,
		x: f64,
		y: f64,
		children: &WindowChildren,
	) -> Option<(WlSurface, (f64, f64))> {
		let offset = f64::from(self.output.current_location().x);
		self.window_popups(children).into_iter().find_map(|popup| {
			let at = (
				offset + f64::from(popup.origin.0),
				f64::from(popup.origin.1),
			);
			local_point(at, popup.frame.size, x, y)
				.is_some_and(|point| accepts(&popup.frame.surface, point))
				.then(|| (popup.frame.surface.clone(), at))
		})
	}
}

/// Geometry of the popup in the coordinates of its parent window geometry.
/// `origin` is where that geometry starts inside the output. `area` is the
/// logical output area.
pub fn unconstrain(
	positioner: PositionerState,
	area: Rect,
	origin: (i32, i32),
) -> Rectangle<i32, Logical> {
	let target = Rectangle::new(
		(area.x - origin.0, area.y - origin.1).into(),
		(area.w, area.h).into(),
	);
	positioner.get_unconstrained_geometry(target)
}

/// Pointer position inside a popup of the given size, if any.
pub fn local_point(origin: (f64, f64), size: (i32, i32), x: f64, y: f64) -> Option<(i32, i32)> {
	let point = ((x - origin.0).floor() as i32, (y - origin.1).floor() as i32);
	((0..size.0).contains(&point.0) && (0..size.1).contains(&point.1)).then_some(point)
}

pub fn accepts(surface: &WlSurface, point: (i32, i32)) -> bool {
	with_states(surface, |s| {
		s.cached_state
			.get::<SurfaceAttributes>()
			.current()
			.input_region
			.as_ref()
			.is_none_or(|r| r.contains(point))
	})
}

fn stage(buffer: &WlBuffer, previous: Option<Pixels>) -> Option<Pixels> {
	if let Some(direct) = crate::direct::Frame::attach(buffer, false, &None) {
		// Frame releases the client buffer when the staged copy is complete.
		direct.copy().ok()
	} else {
		let frame = crate::server::copy_shm(buffer, previous);
		buffer.release();
		frame
	}
}

impl Panel {
	/// True for the panel surface and for every popup attached to it.
	pub fn owns(&self, surface: &WlSurface) -> bool {
		self.surface() == surface || self.popups.iter().any(|f| f.surface == *surface)
	}
}

/// Where the frames of a popup tree live.
#[derive(Clone, Copy)]
enum Owner {
	Panel(usize, usize),
	Window(usize),
}

impl Owner {
	fn scene(self) -> usize {
		match self {
			Self::Panel(s, _) | Self::Window(s) => s,
		}
	}
}

impl App {
	fn popup_root(popup: &PopupSurface) -> Option<WlSurface> {
		find_popup_root_surface(&PopupKind::Xdg(popup.clone())).ok()
	}
	fn panel_slot(&self, root: &WlSurface) -> Option<(usize, usize)> {
		self.scenes.iter().enumerate().find_map(|(s, scene)| {
			scene
				.panels
				.iter()
				.position(|p| p.surface() == root)
				.map(|p| (s, p))
		})
	}
	/// Find the layer panel or the mapped window that owns a popup tree.
	fn popup_owner(&self, root: &WlSurface) -> Option<Owner> {
		if let Some((s, p)) = self.panel_slot(root) {
			return Some(Owner::Panel(s, p));
		}
		self.scenes
			.iter()
			.position(|scene| scene.contains(root))
			.map(Owner::Window)
	}
	/// Root surface of a popup tree. Other surfaces return themselves.
	pub fn popup_root_of(&self, surface: &WlSurface) -> WlSurface {
		self.popups
			.find_popup(surface)
			.and_then(|kind| find_popup_root_surface(&kind).ok())
			.unwrap_or_else(|| surface.clone())
	}
	/// Place a popup inside its output and report the geometry to the client.
	fn popup_geometry(
		&self,
		popup: &PopupSurface,
		positioner: PositionerState,
	) -> Option<Rectangle<i32, Logical>> {
		let root = Self::popup_root(popup)?;
		let owner = self.popup_owner(&root)?;
		let scene = &self.scenes[owner.scene()];
		let mut origin = match owner {
			Owner::Panel(_, p) => {
				let rect = scene.panels[p].rect;
				(rect.x, rect.y)
			}
			Owner::Window(_) => {
				let at = scene.window_origin(&root)?;
				let shift = scene.popup_anchor_shift(&root, &self.window_children);
				(at.0 + shift.0, at.1 + shift.1)
			}
		};
		if let Some(parent) = popup.get_parent_surface()
			&& parent != root
			&& let Some((_, at)) = PopupManager::popups_for_surface(&root)
				.find(|(kind, _)| *kind.wl_surface() == parent)
		{
			origin = (origin.0 + at.x, origin.1 + at.y);
		}
		Some(unconstrain(positioner, scene.full_area(), origin))
	}
	/// Called for layer parents, toplevel parents and nested popups.
	pub fn popup_attach(&mut self, popup: PopupSurface) {
		// A popup created for a layer surface has no parent until `get_popup`.
		let Some(root) = Self::popup_root(&popup) else {
			return;
		};
		let positioner = popup.with_pending_state(|s| s.positioner);
		let Some(geometry) = self.popup_geometry(&popup, positioner) else {
			popup.send_popup_done();
			return;
		};
		popup.with_pending_state(|s| s.geometry = geometry);
		if let Some(owner) = self.popup_owner(&root) {
			let scene = &self.scenes[owner.scene()];
			scene.output.enter(popup.wl_surface());
			scene.scale.notify(popup.wl_surface());
		}
		let _ = self.popups.track_popup(PopupKind::Xdg(popup));
	}
	pub fn popup_reposition(
		&mut self,
		popup: PopupSurface,
		positioner: PositionerState,
		token: u32,
	) {
		let Some(geometry) = self.popup_geometry(&popup, positioner) else {
			return;
		};
		popup.with_pending_state(|s| {
			s.positioner = positioner;
			s.geometry = geometry;
		});
		popup.send_repositioned(token);
	}
	pub fn popup_grab(&mut self, popup: PopupSurface, seat: WlSeat, serial: Serial) {
		let Some(seat) = Seat::<Self>::from_resource(&seat) else {
			return;
		};
		let kind = PopupKind::Xdg(popup.clone());
		let Some(root) = Self::popup_root(&popup) else {
			return;
		};
		if self.popup_owner(&root).is_none() {
			return;
		}
		// Only the client that owns the pointer or keyboard may grab the seat.
		let owner = root.client();
		let holds = |focus: Option<WlSurface>| focus.is_some_and(|s| s.client() == owner);
		let pointer = seat.get_pointer();
		let keyboard = seat.get_keyboard();
		if !pointer.as_ref().is_some_and(|p| holds(p.current_focus()))
			&& !keyboard.as_ref().is_some_and(|k| holds(k.current_focus()))
		{
			popup.send_popup_done();
			return;
		}
		let Ok(mut grab) = self.popups.grab_popup(root.clone(), kind, &seat, serial) else {
			return;
		};
		let previous = grab.previous_serial().unwrap_or(serial);
		let keyboard_conflict = keyboard.as_ref().is_some_and(|keyboard| {
			keyboard.is_grabbed() && !(keyboard.has_grab(serial) || keyboard.has_grab(previous))
		});
		let pointer_conflict = pointer.as_ref().is_some_and(|pointer| {
			pointer.is_grabbed() && !(pointer.has_grab(serial) || pointer.has_grab(previous))
		});
		if keyboard_conflict || pointer_conflict {
			grab.ungrab(PopupUngrabStrategy::All);
			return;
		}
		if let Some(keyboard) = keyboard {
			keyboard.set_focus(self, grab.current_grab(), serial);
			keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
		}
		if let Some(pointer) = pointer {
			pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
		}
		self.active_popup = Some((root, grab));
	}
	/// Handle a commit on an XDG popup. Returns false for other surfaces.
	pub fn popup_commit(&mut self, surface: &WlSurface) -> bool {
		if smithay::wayland::compositor::get_role(surface) != Some(XDG_POPUP_ROLE) {
			return false;
		}
		self.popups.commit(surface);
		let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface) else {
			return true;
		};
		if !popup.is_initial_configure_sent() {
			let _ = popup.send_configure();
			return true;
		}
		let Some(owner) = Self::popup_root(&popup).and_then(|root| self.popup_owner(&root)) else {
			return true;
		};
		let (buffer, size) = with_states(surface, |states| {
			let mut attributes = states.cached_state.get::<SurfaceAttributes>();
			let current = attributes.current();
			current.damage.clear();
			let scale = current.buffer_scale.max(1);
			let viewport = states
				.cached_state
				.get::<ViewportCachedState>()
				.current()
				.size();
			(current.buffer.take(), (scale, viewport))
		});
		let scene = &mut self.scenes[owner.scene()];
		let frames = match owner {
			Owner::Panel(_, p) => &mut scene.panels[p].popups,
			Owner::Window(_) => &mut scene.popups,
		};
		let index = frames
			.iter()
			.position(|f| f.surface == *surface)
			.unwrap_or_else(|| {
				frames.push(Frame {
					surface: surface.clone(),
					frame: None,
					revision: 0,
					size: (0, 0),
				});
				frames.len() - 1
			});
		let entry = &mut frames[index];
		match buffer {
			Some(BufferAssignment::NewBuffer(b)) => {
				crate::scale::record_format(surface, &b);
				entry.revision = entry.revision.wrapping_add(1);
				entry.frame = stage(&b, entry.frame.take());
				let (scale, viewport) = size;
				entry.size = viewport.map_or_else(
					|| {
						entry.frame.as_ref().map_or((0, 0), |(w, h, _)| {
							(
								(*w as i32 + scale - 1) / scale,
								(*h as i32 + scale - 1) / scale,
							)
						})
					},
					|v| (v.w, v.h),
				);
			}
			Some(BufferAssignment::Removed) => {
				entry.frame = None;
				entry.revision = entry.revision.wrapping_add(1);
			}
			None => {}
		}
		scene.invalidate();
		self.refresh_pointer();
		true
	}
	/// Drop the staged frame when a popup or its surface goes away.
	pub fn popup_forget(&mut self, surface: &WlSurface) {
		let mut found = false;
		for scene in &mut self.scenes {
			let before = scene.popups.len();
			scene.popups.retain(|f| f.surface != *surface);
			let mut changed = scene.popups.len() != before;
			for panel in &mut scene.panels {
				let before = panel.popups.len();
				panel.popups.retain(|f| f.surface != *surface);
				changed |= panel.popups.len() != before;
			}
			if changed {
				scene.output.leave(surface);
				scene.invalidate();
				found = true;
			}
		}
		// A popup can be destroyed before it ever had a staged frame.
		if found || self.active_popup.is_some() {
			self.popups.cleanup();
		}
		if self
			.active_popup
			.take_if(|(_, grab)| grab.has_ended())
			.is_some()
			|| found
		{
			self.refresh_pointer();
			self.sync_focus();
		}
	}
	/// Send `popup_done` to every popup of a closing panel or window.
	pub fn popups_dismiss(&mut self, root: &WlSurface) {
		if !root.alive() {
			return;
		}
		let gone: Vec<WlSurface> = PopupManager::popups_for_surface(root)
			.map(|(popup, _)| popup.wl_surface().clone())
			.collect();
		if let Some((_, mut grab)) = self.active_popup.take_if(|(owner, _)| owner == root) {
			grab.ungrab(PopupUngrabStrategy::All);
			// Smithay keeps dismissed popups until the client destroys them.
			// Release only the seat grabs installed for this popup.
			if let Some(k) = self
				.seat
				.get_keyboard()
				.filter(|k| k.has_grab(grab.serial()))
			{
				k.unset_grab(self);
			}
			if let Some(p) = self
				.seat
				.get_pointer()
				.filter(|p| p.has_grab(grab.serial()))
			{
				p.unset_grab(self, smithay::utils::SERIAL_COUNTER.next_serial(), 0);
			}
		}
		if gone.is_empty() {
			return;
		}
		let remaining: Vec<_> = PopupManager::popups_for_surface(root).collect();
		for (popup, _) in remaining {
			let _ = PopupManager::dismiss_popup(root, &popup);
		}
		for scene in &mut self.scenes {
			let before = scene.popups.len();
			scene.popups.retain(|f| !gone.contains(&f.surface));
			if scene.popups.len() != before {
				scene.invalidate();
			}
		}
		self.popups.cleanup();
	}
	/// Dismiss popups of toplevels that no output shows. A workspace switch,
	/// an unmap and a layout change can hide a window with open popups.
	pub fn popups_dismiss_hidden(&mut self) {
		let roots: Vec<WlSurface> = self
			.xdg_shell_state
			.toplevel_surfaces()
			.iter()
			.map(|t| t.wl_surface().clone())
			.collect();
		let gone: Vec<WlSurface> = hidden(&roots, |r| self.scenes.iter().any(|s| s.contains(r)))
			.into_iter()
			.cloned()
			.collect();
		for root in gone {
			self.popups_dismiss(&root);
		}
	}
	/// Dismiss the popups of every window on every output.
	pub fn popups_dismiss_windows(&mut self) {
		let roots: Vec<WlSurface> = self
			.xdg_shell_state
			.toplevel_surfaces()
			.iter()
			.map(|t| t.wl_surface().clone())
			.collect();
		for root in roots {
			self.popups_dismiss(&root);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_positioner::{
		Anchor, ConstraintAdjustment as Adjust, Gravity,
	};

	fn menu(anchor_rect: (i32, i32, i32, i32), adjust: Adjust) -> PositionerState {
		PositionerState {
			rect_size: (200, 150).into(),
			anchor_rect: Rectangle::new(
				(anchor_rect.0, anchor_rect.1).into(),
				(anchor_rect.2, anchor_rect.3).into(),
			),
			anchor_edges: Anchor::BottomLeft,
			gravity: Gravity::BottomRight,
			constraint_adjustment: adjust,
			..Default::default()
		}
	}
	const OUTPUT: Rect = Rect {
		x: 0,
		y: 0,
		w: 768,
		h: 480,
	};

	#[test]
	fn test_popups_unconstrain_keeps_fitting_geometry() {
		let state = menu((20, 0, 100, 36), Adjust::SlideX | Adjust::SlideY);
		let geometry = unconstrain(state, OUTPUT, (0, 0));
		assert_eq!(geometry, Rectangle::new((20, 36).into(), (200, 150).into()));
	}

	#[test]
	fn test_popups_unconstrain_slides_inside_output() {
		let state = menu((700, 0, 60, 36), Adjust::SlideX | Adjust::SlideY);
		let geometry = unconstrain(state, OUTPUT, (0, 0));
		assert_eq!(
			geometry,
			Rectangle::new((568, 36).into(), (200, 150).into())
		);
	}

	#[test]
	fn test_popups_unconstrain_flips_above_bottom_panel() {
		let state = menu((10, 0, 40, 36), Adjust::FlipY);
		let geometry = unconstrain(state, OUTPUT, (0, 460));
		assert_eq!(geometry.size, (200, 150).into());
		assert_eq!(geometry.loc.y, -150);
	}

	#[test]
	fn test_popups_unconstrain_uses_parent_origin() {
		// The panel sits 300 pixels from the left edge. The target moves with it.
		let state = menu((0, 0, 10, 36), Adjust::SlideX);
		let geometry = unconstrain(state, OUTPUT, (300, 0));
		assert_eq!(geometry.loc.x, 0);
		let state = menu((400, 0, 10, 36), Adjust::SlideX);
		let geometry = unconstrain(state, OUTPUT, (300, 0));
		assert_eq!(geometry.loc.x, 768 - 300 - 200);
	}

	#[test]
	fn test_popups_local_point_bounds() {
		assert_eq!(
			local_point((568., 36.), (200, 150), 568., 36.),
			Some((0, 0))
		);
		assert_eq!(
			local_point((568., 36.), (200, 150), 767.9, 185.9),
			Some((199, 149))
		);
		assert_eq!(local_point((568., 36.), (200, 150), 768., 100.), None);
		assert_eq!(local_point((568., 36.), (200, 150), 567.5, 100.), None);
		assert_eq!(local_point((568., 36.), (200, 150), 600., 186.), None);
	}

	const TILES: [(u8, Rect); 2] = [
		(
			1,
			Rect {
				x: 8,
				y: 8,
				w: 380,
				h: 464,
			},
		),
		(
			2,
			Rect {
				x: 396,
				y: 8,
				w: 364,
				h: 464,
			},
		),
	];

	#[test]
	fn test_popups_tile_origin_follows_tile() {
		assert_eq!(tile_origin(&TILES, Some(&1), &1), Some((8, 8)));
		assert_eq!(tile_origin(&TILES, Some(&1), &2), Some((396, 8)));
	}

	#[test]
	fn test_popups_tile_origin_lone_window_covers_output() {
		let none: [(u8, Rect); 0] = [];
		assert_eq!(tile_origin(&none, Some(&1), &1), Some((0, 0)));
		assert_eq!(tile_origin(&none, Some(&1), &2), None);
		assert_eq!(tile_origin(&none, None, &1), None);
	}

	#[test]
	fn test_popups_tile_origin_unknown_root_is_none() {
		assert_eq!(tile_origin(&TILES, Some(&1), &3), None);
	}

	#[test]
	fn test_popups_surface_origin_adds_window_geometry_shift() {
		// Popup geometry at (20, 36) in the window geometry. The window
		// geometry starts 10 pixels into its surface.
		assert_eq!(surface_origin((20, 36), (0, 0), (10, 10)), (30, 46));
		assert_eq!(surface_origin((20, 36), (4, 4), (0, 0)), (16, 32));
	}

	#[test]
	fn test_popups_anchor_shift_uses_geometry_only_for_raw_lone_window() {
		let geometry = (12, 8);
		let location = (24, 40);
		let own = (2, 4);
		assert_eq!(
			surface_origin(location, own, anchor_shift(false, geometry)),
			(34, 44)
		);
		assert_eq!(
			surface_origin(location, own, anchor_shift(true, geometry)),
			(22, 36)
		);
	}

	#[test]
	fn test_popups_hidden_lists_roots_without_scene() {
		let roots = [1u8, 2, 3];
		let hidden = hidden(&roots, |r| *r != 2);
		assert_eq!(hidden, vec![&2]);
		assert!(super::hidden(&roots, |_| true).is_empty());
		assert_eq!(super::hidden(&roots, |_| false).len(), 3);
	}

	#[test]
	fn test_popups_unconstrain_toplevel_slides_at_right_edge() {
		// The tile sits at x=396. A popup anchored at its right edge slides back.
		let state = menu((330, 0, 30, 36), Adjust::SlideX);
		let geometry = unconstrain(state, OUTPUT, (396, 8));
		assert_eq!(geometry.loc.x, 768 - 396 - 200);
	}

	#[test]
	fn test_popups_unconstrain_toplevel_may_leave_tile() {
		// The popup crosses the tile edge but stays inside the output.
		let state = menu((300, 0, 60, 36), Adjust::SlideX);
		let geometry = unconstrain(state, OUTPUT, (8, 8));
		assert_eq!(geometry.loc.x, 300);
		assert!(geometry.loc.x + geometry.size.w + 8 > 380);
	}

	#[test]
	fn test_popups_unconstrain_toplevel_flips_at_bottom_edge() {
		let state = menu((10, 400, 40, 20), Adjust::FlipY);
		let geometry = unconstrain(state, OUTPUT, (8, 8));
		assert_eq!(geometry.loc.y, 400 - 150);
	}

	#[test]
	fn test_popups_unconstrain_toplevel_nested_uses_parent_origin() {
		// A nested popup measures from its parent popup, not from the tile.
		let state = menu((0, 0, 10, 10), Adjust::SlideX);
		let geometry = unconstrain(state, OUTPUT, (8 + 600, 8));
		assert_eq!(geometry.loc.x, 768 - 608 - 200);
	}
}

//! Selection forwarding between X11 and Wayland clients.
//!
//! Ownership is tracked per target so a selection set by X11 is not
//! echoed back to X11, and vice versa.

use crate::server::App;
use smithay::{
	wayland::selection::{
		SelectionSource, SelectionTarget,
		data_device::{
			clear_data_device_selection, request_data_device_client_selection,
			set_data_device_selection,
		},
		primary_selection::{
			clear_primary_selection, request_primary_client_selection, set_primary_selection,
		},
	},
	xwayland::xwm::XwmId,
};
use std::os::unix::io::OwnedFd;

/// Tracks which selection targets are currently owned by an X11 client.
#[derive(Default)]
pub(crate) struct SelectionState {
	clipboard: bool,
	primary: bool,
}

impl SelectionState {
	fn slot(&self, ty: SelectionTarget) -> bool {
		match ty {
			SelectionTarget::Clipboard => self.clipboard,
			SelectionTarget::Primary => self.primary,
		}
	}

	fn slot_mut(&mut self, ty: SelectionTarget) -> &mut bool {
		match ty {
			SelectionTarget::Clipboard => &mut self.clipboard,
			SelectionTarget::Primary => &mut self.primary,
		}
	}

	pub(super) fn owns(&self, ty: SelectionTarget) -> bool {
		self.slot(ty)
	}

	/// Claim a target for X11. Returns false if X11 already owns it.
	fn claim(&mut self, ty: SelectionTarget) -> bool {
		let slot = self.slot_mut(ty);
		if *slot {
			false
		} else {
			*slot = true;
			true
		}
	}

	fn release(&mut self, ty: SelectionTarget) {
		*self.slot_mut(ty) = false;
	}
}

/// Format a display number as a `DISPLAY` value, e.g. `:0`.
pub(crate) fn display_name_for(display_number: u32) -> String {
	format!(":{display_number}")
}

/// Fall back to the instance name when the class is empty.
pub(crate) fn app_id_fallback(class: &str, instance: &str) -> String {
	if class.is_empty() {
		instance.to_owned()
	} else {
		class.to_owned()
	}
}

impl App {
	/// Forward a Wayland client selection update to XWayland.
	///
	/// Clears any prior X11 ownership flag because `SelectionHandler::new_selection`
	/// only fires for client-initiated Wayland selections, not compositor-set ones.
	pub(crate) fn xwayland_new_selection(
		&mut self,
		ty: SelectionTarget,
		source: Option<SelectionSource>,
	) {
		self.xwayland.selection.release(ty);
		let mime_types = source.map(|src| src.mime_types());
		let Some(wm) = self.xwayland.wm.as_mut() else {
			return;
		};
		if let Err(error) = wm.new_selection(ty, mime_types) {
			eprintln!("XWayland new_selection failed: {error}");
		}
	}

	/// Forward a Wayland client's read request for an X11-owned selection
	/// to the XWayland window manager.
	pub(crate) fn xwayland_send_selection(
		&mut self,
		ty: SelectionTarget,
		mime_type: String,
		fd: OwnedFd,
	) {
		let Some(handle) = self.xwayland.loop_handle.clone() else {
			return;
		};
		let Some(wm) = self.xwayland.wm.as_mut() else {
			return;
		};
		if let Err(error) = wm.send_selection(ty, mime_type, fd, handle) {
			eprintln!("XWayland send_selection failed: {error}");
		}
	}
}

fn map_resize_edge(
	edge: smithay::xwayland::xwm::ResizeEdge,
) -> smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge {
	use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge as Xdg;
	use smithay::xwayland::xwm::ResizeEdge as X11;
	match edge {
		X11::Top => Xdg::Top,
		X11::Bottom => Xdg::Bottom,
		X11::Left => Xdg::Left,
		X11::TopLeft => Xdg::TopLeft,
		X11::BottomLeft => Xdg::BottomLeft,
		X11::Right => Xdg::Right,
		X11::TopRight => Xdg::TopRight,
		X11::BottomRight => Xdg::BottomRight,
	}
}

impl smithay::xwayland::XwmHandler for App {
	#[expect(
		clippy::expect_used,
		reason = "XwmHandler is only invoked while wm is installed"
	)]
	fn xwm_state(&mut self, _xwm: XwmId) -> &mut smithay::xwayland::X11Wm {
		self.xwayland
			.wm
			.as_mut()
			.expect("XwmHandler invoked without an X11Wm")
	}

	fn new_window(&mut self, _xwm: XwmId, window: smithay::xwayland::X11Surface) {
		self.xwayland.track_pending(window);
	}

	fn new_override_redirect_window(&mut self, _xwm: XwmId, window: smithay::xwayland::X11Surface) {
		self.xwayland.track_pending(window);
	}

	fn map_window_request(&mut self, _xwm: XwmId, window: smithay::xwayland::X11Surface) {
		if let Err(error) = window.set_mapped(true) {
			eprintln!("XWayland set_mapped failed: {error}");
		}
		let id = window.window_id();
		self.xwayland.track_window(window);
		if let Some(surface) = self
			.xwayland
			.find_by_x11_id(id)
			.and_then(|w| w.wl_surface())
		{
			self.map_x11_surface(&surface);
		}
	}

	fn map_window_notify(&mut self, _xwm: XwmId, window: smithay::xwayland::X11Surface) {
		let surface = window.wl_surface();
		self.xwayland.track_window(window);
		if let Some(surface) = surface {
			self.map_x11_surface(&surface);
		}
	}

	fn mapped_override_redirect_window(
		&mut self,
		_xwm: XwmId,
		window: smithay::xwayland::X11Surface,
	) {
		self.xwayland.track_override_redirect(window);
		self.sync_override_redirect_to_scenes();
		self.invalidate_scenes();
	}

	fn unmapped_window(&mut self, _xwm: XwmId, window: smithay::xwayland::X11Surface) {
		let surface = window.wl_surface();
		self.xwayland.remove_window(window.window_id());
		if let Some(surface) = surface {
			self.remove_x11_overlay(&surface);
			self.unmap_window_surface(&surface);
		}
		self.sync_override_redirect_to_scenes();
		self.invalidate_scenes();
	}

	fn destroyed_window(&mut self, _xwm: XwmId, window: smithay::xwayland::X11Surface) {
		let surface = window.wl_surface();
		self.xwayland.remove_window(window.window_id());
		if let Some(surface) = surface {
			self.remove_x11_overlay(&surface);
			self.unmap_window_surface(&surface);
		}
		self.sync_override_redirect_to_scenes();
		self.invalidate_scenes();
	}

	fn configure_request(
		&mut self,
		_xwm: XwmId,
		window: smithay::xwayland::X11Surface,
		x: Option<i32>,
		y: Option<i32>,
		w: Option<u32>,
		h: Option<u32>,
		_reorder: Option<smithay::xwayland::xwm::Reorder>,
	) {
		let geometry = window.geometry();
		let granted = if window.is_override_redirect() || self.is_floating_scene_for(&window) {
			let clamp_i32 = |v: u32| v.min(i32::MAX as u32) as i32;
			Some(smithay::utils::Rectangle::new(
				(x.unwrap_or(geometry.loc.x), y.unwrap_or(geometry.loc.y)).into(),
				(
					w.map_or(geometry.size.w, clamp_i32),
					h.map_or(geometry.size.h, clamp_i32),
				)
					.into(),
			))
		} else {
			self.tile_rect_global(&window).map(|rect| {
				smithay::utils::Rectangle::new((rect.x, rect.y).into(), (rect.w, rect.h).into())
			})
		};
		if let Err(error) = window.configure(granted) {
			eprintln!("XWayland configure failed: {error}");
		}
	}

	fn configure_notify(
		&mut self,
		_xwm: XwmId,
		window: smithay::xwayland::X11Surface,
		_geometry: smithay::utils::Rectangle<i32, smithay::utils::Logical>,
		above: Option<smithay::xwayland::xwm::X11Window>,
	) {
		if window.is_override_redirect() {
			self.xwayland.reorder_override_redirect(&window, above);
			self.sync_override_redirect_to_scenes();
			self.invalidate_scenes();
		}
	}

	fn property_notify(
		&mut self,
		_xwm: XwmId,
		window: smithay::xwayland::X11Surface,
		property: smithay::xwayland::xwm::WmWindowProperty,
	) {
		if !matches!(
			property,
			smithay::xwayland::xwm::WmWindowProperty::Title
				| smithay::xwayland::xwm::WmWindowProperty::Class
		) {
			return;
		}
		let Some(surface) = window.wl_surface() else {
			return;
		};
		let title = window.title();
		let app_id = app_id_fallback(&window.class(), &window.instance());
		self.windows.update_x11(&surface, &title, &app_id);
	}

	fn fullscreen_request(&mut self, _xwm: XwmId, window: smithay::xwayland::X11Surface) {
		if let Some(surface) = window.wl_surface() {
			self.set_window_fullscreen(&surface, true);
		}
	}

	fn unfullscreen_request(&mut self, _xwm: XwmId, window: smithay::xwayland::X11Surface) {
		if let Some(surface) = window.wl_surface() {
			self.set_window_fullscreen(&surface, false);
		}
	}

	fn maximize_request(&mut self, _xwm: XwmId, window: smithay::xwayland::X11Surface) {
		if let Err(error) = window.set_maximized(true) {
			eprintln!("XWayland set_maximized failed: {error}");
		}
	}

	fn unmaximize_request(&mut self, _xwm: XwmId, window: smithay::xwayland::X11Surface) {
		if let Err(error) = window.set_maximized(false) {
			eprintln!("XWayland set_maximized failed: {error}");
		}
	}

	fn move_request(&mut self, _xwm: XwmId, window: smithay::xwayland::X11Surface, button: u32) {
		if let Some(surface) = window.wl_surface() {
			self.begin_x11_drag(
				&surface,
				button,
				smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge::None,
			);
		}
	}

	fn resize_request(
		&mut self,
		_xwm: XwmId,
		window: smithay::xwayland::X11Surface,
		button: u32,
		resize_edge: smithay::xwayland::xwm::ResizeEdge,
	) {
		if let Some(surface) = window.wl_surface() {
			self.begin_x11_drag(&surface, button, map_resize_edge(resize_edge));
		}
	}

	fn allow_selection_access(&mut self, _xwm: XwmId, _selection: SelectionTarget) -> bool {
		!self.is_locked()
			&& self
				.window_focus()
				.is_some_and(|surface| self.xwayland.is_x11_surface(&surface))
	}

	fn send_selection(
		&mut self,
		_xwm: XwmId,
		selection: SelectionTarget,
		mime_type: String,
		fd: OwnedFd,
	) {
		match selection {
			SelectionTarget::Clipboard => {
				if let Err(error) =
					request_data_device_client_selection::<App>(&self.seat, mime_type, fd)
				{
					eprintln!("XWayland clipboard transfer failed: {error}");
				}
			}
			SelectionTarget::Primary => {
				if let Err(error) =
					request_primary_client_selection::<App>(&self.seat, mime_type, fd)
				{
					eprintln!("XWayland primary transfer failed: {error}");
				}
			}
		}
	}

	fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
		self.xwayland.selection.claim(selection);
		match selection {
			SelectionTarget::Clipboard => {
				set_data_device_selection::<App>(&self.dh, &self.seat, mime_types, ());
			}
			SelectionTarget::Primary => {
				set_primary_selection::<App>(&self.dh, &self.seat, mime_types, ());
			}
		}
	}

	fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
		if !self.xwayland.selection.owns(selection) {
			return;
		}
		self.xwayland.selection.release(selection);
		match selection {
			SelectionTarget::Clipboard => {
				clear_data_device_selection::<App>(&self.dh, &self.seat);
			}
			SelectionTarget::Primary => {
				clear_primary_selection::<App>(&self.dh, &self.seat);
			}
		}
	}

	fn disconnected(&mut self, _xwm: XwmId) {
		self.teardown_xwayland();
	}
}

impl App {
	fn invalidate_scenes(&mut self) {
		for scene in &mut self.scenes {
			scene.invalidate();
		}
	}

	fn is_floating_scene_for(&self, window: &smithay::xwayland::X11Surface) -> bool {
		let Some(surface) = window.wl_surface() else {
			return false;
		};
		self.scenes.iter().any(|scene| {
			scene.floating
				&& (scene.mapped.as_ref() == Some(&surface)
					|| scene.tiles.iter().any(|(s, _)| s == &surface))
		})
	}

	fn tile_rect_global(
		&self,
		window: &smithay::xwayland::X11Surface,
	) -> Option<crate::tiling::Rect> {
		let surface = window.wl_surface()?;
		self.scenes.iter().find_map(|scene| {
			scene
				.tiles
				.iter()
				.find(|(s, _)| s == &surface)
				.map(|(_, rect)| {
					let origin = scene.output.current_location();
					crate::tiling::Rect {
						x: origin.x + rect.x,
						y: origin.y + rect.y,
						w: rect.w,
						h: rect.h,
					}
				})
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_xwayland_selection_loop_guard() {
		let mut state = SelectionState::default();
		assert!(state.claim(SelectionTarget::Clipboard));
		assert!(!state.claim(SelectionTarget::Clipboard));
		assert!(state.owns(SelectionTarget::Clipboard));
		state.release(SelectionTarget::Clipboard);
		assert!(!state.owns(SelectionTarget::Clipboard));
	}

	#[test]
	fn test_xwayland_map_resize_edge_all_variants() {
		use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge as Xdg;
		use smithay::xwayland::xwm::ResizeEdge as X11;
		assert_eq!(map_resize_edge(X11::Top), Xdg::Top);
		assert_eq!(map_resize_edge(X11::Bottom), Xdg::Bottom);
		assert_eq!(map_resize_edge(X11::Left), Xdg::Left);
		assert_eq!(map_resize_edge(X11::TopLeft), Xdg::TopLeft);
		assert_eq!(map_resize_edge(X11::BottomLeft), Xdg::BottomLeft);
		assert_eq!(map_resize_edge(X11::Right), Xdg::Right);
		assert_eq!(map_resize_edge(X11::TopRight), Xdg::TopRight);
		assert_eq!(map_resize_edge(X11::BottomRight), Xdg::BottomRight);
	}

	#[test]
	fn test_xwayland_display_name_format() {
		assert_eq!(display_name_for(0), ":0");
		assert_eq!(display_name_for(42), ":42");
	}

	#[test]
	fn test_xwayland_app_id_fallback() {
		assert_eq!(app_id_fallback("Firefox", "firefox"), "Firefox");
		assert_eq!(app_id_fallback("", "firefox"), "firefox");
	}
}

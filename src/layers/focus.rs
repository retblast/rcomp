//! Keep the selected application and on-demand layer while an overlay owns the seat.
use super::{App, Panel, WlSurface};
use smithay::{utils::SERIAL_COUNTER, wayland::shell::wlr_layer::KeyboardInteractivity as Keys};

#[derive(Default)]
pub struct Focus {
	pub window: Option<WlSurface>,
	demand: Option<WlSurface>,
}

impl App {
	fn visible_panels(&self) -> impl Iterator<Item = &Panel> {
		self.scenes
			.iter()
			.flat_map(|s| s.panels.iter().filter(|p| s.visible_panel(p)))
	}
	pub(crate) fn exclusive_panel(&self) -> Option<WlSurface> {
		self.visible_panels()
			.filter(|p| p.above() && p.state.keyboard_interactivity == Keys::Exclusive)
			.max_by_key(|p| p.state.layer as u8)
			.map(|p| p.surface().clone())
	}
	pub fn window_focus(&self) -> Option<WlSurface> {
		self.focus.window.clone()
	}
	pub fn focus_window(&mut self, window: Option<WlSurface>) {
		let previous = self.focus.window.clone();
		self.focus.window = window;
		self.focus.demand = None;
		self.sync_focus();
		if self.focus.window != previous
			&& (previous
				.as_ref()
				.is_some_and(|s| self.windows.is_shrinkable(s))
				|| self
					.focus
					.window
					.as_ref()
					.is_some_and(|s| self.windows.is_shrinkable(s))
				|| self.scenes.iter().any(|s| !s.shrunk.is_empty()))
		{
			self.configure_windows();
			self.refresh_pointer();
		}
	}
	pub fn sync_focus(&mut self) {
		let Some(k) = self.seat.get_keyboard() else {
			return;
		};
		if self.is_locked() {
			let next = self.lock_focus_surface();
			if k.current_focus() != next {
				k.set_focus(self, next, SERIAL_COUNTER.next_serial());
			}
			return;
		}
		if let Some(demand) = &self.focus.demand
			&& !self
				.visible_panels()
				.any(|p| p.surface() == demand && p.state.keyboard_interactivity == Keys::OnDemand)
		{
			self.focus.demand = None;
		}
		if let Some(window) = &self.focus.window
			&& !self.scenes.iter().any(|s| s.contains(window))
		{
			self.focus.window = self.scenes.iter().find_map(super::Scene::front_surface);
		}
		let next = self
			.exclusive_panel()
			.or_else(|| self.focus.demand.clone())
			.or_else(|| self.window_focus());
		if k.current_focus() != next {
			k.set_focus(self, next, SERIAL_COUNTER.next_serial());
		}
	}
	pub fn click_focus(&mut self) {
		if self.is_locked() || self.exclusive_panel().is_some() {
			return;
		}
		let (x, y) = self.pointer_position();
		let scene = self.at_x(x);
		let Some((surface, _)) = scene.hit(x, y, &self.window_children) else {
			self.focus.demand = None;
			self.sync_focus();
			return;
		};
		if let Some(panel) = scene.panels.iter().find(|p| p.owns(&surface)) {
			if panel.state.keyboard_interactivity == Keys::OnDemand {
				self.focus.demand = Some(panel.surface().clone());
				self.sync_focus();
			}
		} else {
			if scene.x11_overlays.iter().any(|o| o.surface == surface) {
				return;
			}
			// A popup click focuses the window that owns the popup.
			let root = self.popup_root_of(&Self::input_root(&surface));
			self.focus_window(Some(root));
		}
	}
	pub fn follow_window(&mut self, surface: &WlSurface) {
		if !self.is_locked()
			&& self.focus.demand.is_none()
			&& self.focus.window.as_ref() != Some(surface)
			&& self.scenes.iter().any(|s| s.contains(surface))
			&& self.exclusive_panel().is_none()
		{
			self.focus_window(Some(surface.clone()));
		}
	}
}

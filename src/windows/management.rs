//! wlr-foreign-toplevel-management-unstable-v1 support for standalone sessions.
use crate::server::App;
use smithay::reexports::{
	wayland_protocols_wlr::foreign_toplevel::v1::server::{
		zwlr_foreign_toplevel_handle_v1::{self, State, ZwlrForeignToplevelHandleV1},
		zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
	},
	wayland_server::{
		Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
		backend::ObjectId, protocol::wl_surface::WlSurface,
	},
};
use std::collections::HashMap;

pub struct Management {
	dh: DisplayHandle,
	managers: Vec<ZwlrForeignToplevelManagerV1>,
	flags: HashMap<WlSurface, (bool, bool)>,
	handles: HashMap<WlSurface, Vec<ZwlrForeignToplevelHandleV1>>,
}

impl Management {
	pub fn new(dh: &DisplayHandle, standalone: bool) -> Self {
		dh.create_global::<App, ZwlrForeignToplevelManagerV1, bool>(3, standalone);
		Self {
			dh: dh.clone(),
			managers: Vec::new(),
			flags: HashMap::new(),
			handles: HashMap::new(),
		}
	}
	pub fn map(&mut self, surface: &WlSurface, title: &str, app_id: &str, fullscreen: bool) {
		self.flags.insert(surface.clone(), (false, fullscreen));
		self.managers.retain(Resource::is_alive);
		let mut created = Vec::new();
		for manager in &self.managers {
			let Some(client) = manager.client() else {
				continue;
			};
			let Ok(handle) = client.create_resource::<ZwlrForeignToplevelHandleV1, _, App>(
				&self.dh,
				manager.version(),
				surface.clone(),
			) else {
				continue;
			};
			send_initial(manager, &handle, title, app_id, (false, fullscreen));
			created.push(handle);
		}
		if !created.is_empty() {
			self.handles.insert(surface.clone(), created);
		}
	}
	pub fn update(&mut self, surface: &WlSurface, title: &str, app_id: &str) {
		let Some(handles) = self.handles.get_mut(surface) else {
			return;
		};
		handles.retain(Resource::is_alive);
		for handle in handles {
			handle.title(title.into());
			handle.app_id(app_id.into());
			handle.done();
		}
	}
	pub fn unmap(&mut self, surface: &WlSurface) {
		self.flags.remove(surface);
		if let Some(handles) = self.handles.remove(surface) {
			for handle in handles {
				if handle.is_alive() {
					handle.closed();
				}
			}
		}
	}
	pub fn sync(&mut self, focused: Option<&WlSurface>, fullscreen: &[WlSurface]) {
		for (surface, previous) in &mut self.flags {
			let is_fullscreen = !fullscreen.is_empty() && fullscreen.contains(surface);
			let next = (focused == Some(surface), is_fullscreen);
			if *previous == next {
				continue;
			}
			*previous = next;
			if let Some(handles) = self.handles.get(surface) {
				for handle in handles.iter().filter(|h| h.is_alive()) {
					handle.state(encode_state(next.0, next.1));
					handle.done();
				}
			}
		}
	}
	pub fn drop_manager(&mut self, id: &ObjectId) {
		self.managers.retain(|m| m.id() != *id);
	}
	pub fn drop_handle(&mut self, surface: &WlSurface, id: &ObjectId) {
		if let Some(handles) = self.handles.get_mut(surface) {
			handles.retain(|h| h.id() != *id);
			if handles.is_empty() {
				self.handles.remove(surface);
			}
		}
	}
}

fn encode_state(focused: bool, fullscreen: bool) -> Vec<u8> {
	let mut bytes = Vec::new();
	if focused {
		bytes.extend_from_slice(&(State::Activated as u32).to_ne_bytes());
	}
	if fullscreen {
		bytes.extend_from_slice(&(State::Fullscreen as u32).to_ne_bytes());
	}
	bytes
}

fn send_initial(
	manager: &ZwlrForeignToplevelManagerV1,
	handle: &ZwlrForeignToplevelHandleV1,
	title: &str,
	app_id: &str,
	flags: (bool, bool),
) {
	manager.toplevel(handle);
	handle.title(title.into());
	handle.app_id(app_id.into());
	handle.state(encode_state(flags.0, flags.1));
	handle.done();
}

impl GlobalDispatch<ZwlrForeignToplevelManagerV1, bool> for App {
	fn bind(
		state: &mut Self,
		dh: &DisplayHandle,
		client: &Client,
		resource: New<ZwlrForeignToplevelManagerV1>,
		_data: &bool,
		data_init: &mut DataInit<'_, Self>,
	) {
		let manager = data_init.init(resource, ());
		let snapshot = state.windows.snapshot();
		for (surface, title, app_id) in snapshot {
			let Ok(handle) = client.create_resource::<ZwlrForeignToplevelHandleV1, _, App>(
				dh,
				manager.version(),
				surface.clone(),
			) else {
				continue;
			};
			let flags = state
				.windows
				.management
				.flags
				.get(&surface)
				.copied()
				.unwrap_or_default();
			send_initial(&manager, &handle, &title, &app_id, flags);
			state
				.windows
				.management
				.handles
				.entry(surface)
				.or_default()
				.push(handle);
		}
		state.windows.management.managers.push(manager);
	}
	fn can_view(_client: Client, standalone: &bool) -> bool {
		*standalone
	}
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		manager: &ZwlrForeignToplevelManagerV1,
		request: zwlr_foreign_toplevel_manager_v1::Request,
		_data: &(),
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		if matches!(request, zwlr_foreign_toplevel_manager_v1::Request::Stop) {
			state.windows.management.drop_manager(&manager.id());
			manager.finished();
		}
	}
	fn destroyed(
		state: &mut Self,
		_client: smithay::reexports::wayland_server::backend::ClientId,
		manager: &ZwlrForeignToplevelManagerV1,
		_data: &(),
	) {
		state.windows.management.drop_manager(&manager.id());
	}
}

impl Dispatch<ZwlrForeignToplevelHandleV1, WlSurface> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		handle: &ZwlrForeignToplevelHandleV1,
		request: zwlr_foreign_toplevel_handle_v1::Request,
		surface: &WlSurface,
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			zwlr_foreign_toplevel_handle_v1::Request::Destroy => {
				state.windows.management.drop_handle(surface, &handle.id());
			}
			_ if state.is_locked() => {}
			zwlr_foreign_toplevel_handle_v1::Request::Activate { .. } => {
				state.activate_window(surface.clone());
			}
			zwlr_foreign_toplevel_handle_v1::Request::Close => {
				if let Some(top) = state
					.xdg_shell_state
					.toplevel_surfaces()
					.iter()
					.find(|t| t.wl_surface() == surface)
				{
					top.send_close();
				}
			}
			zwlr_foreign_toplevel_handle_v1::Request::SetFullscreen { .. } => {
				if let Some(top) = state
					.xdg_shell_state
					.toplevel_surfaces()
					.iter()
					.find(|t| t.wl_surface() == surface)
					.cloned()
				{
					state.set_fullscreen(&top, true);
				}
			}
			zwlr_foreign_toplevel_handle_v1::Request::UnsetFullscreen => {
				if let Some(top) = state
					.xdg_shell_state
					.toplevel_surfaces()
					.iter()
					.find(|t| t.wl_surface() == surface)
					.cloned()
				{
					state.set_fullscreen(&top, false);
				}
			}
			_ => {}
		}
	}
	fn destroyed(
		state: &mut Self,
		_client: smithay::reexports::wayland_server::backend::ClientId,
		handle: &ZwlrForeignToplevelHandleV1,
		surface: &WlSurface,
	) {
		state.windows.management.drop_handle(surface, &handle.id());
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_windows_management_encodes_state_flags() {
		assert!(encode_state(false, false).is_empty());
		assert_eq!(
			encode_state(true, false),
			(State::Activated as u32).to_ne_bytes().to_vec()
		);
		let mut both = (State::Activated as u32).to_ne_bytes().to_vec();
		both.extend_from_slice(&(State::Fullscreen as u32).to_ne_bytes());
		assert_eq!(encode_state(true, true), both);
	}
}

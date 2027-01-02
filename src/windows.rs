//! Mapped XDG toplevels share one identity across Wayland and shell IPC.
mod management;
use crate::server::App;
use serde::Serialize;
use smithay::{
	reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
	wayland::{
		compositor::with_states,
		foreign_toplevel_list::{
			ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
		},
		shell::xdg::XdgToplevelSurfaceData,
	},
};
use std::{collections::HashMap, rc::Rc};

#[derive(Serialize, PartialEq)]
pub struct Metadata {
	pub(crate) id: String,
	title: String,
	pub(crate) app_id: String,
}

struct Entry {
	handle: ForeignToplevelHandle,
	metadata: Rc<Metadata>,
}

pub struct Windows {
	list: ForeignToplevelListState,
	management: management::Management,
	mapped: HashMap<WlSurface, Entry>,
	pub shrinkable: std::collections::HashSet<WlSurface>,
}

fn properties(surface: &WlSurface) -> (String, String) {
	with_states(surface, |s| {
		let Some(data) = s.data_map.get::<XdgToplevelSurfaceData>() else {
			return Default::default();
		};
		let data = data.lock().unwrap_or_else(|e| e.into_inner());
		(
			data.title.clone().unwrap_or_default(),
			data.app_id.clone().unwrap_or_default(),
		)
	})
}

impl Windows {
	pub fn new(dh: &DisplayHandle, standalone: bool) -> Self {
		Self {
			list: ForeignToplevelListState::new_with_filter::<App>(dh, move |_| standalone),
			management: management::Management::new(dh, standalone),
			mapped: HashMap::new(),
			shrinkable: std::collections::HashSet::new(),
		}
	}
	pub fn snapshot(&self) -> Vec<(WlSurface, String, String)> {
		self.mapped
			.iter()
			.map(|(surface, entry)| {
				(
					surface.clone(),
					entry.metadata.title.clone(),
					entry.metadata.app_id.clone(),
				)
			})
			.collect()
	}
	pub fn sync_management(&mut self, focused: Option<&WlSurface>, fullscreen: &[WlSurface]) {
		self.management.sync(focused, fullscreen);
	}
	pub fn map(&mut self, surface: &WlSurface, fullscreen: bool) {
		let (title, app_id) = properties(surface);
		let handle = self.list.new_toplevel::<App>(&title, &app_id);
		self.management.map(surface, &title, &app_id, fullscreen);
		let metadata = Rc::new(Metadata {
			id: handle.identifier(),
			title,
			app_id,
		});
		self.mapped
			.insert(surface.clone(), Entry { handle, metadata });
	}
	pub fn map_x11(&mut self, surface: &WlSurface, title: &str, app_id: &str, fullscreen: bool) {
		if self.mapped.contains_key(surface) {
			self.update_x11(surface, title, app_id);
			return;
		}
		let handle = self.list.new_toplevel::<App>(title, app_id);
		self.management.map(surface, title, app_id, fullscreen);
		let metadata = Rc::new(Metadata {
			id: handle.identifier(),
			title: title.to_owned(),
			app_id: app_id.to_owned(),
		});
		self.mapped
			.insert(surface.clone(), Entry { handle, metadata });
	}
	pub fn update_x11(&mut self, surface: &WlSurface, title: &str, app_id: &str) {
		let Some(entry) = self.mapped.get_mut(surface) else {
			return;
		};
		if entry.metadata.title == title && entry.metadata.app_id == app_id {
			return;
		}
		entry.handle.send_title(title);
		entry.handle.send_app_id(app_id);
		entry.handle.send_done();
		self.management.update(surface, title, app_id);
		entry.metadata = Rc::new(Metadata {
			id: entry.handle.identifier(),
			title: title.to_owned(),
			app_id: app_id.to_owned(),
		});
	}
	pub fn update(&mut self, surface: &WlSurface) {
		let Some(entry) = self.mapped.get_mut(surface) else {
			return;
		};
		let (title, app_id) = properties(surface);
		if entry.metadata.title == title && entry.metadata.app_id == app_id {
			return;
		}
		entry.handle.send_title(&title);
		entry.handle.send_app_id(&app_id);
		entry.handle.send_done();
		self.management.update(surface, &title, &app_id);
		entry.metadata = Rc::new(Metadata {
			id: entry.handle.identifier(),
			title,
			app_id,
		});
	}
	pub fn unmap(&mut self, surface: &WlSurface) {
		self.shrinkable.remove(surface);
		if let Some(entry) = self.mapped.remove(surface) {
			self.list.remove_toplevel(&entry.handle);
			self.management.unmap(surface);
		}
	}
	pub fn is_shrinkable(&self, surface: &WlSurface) -> bool {
		self.shrinkable.contains(surface)
	}
	pub fn toggle_shrinkable(&mut self, surface: &WlSurface) -> bool {
		if self.shrinkable.contains(surface) {
			self.shrinkable.remove(surface);
			false
		} else {
			self.shrinkable.insert(surface.clone());
			true
		}
	}
	pub fn find(&self, id: &str) -> Option<WlSurface> {
		self.mapped
			.iter()
			.find(|(_, entry)| entry.metadata.id == id)
			.map(|(surface, _)| surface.clone())
	}
	pub fn surface_for_ext_handle(
		&self,
		handle: &smithay::reexports::wayland_protocols::ext::foreign_toplevel_list::v1::server::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
	) -> Option<WlSurface> {
		let matched = ForeignToplevelHandle::from_resource(handle)?;
		self.find(&matched.identifier())
	}
	pub fn get(&self, surface: &WlSurface) -> Option<Rc<Metadata>> {
		self.mapped.get(surface).map(|entry| entry.metadata.clone())
	}
}

impl ForeignToplevelListHandler for App {
	fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
		&mut self.windows.list
	}
}
smithay::delegate_foreign_toplevel_list!(App);

impl App {
	pub fn activate_window(&mut self, surface: WlSurface) -> bool {
		if self.exclusive_panel().is_some() {
			return false;
		}
		let output = if let Some(output) = self.scenes.iter().position(|s| s.contains(&surface)) {
			output
		} else {
			let Some(workspace) = self
				.parked
				.iter()
				.find(|p| p.surface == surface)
				.map(|p| p.workspace)
			else {
				return false;
			};
			if self.focus_workspace(workspace).is_err() {
				return false;
			}
			let output = self.navigation_output();
			// Navigation can restore this window or a different member of its stack.
			if !self.scenes[output].contains(&surface) {
				let Some(index) = self.parked.iter().position(|p| p.surface == surface) else {
					return false;
				};
				self.show_parked(output, index);
			}
			output
		};
		self.swipe.cancel();
		if self.scenes[output].floating {
			self.raise_float(&surface);
		} else {
			self.focus_window(Some(surface));
		}
		true
	}
}

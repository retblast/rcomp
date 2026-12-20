//! Only explicitly configured clipboard tools receive background offers.
use crate::server::{App, ClientState};
use smithay::{
	reexports::wayland_server::{Client, DisplayHandle},
	wayland::selection::{
		ext_data_control as ext, primary_selection::PrimarySelectionState, wlr_data_control as wlr,
	},
};
use std::{os::unix::net::UnixStream, path::PathBuf};

pub struct Clipboard {
	allowed: Vec<PathBuf>,
	ext: ext::DataControlState,
	wlr: wlr::DataControlState,
}

fn can_control(client: &Client) -> bool {
	client
		.get_data::<ClientState>()
		.is_some_and(|state| state.clipboard_control)
}

impl Clipboard {
	pub fn new(dh: &DisplayHandle, primary: &PrimarySelectionState) -> Self {
		let allowed = std::env::var_os("RCOMP_CLIPBOARD_CLIENTS")
			.map(|paths| {
				std::env::split_paths(&paths)
					.filter(|path| path.is_absolute())
					.filter_map(|path| path.canonicalize().ok())
					.collect()
			})
			.unwrap_or_default();
		Self {
			allowed,
			ext: ext::DataControlState::new::<App, _>(dh, Some(primary), can_control),
			wlr: wlr::DataControlState::new::<App, _>(dh, Some(primary), can_control),
		}
	}

	pub fn permits(&self, socket: &UnixStream) -> bool {
		if self.allowed.is_empty() {
			return false;
		}
		let Ok(peer) = rustix::net::sockopt::socket_peercred(socket) else {
			return false;
		};
		std::fs::read_link(format!("/proc/{}/exe", peer.pid.as_raw_nonzero()))
			.is_ok_and(|exe| self.allowed.contains(&exe))
	}
}
impl ext::DataControlHandler for App {
	fn data_control_state(&self) -> &ext::DataControlState {
		&self.clipboard.ext
	}
}
impl wlr::DataControlHandler for App {
	fn data_control_state(&self) -> &wlr::DataControlState {
		&self.clipboard.wlr
	}
}
smithay::delegate_ext_data_control!(App);
smithay::delegate_data_control!(App);

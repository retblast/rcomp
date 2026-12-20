//! Verify the standard list from a client independent of the mapped application.
use super::{Connection, Dispatch, QueueHandle, State};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
	ext_foreign_toplevel_handle_v1::{self as handle, ExtForeignToplevelHandleV1 as Handle},
	ext_foreign_toplevel_list_v1::{self as list, ExtForeignToplevelListV1 as List},
};
impl Dispatch<List, ()> for State {
	fn event(
		_: &mut Self,
		_: &List,
		event: list::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let list::Event::Toplevel { .. } = event {
			println!("WINDOW_OPEN");
		}
	}
	wayland_client::event_created_child!(State, List, [list::EVT_TOPLEVEL_OPCODE => (Handle, ())]);
}
impl Dispatch<Handle, ()> for State {
	fn event(
		state: &mut Self,
		object: &Handle,
		event: handle::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			handle::Event::Identifier { identifier } => println!("WINDOW_ID {identifier}"),
			handle::Event::Title { title } => println!("WINDOW_TITLE {title}"),
			handle::Event::AppId { app_id } => println!("WINDOW_APP {app_id}"),
			handle::Event::Done => println!("WINDOW_DONE"),
			handle::Event::Closed => {
				object.destroy();
				state.closed = true;
				println!("WINDOW_CLOSED");
			}
			_ => {}
		}
	}
}

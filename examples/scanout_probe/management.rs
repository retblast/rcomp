//! Exercise manager state and actions from an independent Wayland connection.
use super::{Connection, Dispatch, QueueHandle, State};
use wayland_client::{EventQueue, globals::GlobalList, protocol::wl_seat::WlSeat};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
	zwlr_foreign_toplevel_handle_v1::{self as handle, ZwlrForeignToplevelHandleV1 as Handle},
	zwlr_foreign_toplevel_manager_v1::{self as manager, ZwlrForeignToplevelManagerV1 as Manager},
};

#[derive(Default, Debug, Clone, PartialEq)]
struct Properties {
	title: String,
	app: String,
	flags: Option<(bool, bool)>,
}
pub(super) struct Window {
	handle: Handle,
	pending: Properties,
	current: Properties,
	closed: bool,
}
impl Dispatch<Manager, ()> for State {
	fn event(
		s: &mut Self,
		_: &Manager,
		event: manager::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let manager::Event::Toplevel { toplevel } = event {
			s.managed.push(Window {
				handle: toplevel,
				pending: Default::default(),
				current: Default::default(),
				closed: false,
			});
		}
	}
	wayland_client::event_created_child!(State, Manager, [manager::EVT_TOPLEVEL_OPCODE => (Handle, ())]);
}
impl Dispatch<Handle, ()> for State {
	fn event(
		s: &mut Self,
		h: &Handle,
		event: handle::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let Some(w) = s.managed.iter_mut().find(|w| w.handle == *h) else {
			panic!("unannounced handle")
		};
		match event {
			handle::Event::Title { title } => w.pending.title = title,
			handle::Event::AppId { app_id } => w.pending.app = app_id,
			handle::Event::State { state } => {
				let (flags, tail) = state.as_chunks::<4>();
				assert!(tail.is_empty());
				let has = |flag: handle::State| flags.contains(&(flag as u32).to_ne_bytes());
				w.pending.flags = Some((
					has(handle::State::Activated),
					has(handle::State::Fullscreen),
				));
			}
			handle::Event::Done => w.current = w.pending.clone(),
			handle::Event::Closed => w.closed = true,
			_ => {}
		}
	}
}

pub(super) fn run(
	s: &mut State,
	q: &mut EventQueue<State>,
	globals: &GlobalList,
) -> Result<(), Box<dyn std::error::Error>> {
	let seat: WlSeat = globals.bind(&q.handle(), 5..=5, ())?;
	let _manager: Manager = globals.bind(&q.handle(), 3..=3, ())?;
	q.roundtrip(s)?;
	assert_eq!(s.managed.len(), 2);
	let a = s
		.managed
		.iter()
		.position(|w| w.current.app == "org.example.Zebra")
		.ok_or("missing target")?;
	let b = 1 - a;
	let target = s.managed[a].handle.clone();
	let other = s.managed[b].handle.clone();
	assert_eq!(s.managed[a].current.title, "Zebra");
	assert_eq!(s.managed[a].current.flags, Some((false, false)));
	assert_eq!(s.managed[b].current.flags, Some((true, false)));
	target.activate(&seat);
	q.roundtrip(s)?;
	assert_eq!(s.managed[a].current.flags, Some((true, false)));
	assert_eq!(s.managed[b].current.flags, Some((false, false)));
	target.set_fullscreen(None);
	q.roundtrip(s)?;
	assert_eq!(s.managed[a].current.flags, Some((true, true)));
	eprintln!("MANAGER_ACTIVE");
	while s.managed[a].current.app != "org.example.Editor" {
		q.blocking_dispatch(s)?;
	}
	assert_eq!(s.managed[a].current.title, "Zebra edited");
	eprintln!("MANAGER_RENAMED");
	while !std::path::Path::new("/run/locked").exists() {
		std::thread::sleep(std::time::Duration::from_millis(20));
	}
	q.roundtrip(s)?;
	assert_eq!(s.managed[a].current.flags, Some((false, true)));
	other.activate(&seat);
	other.set_fullscreen(None);
	target.unset_fullscreen();
	target.close();
	q.roundtrip(s)?;
	assert_eq!(s.managed[a].current.flags, Some((false, true)));
	assert_eq!(s.managed[b].current.flags, Some((false, false)));
	assert!(!s.managed[a].closed);
	eprintln!("MANAGER_BLOCKED");
	while s.managed[a].current.flags != Some((true, true)) {
		q.blocking_dispatch(s)?;
	}
	target.unset_fullscreen();
	q.roundtrip(s)?;
	assert_eq!(s.managed[a].current.flags, Some((true, false)));
	target.close();
	while !s.managed[a].closed {
		q.blocking_dispatch(s)?;
	}
	q.roundtrip(s)?;
	assert!(!s.managed[b].closed);
	assert_eq!(s.managed[b].current.flags, Some((true, false)));
	target.destroy();
	other.destroy();
	q.roundtrip(s)?;
	eprintln!("MANAGER_OK");
	Ok(())
}

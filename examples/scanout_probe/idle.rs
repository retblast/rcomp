//! Probe client for `ext-idle-notify-v1` inside the disposable KMS VM.
use std::time::{Duration, Instant};
use wayland_client::{
	Connection, Dispatch, QueueHandle, delegate_noop,
	globals::{GlobalListContents, registry_queue_init},
	protocol::{wl_registry, wl_seat},
};
use wayland_protocols::ext::idle_notify::v1::client::{
	ext_idle_notification_v1::{self, ExtIdleNotificationV1},
	ext_idle_notifier_v1::ExtIdleNotifierV1,
};

use wayland_protocols::wp::idle_inhibit::zv1::client::{
	zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
};
delegate_noop!(State: ignore ZwpIdleInhibitManagerV1);
delegate_noop!(State: ignore ZwpIdleInhibitorV1);
delegate_noop!(State: ignore wayland_client::protocol::wl_compositor::WlCompositor);
delegate_noop!(State: ignore wayland_client::protocol::wl_surface::WlSurface);

#[derive(Default)]
struct State {
	input_idle: bool,
	idled: bool,
	resumed: bool,
}

delegate_noop!(State: ignore ExtIdleNotifierV1);
delegate_noop!(State: ignore wl_seat::WlSeat);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
	fn event(
		_: &mut Self,
		_: &wl_registry::WlRegistry,
		_: wl_registry::Event,
		_: &GlobalListContents,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}

impl Dispatch<ExtIdleNotificationV1, bool> for State {
	fn event(
		state: &mut Self,
		_: &ExtIdleNotificationV1,
		event: ext_idle_notification_v1::Event,
		input: &bool,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if *input {
			state.input_idle = matches!(event, ext_idle_notification_v1::Event::Idled);
			return;
		}
		match event {
			ext_idle_notification_v1::Event::Idled => {
				state.idled = true;
				eprintln!("IDLE_IDLED");
			}
			ext_idle_notification_v1::Event::Resumed => {
				state.resumed = true;
				eprintln!("IDLE_RESUMED");
			}
			_ => {}
		}
	}
}

/// Wait for `idled`, then `resumed`. The guest script sends the key between them.
pub fn run(timeout_ms: u32) -> Result<(), Box<dyn std::error::Error>> {
	let conn = Connection::connect_to_env()?;
	let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
	let qh = queue.handle();
	let notifier = globals.bind::<ExtIdleNotifierV1, _, _>(&qh, 1..=2, ())?;
	let seat = globals.bind::<wl_seat::WlSeat, _, _>(&qh, 1..=8, ())?;
	let mut state = State::default();
	let started = Instant::now();
	let _notification = notifier.get_idle_notification(timeout_ms, &seat, &qh, false);
	conn.flush()?;
	let deadline = started + Duration::from_secs(20);
	while !state.resumed {
		if Instant::now() > deadline {
			return Err("timed out waiting for idle events".into());
		}
		queue.blocking_dispatch(&mut state)?;
		if state.idled
			&& state.resumed
			&& started.elapsed() < Duration::from_millis(u64::from(timeout_ms))
		{
			return Err("idled before the timeout".into());
		}
	}
	if !state.idled {
		return Err("resumed without idled".into());
	}
	eprintln!("IDLE_OK");
	Ok(())
}

pub fn inhibit(
	conn: &Connection,
	globals: &wayland_client::globals::GlobalList,
	surface: &wayland_client::protocol::wl_surface::WlSurface,
	hold: bool,
) -> Result<(), Box<dyn std::error::Error>> {
	use wayland_client::protocol::wl_compositor::WlCompositor;
	let mut queue = conn.new_event_queue::<State>();
	let qh = queue.handle();
	let notifier: ExtIdleNotifierV1 = globals.bind(&qh, 2..=2, ())?;
	let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=8, ())?;
	let compositor: WlCompositor = globals.bind(&qh, 1..=4, ())?;
	let manager: ZwpIdleInhibitManagerV1 = globals.bind(&qh, 1..=1, ())?;
	let unmapped = compositor.create_surface(&qh, ());
	let _hidden = manager.create_inhibitor(&unmapped, &qh, ());
	let first = manager.create_inhibitor(surface, &qh, ());
	let last = manager.create_inhibitor(surface, &qh, ());
	let mut state = State::default();
	const MS: u32 = 300;
	let window = Duration::from_millis(u64::from(MS));
	let _ordinary = notifier.get_idle_notification(MS, &seat, &qh, false);
	let _input = notifier.get_input_idle_notification(MS, &seat, &qh, true);
	while !state.input_idle {
		queue.blocking_dispatch(&mut state)?;
	}
	if hold {
		assert!(!state.idled);
		eprintln!("VISIBLE_INHIBITOR");
		while !state.idled {
			queue.blocking_dispatch(&mut state)?;
		}
		eprintln!("HIDDEN_IDLE");
		while !state.resumed {
			queue.blocking_dispatch(&mut state)?;
		}
		eprintln!("HIDDEN_RESUMED");
		loop {
			queue.blocking_dispatch(&mut state)?;
		}
	}
	first.destroy();
	queue.roundtrip(&mut state)?;
	std::thread::sleep(window + Duration::from_millis(50));
	queue.roundtrip(&mut state)?;
	assert!(!state.idled && !state.resumed && state.input_idle);
	let start = Instant::now();
	last.destroy();
	while !state.idled {
		queue.blocking_dispatch(&mut state)?;
	}
	assert!(start.elapsed() >= window && !state.resumed && state.input_idle);
	eprintln!("INHIBIT_OK");
	Ok(())
}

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

#[derive(Default)]
struct State {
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

impl Dispatch<ExtIdleNotificationV1, ()> for State {
	fn event(
		state: &mut Self,
		_: &ExtIdleNotificationV1,
		event: ext_idle_notification_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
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
	let _notification = notifier.get_idle_notification(timeout_ms, &seat, &qh, ());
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

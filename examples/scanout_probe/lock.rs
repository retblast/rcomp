//! Probe client for `ext-session-lock-v1` inside the disposable KMS VM.
use std::{io::Write, os::fd::AsFd, time::Duration};
use wayland_client::protocol::{
	wl_data_device as data, wl_data_device_manager::WlDataDeviceManager, wl_data_offer::WlDataOffer,
};
use wayland_client::{
	Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
	globals::{GlobalListContents, registry_queue_init},
	protocol::{
		wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_registry, wl_seat,
		wl_shm, wl_shm_pool, wl_surface,
	},
};
use wayland_protocols::ext::session_lock::v1::client::{
	ext_session_lock_manager_v1::ExtSessionLockManagerV1,
	ext_session_lock_surface_v1::{self, ExtSessionLockSurfaceV1},
	ext_session_lock_v1::{self, ExtSessionLockV1},
};
use wayland_protocols::wp::primary_selection::zv1::client::{
	zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1 as PrimaryManager,
	zwp_primary_selection_device_v1 as primary,
	zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1 as PrimaryOffer,
};

#[derive(Default)]
struct State {
	locked: bool,
	finished: bool,
	configured: Option<(u32, u32)>,
	frame_done: bool,
}

delegate_noop!(State: ignore WlDataDeviceManager);
delegate_noop!(State: ignore WlDataOffer);
delegate_noop!(State: ignore PrimaryManager);
delegate_noop!(State: ignore PrimaryOffer);

impl Dispatch<data::WlDataDevice, ()> for State {
	wayland_client::event_created_child!(State, data::WlDataDevice, [data::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ())]);
	fn event(
		_: &mut Self,
		_: &data::WlDataDevice,
		event: data::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if matches!(event, data::Event::DataOffer { .. }) {
			eprintln!("LOCK_CLIPBOARD_OFFER");
		}
	}
}
impl Dispatch<primary::ZwpPrimarySelectionDeviceV1, ()> for State {
	wayland_client::event_created_child!(State, primary::ZwpPrimarySelectionDeviceV1, [primary::EVT_DATA_OFFER_OPCODE => (PrimaryOffer, ())]);
	fn event(
		_: &mut Self,
		_: &primary::ZwpPrimarySelectionDeviceV1,
		event: primary::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if matches!(event, primary::Event::DataOffer { .. }) {
			eprintln!("LOCK_PRIMARY_OFFER");
		}
	}
}
delegate_noop!(State: ignore ExtSessionLockManagerV1);
delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_output::WlOutput);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore wl_surface::WlSurface);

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
impl Dispatch<ExtSessionLockV1, ()> for State {
	fn event(
		state: &mut Self,
		_: &ExtSessionLockV1,
		event: ext_session_lock_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			ext_session_lock_v1::Event::Locked => {
				state.locked = true;
				eprintln!("LOCK_LOCKED");
			}
			ext_session_lock_v1::Event::Finished => {
				state.finished = true;
				eprintln!("LOCK_FINISHED");
			}
			_ => {}
		}
	}
}
impl Dispatch<ExtSessionLockSurfaceV1, ()> for State {
	fn event(
		state: &mut Self,
		role: &ExtSessionLockSurfaceV1,
		event: ext_session_lock_surface_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let ext_session_lock_surface_v1::Event::Configure {
			serial,
			width,
			height,
		} = event
		{
			role.ack_configure(serial);
			state.configured = Some((width, height));
			eprintln!("LOCK_CONFIGURE {width} {height}");
		}
	}
}
impl Dispatch<wl_callback::WlCallback, ()> for State {
	fn event(
		state: &mut Self,
		_: &wl_callback::WlCallback,
		_: wl_callback::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		state.frame_done = true;
		eprintln!("LOCK_FRAME_DONE");
	}
}
impl Dispatch<wl_seat::WlSeat, ()> for State {
	fn event(
		_: &mut Self,
		seat: &wl_seat::WlSeat,
		event: wl_seat::Event,
		_: &(),
		_: &Connection,
		qh: &QueueHandle<Self>,
	) {
		if let wl_seat::Event::Capabilities {
			capabilities: WEnum::Value(caps),
		} = event && caps.contains(wl_seat::Capability::Keyboard)
		{
			seat.get_keyboard(qh, ());
		}
	}
}
impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
	fn event(
		_: &mut Self,
		_: &wl_keyboard::WlKeyboard,
		event: wl_keyboard::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_keyboard::Event::Key {
			key,
			state: WEnum::Value(key_state),
			..
		} = event
		{
			eprintln!("LOCK_KEY {key} {key_state:?}");
		}
	}
}

fn solid_buffer(
	shm: &wl_shm::WlShm,
	width: u32,
	height: u32,
	color: u32,
	qh: &QueueHandle<State>,
) -> Result<(wl_shm_pool::WlShmPool, wl_buffer::WlBuffer), Box<dyn std::error::Error>> {
	let stride = width * 4;
	let len = (stride * height) as usize;
	let mut file = std::fs::OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(true)
		.open(format!("/run/rcomp-lock-{}", std::process::id()))?;
	let row = color.to_ne_bytes();
	let mut bytes = Vec::with_capacity(len);
	for _ in 0..(width * height) {
		bytes.extend_from_slice(&row);
	}
	file.write_all(&bytes)?;
	let pool = shm.create_pool(file.as_fd(), len as i32, qh, ());
	let buffer = pool.create_buffer(
		0,
		width as i32,
		height as i32,
		stride as i32,
		wl_shm::Format::Argb8888,
		qh,
		(),
	);
	Ok((pool, buffer))
}

pub fn run(mode: &str) -> Result<(), Box<dyn std::error::Error>> {
	let conn = Connection::connect_to_env()?;
	let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
	let qh = queue.handle();
	let manager = globals.bind::<ExtSessionLockManagerV1, _, _>(&qh, 1..=1, ())?;
	let compositor = globals.bind::<wl_compositor::WlCompositor, _, _>(&qh, 1..=6, ())?;
	let shm = globals.bind::<wl_shm::WlShm, _, _>(&qh, 1..=1, ())?;
	let seat = globals.bind::<wl_seat::WlSeat, _, _>(&qh, 1..=8, ())?;
	let mut state = State::default();

	let lock = manager.lock(&qh, ());
	if mode == "second" {
		for _ in 0..50 {
			queue.blocking_dispatch(&mut state)?;
			if state.finished {
				return Ok(());
			}
			if state.locked {
				lock.unlock_and_destroy();
				conn.flush()?;
				return Err("second lock unexpectedly succeeded".into());
			}
		}
		return Err("timed out waiting for finished".into());
	}

	while !state.locked {
		if state.finished {
			return Err("lock unexpectedly finished".into());
		}
		queue.blocking_dispatch(&mut state)?;
	}
	if mode == "headless" {
		lock.unlock_and_destroy();
		queue.roundtrip(&mut state)?;
		eprintln!("LOCK_HEADLESS_OK");
		return Ok(());
	}
	let color = u32::from_str_radix(mode, 16)?;
	let clipboard = globals.bind::<WlDataDeviceManager, _, _>(&qh, 1..=3, ())?;
	let primary = globals.bind::<PrimaryManager, _, _>(&qh, 1..=1, ())?;
	clipboard.get_data_device(&seat, &qh, ());
	primary.get_device(&seat, &qh, ());
	let output = globals.bind::<wl_output::WlOutput, _, _>(&qh, 1..=4, ())?;
	let surface = compositor.create_surface(&qh, ());
	let role = lock.get_lock_surface(&surface, &output, &qh, ());
	while state.configured.is_none() {
		queue.blocking_dispatch(&mut state)?;
	}
	let (w, h) = state.configured.unwrap_or((1, 1));
	let (_pool, buffer) = solid_buffer(&shm, w, h, color, &qh)?;
	surface.attach(Some(&buffer), 0, 0);
	surface.damage_buffer(0, 0, w as i32, h as i32);
	surface.frame(&qh, ());
	surface.commit();
	while !state.frame_done {
		queue.blocking_dispatch(&mut state)?;
	}
	let unlock_flag = std::path::Path::new("/run/unlock");
	while !unlock_flag.exists() {
		conn.flush()?;
		queue.dispatch_pending(&mut state)?;
		if let Some(guard) = conn.prepare_read() {
			let fd = guard.connection_fd();
			let mut pollfd = [rustix::event::PollFd::new(
				&fd,
				rustix::event::PollFlags::IN,
			)];
			let ts = rustix::event::Timespec::try_from(Duration::from_millis(50)).ok();
			let _ = rustix::event::poll(&mut pollfd, ts.as_ref());
			if let Ok(n) = guard.read()
				&& n > 0
			{
				queue.dispatch_pending(&mut state)?;
			}
		}
	}
	role.destroy();
	lock.unlock_and_destroy();
	conn.flush()?;
	eprintln!("LOCK_UNLOCKED");
	let _ = queue.roundtrip(&mut state);
	Ok(())
}

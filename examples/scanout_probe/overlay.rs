//! Layer-split harness: a translucent wl_subsurface child over a base window.
use super::{State, material};
use std::{fs::File, io::Write, os::fd::AsFd};
use wayland_client::{
	Dispatch, QueueHandle,
	globals::GlobalList,
	protocol::{wl_compositor, wl_pointer, wl_seat, wl_shm, wl_subcompositor},
};
use wayland_protocols::xdg::shell::client::xdg_wm_base;

impl Dispatch<wl_pointer::WlPointer, ()> for State {
	fn event(
		state: &mut Self,
		_: &wl_pointer::WlPointer,
		event: wl_pointer::Event,
		_: &(),
		_: &wayland_client::Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_pointer::Event::Enter { surface, .. } = event
			&& let Some(overlay) = &state.overlay_surface
		{
			if surface == *overlay {
				eprintln!("POINTER_OVERLAY");
			} else {
				eprintln!("POINTER_BASE");
			}
		}
	}
}

pub(super) fn run(
	state: &mut State,
	queue: &mut wayland_client::EventQueue<State>,
	globals: &GlobalList,
	interactive: bool,
) -> Result<(), Box<dyn std::error::Error>> {
	let q = &queue.handle();
	let compositor: wl_compositor::WlCompositor = globals.bind(q, 4..=4, ())?;
	let shell: xdg_wm_base::XdgWmBase = globals.bind(q, 1..=1, ())?;
	let subs: wl_subcompositor::WlSubcompositor = globals.bind(q, 1..=1, ())?;
	let shm: wl_shm::WlShm = globals.bind(q, 1..=1, ())?;
	let base = compositor.create_surface(q, ());
	let xdg = shell.get_xdg_surface(&base, q, ());
	let top = xdg.get_toplevel(q, ());
	top.set_title("Overlay probe".into());
	top.set_app_id("org.example.Overlay".into());
	base.commit();
	state.configured = false;
	while !state.configured {
		queue.blocking_dispatch(state)?;
	}
	let overlay = compositor.create_surface(q, ());
	let subsurface = subs.get_subsurface(&overlay, &base, q, ());
	subsurface.set_position(0, 0);
	if interactive {
		overlay.set_input_region(None);
	} else {
		let region = compositor.create_region(q, ());
		overlay.set_input_region(Some(&region));
		region.destroy();
	}
	let manager: material::Manager = globals.bind(q, 3..=3, ())?;
	manager.clear_regions(&overlay);
	manager.add_region(&overlay, "glass".into(), 180.0, 80.0, 300.0, 220.0, 48.0);
	manager.add_region(&overlay, "frost".into(), 260.0, 150.0, 120.0, 70.0, 35.0);
	manager.destroy();
	state.overlay_surface = Some(overlay.clone());
	let (width, height) = (768, 480);
	let mut base_file = File::from(rustix::fs::memfd_create(
		"overlay-base",
		rustix::fs::MemfdFlags::CLOEXEC,
	)?);
	let mut overlay_file = File::from(rustix::fs::memfd_create(
		"overlay-child",
		rustix::fs::MemfdFlags::CLOEXEC,
	)?);
	let mut base_pixels = Vec::with_capacity((width * height * 4) as usize);
	let overlay_pixels = vec![0u8; (width * height * 4) as usize];
	for y in 0..height {
		for x in 0..width {
			let pixel = if x < width / 2 {
				if (x / 32 + y / 32) % 2 == 0 {
					0xfff5f5f5u32
				} else {
					0xffd8d8d8u32
				}
			} else {
				0xff223344u32
			};
			base_pixels.extend_from_slice(&pixel.to_ne_bytes());
		}
	}
	base_file.write_all(&base_pixels)?;
	overlay_file.write_all(&overlay_pixels)?;
	let base_pool = shm.create_pool(base_file.as_fd(), base_pixels.len() as i32, q, ());
	let overlay_pool = shm.create_pool(overlay_file.as_fd(), overlay_pixels.len() as i32, q, ());
	let base_buffer =
		base_pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Xrgb8888, q, 0);
	let overlay_buffer =
		overlay_pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, q, 1);
	overlay.attach(Some(&overlay_buffer), 0, 0);
	overlay.damage_buffer(0, 0, width, height);
	// A synchronized subsurface must be committed before its parent. The
	// parent commit applies both states atomically.
	overlay.commit();
	base.attach(Some(&base_buffer), 0, 0);
	base.damage_buffer(0, 0, width, height);
	state.presented = false;
	base.frame(q, ());
	base.commit();
	while !state.presented {
		queue.blocking_dispatch(state)?;
	}
	eprintln!("OVERLAY_FRAME_DONE");
	let seat: wl_seat::WlSeat = globals.bind(q, 5..=5, ())?;
	let _pointer = seat.get_pointer(q, ());
	let _keyboard = seat.get_keyboard(q, ());
	while !state.closed {
		queue.blocking_dispatch(state)?;
	}
	drop(subsurface);
	drop(manager);
	Ok(())
}

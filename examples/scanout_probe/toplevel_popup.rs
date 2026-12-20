//! Popup probe for an `xdg_toplevel` parent. A click on the window opens a grabbed popup
//! that extends past the right and bottom edges of the window.
use super::{
	State, wl_compositor, wl_seat, wl_shm, wl_surface, xdg_popup, xdg_positioner, xdg_surface,
	xdg_wm_base,
};
use std::{fs::File, os::fd::AsFd};
use wayland_client::{EventQueue, globals::GlobalList};

type Error = Box<dyn std::error::Error>;
type Open = (
	wl_surface::WlSurface,
	xdg_popup::XdgPopup,
	xdg_surface::XdgSurface,
);

/// Logical size of the window.
const WINDOW: (i32, i32) = (360, 300);
/// Logical size of the popup.
const POPUP: (i32, i32) = (198, 150);
/// Anchor rectangle near the bottom right corner of the window (x, y, width, height).
const ANCHOR: (i32, i32, i32, i32) = (297, 237, 45, 45);
/// Expected popup placement. The popup starts at the bottom right of the anchor rectangle.
const EXPECTED: (i32, i32, i32, i32) = (342, 282, POPUP.0, POPUP.1);

fn solid(name: &str, pixel: u32, width: i32, height: i32) -> Result<File, Error> {
	let mut file = File::from(rustix::fs::memfd_create(
		name,
		rustix::fs::MemfdFlags::CLOEXEC,
	)?);
	use std::io::Write;
	file.write_all(&pixel.to_ne_bytes().repeat((width * height) as usize))?;
	Ok(file)
}

pub fn run(
	state: &mut State,
	queue: &mut EventQueue<State>,
	globals: &GlobalList,
	shell: &xdg_wm_base::XdgWmBase,
	surface: &wl_surface::WlSurface,
) -> Result<(), Error> {
	let q = &queue.handle();
	let xdg = shell.get_xdg_surface(surface, q, ());
	let top = xdg.get_toplevel(q, ());
	top.set_title("Popup parent".into());
	top.set_app_id("org.example.PopupParent".into());
	surface.commit();
	while !state.configured {
		queue.blocking_dispatch(state)?;
	}
	let seat: wl_seat::WlSeat = globals.bind(q, 5..=5, ())?;
	let _keyboard = seat.get_keyboard(q, ());
	let _pointer = seat.get_pointer(q, false);
	let shm: wl_shm::WlShm = globals.bind(q, 1..=1, ())?;
	let (width, height) = WINDOW;
	let file = solid("window", 0x00123456, width, height)?;
	let pool = shm.create_pool(file.as_fd(), width * height * 4, q, ());
	let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Xrgb8888, q, 0);
	state.presented = false;
	surface.attach(Some(&buffer), 0, 0);
	surface.damage_buffer(0, 0, width, height);
	surface.frame(q, ());
	surface.commit();
	while !state.presented {
		queue.blocking_dispatch(state)?;
	}
	eprintln!("TOPLEVEL_FRAME_DONE");
	state.popup.bar = Some(surface.clone());
	state.popup.toplevel = true;
	let mut open: Option<Open> = None;
	while !state.closed {
		queue.blocking_dispatch(state)?;
		if let Some(serial) = state.popup.press.take() {
			open = Some(open_popup(state, queue, globals, &xdg, &seat, serial)?);
		}
		if state.popup.done {
			state.popup.done = false;
			state.popup.surface = None;
			if let Some((surface, popup, xdg)) = open.take() {
				popup.destroy();
				xdg.destroy();
				surface.destroy();
			}
			eprintln!("TOPLEVEL_POPUP_DONE");
		}
	}
	if let Some((surface, popup, xdg)) = open.take() {
		popup.destroy();
		xdg.destroy();
		surface.destroy();
	}
	Ok(())
}

/// Open a grabbed popup whose parent is the window surface.
fn open_popup(
	state: &mut State,
	queue: &mut EventQueue<State>,
	globals: &GlobalList,
	parent: &xdg_surface::XdgSurface,
	seat: &wl_seat::WlSeat,
	serial: u32,
) -> Result<Open, Error> {
	let q = &queue.handle();
	let compositor: wl_compositor::WlCompositor = globals.bind(q, 4..=4, ())?;
	let shell: xdg_wm_base::XdgWmBase = globals.bind(q, 1..=1, ())?;
	let shm: wl_shm::WlShm = globals.bind(q, 1..=1, ())?;
	let (width, height) = POPUP;
	let positioner = shell.create_positioner(q, ());
	positioner.set_size(width, height);
	positioner.set_anchor_rect(ANCHOR.0, ANCHOR.1, ANCHOR.2, ANCHOR.3);
	positioner.set_anchor(xdg_positioner::Anchor::BottomRight);
	positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
	let surface = compositor.create_surface(q, ());
	let xdg = shell.get_xdg_surface(&surface, q, ());
	let popup = xdg.get_popup(Some(parent), &positioner, q, ());
	positioner.destroy();
	popup.grab(seat, serial);
	state.popup.geometry = None;
	state.configured = false;
	surface.commit();
	while !state.configured {
		queue.blocking_dispatch(state)?;
	}
	let (x, y, w, h) = state.popup.geometry.ok_or("missing popup configure")?;
	eprintln!("TOPLEVEL_POPUP_CONFIGURE {x} {y} {w} {h}");
	assert_eq!((x, y, w, h), EXPECTED);
	let file = solid("popup", 0xffa05010, width, height)?;
	let pool = shm.create_pool(file.as_fd(), width * height * 4, q, ());
	let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, q, 0);
	state.presented = false;
	surface.attach(Some(&buffer), 0, 0);
	surface.damage_buffer(0, 0, width, height);
	surface.frame(q, ());
	surface.commit();
	state.popup.surface = Some(surface.clone());
	while !state.presented {
		queue.blocking_dispatch(state)?;
	}
	eprintln!("TOPLEVEL_POPUP_FRAME_DONE");
	Ok((surface, popup, xdg))
}

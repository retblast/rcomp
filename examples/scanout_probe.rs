//! VM-only test client. Export virtio dumb buffers to the Wayland server.
#[path = "scanout_probe/constraints.rs"]
mod constraints;
#[path = "scanout_probe/idle.rs"]
mod idle;
#[path = "scanout_probe/lock.rs"]
mod lock;
#[path = "scanout_probe/management.rs"]
mod management;
#[path = "scanout_probe/material.rs"]
mod material;
#[path = "scanout_probe/overlay.rs"]
mod overlay;
#[path = "scanout_probe/presentation.rs"]
mod presentation;
#[path = "scanout_probe/screencopy.rs"]
mod screencopy;
#[path = "scanout_probe/toplevel_popup.rs"]
mod toplevel_popup;
#[path = "scanout_probe/windows.rs"]
mod windows;
use drm::{
	buffer::{Buffer, DrmFourcc},
	control::Device,
};
use std::{
	fs::File,
	os::fd::{AsFd, BorrowedFd},
	time::Duration,
};
use wayland_client::{
	Connection, Dispatch, QueueHandle, delegate_noop,
	globals::{GlobalListContents, registry_queue_init},
	protocol::{
		wl_buffer, wl_callback, wl_compositor, wl_registry, wl_subcompositor, wl_subsurface,
		wl_surface,
	},
};
use wayland_protocols::{
	wp::linux_dmabuf::zv1::client::{
		zwp_linux_buffer_params_v1 as params, zwp_linux_dmabuf_v1 as linux,
	},
	wp::{
		fractional_scale::v1::client::{
			wp_fractional_scale_manager_v1 as manager, wp_fractional_scale_v1 as fractional,
		},
		viewporter::client::{wp_viewport, wp_viewporter},
	},
	xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

struct Card(File);
impl AsFd for Card {
	fn as_fd(&self) -> BorrowedFd<'_> {
		self.0.as_fd()
	}
}
impl drm::Device for Card {}
impl Device for Card {}

#[derive(Default)]
struct State {
	timing: presentation::Probe,
	input_pass: Option<bool>,
	constraints: Option<constraints::Probe>,
	pointer_releases: u32,
	managed: Vec<management::Window>,
	rename: Option<xdg_toplevel::XdgToplevel>,
	drag: Option<(wl_seat::WlSeat, xdg_toplevel::XdgToplevel)>,
	resizing: bool,
	resize: Option<bool>,
	minimum: Option<i32>,
	cursor: Option<wl_surface::WlSurface>,
	closed: bool,
	scale: u32,
	logical: (i32, i32),
	configured: bool,
	presented: bool,
	released: [bool; 4],
	popup: Popup,
	overlay_surface: Option<wl_surface::WlSurface>,
}
/// Pointer and popup bookkeeping for `--bar popup`.
#[derive(Default)]
struct Popup {
	bar: Option<wl_surface::WlSurface>,
	surface: Option<wl_surface::WlSurface>,
	focus: Option<wl_surface::WlSurface>,
	press: Option<u32>,
	geometry: Option<(i32, i32, i32, i32)>,
	done: bool,
	toplevel: bool,
}
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(State: ignore wl_subsurface::WlSubsurface);
delegate_noop!(State: ignore linux::ZwpLinuxDmabufV1);
delegate_noop!(State: ignore params::ZwpLinuxBufferParamsV1);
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
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
	fn event(
		_: &mut Self,
		base: &xdg_wm_base::XdgWmBase,
		event: xdg_wm_base::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let xdg_wm_base::Event::Ping { serial } = event {
			base.pong(serial);
		}
	}
}
impl Dispatch<xdg_surface::XdgSurface, ()> for State {
	fn event(
		s: &mut Self,
		surface: &xdg_surface::XdgSurface,
		event: xdg_surface::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let xdg_surface::Event::Configure { serial } = event {
			surface.ack_configure(serial);
			s.configured = true;
		}
	}
}
impl Dispatch<wl_buffer::WlBuffer, usize> for State {
	fn event(
		s: &mut Self,
		_: &wl_buffer::WlBuffer,
		_: wl_buffer::Event,
		index: &usize,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		s.released[*index] = true;
	}
}
impl Dispatch<wl_callback::WlCallback, ()> for State {
	fn event(
		s: &mut Self,
		_: &wl_callback::WlCallback,
		_: wl_callback::Event,
		_: &(),
		_: &Connection,
		queue: &QueueHandle<Self>,
	) {
		if let Some(cursor) = &s.cursor {
			if !s.presented {
				cursor.frame(queue, ());
				cursor.commit();
			} else {
				eprintln!("CURSOR_FRAME_DONE");
			}
		}
		s.presented = true;
	}
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
	let card = Card(
		File::options()
			.read(true)
			.write(true)
			.open("/dev/dri/card0")?,
	);
	let conn = Connection::connect_to_env()?;
	let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
	let q = &queue.handle();
	let mut state = State::default();
	if std::env::args().nth(1).as_deref() == Some("--manage") {
		return management::run(&mut state, &mut queue, &globals);
	}
	if std::env::args().nth(1).as_deref() == Some("--screencopy") {
		let mode = std::env::args().nth(2).unwrap_or_else(|| "full".into());
		return screencopy::run(&mode, &card);
	}
	if std::env::args().nth(1).as_deref() == Some("--idle") {
		let ms = std::env::args()
			.nth(2)
			.and_then(|v| v.parse().ok())
			.unwrap_or(300);
		return idle::run(ms);
	}
	if std::env::args().nth(1).as_deref() == Some("--lock") {
		let mode = std::env::args().nth(2).unwrap_or_else(|| "ff00aa00".into());
		return lock::run(&mode);
	}
	if std::env::args().nth(1).as_deref() == Some("--windows") {
		let _list:wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1=globals.bind(q,1..=1,())?;
		while !state.closed {
			queue.blocking_dispatch(&mut state)?;
		}
		return Ok(());
	}
	if matches!(
		std::env::args().nth(1).as_deref(),
		Some("--overlay" | "--overlay-interactive")
	) {
		let interactive = std::env::args().nth(1).as_deref() == Some("--overlay-interactive");
		return overlay::run(&mut state, &mut queue, &globals, interactive);
	}
	let compositor: wl_compositor::WlCompositor = globals.bind(q, 4..=4, ())?;
	let shell: xdg_wm_base::XdgWmBase = globals.bind(q, 1..=1, ())?;
	let dma: linux::ZwpLinuxDmabufV1 = globals.bind(q, 3..=3, ())?;
	let surface = compositor.create_surface(q, ());
	let manager: manager::WpFractionalScaleManagerV1 = globals.bind(q, 1..=1, ())?;
	let _fractional = manager.get_fractional_scale(&surface, q, ());
	let viewporter: wp_viewporter::WpViewporter = globals.bind(q, 1..=1, ())?;
	let viewport = viewporter.get_viewport(&surface, q, ());
	if std::env::args().nth(1).as_deref() == Some("--bar") {
		let layers: layer::ZwlrLayerShellV1 = globals.bind(q, 4..=4, ())?;
		let mode = std::env::args().nth(2);
		let glass = mode.as_deref() == Some("glass");
		let corner = mode.as_deref() == Some("corner");
		let v3 = matches!(mode.as_deref(), Some("v3" | "nested" | "radius"));
		let optics = glass || corner || mode.as_deref() == Some("optics") || v3;
		let standard = mode.as_deref() == Some("region");
		let material_panel = standard || optics || mode.as_deref() == Some("frost") || v3;
		let background = mode.as_deref() == Some("background");
		let exclusive = mode.as_deref() == Some("exclusive");
		let panel_height = if v3 { 80 } else { 36 };
		let (width, height, color) = if background {
			(200, 200, 0xffffffffu32)
		} else if exclusive {
			(200, 100, 0x00654321u32)
		} else {
			(
				768,
				panel_height,
				if material_panel { 0 } else { 0xff34cdefu32 },
			)
		};
		let level = if background {
			layer::Layer::Background
		} else if exclusive {
			layer::Layer::Overlay
		} else {
			layer::Layer::Top
		};
		let bar = layers.get_layer_surface(&surface, None, level, "probe-bar".into(), q, ());
		if background {
			bar.set_anchor(panel::Anchor::Top | panel::Anchor::Left);
			bar.set_size(width, height);
		} else if exclusive {
			bar.set_anchor(panel::Anchor::Top | panel::Anchor::Left);
			bar.set_margin(8, 0, 0, 12);
			bar.set_size(width, height);
			bar.set_keyboard_interactivity(panel::KeyboardInteractivity::Exclusive);
		} else {
			bar.set_anchor(panel::Anchor::Top | panel::Anchor::Left | panel::Anchor::Right);
			bar.set_size(0, height);
			if material_panel && !standard {
				if v3 {
					let manager: material::Manager = globals.bind(q, 3..=3, ())?;
					manager.clear_regions(&surface);
					match mode.as_deref() {
						Some("v3") => {
							manager.add_region(
								&surface,
								"glass".into(),
								24.0,
								8.0,
								720.0,
								64.0,
								32.0,
							);
							manager.add_region(
								&surface,
								"frost".into(),
								48.0,
								24.0,
								112.0,
								32.0,
								16.0,
							);
							manager.add_region(
								&surface,
								"dark-frost".into(),
								176.0,
								24.0,
								112.0,
								32.0,
								16.0,
							);
							manager.add_region(
								&surface,
								"glass".into(),
								480.0,
								16.0,
								180.0,
								48.0,
								100.0,
							);
						}
						Some("nested") => {
							manager.add_region(
								&surface,
								"glass".into(),
								24.0,
								8.0,
								720.0,
								64.0,
								32.0,
							);
							for x in [48.0, 176.0, 304.0] {
								manager.add_region(
									&surface,
									"frost".into(),
									x,
									24.0,
									112.0,
									32.0,
									16.0,
								);
							}
						}
						Some("radius") => {
							manager.add_region(
								&surface,
								"frost".into(),
								48.0,
								8.0,
								180.0,
								64.0,
								4.0,
							);
							manager.add_region(
								&surface,
								"frost".into(),
								252.0,
								8.0,
								180.0,
								64.0,
								20.0,
							);
							manager.add_region(
								&surface,
								"glass".into(),
								456.0,
								8.0,
								180.0,
								64.0,
								100.0,
							);
						}
						_ => {}
					}
					manager.destroy();
				} else {
					let version = if optics { 2 } else { 1 };
					let manager: material::Manager = globals.bind(q, version..=version, ())?;
					use meniscus_core::theme::SurfaceTag;
					let (tag, x) = if glass {
						(SurfaceTag::Glass, 60)
					} else if corner {
						(SurfaceTag::Frost, 190)
					} else {
						(SurfaceTag::Frost, 160)
					};
					manager.set_material(&surface, tag.as_str().into(), x, 6, 80, 24);
					manager.destroy();
				}
			} else if !standard {
				bar.set_exclusive_zone(height as i32);
			}
			if mode.as_deref() == Some("demand") {
				bar.set_keyboard_interactivity(panel::KeyboardInteractivity::OnDemand);
			}
		}
		let (width, height) = (width as i32, height as i32);
		surface.commit();
		while !state.configured {
			queue.blocking_dispatch(&mut state)?;
		}
		assert_eq!(state.logical, (width, height));
		assert_eq!(state.scale, 200);
		let seat: wl_seat::WlSeat = globals.bind(q, 5..=5, ())?;
		let _pointer = seat.get_pointer(q, false);
		let _keyboard = seat.get_keyboard(q, ());
		let shm: wl_shm::WlShm = globals.bind(q, 1..=1, ())?;
		let mut file = File::from(rustix::fs::memfd_create(
			"panel",
			rustix::fs::MemfdFlags::CLOEXEC,
		)?);
		use std::io::Write;
		file.write_all(&color.to_ne_bytes().repeat((width * height) as usize))?;
		let pool = shm.create_pool(file.as_fd(), width * height * 4, q, ());
		let buffer = pool.create_buffer(
			0,
			width,
			height,
			width * 4,
			if exclusive {
				wl_shm::Format::Xrgb8888
			} else {
				wl_shm::Format::Argb8888
			},
			q,
			0,
		);
		surface.attach(Some(&buffer), 0, 0);
		surface.damage_buffer(0, 0, width, height);
		surface.frame(q, ());
		surface.commit();
		while !state.presented {
			queue.blocking_dispatch(&mut state)?;
		}
		if standard {
			let manager: material::Background = globals.bind(q, 1..=1, ())?;
			let effect = manager.get_background_effect(&surface, q, ());
			manager.destroy();
			let region = compositor.create_region(q, ());
			region.add(160, 6, 80, 24);
			region.subtract(160, 12, 80, 6);
			region.add(198, 12, 4, 6);
			effect.set_blur_region(Some(&region));
			region.subtract(0, 0, width, height);
			region.destroy();
			surface.commit();
			queue.roundtrip(&mut state)?;
			eprintln!("REGION_SET");
			while !std::path::Path::new("/run/clear-region").exists() {
				std::thread::sleep(std::time::Duration::from_millis(20));
			}
			effect.destroy();
			surface.commit();
			queue.roundtrip(&mut state)?;
		}
		eprintln!("BAR_FRAME_DONE");
		if mode.as_deref() == Some("popup") {
			state.popup.bar = Some(surface.clone());
			let mut open = None;
			while !state.closed {
				queue.blocking_dispatch(&mut state)?;
				if let Some(serial) = state.popup.press.take() {
					open = Some(open_popup(&mut state, &mut queue, &globals, &bar, serial)?);
				}
				if state.popup.done {
					state.popup.done = false;
					state.popup.surface = None;
					if let Some((surface, popup, xdg)) = open.take() {
						popup.destroy();
						xdg.destroy();
						surface.destroy();
					}
					eprintln!("POPUP_DONE");
				}
			}
			return Ok(());
		}
		while !state.closed {
			queue.blocking_dispatch(&mut state)?;
		}
		return Ok(());
	}
	if std::env::args().nth(1).as_deref() == Some("--toplevel-popup") {
		return toplevel_popup::run(&mut state, &mut queue, &globals, &shell, &surface);
	}
	let xdg = shell.get_xdg_surface(&surface, q, ());
	let top = xdg.get_toplevel(q, ());
	top.set_title("Zebra".into());
	top.set_app_id(
		if std::env::args().any(|arg| arg == "--other") {
			"org.example.Other"
		} else {
			"org.example.Zebra"
		}
		.into(),
	);
	state.rename = Some(top.clone());
	surface.commit();
	while !state.configured {
		queue.blocking_dispatch(&mut state)?;
	}
	if let Some(color) = std::env::args().nth(1) {
		if std::env::args().any(|arg| arg == "--light") {
			let _: material::Manager = globals.bind(q, 2..=2, ())?;
		}
		let seat: wl_seat::WlSeat = globals.bind(q, 5..=5, ())?;
		if std::env::args().any(|a| a == "--drag") {
			state.drag = Some((seat.clone(), top.clone()));
		}
		let _keyboard = seat.get_keyboard(q, ());
		let pointer = seat.get_pointer(
			q,
			std::env::args().nth(2).as_deref() == Some("--hide-cursor"),
		);
		if std::env::args().any(|a| a == "--relative") {
			let manager: RelativeManager = globals.bind(q, 1..=1, ())?;
			manager.get_relative_pointer(&pointer, q, ());
			let probe = constraints::Probe {
				manager: globals.bind(q, 1..=1, ())?,
				surface: surface.clone(),
				pointer: pointer.clone(),
				compositor: compositor.clone(),
			};
			probe.lock(q);
			state.constraints = Some(probe);
			manager.destroy();
		}
		for global in globals
			.contents()
			.clone_list()
			.iter()
			.filter(|g| g.interface == "wl_output")
		{
			let _: wl_output::WlOutput = globals.registry().bind(global.name, 3, q, ());
		}
		let shm: wl_shm::WlShm = globals.bind(q, 1..=1, ())?;
		let mut file = File::from(rustix::fs::memfd_create(
			"solid",
			rustix::fs::MemfdFlags::CLOEXEC,
		)?);
		use std::io::Write;
		if std::env::args().nth(2).as_deref() == Some("--crosshair") {
			let cursor = compositor.create_surface(q, ());
			let mut pixels = Vec::new();
			let cropped = std::env::args().any(|a| a == "--cursor-viewport");
			let (w, h) = if cropped { (32, 40) } else { (24, 24) };
			for y in 0..h {
				for x in 0..w {
					let (u, v, side) = if cropped {
						(y - 4, 31 - x - 6, 18)
					} else {
						(x, y, 24)
					};
					let line = side / 2 - 2..side / 2 + 2;
					let pixel: u32 = if !(0..side).contains(&u) || !(0..side).contains(&v) {
						0xffff00ff
					} else if line.contains(&u) || line.contains(&v) {
						0xff34cdef
					} else {
						0
					};
					pixels.extend_from_slice(&pixel.to_ne_bytes());
				}
			}
			let mut exported = None;
			let bitmap = if std::env::args().any(|a| a == "--dma-cursor") {
				let code = DrmFourcc::Argb8888;
				let mut dumb = card.create_dumb_buffer((w as u32, h as u32), code, 32)?;
				let pitch = dumb.pitch();
				{
					let mut map = card.map_dumb_buffer(&mut dumb)?;
					for (dst, src) in map
						.as_mut()
						.chunks_exact_mut(pitch as usize)
						.zip(pixels.chunks_exact(w as usize * 4))
					{
						dst[..src.len()].copy_from_slice(src);
					}
				}
				let fd = card.buffer_to_prime_fd(dumb.handle(), 0)?;
				let params = dma.create_params(q, ());
				params.add(fd.as_fd(), 0, 0, pitch, 0, 0);
				let image = params.create_immed(w, h, code as u32, params::Flags::empty(), q, 1);
				params.destroy();
				exported = Some(dumb);
				image
			} else {
				let mut image = File::from(rustix::fs::memfd_create(
					"crosshair",
					rustix::fs::MemfdFlags::CLOEXEC,
				)?);
				image.write_all(&pixels)?;
				let pool = shm.create_pool(image.as_fd(), w * h * 4, q, ());
				pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, q, 1)
			};
			cursor.set_buffer_scale(2);
			if cropped {
				cursor.set_buffer_transform(wl_output::Transform::_90);
				let view = viewporter.get_viewport(&cursor, q, ());
				view.set_source(2., 3., 9., 9.);
				view.set_destination(12, 12);
			}
			cursor.attach(Some(&bitmap), 0, 0);
			cursor.damage_buffer(0, 0, w, h);
			cursor.frame(q, ());
			cursor.commit();
			if let Some(mut dumb) = exported {
				queue.roundtrip(&mut state)?;
				assert!(state.released[1]);
				// Reuse the allocation before set_cursor. The compositor must have its own copy.
				card.map_dumb_buffer(&mut dumb)?.as_mut().fill(0);
				bitmap.destroy();
				card.destroy_dumb_buffer(dumb)?;
				eprintln!("DMA_CURSOR_RELEASED");
			}
			state.cursor = Some(cursor);
		}
		let inhibit = matches!(color.as_str(), "--inhibit" | "--keep-awake");
		if std::env::args().any(|arg| arg == "--small-inhibitor") {
			viewport.set_destination(100, 100);
		}
		let pixel = if inhibit {
			0xff123456u32
		} else {
			u32::from_str_radix(&color, 16)?
		}
		.to_ne_bytes();
		// Keep pointer focus on the client at both output corners. The
		// visible patch stays identical to the scaled 200x200 fixture.
		if std::env::args().any(|a| a == "--cursor-canvas") {
			viewport.set_destination(768, 480);
			let mut canvas = vec![0u8; 1280 * 800 * 4];
			for row in canvas
				.as_chunks_mut::<{ 1280 * 4 }>()
				.0
				.iter_mut()
				.take(333)
			{
				row[..333 * 4].as_chunks_mut::<4>().0.fill(pixel);
			}
			file.write_all(&canvas)?;
			let pool = shm.create_pool(file.as_fd(), canvas.len() as i32, q, ());
			let buffer = pool.create_buffer(0, 1280, 800, 1280 * 4, wl_shm::Format::Xrgb8888, q, 0);
			surface.attach(Some(&buffer), 0, 0);
			surface.damage_buffer(0, 0, 1280, 800);
			surface.commit();
			while !state.closed {
				queue.blocking_dispatch(&mut state)?;
			}
			return Ok(());
		}
		if std::env::args().any(|arg| arg == "--window-frost") {
			let manager: material::Manager = globals.bind(q, 1..=1, ())?;
			let stacked = std::env::args().any(|a| a == "--stack");
			let x = if stacked { 128 } else { 160 };
			manager.set_material(&surface, "frost".into(), x, 6, 80, 24);
			file.write_all(&pixel.repeat(300 * 200))?;
			let pool = shm.create_pool(file.as_fd(), 240000, q, ());
			let buffer = pool.create_buffer(0, 300, 200, 1200, wl_shm::Format::Argb8888, q, 0);
			surface.attach(Some(&buffer), 0, 0);
			surface.damage_buffer(0, 0, 300, 200);
			surface.frame(q, ());
			surface.commit();
			while !state.presented {
				queue.blocking_dispatch(&mut state)?;
			}
			eprintln!("WINDOW_FROST");
			if stacked {
				while !state.closed {
					queue.blocking_dispatch(&mut state)?;
				}
				return Ok(());
			}
			while !std::path::Path::new("/run/clear-window").exists() {
				std::thread::sleep(std::time::Duration::from_millis(20));
			}
			manager.set_material(&surface, "none".into(), 0, 0, 0, 0);
			surface.commit();
			queue.roundtrip(&mut state)?;
			eprintln!("WINDOW_CLEAR");
			while !state.closed {
				queue.blocking_dispatch(&mut state)?;
			}
			return Ok(());
		}
		file.write_all(&pixel.repeat(200 * 200))?;
		if std::env::args().any(|a| a == "--repaint") {
			file.write_all(&0xffff0000u32.to_ne_bytes().repeat(200 * 200))?;
			let pool = shm.create_pool(file.as_fd(), 320000, q, ());
			for (index, marker) in ["WHITE", "RED"].into_iter().enumerate() {
				if index == 1 {
					while !std::path::Path::new("/run/repaint").exists() {
						std::thread::sleep(Duration::from_millis(20));
					}
				}
				let buffer = pool.create_buffer(
					index as i32 * 160000,
					200,
					200,
					800,
					wl_shm::Format::Xrgb8888,
					q,
					0,
				);
				surface.attach(Some(&buffer), 0, 0);
				surface.damage_buffer(0, 0, 200, 200);
				state.presented = false;
				surface.frame(q, ());
				surface.commit();
				while !state.presented {
					queue.blocking_dispatch(&mut state)?;
				}
				eprintln!("LOWER_{marker}");
			}
			while !state.closed {
				queue.blocking_dispatch(&mut state)?;
			}
			return Ok(());
		}
		let regions = std::env::args().any(|a| a == "--input-region");
		let resize = std::env::args().any(|a| a == "--resize");
		if resize {
			file.write_all(&0xff34cdefu32.to_ne_bytes().repeat(100 * 100))?;
		}
		let pool = shm.create_pool(file.as_fd(), if resize { 200000 } else { 160000 }, q, ());
		let small = resize
			.then(|| pool.create_buffer(160000, 100, 100, 400, wl_shm::Format::Xrgb8888, q, 2));
		let buffer = pool.create_buffer(0, 200, 200, 800, wl_shm::Format::Xrgb8888, q, 0);
		surface.attach(Some(&buffer), 0, 0);
		surface.damage_buffer(0, 0, 200, 200);
		surface.commit();
		if inhibit {
			queue.roundtrip(&mut state)?;
			return idle::inhibit(&conn, &globals, &surface, color == "--keep-awake");
		}
		while !state.closed {
			queue.blocking_dispatch(&mut state)?;
			if regions && let Some(pass) = state.input_pass.take() {
				if pass {
					let region = compositor.create_region(q, ());
					region.add(180, 0, 20, 200);
					surface.set_input_region(Some(&region));
					region.destroy();
				} else {
					surface.set_input_region(None);
				}
				surface.commit();
			}
			if resize && let Some(width) = state.minimum.take() {
				top.set_min_size(width, 0);
				surface.commit();
			}
			if let (Some(small), Some(shrink)) = (&small, state.resize.take()) {
				surface.attach(Some(if shrink { small } else { &buffer }), 0, 0);
				surface.damage_buffer(0, 0, 200, 200);
				surface.commit();
			}
		}
		return Ok(());
	}
	let units = std::env::var("RCOMP_SCALE_120")?
		.split(',')
		.next()
		.ok_or("missing scale")?
		.parse::<u32>()?;
	assert_eq!(state.scale, units);
	assert_eq!(
		state.logical,
		((1280 * 120 / units) as i32, (800 * 120 / units) as i32)
	);
	println!("PREFERRED_SCALE {units} {:?}", state.logical);
	let timing: wayland_protocols::wp::presentation_time::client::wp_presentation::WpPresentation =
		globals.bind(q, 1..=2, ())?;
	let _: wl_output::WlOutput = globals.bind(q, 1..=3, ())?;
	let abandoned = compositor.create_surface(q, ());
	timing.feedback(&abandoned, q, None);
	abandoned.commit();
	abandoned.destroy();
	viewport.set_destination(state.logical.0, state.logical.1);
	for (index, (w, h, color)) in [
		(1280, 800, [0x56, 0x34, 0x12, 0xff]),
		(1280, 800, [0xab, 0xcd, 0xef, 0xff]),
		(1280, 800, [0x23, 0x45, 0x67, 0xff]),
		(200, 100, [0x21, 0x43, 0x65, 0xff]),
	]
	.into_iter()
	.enumerate()
	{
		let code = if index == 2 {
			DrmFourcc::Argb8888
		} else {
			DrmFourcc::Xrgb8888
		};
		let mut dumb = card.create_dumb_buffer((w, h), code, 32)?;
		let pitch = dumb.pitch();
		{
			let mut map = card.map_dumb_buffer(&mut dumb)?;
			for (y, row) in map.as_mut().chunks_exact_mut(pitch as usize).enumerate() {
				for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
					// The viewport must crop away this high-contrast border.
					*pixel = if index == 3 && (!(5..195).contains(&x) || !(5..95).contains(&y)) {
						[255; 4]
					} else {
						color
					};
				}
			}
		}
		let fd = card.buffer_to_prime_fd(dumb.handle(), 0)?;
		let p = dma.create_params(q, ());
		p.add(fd.as_fd(), 0, 0, pitch, 0, 0);
		let buffer = p.create_immed(
			w as i32,
			h as i32,
			code as u32,
			params::Flags::empty(),
			q,
			index,
		);
		p.destroy();
		if index == 3 {
			viewport.set_source(10., 10., 180., 80.);
			viewport.set_destination(180, 90);
		}
		state.presented = false;
		surface.attach(Some(&buffer), 0, 0);
		surface.damage_buffer(0, 0, w as i32, h as i32);
		timing.feedback(&surface, q, Some(index));
		surface.frame(q, ());
		surface.commit();
		while !state.presented {
			queue.blocking_dispatch(&mut state)?;
		}
		queue.roundtrip(&mut state)?;
		assert_eq!(
			state.released,
			[index >= 1, index >= 2, index >= 2, index == 3]
		);
		state.timing.check(index);
		println!("PROBE_FRAME_{index}");
		std::thread::sleep(Duration::from_secs(1));
	}
	println!("PRESENTATION_OK");
	Ok(())
}
delegate_noop!(State: ignore manager::WpFractionalScaleManagerV1);
delegate_noop!(State: ignore wp_viewporter::WpViewporter);
delegate_noop!(State: ignore wp_viewport::WpViewport);
impl Dispatch<fractional::WpFractionalScaleV1, ()> for State {
	fn event(
		s: &mut Self,
		_: &fractional::WpFractionalScaleV1,
		event: fractional::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let fractional::Event::PreferredScale { scale } = event {
			s.scale = scale;
		}
	}
}
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
	fn event(
		s: &mut Self,
		_: &xdg_toplevel::XdgToplevel,
		event: xdg_toplevel::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let xdg_toplevel::Event::Close = event {
			s.closed = true;
		}
		if let xdg_toplevel::Event::Configure {
			width,
			height,
			states,
		} = event
		{
			let resizing = states
				.as_chunks::<4>()
				.0
				.iter()
				.any(|b| *b == (xdg_toplevel::State::Resizing as u32).to_ne_bytes());
			if resizing != s.resizing {
				eprintln!("probe resizing={resizing}");
				s.resizing = resizing;
			}
			s.logical = (width, height);
		}
	}
}

use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_shm_pool};
delegate_noop!(State: ignore wl_seat::WlSeat);
impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
	fn event(
		s: &mut Self,
		_: &wl_keyboard::WlKeyboard,
		event: wl_keyboard::Event,
		_: &(),
		_: &Connection,
		q: &QueueHandle<Self>,
	) {
		if let wl_keyboard::Event::Key {
			key: 48,
			state: wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed),
			..
		} = event && let Some(probe) = &s.constraints
		{
			probe.confine(q);
		}
		if let wl_keyboard::Event::Key {
			key: 19,
			state: wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed),
			..
		} = event && let Some(top) = s.rename.take()
		{
			top.set_title("Zebra edited".into());
			top.set_app_id("org.example.Editor".into());
		}
		if let wl_keyboard::Event::Key {
			key: key @ (35 | 36),
			state: wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed),
			..
		} = event
		{
			s.input_pass = Some(key == 35);
		}
		if let wl_keyboard::Event::Key {
			key: key @ (21 | 22 | 49 | 50),
			state: wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed),
			..
		} = event
		{
			match key {
				49 => s.minimum = Some(0),
				50 => s.minimum = Some(480),
				_ => s.resize = Some(key == 22),
			}
		}
	}
}
delegate_noop!(State: ignore wl_output::WlOutput);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);

impl Dispatch<wl_pointer::WlPointer, bool> for State {
	fn event(
		state: &mut Self,
		pointer: &wl_pointer::WlPointer,
		event: wl_pointer::Event,
		hide: &bool,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_pointer::Event::Button {
			serial,
			button,
			state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed),
			..
		} = event && let Some((seat, top)) = &state.drag
		{
			// An invalid serial must not reserve the drag before the real request.
			let stale = serial.wrapping_sub(1);
			let edge = xdg_toplevel::ResizeEdge::BottomRight;
			if button == 272 {
				top.resize(seat, stale, edge);
				top._move(seat, serial);
			} else {
				top._move(seat, stale);
				top.resize(seat, serial, edge);
			}
		}
		let popup = &mut state.popup;
		match &event {
			wl_pointer::Event::Enter { surface, .. } => popup.focus = Some(surface.clone()),
			wl_pointer::Event::Leave { .. } => popup.focus = None,
			wl_pointer::Event::Button {
				serial,
				state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed),
				..
			} if popup.bar.is_some() => {
				if popup.focus.is_some() && popup.focus == popup.surface {
					eprintln!(
						"{}POPUP_CLICKED",
						if popup.toplevel { "TOPLEVEL_" } else { "" }
					);
				} else if popup.focus == popup.bar && popup.surface.is_none() {
					popup.press = Some(*serial);
				}
			}
			_ => {}
		}
		if let wl_pointer::Event::Enter { serial, .. } = event {
			if let Some(cursor) = &state.cursor {
				pointer.set_cursor(serial, Some(cursor), 6, 6);
			} else if *hide {
				pointer.set_cursor(serial, None, 0, 0);
			}
		}
	}
}

use wayland_protocols_wlr::layer_shell::v1::client::{
	zwlr_layer_shell_v1 as layer, zwlr_layer_surface_v1 as panel,
};
delegate_noop!(State:ignore layer::ZwlrLayerShellV1);
impl Dispatch<panel::ZwlrLayerSurfaceV1, ()> for State {
	fn event(
		s: &mut Self,
		p: &panel::ZwlrLayerSurfaceV1,
		event: panel::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			panel::Event::Configure {
				serial,
				width,
				height,
			} => {
				p.ack_configure(serial);
				s.logical = (width as i32, height as i32);
				s.configured = true;
			}
			panel::Event::Closed => s.closed = true,
			_ => {}
		}
	}
}

use wayland_protocols::xdg::shell::client::{xdg_popup, xdg_positioner};
delegate_noop!(State: ignore xdg_positioner::XdgPositioner);
impl Dispatch<xdg_popup::XdgPopup, ()> for State {
	fn event(
		s: &mut Self,
		_: &xdg_popup::XdgPopup,
		event: xdg_popup::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			xdg_popup::Event::Configure {
				x,
				y,
				width,
				height,
			} => s.popup.geometry = Some((x, y, width, height)),
			xdg_popup::Event::PopupDone => s.popup.done = true,
			_ => {}
		}
	}
}

/// Menu probe. A click on the bar opens a grabbed popup below it. The
/// positioner asks for a spot beyond the right output edge.
fn open_popup(
	state: &mut State,
	queue: &mut wayland_client::EventQueue<State>,
	globals: &wayland_client::globals::GlobalList,
	bar: &panel::ZwlrLayerSurfaceV1,
	serial: u32,
) -> Result<
	(
		wl_surface::WlSurface,
		xdg_popup::XdgPopup,
		xdg_surface::XdgSurface,
	),
	Box<dyn std::error::Error>,
> {
	let q = &queue.handle();
	let compositor: wl_compositor::WlCompositor = globals.bind(q, 4..=4, ())?;
	let shell: xdg_wm_base::XdgWmBase = globals.bind(q, 1..=1, ())?;
	let seat: wl_seat::WlSeat = globals.bind(q, 5..=5, ())?;
	let shm: wl_shm::WlShm = globals.bind(q, 1..=1, ())?;
	let (width, height) = (200, 150);
	let positioner = shell.create_positioner(q, ());
	positioner.set_size(width, height);
	positioner.set_anchor_rect(700, 0, 60, 36);
	positioner.set_anchor(xdg_positioner::Anchor::BottomLeft);
	positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
	positioner.set_constraint_adjustment(
		xdg_positioner::ConstraintAdjustment::SlideX | xdg_positioner::ConstraintAdjustment::SlideY,
	);
	let surface = compositor.create_surface(q, ());
	let xdg = shell.get_xdg_surface(&surface, q, ());
	let popup = xdg.get_popup(None, &positioner, q, ());
	bar.get_popup(&popup);
	popup.grab(&seat, serial);
	state.popup.geometry = None;
	state.configured = false;
	surface.commit();
	while !state.configured {
		queue.blocking_dispatch(state)?;
	}
	let (x, y, w, h) = state.popup.geometry.ok_or("missing popup configure")?;
	eprintln!("POPUP_CONFIGURE {x} {y} {w} {h}");
	assert_eq!((x, y, w, h), (568, 36, width, height));
	let mut file = File::from(rustix::fs::memfd_create(
		"popup",
		rustix::fs::MemfdFlags::CLOEXEC,
	)?);
	use std::io::Write;
	file.write_all(
		&0xffa05010u32
			.to_ne_bytes()
			.repeat((width * height) as usize),
	)?;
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
	eprintln!("POPUP_FRAME_DONE");
	Ok((surface, popup, xdg))
}

use wayland_protocols::wp::relative_pointer::zv1::client::{
	zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1 as RelativeManager,
	zwp_relative_pointer_v1::{self as relative, ZwpRelativePointerV1},
};
delegate_noop!(State: ignore RelativeManager);
impl Dispatch<ZwpRelativePointerV1, ()> for State {
	fn event(
		_: &mut Self,
		_: &ZwpRelativePointerV1,
		event: relative::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let relative::Event::RelativeMotion {
			utime_hi,
			utime_lo,
			dx,
			dy,
			dx_unaccel,
			dy_unaccel,
		} = event
		{
			let time = (u64::from(utime_hi) << 32) | u64::from(utime_lo);
			eprintln!("RELATIVE {time} {dx} {dy} {dx_unaccel} {dy_unaccel}");
		}
	}
}

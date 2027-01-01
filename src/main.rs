mod clipboard;
mod color;
mod constraints;
mod damage;
mod devices;
mod direct;
mod floating;
mod gamescope;
mod headless;
mod idle;
mod image_capture;
mod ipc;
mod keyboard;
mod kms;
mod layers;
mod lock;
mod material;
mod output_management;
mod output_power;
mod outputs;
mod pointer_image;
mod preferences;
mod relay;
mod renderer;
mod scale;
mod scanout;
mod screencopy;
mod scroll;
mod server;
mod shortcuts;
mod swipe;
mod tiling;
mod windows;
mod workspace;
mod xwayland;
use rustix::event::{PollFd, PollFlags, poll};
use std::{
	sync::Arc,
	time::{Duration, Instant},
};
use winit::{
	application::ApplicationHandler,
	event::WindowEvent,
	event_loop::{ActiveEventLoop, EventLoop},
	platform::pump_events::{EventLoopExtPumpEvents, PumpStatus},
	window::{Window, WindowId},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
struct Desktop {
	app: server::App,
	gpu: Option<renderer::Gpu>,
	start: Instant,
	error: Option<Box<dyn std::error::Error>>,
}
impl ApplicationHandler for Desktop {
	fn resumed(&mut self, el: &ActiveEventLoop) {
		if self.gpu.is_some() {
			return;
		}
		let init = || -> Result<_> {
			let win = Arc::new(
				el.create_window(
					Window::default_attributes()
						.with_title("rcomp")
						.with_inner_size(winit::dpi::PhysicalSize::new(800, 600)),
				)?,
			);
			renderer::Gpu::new(win)
		};
		match init() {
			Ok(g) => {
				self.app.resize(g.config.width, g.config.height);
				match relay::Relay::new(g.window.clone()) {
					Ok(r) => {
						self.app.dmabuf.create_global::<server::App>(
							&self.app.dh,
							r.formats().iter().copied(),
						);
						self.app.relay = Some(r);
					}
					Err(e) => eprintln!("DMA-BUF relay unavailable: {e}"),
				}
				self.gpu = Some(g)
			}
			Err(e) => {
				self.error = Some(e);
				el.exit()
			}
		}
	}
	fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
		let Some(g) = &mut self.gpu else { return };
		let time = self.start.elapsed().as_millis() as u32;
		match event {
			WindowEvent::CloseRequested => el.exit(),
			WindowEvent::Resized(s) if s.width > 0 && s.height > 0 => {
				g.resize(s.width, s.height);
				self.app.resize(s.width, s.height);
				g.window.request_redraw();
			}
			WindowEvent::RedrawRequested => match g.draw(self.app.scenes[0].frame.as_ref()) {
				Ok(true) => self.app.done(time),
				Ok(false) => g.window.request_redraw(),
				Err(e) => {
					self.error = Some(e);
					el.exit()
				}
			},
			_ => self.app.input(&event, time),
		}
	}
}
fn main() -> Result<()> {
	let mut args = std::env::args_os().skip(1);
	if let Some(option) = args.next() {
		if option == "--reload-color" && args.len() == 2 {
			let mut next = || {
				args.next()
					.and_then(|s| s.into_string().ok())
					.ok_or("invalid shell request")
			};
			let generation = next()?;
			return ipc::action::send(
				generation,
				ipc::action::Command::ReloadColor,
				next()?.parse()?,
			);
		}
		if (option == "--set-color-mode" || option == "--set-night-light") && args.len() == 4 {
			let mut next = || {
				args.next()
					.and_then(|s| s.into_string().ok())
					.ok_or("invalid shell request")
			};
			let generation = next()?;
			let connector = next()?;
			let value = next()?;
			let command = if option == "--set-color-mode" {
				let mode = match value.as_str() {
					"default" => color::ColorMode::Default,
					"sdr-native" => color::ColorMode::SdrNative,
					"bt2100-pq" => color::ColorMode::Bt2100Pq,
					"bt2100-hlg" => color::ColorMode::Bt2100Hlg,
					"custom" => color::ColorMode::Custom,
					_ => {
						return Err(
							"expected default, sdr-native, bt2100-pq, bt2100-hlg or custom".into(),
						);
					}
				};
				ipc::action::Command::SetColor {
					connector,
					mode: Some(mode),
					sdr_white_nits: None,
					peak_nits: None,
					tone_map: None,
					night_light_kelvin: None,
					auto_hdr_enabled: None,
					use_edid_defaults: None,
				}
			} else {
				ipc::action::Command::SetColor {
					connector,
					mode: None,
					sdr_white_nits: None,
					peak_nits: None,
					tone_map: None,
					night_light_kelvin: Some(value.parse()?),
					auto_hdr_enabled: None,
					use_edid_defaults: None,
				}
			};
			return ipc::action::send(generation, command, next()?.parse()?);
		}
		if (option == "--drop-window" && args.len() == 4)
			|| (args.len() == 2 && option == "--cursor-position")
			|| (args.len() == 3
				&& matches!(
					option.to_str(),
					Some(
						"--focus-workspace"
							| "--focus-window" | "--close-window"
							| "--keyboard-layout" | "--logout"
					)
				)) {
			let mut next = || {
				args.next()
					.and_then(|s| s.into_string().ok())
					.ok_or("invalid shell request")
			};
			let generation = next()?;
			let command = if option == "--drop-window" {
				ipc::action::Command::DropWindow {
					serial: next()?.parse()?,
					workspace: workspace::Id::from_raw(next()?.parse()?),
				}
			} else if option == "--cursor-position" {
				ipc::action::Command::CursorPosition
			} else {
				ipc::action::parse(option.to_str().ok_or("invalid option")?, next()?)?
			};
			return ipc::action::send(generation, command, next()?.parse()?);
		}
		if (option == "--snapshot" || option == "--watch") && args.len() == 0 {
			return ipc::read(option == "--watch");
		}
		if option == "--headless" {
			let rest: Vec<_> = args.collect();
			return headless::run(headless::parse_headless(&rest)?);
		}
		if option == "--drm"
			&& let Some(path) = args.next()
		{
			let mut inputs = Vec::new();
			let mut rshell = false;
			while let Some(flag) = args.next() {
				if flag == "--rshell" && !rshell {
					rshell = true;
					continue;
				}
				if flag != "--input" {
					return Err("expected --input DEVICE or one --rshell flag".into());
				}
				inputs.push(args.next().ok_or("missing input path")?);
			}
			return kms::run(std::path::Path::new(&path), &inputs, rshell);
		}
		return Err(
			"usage: rcomp [--snapshot | --watch | --drop-window GENERATION SERIAL WORKSPACE ACTION | --cursor-position GENERATION ACTION | --logout GENERATION confirm ACTION | --keyboard-layout GENERATION es|us|next ACTION | (--focus-workspace | --focus-window | --close-window) GENERATION ID ACTION | --headless [--socket NAME] [--width W] [--height H] [--fake-seat] | --drm DEVICE|auto [--rshell] [--input DEVICE]...]"
				.into(),
		);
	}
	let mut events = EventLoop::new()?;
	let (mut display, app, listener) = server::init(false)?;
	let mut desktop = Desktop {
		app,
		gpu: None,
		start: Instant::now(),
		error: None,
	};
	println!(
		"WAYLAND_DISPLAY={}",
		listener
			.socket_name()
			.ok_or("missing socket")?
			.to_string_lossy()
	);
	loop {
		if let PumpStatus::Exit(_) = events.pump_app_events(Some(Duration::ZERO), &mut desktop) {
			return desktop.error.map_or(Ok(()), Err);
		}
		while let Some(stream) = listener.accept()? {
			desktop.app.connect_client(stream)?;
		}
		display.dispatch_clients(&mut desktop.app)?;
		crate::color::protocol::flush_pending_info(&mut desktop.app.pending_color_info);
		if let Some(r) = &mut desktop.app.relay
			&& r.pump()?
		{
			desktop.app.done(desktop.start.elapsed().as_millis() as u32)
		}
		display.flush_clients()?;
		if desktop.app.scenes[0].dirty
			&& let Some(g) = &desktop.gpu
		{
			desktop.app.scenes[0].dirty = false;
			g.window.request_redraw();
			continue;
		}
		// Mesa and winit share the host display with the relay. A concurrent
		// reader can drain the socket after we dispatch pending events. Register
		// before sleeping so a queued callback cannot lose its wakeup.
		let _read_guard = if let Some(relay) = &desktop.app.relay {
			let Some(guard) = relay.prepare_read() else {
				continue;
			};
			Some(guard)
		} else {
			None
		};
		let mut fds = [
			PollFd::new(&events, PollFlags::IN),
			PollFd::new(&listener, PollFlags::IN),
			PollFd::new(&display, PollFlags::IN),
		];
		if let Err(e) = poll(&mut fds, None)
			&& e != rustix::io::Errno::INTR
		{
			return Err(e.into());
		}
	}
}

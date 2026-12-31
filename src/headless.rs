//! Headless backend: a virtual output and a fake seat, no DRM/KMS/libinput.
//!
//! Reuses `server::init` (standalone mode) so clients get the same globals
//! as the KMS backend: wl_seat (keyboard + pointer), wl_output,
//! meniscus_material_manager_v1 (added in `run`), and layer-shell.

use crate::{Result, server};
use rustix::event::{PollFd, PollFlags, poll};
use std::{
	sync::atomic::{AtomicBool, Ordering},
	time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadlessConfig {
	pub socket: Option<String>,
	pub width: u32,
	pub height: u32,
	pub fake_seat: bool,
}

impl Default for HeadlessConfig {
	fn default() -> Self {
		Self {
			socket: None,
			width: 1280,
			height: 720,
			// Headless mode always advertises a wl_seat; --fake-seat is explicit.
			fake_seat: true,
		}
	}
}

fn parse_dimension(value: &str, name: &str) -> Result<u32> {
	let parsed: u32 = value.parse().map_err(|_| {
		Box::<dyn std::error::Error>::from(format!("{name} must be a positive integer"))
	})?;
	if !(1..=8192).contains(&parsed) {
		return Err(Box::<dyn std::error::Error>::from(format!(
			"{name} must be between 1 and 8192"
		)));
	}
	Ok(parsed)
}

/// Parse the arguments after `--headless`. Unknown flags are rejected.
pub fn parse_headless(args: &[std::ffi::OsString]) -> Result<HeadlessConfig> {
	let mut config = HeadlessConfig::default();
	let mut i = 0;
	while i < args.len() {
		let flag = args[i].to_str().ok_or("invalid headless argument")?;
		let (key, inline) = match flag.split_once('=') {
			Some((k, v)) => (k, Some(v)),
			None => (flag, None),
		};
		let take_value = |i: &mut usize, inline: Option<&str>| -> Result<String> {
			if let Some(v) = inline {
				return Ok(v.to_owned());
			}
			*i += 1;
			args.get(*i)
				.and_then(|a| a.to_str())
				.map(str::to_owned)
				.ok_or_else(|| {
					Box::<dyn std::error::Error>::from(format!("missing value for {key}"))
				})
		};
		match key {
			"--fake-seat" => {
				if inline.is_some() {
					return Err("--fake-seat takes no value".into());
				}
				config.fake_seat = true;
			}
			"--socket" => config.socket = Some(take_value(&mut i, inline)?),
			"--width" => config.width = parse_dimension(&take_value(&mut i, inline)?, "--width")?,
			"--height" => {
				config.height = parse_dimension(&take_value(&mut i, inline)?, "--height")?
			}
			_ => {
				return Err(Box::<dyn std::error::Error>::from(format!(
					"unknown headless option: {key}"
				)));
			}
		}
		i += 1;
	}
	Ok(config)
}

fn resolve_socket(config: &HeadlessConfig) -> String {
	if let Some(name) = &config.socket {
		return name.clone();
	}
	if let Ok(name) = std::env::var("WAYLAND_DISPLAY")
		&& !name.is_empty()
	{
		return name;
	}
	format!("wl-rcomp-{}", std::process::id())
}

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_signum: LibcSig) {
	SHUTDOWN.store(true, Ordering::SeqCst);
}

type LibcSig = std::os::raw::c_int;

unsafe extern "C" {
	fn signal(signum: LibcSig, handler: extern "C" fn(LibcSig)) -> extern "C" fn(LibcSig);
}

fn install_signal_handlers() {
	// SIGINT = 2, SIGTERM = 15 (POSIX). Handler only sets a flag.
	unsafe {
		signal(2, on_signal);
		signal(15, on_signal);
	}
}

pub fn run(config: HeadlessConfig) -> Result<()> {
	let socket = resolve_socket(&config);
	let (mut display, mut app, listener) = server::init_with(true, Some(socket.clone().into()))?;
	// Standalone init already created the wl_seat and added keyboard+pointer.
	// Advertise the material manager like the KMS backend.
	crate::material::init(&app.dh);
	app.resize(config.width, config.height);
	let mut xwayland = if std::env::var_os("RCOMP_NO_XWAYLAND").is_some_and(|v| v == "1") {
		None
	} else {
		let dh = app.dh.clone();
		match crate::xwayland::Runtime::start(&dh, &mut app) {
			Ok(rt) => Some(rt),
			Err(error) => {
				eprintln!("XWayland unavailable: {error}");
				None
			}
		}
	};
	install_signal_handlers();
	eprintln!(
		"headless {}x{} socket={socket} fake_seat={}",
		config.width, config.height, config.fake_seat
	);
	println!("WAYLAND_DISPLAY={socket}");
	let start = Instant::now();
	let mut next_frame = Instant::now();
	loop {
		if SHUTDOWN.load(Ordering::SeqCst) {
			eprintln!("headless shutdown requested");
			break;
		}
		while let Some(stream) = listener.accept()? {
			app.connect_client(stream)?;
		}
		display.dispatch_clients(&mut app)?;
		if let Some(rt) = xwayland.as_mut()
			&& let Err(error) = rt.dispatch(&mut app)
		{
			eprintln!("XWayland dispatch failed: {error}");
			app.xwayland.clear_runtime();
			app.shortcuts.set_x11_display(None);
			xwayland = None;
		}
		crate::color::protocol::flush_pending_info(&mut app.pending_color_info);
		let now = Instant::now();
		if now >= next_frame {
			app.done(start.elapsed().as_millis() as u32);
			next_frame = now + Duration::from_millis(16);
		}
		display.flush_clients()?;
		if app.logout_requested {
			break;
		}
		let timeout = next_frame.saturating_duration_since(Instant::now());
		let mut fds = [
			PollFd::new(&listener, PollFlags::IN),
			PollFd::new(&display, PollFlags::IN),
			xwayland.as_ref().map_or_else(
				|| PollFd::new(&listener, PollFlags::empty()),
				|rt| PollFd::new(rt, PollFlags::IN),
			),
		];
		let timeout = rustix::event::Timespec {
			tv_sec: timeout.as_secs() as i64,
			tv_nsec: timeout.subsec_nanos().into(),
		};
		if let Err(e) = poll(&mut fds, Some(&timeout))
			&& e != rustix::io::Errno::INTR
		{
			return Err(e.into());
		}
	}
	Ok(())
}

#[test]
fn test_headless_parse_defaults() {
	let Ok(config) = parse_headless(&[]) else {
		panic!("defaults should parse");
	};
	assert_eq!(config.width, 1280);
	assert_eq!(config.height, 720);
	assert_eq!(config.socket, None);
	assert!(config.fake_seat);
}

#[test]
fn test_headless_parse_all_flags() {
	let args: Vec<std::ffi::OsString> = [
		"--socket",
		"wl-test",
		"--width",
		"1024",
		"--height",
		"768",
		"--fake-seat",
	]
	.iter()
	.map(Into::into)
	.collect();
	let Ok(config) = parse_headless(&args) else {
		panic!("all flags should parse");
	};
	assert_eq!(config.socket.as_deref(), Some("wl-test"));
	assert_eq!((config.width, config.height), (1024, 768));
	assert!(config.fake_seat);
}

#[test]
fn test_headless_parse_equals_form_and_rejects_bad() {
	let Ok(config) = parse_headless(&["--width=800".into(), "--height=600".into()]) else {
		panic!("equals form should parse");
	};
	assert_eq!((config.width, config.height), (800, 600));
	assert!(parse_headless(&["--bogus".into()]).is_err());
	assert!(parse_headless(&["--width".into()]).is_err());
	assert!(parse_headless(&["--width".into(), "0".into()]).is_err());
	assert!(parse_headless(&["--height".into(), "9000".into()]).is_err());
	assert!(parse_headless(&["--fake-seat=true".into()]).is_err());
}

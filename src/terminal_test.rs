//! Exercise the real client and PTY on a private Wayland socket.
use super::init;
use std::{
	fs,
	path::PathBuf,
	process::{Child, Command},
	thread,
	time::{Duration, Instant},
};
type Result<T> = core::result::Result<T, Box<dyn std::error::Error>>;

struct Terminal(Child);
impl Drop for Terminal {
	fn drop(&mut self) {
		let _ = self.0.kill();
		let _ = self.0.wait();
	}
}

#[test]
#[ignore = "run scripts/test-terminal with the sibling rterm binary"]
fn test_server_terminal_keyboard_resize_close() -> Result<()> {
	let root =
		PathBuf::from(std::env::var_os("RCOMP_TEST_HOME").ok_or("use scripts/test-terminal")?);
	let (mut display, mut app, listener) = init(false)?;
	app.resize(800, 600);
	const PROBE: &str = r#"
stty size > "$HOME/before"
IFS= read -r line
echo "$line" > "$HOME/input"
IFS= read -r line
stty size > "$HOME/after"
IFS= read -r line
echo "$line" > "$HOME/pasted"
IFS= read -r line
"#;
	let client = std::env::var_os("RCOMP_TEST_CLIENT").ok_or("missing terminal")?;
	let mut child = Terminal(
		Command::new(client)
			.env(
				"WAYLAND_DISPLAY",
				listener.socket_name().ok_or("missing socket")?,
			)
			.env("WAYLAND_DEBUG", "client")
			.stderr(fs::File::create(root.join("wire"))?)
			.env("HOME", &root)
			.env("XDG_CONFIG_HOME", &root)
			.env("XDG_CACHE_HOME", &root)
			.env("PATH", root.join("bin"))
			.env_remove("WAYLAND_SOCKET")
			.env_remove("DISPLAY")
			.env_remove("DBUS_SESSION_BUS_ADDRESS")
			.args(["-e", "bash", "-c", PROBE])
			.spawn()?,
	);
	let start = Instant::now();
	let mut step = 0;
	let mut clipboard = None;
	let mut original = None;
	while start.elapsed() < Duration::from_secs(20) {
		while let Some(socket) = listener.accept()? {
			app.connect_client(socket)?;
		}
		display.dispatch_clients(&mut app)?;
		let time = start.elapsed().as_millis() as u32;
		if app.scenes[0].dirty {
			app.scenes[0].dirty = false;
			app.done(time);
		}
		let size = app.scenes[0].frame.as_ref().map(|(w, h, _)| (*w, *h));
		match step {
			0 if size == Some((800, 600)) && root.join("before").exists() => {
				for code in [30, 48, 46, 39] {
					app.key(code, true, time);
					app.key(code, false, time);
				}
				// The same physical key produces ñ on Spanish and ; on US.
				for us_first in [true, false] {
					app.device_key(39, true, time, us_first);
					app.device_key(39, false, time, us_first);
				}
				app.key(125, true, time);
				app.key(37, true, time);
				app.key(125, false, time);
				app.key(37, false, time);
				for us_first in [false, true] {
					app.device_key(39, true, time, us_first);
					app.device_key(39, false, time, us_first);
				}
				use crate::keyboard::Selection;
				// The last key came from the US-first keyboard, now using Spanish.
				for (choice, external) in [
					(Selection::Us, true),
					(Selection::Us, true),
					(Selection::Next, true),
					(Selection::Es, false),
				] {
					assert!(app.select_layout(choice));
					app.device_key(39, true, time, external);
					app.device_key(39, false, time, external);
				}
				app.key(28, true, time);
				app.key(28, false, time);
				step = 1;
			}
			1 if root.join("input").metadata().is_ok_and(|m| m.len() > 0) => {
				assert_eq!(fs::read_to_string(root.join("input"))?, "abcñ;ñ;ñ;;ñ;\n");
				app.resize(1024, 768);
				step = 2;
			}
			2 if size == Some((1024, 768)) => {
				app.key(28, true, time);
				app.key(28, false, time);
				step = 3;
			}
			3 if root.join("after").metadata().is_ok_and(|m| m.len() > 0) => {
				let dimensions = |name: &str| -> Result<Vec<u32>> {
					Ok(fs::read_to_string(root.join(name))?
						.split_whitespace()
						.map(str::parse)
						.collect::<core::result::Result<_, _>>()?)
				};
				let before = dimensions("before")?;
				let after = dimensions("after")?;
				assert_eq!(before.len(), 2);
				assert_eq!(after.len(), 2);
				assert!(
					after[0] > before[0] && after[1] > before[1],
					"{before:?} -> {after:?}"
				);
				check_pointer(&mut app, time)?;
				original = app.scenes[0].mapped.clone();
				clipboard = Some(Terminal(
					Command::new("wl-copy")
						.env(
							"WAYLAND_DISPLAY",
							listener.socket_name().ok_or("missing socket")?,
						)
						.env_remove("WAYLAND_SOCKET")
						.env_remove("DISPLAY")
						.env("WAYLAND_DEBUG", "client")
						.stderr(fs::File::create(root.join("copy-wire"))?)
						.args(["--foreground", "--type", "text/plain", "paste-ñ"])
						.spawn()?,
				));
				step = 4;
			}
			4 if fs::read_to_string(root.join("copy-wire"))?.contains(".set_selection(")
				&& app.scenes[0].mapped == original
				&& app.parked.is_empty()
				&& fs::read_to_string(root.join("wire"))?.contains(".offer(\"text/plain") =>
			{
				assert_eq!(
					app.seat
						.get_keyboard()
						.ok_or("missing keyboard")?
						.current_focus(),
					original
				);
				for code in [29, 42, 47] {
					app.key(code, true, time);
				}
				for code in [47, 42, 29] {
					app.key(code, false, time);
				}
				step = 5;
			}
			5 if fs::read_to_string(root.join("copy-wire"))?.contains(".send(") => {
				app.key(28, true, time);
				app.key(28, false, time);
				step = 6;
			}
			6 if root.join("pasted").metadata().is_ok_and(|m| m.len() > 0) => {
				assert_eq!(fs::read_to_string(root.join("pasted"))?, "paste-ñ\n");
				drop(clipboard.take());
				app.xdg_shell_state
					.toplevel_surfaces()
					.first()
					.ok_or("missing terminal")?
					.send_close();
				step = 7;
			}
			_ => {}
		}
		display.flush_clients()?;
		if let Some(status) = child.0.try_wait()? {
			assert_eq!(step, 7, "unexpected exit {status}");
			assert!(status.success(), "{status}");
			let trace = fs::read_to_string(root.join("wire"))?;
			for event in [".enter(", ".button(", ".axis(", ".axis_stop(", ".leave("] {
				assert!(
					trace
						.lines()
						.any(|line| line.contains("wl_pointer") && line.contains(event)),
					"missing wl_pointer{event}"
				);
			}
			return Ok(());
		}
		thread::sleep(Duration::from_millis(5));
	}
	Err(format!("terminal timed out at step {step}").into())
}

fn check_pointer(app: &mut super::App, time: u32) -> Result<()> {
	use winit::{
		dpi::PhysicalPosition,
		event::{DeviceId, ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent},
	};
	let device_id = DeviceId::dummy();
	let pointer = app.seat.get_pointer().ok_or("missing pointer")?;
	app.input(
		&WindowEvent::CursorMoved {
			device_id,
			position: PhysicalPosition::new(350., 250.),
		},
		time,
	);
	assert_eq!(pointer.current_focus(), app.scenes[0].mapped);
	for state in [ElementState::Pressed, ElementState::Released] {
		app.input(
			&WindowEvent::MouseInput {
				device_id,
				state,
				button: MouseButton::Left,
			},
			time,
		);
	}
	for (delta, phase) in [
		(MouseScrollDelta::LineDelta(0., -1.), TouchPhase::Moved),
		(
			MouseScrollDelta::PixelDelta(PhysicalPosition::new(2.5, 0.)),
			TouchPhase::Started,
		),
		(
			MouseScrollDelta::PixelDelta(PhysicalPosition::new(0., 0.)),
			TouchPhase::Ended,
		),
	] {
		app.input(
			&WindowEvent::MouseWheel {
				device_id,
				delta,
				phase,
			},
			time,
		);
	}
	app.input(&WindowEvent::CursorLeft { device_id }, time);
	assert!(pointer.current_focus().is_none());
	Ok(())
}

#[test]
#[ignore = "run scripts/test-terminal with the sibling rterm binary"]
fn test_server_shortcuts_launch_fullscreen_close() -> Result<()> {
	let root =
		PathBuf::from(std::env::var_os("RCOMP_TEST_HOME").ok_or("use scripts/test-terminal")?);
	if std::env::var_os("RCOMP_TERMINAL").as_deref() != Some(root.join("launch").as_os_str()) {
		return Err("missing terminal fixture".into());
	}
	let (mut display, mut app, listener) = init(false)?;
	app.resize(800, 600);
	let chord = |app: &mut super::App, key, time| {
		app.key(125, true, time);
		app.key(key, true, time);
		app.key(125, false, time);
		app.key(key, false, time);
	};
	chord(&mut app, 28, 0);
	let start = Instant::now();
	let mut step = 0;
	while start.elapsed() < Duration::from_secs(20) {
		while let Some(socket) = listener.accept()? {
			app.connect_client(socket)?;
		}
		display.dispatch_clients(&mut app)?;
		let time = start.elapsed().as_millis() as u32;
		if app.scenes[0].dirty {
			app.scenes[0].dirty = false;
			app.done(time);
		}
		if let Some(top) = app.xdg_shell_state.toplevel_surfaces().first() {
			let fullscreen = top
				.current_state()
				.states
				.contains(super::xdg_toplevel::State::Fullscreen);
			match step {
				0 if app.scenes[0].mapped.is_some() => {
					chord(&mut app, 33, time);
					step = 1;
				}
				1 if fullscreen => {
					chord(&mut app, 33, time);
					step = 2;
				}
				2 if !fullscreen => {
					chord(&mut app, 16, time);
					step = 3;
				}
				_ => {}
			}
		}
		display.flush_clients()?;
		if root.join("closed").exists() {
			assert_eq!(step, 3);
			let trace = fs::read_to_string(root.join("launched-wire"))?;
			assert!(
				trace
					.lines()
					.any(|l| l.contains("xdg_toplevel") && l.contains(".close("))
			);
			for line in trace
				.lines()
				.filter(|l| l.contains("wl_keyboard") && l.contains(".key("))
			{
				assert!(
					!line.contains(", 16, ") && !line.contains(", 33, "),
					"{line}"
				);
			}
			return Ok(());
		}
		thread::sleep(Duration::from_millis(5));
	}
	Err(format!("shortcut test timed out at step {step}").into())
}

//! Exercise the real client and PTY on a private Wayland socket.
use super::{ClientState, init};
use std::{
	fs,
	path::PathBuf,
	process::{Child, Command},
	sync::Arc,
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
	let (mut display, mut app, listener) = init()?;
	app.resize(800, 600);
	const PROBE: &str = r#"
stty size > "$HOME/before"
IFS= read -r line
echo "$line" > "$HOME/input"
IFS= read -r line
stty size > "$HOME/after"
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
	while start.elapsed() < Duration::from_secs(20) {
		while let Some(socket) = listener.accept()? {
			display
				.handle()
				.insert_client(socket, Arc::new(ClientState::default()))?;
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
				app.key(28, true, time);
				app.key(28, false, time);
				step = 1;
			}
			1 if root.join("input").metadata().is_ok_and(|m| m.len() > 0) => {
				assert_eq!(fs::read_to_string(root.join("input"))?, "abcñ;ñ;ñ\n");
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
				app.xdg_shell_state
					.toplevel_surfaces()
					.first()
					.ok_or("missing terminal")?
					.send_close();
				step = 4;
			}
			_ => {}
		}
		display.flush_clients()?;
		if let Some(status) = child.0.try_wait()? {
			assert_eq!(step, 4, "unexpected exit {status}");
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

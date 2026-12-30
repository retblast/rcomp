//! A command is one newline-delimited JSON object on the snapshot stream.
use crate::{
	Result,
	server::App,
	workspace::{FocusError, Id},
};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
	io::{self, BufRead, BufReader, Read, Write},
	os::unix::net::UnixStream,
	path::Path,
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
	version: u8,
	generation: String,
	action: u64,
	#[serde(flatten)]
	command: Command,
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
	Logout(Logout),
	KeyboardLayout(crate::keyboard::Selection),
	FocusWorkspace(Id),
	DropWindow {
		serial: u64,
		workspace: Id,
	},
	MoveWindow {
		window: String,
		workspace: Id,
	},
	PreviewDragWindow {
		window: String,
		workspace: Id,
		x: f64,
		y: f64,
	},
	ShrinkDragWindow {
		window: String,
	},
	RestoreDragWindow {
		window: String,
	},
	RefreshDragLayout,
	FocusMonitor(String),
	FocusWindow(String),
	CloseWindow(String),
	ToggleShrinkable(String),
	CursorPosition,
	SetColor {
		connector: String,
		#[serde(default)]
		mode: Option<crate::color::ColorMode>,
		#[serde(default)]
		sdr_white_nits: Option<f32>,
		#[serde(
			default,
			deserialize_with = "deserialize_peak_nits",
			skip_serializing_if = "Option::is_none"
		)]
		peak_nits: Option<Option<f32>>,
		#[serde(default)]
		tone_map: Option<crate::color::ToneMapMode>,
		#[serde(default)]
		night_light_kelvin: Option<u32>,
		#[serde(default)]
		auto_hdr_enabled: Option<bool>,
		#[serde(default)]
		use_edid_defaults: Option<bool>,
	},
	SetBrightness {
		connector: String,
		brightness: f32,
	},
	ReloadColor,
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Logout {
	Confirm,
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
struct CursorPosition {
	x: f64,
	y: f64,
}

#[derive(Deserialize, Serialize)]
struct Reply {
	version: u8,
	generation: String,
	action: u64,
	result: Status,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	cursor: Option<CursorPosition>,
}
#[derive(Deserialize, Serialize, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
enum Status {
	Applied,
	UnsupportedVersion,
	StaleSession,
	Inactive,
	UnknownWorkspace,
	UnknownWindow,
	Unavailable,
}

// A missing field leaves the override alone. An explicit null clears it.
fn deserialize_peak_nits<'de, D: Deserializer<'de>>(
	deserializer: D,
) -> std::result::Result<Option<Option<f32>>, D::Error> {
	Option::<f32>::deserialize(deserializer).map(Some)
}

fn persist_color(
	path: &Path,
	connector: &str,
	color: &crate::color::SceneColor,
	update: impl FnOnce(&mut crate::color::MonitorColorConfig),
) -> io::Result<crate::color::MonitorColorConfig> {
	let mut store = crate::color::ColorConfigStore::load(path)?;
	let mut cfg = store
		.monitors
		.remove(connector)
		.unwrap_or_else(|| color.to_config(connector.to_owned()));
	update(&mut cfg);
	for warning in cfg.validate_and_clamp() {
		eprintln!("Color config {connector}: {warning}");
	}
	store.monitors.insert(connector.to_owned(), cfg.clone());
	store.save(path)?;
	Ok(cfg)
}

impl Request {
	fn apply(&self, generation: &str, active: bool, app: &mut App) -> Status {
		if self.version != 1 {
			return Status::UnsupportedVersion;
		}
		if self.generation != generation {
			return Status::StaleSession;
		}
		if !active || app.logout_requested {
			return Status::Inactive;
		}
		match &self.command {
			Command::KeyboardLayout(layout) => {
				if app.select_layout(*layout) {
					Status::Applied
				} else {
					Status::Unavailable
				}
			}
			Command::SetBrightness {
				connector,
				brightness,
			} => {
				let Some(scene) = app
					.scenes
					.iter_mut()
					.find(|s| s.output.name() == *connector)
				else {
					return Status::Unavailable;
				};
				if !brightness.is_finite() {
					return Status::Unavailable;
				}
				scene.color.output.brightness =
					crate::color::state::OrderedF32::new(brightness.clamp(0.05, 1.0));
				scene.color.needs_apply = true;
				scene.invalidate();
				Status::Applied
			}
			Command::ReloadColor => {
				let path = crate::color::ColorConfigStore::default_path();
				let Ok(store) = crate::color::ColorConfigStore::load(&path) else {
					return Status::Unavailable;
				};
				for scene in &mut app.scenes {
					let name = scene.output.name();
					if let Some(mut cfg) = store.monitors.get(&name).cloned() {
						for warning in cfg.validate_and_clamp() {
							eprintln!("Color config {name}: {warning}");
						}
						scene.color.apply_config(cfg);
						scene.color.needs_apply = true;
						scene.invalidate();
					}
				}
				Status::Applied
			}
			Command::SetColor {
				connector,
				mode,
				sdr_white_nits,
				peak_nits,
				tone_map,
				night_light_kelvin,
				auto_hdr_enabled,
				use_edid_defaults,
			} => {
				let Some(scene) = app
					.scenes
					.iter_mut()
					.find(|s| s.output.name() == *connector)
				else {
					return Status::Unavailable;
				};
				let path = crate::color::ColorConfigStore::default_path();
				let cfg = match persist_color(&path, connector, &scene.color, |cfg| {
					if let Some(m) = mode {
						cfg.mode = *m;
					}
					if let Some(w) = sdr_white_nits {
						cfg.sdr_white_in_hdr_nits = *w;
					}
					if let Some(p) = peak_nits {
						cfg.peak_luminance_nits = *p;
					}
					if let Some(t) = tone_map {
						cfg.tone_map = *t;
					}
					if let Some(k) = night_light_kelvin {
						cfg.night_light_kelvin = *k;
					}
					if let Some(e) = auto_hdr_enabled {
						cfg.auto_hdr.enabled = *e;
					}
					if let Some(edid_toggle) = use_edid_defaults {
						cfg.use_edid_defaults = *edid_toggle;
					}
				}) {
					Ok(cfg) => cfg,
					Err(error) => {
						eprintln!("Color config {connector}: {error}");
						return Status::Unavailable;
					}
				};
				scene.color.apply_config(cfg);
				scene.color.needs_apply = true;
				scene.invalidate();
				Status::Applied
			}
			Command::CursorPosition => Status::Applied,
			_ if app.is_locked() => Status::Unavailable,
			Command::Logout(Logout::Confirm) => {
				app.logout_requested = true;
				Status::Applied
			}
			Command::DropWindow { serial, workspace } => {
				if !app.strip.ids().any(|id| id == *workspace) {
					Status::UnknownWorkspace
				} else if app.drop_window(*serial, *workspace) {
					Status::Applied
				} else {
					Status::Unavailable
				}
			}
			Command::MoveWindow { window, workspace } => {
				if !app.strip.ids().any(|id| id == *workspace) {
					Status::UnknownWorkspace
				} else if let Some(surface) = app.windows.find(window) {
					if app.move_surface_to_workspace(surface, *workspace) {
						Status::Applied
					} else {
						Status::Unavailable
					}
				} else {
					Status::UnknownWindow
				}
			}
			Command::PreviewDragWindow {
				window,
				workspace,
				x,
				y,
			} => {
				if !app.strip.ids().any(|id| id == *workspace) {
					Status::UnknownWorkspace
				} else if app.windows.find(window).is_none() {
					Status::UnknownWindow
				} else if app.floating.preview_drag(window, *workspace, *x, *y) {
					Status::Applied
				} else {
					Status::Unavailable
				}
			}
			Command::ShrinkDragWindow { window } => {
				if app.windows.find(window).is_none() {
					Status::UnknownWindow
				} else if app.floating.shrink_drag(window) {
					Status::Applied
				} else {
					Status::Unavailable
				}
			}
			Command::RestoreDragWindow { window } => {
				if app.windows.find(window).is_none() {
					Status::UnknownWindow
				} else if app.floating.restore_drag(window) {
					Status::Applied
				} else {
					Status::Unavailable
				}
			}
			Command::RefreshDragLayout => Status::Applied,
			Command::FocusMonitor(name) => {
				let Some(index) = app.scenes.iter().position(|s| s.output.name() == *name) else {
					return Status::Unavailable;
				};
				app.focus_window(app.scenes[index].front_surface());
				Status::Applied
			}
			Command::FocusWorkspace(id) => match app.focus_workspace(*id) {
				Err(FocusError::Unknown) => Status::UnknownWorkspace,
				Err(FocusError::Unavailable) => Status::Unavailable,
				Ok(()) => Status::Applied,
			},
			Command::FocusWindow(id) | Command::CloseWindow(id) => {
				let Some(surface) = app.windows.find(id) else {
					return Status::UnknownWindow;
				};
				if matches!(self.command, Command::CloseWindow(_)) {
					let Some(top) = app
						.xdg_shell_state
						.toplevel_surfaces()
						.iter()
						.find(|t| t.wl_surface() == &surface)
					else {
						return Status::UnknownWindow;
					};
					top.send_close();
				} else if !app.activate_window(surface) {
					return Status::Unavailable;
				}
				Status::Applied
			}
			Command::ToggleShrinkable(id) => {
				let Some(surface) = app.windows.find(id) else {
					return Status::UnknownWindow;
				};
				app.windows.toggle_shrinkable(&surface);
				app.configure_windows();
				app.refresh_pointer();
				Status::Applied
			}
		}
	}
}

#[derive(Default)]
pub(super) struct Input(Vec<u8>);
impl Input {
	fn consume(
		&mut self,
		bytes: &[u8],
		mut handle: impl FnMut(Request) -> io::Result<()>,
	) -> io::Result<()> {
		for &byte in bytes {
			if byte == b'\n' {
				let request = serde_json::from_slice(&self.0)?;
				self.0.clear();
				handle(request)?;
			} else if self.0.len() < 1024 {
				self.0.push(byte);
			} else {
				return Err(io::ErrorKind::InvalidData.into());
			}
		}
		Ok(())
	}
	pub(super) fn dispatch(
		&mut self,
		stream: &mut UnixStream,
		generation: &str,
		active: bool,
		app: &mut App,
	) -> io::Result<()> {
		// Bound the work per peer per compositor iteration, including unterminated lines.
		let mut buf = [0; 1024];
		let size = match stream.read(&mut buf) {
			Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
			Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
			result => result?,
		};
		self.consume(&buf[..size], |request| {
			let result = request.apply(generation, active, app);
			let cursor = if result == Status::Applied
				&& matches!(&request.command, Command::CursorPosition)
			{
				let (x, y) = app.pointer_position();
				Some(CursorPosition { x, y })
			} else {
				None
			};
			let reply = Reply {
				version: 1,
				generation: generation.into(),
				action: request.action,
				result,
				cursor,
			};
			let mut line = serde_json::to_vec(&reply)?;
			line.push(b'\n');
			stream.write_all(&line)
		})
	}
}

pub fn parse(option: &str, target: String) -> Result<Command> {
	use crate::keyboard::Selection;
	Ok(match option {
		"--logout" if target == "confirm" => Command::Logout(Logout::Confirm),
		"--logout" => return Err("expected explicit logout confirmation".into()),
		"--focus-window" => Command::FocusWindow(target),
		"--close-window" => Command::CloseWindow(target),
		"--focus-workspace" => Command::FocusWorkspace(Id::from_raw(target.parse()?)),
		"--keyboard-layout" => Command::KeyboardLayout(match target.as_str() {
			"es" => Selection::Es,
			"us" => Selection::Us,
			"next" => Selection::Next,
			_ => return Err("expected es, us or next".into()),
		}),
		_ => return Err("unknown shell request".into()),
	})
}
pub fn send(generation: String, command: Command, action: u64) -> Result<()> {
	let mut socket = super::connect()?;
	let request = Request {
		version: 1,
		generation,
		action,
		command,
	};
	let mut line = serde_json::to_vec(&request)?;
	line.push(b'\n');
	socket.write_all(&line)?;
	for line in BufReader::new(socket).lines() {
		let line = line?;
		if let Ok(reply) = serde_json::from_str::<Reply>(&line)
			&& reply.action == action
		{
			writeln!(io::stdout().lock(), "{line}")?;
			if reply.result == Status::Applied && reply.generation == request.generation {
				return Ok(());
			}
			return Err("shell request rejected".into());
		}
	}
	Err("shell stream closed before reply".into())
}

#[test]
fn test_ipc_logout_requires_explicit_confirmation() -> Result<()> {
	assert_eq!(
		parse("--logout", "confirm".into())?,
		Command::Logout(Logout::Confirm)
	);
	assert!(parse("--logout", "cancel".into()).is_err());
	for value in ["null", "true", "false", "1", r#""cancel""#] {
		let line = format!(r#"{{"version":1,"generation":"a","action":1,"logout":{value}}}"#);
		assert!(serde_json::from_str::<Request>(&line).is_err());
	}
	Ok(())
}

#[test]
fn test_ipc_action_fragmented_and_coalesced_requests() -> io::Result<()> {
	let mut input = Input::default();
	let mut actions = Vec::new();
	let line = b"{\"version\":1,\"generation\":\"a\",\"action\":42,\"focus_workspace\":0}\n";
	input.consume(&line[..13], |_| panic!("partial request"))?;
	input.consume(&[&line[13..], line].concat(), |r| {
		actions.push(r.action);
		Ok(())
	})?;
	assert_eq!(actions, [42, 42]);
	assert!(input.consume(&[b'x'; 1025], |_| Ok(())).is_err());
	Ok(())
}

#[test]
fn test_ipc_action_requires_one_target() {
	for extra in [
		r#","close_window":"x""#,
		r#","unknown":0"#,
		r#","focus_workspace":1"#,
	] {
		let request =
			format!(r#"{{"version":1,"generation":"a","action":7,"focus_window":"x"{extra}}}"#);
		assert!(serde_json::from_str::<Request>(&request).is_err());
	}
}

#[test]
fn test_ipc_drop_requires_serial_and_workspace() -> Result<()> {
	let command = Command::DropWindow {
		serial: 9,
		workspace: Id::from_raw(3),
	};
	let request = Request {
		version: 1,
		generation: "a".into(),
		action: 8,
		command,
	};
	let line = serde_json::to_string(&request)?;
	assert_eq!(
		serde_json::from_str::<Request>(&line)?.command,
		request.command
	);
	for invalid in [
		r#"{"serial":9}"#,
		r#"{"workspace":3}"#,
		r#"{"serial":9,"workspace":3,"extra":true}"#,
	] {
		let line =
			format!(r#"{{"version":1,"generation":"a","action":8,"drop_window":{invalid}}}"#);
		assert!(serde_json::from_str::<Request>(&line).is_err());
	}
	Ok(())
}

#[test]
fn test_ipc_color_commands_round_trip() -> Result<()> {
	let set = Command::SetColor {
		connector: "HDMI-A-1".into(),
		mode: Some(crate::color::ColorMode::Bt2100Pq),
		sdr_white_nits: Some(203.0),
		peak_nits: Some(Some(1000.0)),
		tone_map: Some(crate::color::ToneMapMode::Bt2390),
		night_light_kelvin: Some(4500),
		auto_hdr_enabled: Some(false),
		use_edid_defaults: Some(false),
	};
	let req = Request {
		version: 1,
		generation: "g".into(),
		action: 99,
		command: set,
	};
	let json = serde_json::to_string(&req)?;
	assert_eq!(serde_json::from_str::<Request>(&json)?.command, req.command);
	let reload_json = r#"{"version":1,"generation":"g","action":100,"reload_color":null}"#;
	assert_eq!(
		serde_json::from_str::<Request>(reload_json)?.command,
		Command::ReloadColor
	);
	Ok(())
}

#[test]
fn test_ipc_color_peak_update_states() -> Result<()> {
	for (field, expected) in [
		("", None),
		(r#","peak_nits":null"#, Some(None)),
		(r#","peak_nits":1200"#, Some(Some(1200.0))),
	] {
		let raw = format!(r#"{{"connector":"HDMI-A-1"{field}}}"#);
		let value = serde_json::from_str::<serde_json::Value>(&raw)?;
		let command: Command = serde_json::from_value(serde_json::json!({"set_color": value}))?;
		assert!(matches!(&command, Command::SetColor { peak_nits, .. } if *peak_nits == expected));
		let encoded = serde_json::to_value(command)?;
		assert_eq!(
			encoded["set_color"].get("peak_nits"),
			expected.map(|peak| serde_json::json!(peak)).as_ref()
		);
	}
	Ok(())
}

#[test]
fn test_ipc_color_persistence_preserves_edid_comparison_overrides() -> Result<()> {
	use crate::color::{ColorConfigStore, ColorMode, SceneColor, ToneMapMode};
	let connector = "HDMI-A-1";
	let path = std::env::temp_dir().join(format!("rcomp-ipc-color-{}.json", std::process::id()));
	let mut color = SceneColor::new(connector.into());
	let compared = persist_color(&path, connector, &color, |cfg| {
		cfg.mode = ColorMode::Bt2100Pq;
		cfg.peak_luminance_nits = Some(1300.0);
		cfg.sdr_white_in_hdr_nits = 300.0;
		cfg.night_light_kelvin = 4000;
		cfg.use_edid_defaults = true;
	})?;
	color.apply_config(compared);
	assert_eq!(color.output.peak_luminance_override, None);
	let telemetry = color.telemetry();
	assert!(telemetry.use_edid_defaults);
	assert_eq!(telemetry.sdr_white_in_hdr_nits, 300.0);
	assert_eq!(telemetry.peak_luminance_nits, Some(1300.0));
	assert_eq!(telemetry.night_light_kelvin, 4000);

	// An update during comparison must start with the saved overrides.
	persist_color(&path, connector, &color, |cfg| {
		cfg.tone_map = ToneMapMode::Bt2390;
	})?;
	let restored = persist_color(&path, connector, &color, |cfg| {
		cfg.use_edid_defaults = false;
	})?;
	let output = restored.to_output_state_with_edid(&color.edid);
	assert_eq!(output.peak_luminance_nits.get(), 1300.0);
	assert_eq!(output.sdr_white_in_hdr_nits.get(), 300.0);
	assert_eq!(output.night_light_kelvin, 4000);

	persist_color(&path, connector, &color, |cfg| {
		cfg.peak_luminance_nits = None;
	})?;
	let loaded = ColorConfigStore::load(&path)?;
	assert_eq!(loaded.monitors[connector].peak_luminance_nits, None);

	std::fs::write(&path, b"malformed")?;
	let result = persist_color(&path, connector, &color, |_| {});
	assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidData));
	assert_eq!(std::fs::read(&path)?, b"malformed");
	std::fs::remove_file(path)?;
	Ok(())
}

#[test]
fn test_ipc_move_window_and_focus_monitor_round_trip() -> Result<()> {
	let move_json = r#"{"version":1,"generation":"g","action":101,"move_window":{"window":"win-1","workspace":2}}"#;
	let parsed_move = serde_json::from_str::<Request>(move_json)?;
	let reencoded_move = serde_json::to_string(&parsed_move)?;
	assert_eq!(
		serde_json::from_str::<Request>(&reencoded_move)?.command,
		parsed_move.command
	);
	let focus_req = Request {
		version: 1,
		generation: "g".into(),
		action: 102,
		command: Command::FocusMonitor("HDMI-A-1".into()),
	};
	let focus_json = serde_json::to_string(&focus_req)?;
	assert_eq!(
		serde_json::from_str::<Request>(&focus_json)?.command,
		focus_req.command
	);
	Ok(())
}

#[test]
fn test_ipc_drag_preview_commands_round_trip() -> Result<()> {
	for command in [
		Command::PreviewDragWindow {
			window: "win-1".into(),
			workspace: Id::from_raw(2),
			x: 12.5,
			y: 34.0,
		},
		Command::ShrinkDragWindow {
			window: "win-1".into(),
		},
		Command::RestoreDragWindow {
			window: "win-1".into(),
		},
		Command::RefreshDragLayout,
	] {
		let request = Request {
			version: 1,
			generation: "g".into(),
			action: 110,
			command,
		};
		let json = serde_json::to_string(&request)?;
		assert_eq!(
			serde_json::from_str::<Request>(&json)?.command,
			request.command
		);
	}
	let preview = r#"{"version":1,"generation":"g","action":111,"preview_drag_window":{"window":"win-1","workspace":2,"x":12.5,"y":34.0}}"#;
	assert_eq!(
		serde_json::from_str::<Request>(preview)?.command,
		Command::PreviewDragWindow {
			window: "win-1".into(),
			workspace: Id::from_raw(2),
			x: 12.5,
			y: 34.0,
		}
	);
	let shrink =
		r#"{"version":1,"generation":"g","action":112,"shrink_drag_window":{"window":"win-1"}}"#;
	assert_eq!(
		serde_json::from_str::<Request>(shrink)?.command,
		Command::ShrinkDragWindow {
			window: "win-1".into()
		}
	);
	let restore =
		r#"{"version":1,"generation":"g","action":113,"restore_drag_window":{"window":"win-1"}}"#;
	assert_eq!(
		serde_json::from_str::<Request>(restore)?.command,
		Command::RestoreDragWindow {
			window: "win-1".into()
		}
	);
	let refresh = r#"{"version":1,"generation":"g","action":114,"refresh_drag_layout":null}"#;
	assert_eq!(
		serde_json::from_str::<Request>(refresh)?.command,
		Command::RefreshDragLayout
	);
	for invalid in [
		r#"{"preview_drag_window":{"window":"win-1","workspace":2,"x":1.0}}"#,
		r#"{"preview_drag_window":{"window":"win-1","workspace":2,"x":1.0,"y":2.0,"extra":true}}"#,
		r#"{"shrink_drag_window":{"window":"win-1","extra":true}}"#,
		r#"{"restore_drag_window":{}}"#,
	] {
		let line = format!(r#"{{"version":1,"generation":"g","action":115,{invalid}}}"#);
		assert!(serde_json::from_str::<Request>(&line).is_err());
	}
	Ok(())
}

#[test]
fn test_ipc_action_toggle_shrinkable_round_trip() -> Result<()> {
	let command: Command = serde_json::from_str(r#"{"toggle_shrinkable":"win-1"}"#)?;
	assert_eq!(command, Command::ToggleShrinkable("win-1".into()));

	let request = Request {
		version: 1,
		generation: "g".into(),
		action: 116,
		command: Command::ToggleShrinkable("win-1".into()),
	};
	let json = serde_json::to_string(&request)?;
	assert_eq!(
		serde_json::from_str::<Request>(&json)?.command,
		request.command
	);
	Ok(())
}

#[test]
fn test_ipc_set_brightness_round_trip() -> Result<()> {
	let req = Request {
		version: 1,
		generation: "g".into(),
		action: 103,
		command: Command::SetBrightness {
			connector: "HDMI-A-1".into(),
			brightness: 0.75,
		},
	};
	let json = serde_json::to_string(&req)?;
	assert_eq!(serde_json::from_str::<Request>(&json)?.command, req.command);
	Ok(())
}

#[test]
fn test_ipc_cursor_position_query_and_reply() -> Result<()> {
	let request_json = r#"{"version":1,"generation":"g","action":104,"cursor_position":null}"#;
	let request = serde_json::from_str::<Request>(request_json)?;
	assert_eq!(request.command, Command::CursorPosition);
	let reply = Reply {
		version: 1,
		generation: "g".into(),
		action: 104,
		result: Status::Applied,
		cursor: Some(CursorPosition { x: 12.5, y: 34.0 }),
	};
	let encoded = serde_json::to_value(&reply)?;
	assert_eq!(encoded["cursor"], serde_json::json!({"x": 12.5, "y": 34.0}));
	let parsed: Reply = serde_json::from_value(encoded)?;
	assert_eq!(parsed.cursor, Some(CursorPosition { x: 12.5, y: 34.0 }));
	let plain: Reply =
		serde_json::from_str(r#"{"version":1,"generation":"g","action":1,"result":"applied"}"#)?;
	assert_eq!(plain.cursor, None);
	Ok(())
}

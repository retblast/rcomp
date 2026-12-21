//! A command is one newline-delimited JSON object on the snapshot stream.
use crate::{
	Result,
	server::App,
	workspace::{FocusError, Id},
};
use serde::{Deserialize, Serialize};
use std::{
	io::{self, BufRead, BufReader, Read, Write},
	os::unix::net::UnixStream,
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
	DropWindow { serial: u64, workspace: Id },
	FocusWindow(String),
	CloseWindow(String),
}

#[derive(Deserialize, Serialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Logout {
	Confirm,
}

#[derive(Deserialize, Serialize)]
struct Reply {
	version: u8,
	generation: String,
	action: u64,
	result: Status,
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
			let reply = Reply {
				version: 1,
				generation: generation.into(),
				action: request.action,
				result: request.apply(generation, active, app),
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

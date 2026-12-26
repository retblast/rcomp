//! Standalone shell snapshots and workspace control.
pub mod action;
use crate::{Result, server::App, tiling::Rect, workspace::Id};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde::Serialize;
use smithay::reexports::wayland_server::ListeningSocket;
use std::{
	ffi::{OsStr, OsString},
	io::{BufRead, BufReader, Write},
	os::unix::net::UnixStream,
	path::PathBuf,
};

#[derive(Serialize, PartialEq)]
struct Output {
	name: String,
	focused: bool,
	x: i32,
	y: i32,
	width: i32,
	height: i32,
	scale_120: u32,
	workspace: Id,
	work_area: Rect,
	color: crate::color::ColorTelemetry,
}
#[derive(Serialize, PartialEq)]
struct Workspace {
	#[serde(skip_serializing_if = "Option::is_none")]
	special: Option<&'static str>,
	id: Id,
	number: usize,
	windows: usize,
	floating: bool,
}
#[derive(Serialize, PartialEq)]
struct Window {
	#[serde(flatten)]
	metadata: std::rc::Rc<crate::windows::Metadata>,
	workspace: Id,
	#[serde(skip_serializing_if = "Option::is_none")]
	output: Option<String>,
	focused: bool,
	visible: bool,
}
#[derive(Serialize, PartialEq)]
struct State {
	#[serde(skip_serializing_if = "Option::is_none")]
	workspace_drag: Option<std::rc::Rc<crate::floating::WorkspaceDrag>>,
	keyboard_layout: Option<&'static str>,
	keyboard_layouts: [&'static str; 2],
	windows: Vec<Window>,
	outputs: Vec<Output>,
	workspaces: Vec<Workspace>,
}
impl State {
	fn capture(app: &App, connected: usize) -> Self {
		let focus = app.navigation_output();
		let outputs = app
			.scenes
			.iter()
			.take(connected)
			.enumerate()
			.map(|(i, s)| {
				let origin = s.output.current_location();
				Output {
					name: s.output.name(),
					focused: i == focus,
					x: origin.x,
					y: origin.y,
					width: s.size.0,
					height: s.size.1,
					scale_120: s.scale.0,
					workspace: app.strip.at(i),
					work_area: s.work_area(),
					color: s.color.telemetry(),
				}
			})
			.collect();
		let mut counts = std::collections::HashMap::new();
		let keyboard = app.seat.get_keyboard();
		let keyboard_layout = keyboard.as_ref().and_then(|k| {
			crate::keyboard::CODES
				.get(k.modifier_state().serialized.layout_effective as usize)
				.copied()
		});
		let focused = keyboard.and_then(|k| k.current_focus());
		let mut owners = std::collections::HashMap::new();
		for w in &app.parked {
			owners.insert(&w.surface, (w.workspace, false, None));
		}
		for (i, s) in app.scenes.iter().enumerate() {
			let placement = (app.strip.at(i), i < connected, Some(s.output.name()));
			for surface in s
				.mapped
				.iter()
				.chain(s.tiles.iter().map(|(surface, _)| surface))
			{
				owners.insert(surface, placement.clone());
			}
		}
		let windows = app
			.xdg_shell_state
			.toplevel_surfaces()
			.iter()
			.filter_map(|top| {
				let surface = top.wl_surface();
				let (workspace, visible, output) = owners.get(surface)?.clone();
				let metadata = app.windows.get(surface)?;
				*counts.entry(workspace).or_insert(0) += 1;
				Some(Window {
					metadata,
					workspace,
					output,
					focused: focused.as_ref() == Some(surface),
					visible,
				})
			})
			.collect();
		let workspaces = app
			.strip
			.ids()
			.enumerate()
			.map(|(i, id)| Workspace {
				special: (app.strip.gaming() == Some(id)).then_some("gaming"),
				id,
				number: i + 1,
				windows: counts.get(&id).copied().unwrap_or_default(),
				floating: app.strip.floating.contains(&id),
			})
			.collect();
		Self {
			workspace_drag: app.floating.workspace_drag.clone(),
			keyboard_layout,
			keyboard_layouts: crate::keyboard::CODES,
			windows,
			outputs,
			workspaces,
		}
	}
}

fn name(display: &OsStr) -> OsString {
	let mut name = display.to_owned();
	// The Wayland listener replaces file extensions when it names the lock.
	name.push("-ipc");
	name
}

const MAX_CLIENTS: usize = u32::BITS as usize;
const SOURCES: usize = 7;
const FIRST_CLIENT: usize = SOURCES + 1;

struct Peer {
	stream: UnixStream,
	input: action::Input,
	ready: bool,
}
pub struct Feed {
	listener: ListeningSocket,
	generation: String,
	last: Option<State>,
	clients: Vec<Peer>,
	dirty: bool,
}
impl Feed {
	pub fn bind(display: &OsStr) -> Result<Self> {
		Ok(Self {
			listener: ListeningSocket::bind(name(display))?,
			generation: std::fs::read_to_string("/proc/sys/kernel/random/uuid")?
				.trim()
				.to_owned(),
			last: None,
			clients: Vec::new(),
			dirty: true,
		})
	}
	pub fn mark_dirty(&mut self) {
		self.dirty = true;
	}
	pub fn wait(
		&mut self,
		fds: &[PollFd<'_>; SOURCES],
		timeout: Option<&Timespec>,
	) -> rustix::io::Result<([PollFlags; SOURCES], bool)> {
		// Monitor subscribers with the existing seat poll. Read commands after seat events.
		let count = self.clients.len();
		let mut all: [PollFd<'_>; FIRST_CLIENT + MAX_CLIENTS] =
			std::array::from_fn(|_| PollFd::new(&self.listener, PollFlags::IN));
		all[..SOURCES].clone_from_slice(fds);
		for (slot, client) in all[FIRST_CLIENT..].iter_mut().zip(&self.clients) {
			*slot = PollFd::new(&client.stream, PollFlags::IN);
		}
		poll(&mut all[..FIRST_CLIENT + count], timeout)?;
		let ready = std::array::from_fn(|i| all[i].revents());
		let incoming = all[SOURCES].revents().contains(PollFlags::IN);
		let readable: [bool; MAX_CLIENTS] =
			std::array::from_fn(|i| !all[FIRST_CLIENT + i].revents().is_empty());
		for (peer, ready) in self.clients.iter_mut().zip(readable) {
			peer.ready = ready;
		}
		Ok((ready, incoming))
	}
	pub fn dispatch(&mut self, app: &mut App, active: bool) {
		if self.clients.iter().any(|peer| peer.ready) {
			self.dirty = true;
		}
		self.clients.retain_mut(|peer| {
			!peer.ready
				|| peer
					.input
					.dispatch(&mut peer.stream, &self.generation, active, app)
					.is_ok()
		});
	}
	pub fn publish(&mut self, app: &App, connected: usize, incoming: bool) -> Result<()> {
		if !incoming && self.clients.is_empty() {
			return Ok(());
		}
		let old = self.clients.len();
		if incoming {
			for _ in 0..16 {
				let Some(stream) = self.listener.accept()? else {
					break;
				};
				if self.clients.len() < MAX_CLIENTS && stream.set_nonblocking(true).is_ok() {
					self.clients.push(Peer {
						stream,
						input: Default::default(),
						ready: false,
					});
				}
			}
		}
		if !self.dirty && old == self.clients.len() && self.last.is_some() {
			return Ok(());
		}
		self.dirty = false;
		let state = State::capture(app, connected);
		let changed = self.last.as_ref() != Some(&state);
		if !changed && old == self.clients.len() {
			return Ok(());
		}
		#[derive(Serialize)]
		struct Snapshot<'a> {
			version: u8,
			generation: &'a str,
			#[serde(flatten)]
			state: &'a State,
		}
		let mut line = serde_json::to_vec(&Snapshot {
			version: 1,
			generation: &self.generation,
			state: &state,
		})?;
		line.push(b'\n');
		let mut index = 0;
		self.clients.retain_mut(|peer| {
			let send = changed || index >= old;
			index += 1;
			!send || peer.stream.write_all(&line).is_ok()
		});
		self.last = Some(state);
		Ok(())
	}
}

fn connect() -> Result<UnixStream> {
	let display = std::env::var_os("WAYLAND_DISPLAY").ok_or("missing WAYLAND_DISPLAY")?;
	let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").ok_or("missing XDG_RUNTIME_DIR")?);
	Ok(UnixStream::connect(dir.join(name(&display)))?)
}
pub fn read(watch: bool) -> Result<()> {
	let socket = connect()?;
	let mut lines = BufReader::new(socket).lines();
	loop {
		let line = lines.next().ok_or("snapshot stream closed")??;
		writeln!(std::io::stdout().lock(), "{line}")?;
		if !watch {
			return Ok(());
		}
	}
}

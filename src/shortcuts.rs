//! Match evdev keys before forwarding them to the focused surface.
mod recovery;
use smithay::input::keyboard::ModifiersState;
use std::{
	collections::HashSet,
	ffi::OsString,
	process::{Command, Stdio},
};

#[derive(Debug, PartialEq)]
pub enum Action {
	ToggleFloating,
	Gaming { move_focused: bool },
	Workspace(crate::workspace::Navigation),
	Close,
	Fullscreen,
	Cycle,
	Terminal,
	Run(&'static str, &'static [&'static str]),
}

fn binding(code: u32, mods: ModifiersState, standalone: bool) -> Option<Action> {
	use Action::*;
	if mods.iso_level3_shift || mods.iso_level5_shift {
		return None;
	}
	if mods.ctrl {
		if standalone && mods.alt && !mods.logo && matches!(code, 105 | 106) {
			let delta = if code == 105 { -1 } else { 1 };
			use crate::workspace::Navigation;
			return Some(Workspace(if mods.shift {
				Navigation::Move(delta)
			} else {
				Navigation::Step(delta)
			}));
		}
		return None;
	}
	match (mods.logo, mods.alt, mods.shift, code) {
		(true, false, false, 28) | (false, false, false, 88) => Some(Terminal),
		(true, false, false, 16) => Some(Close),
		(true, false, false, 33) => Some(Fullscreen),
		(false, true, false, 15) if standalone => Some(Cycle),
		_ if !standalone => None,
		(true, false, move_focused, 34) => Some(Gaming { move_focused }),
		(true, false, false, 2..=11) => Some(Workspace(crate::workspace::Navigation::Number(
			code as usize - 1,
		))),
		(true, false, false, 38) => Some(Run("swaylock", &[])),
		(true, false, false, 18) => Some(Run("nautilus", &[])),
		(true, false, true, 57) => Some(ToggleFloating),
		(true, false, false, 57) => Some(Run("rshell", &["launcher"])),
		(false, false, false, 164) => Some(Run("playerctl", &["play-pause"])),
		(false, false, false, 163) => Some(Run("playerctl", &["next"])),
		(false, false, false, 165) => Some(Run("playerctl", &["previous"])),
		(false, false, false, 115) => Some(Run("pamixer", &["-i", "5"])),
		(false, false, false, 114) => Some(Run("pamixer", &["-d", "5"])),
		(false, false, false, 113) => Some(Run("pamixer", &["-t"])),
		(false, false, false, 225) => Some(Run("brightnessctl", &["set", "+5%"])),
		(false, false, false, 224) => Some(Run("brightnessctl", &["set", "5%-"])),
		_ => None,
	}
}

pub struct Shortcuts {
	display: OsString,
	x11_display: Option<OsString>,
	held: HashSet<u32>,
}
impl Shortcuts {
	pub fn new(display: OsString) -> Self {
		Self {
			display,
			x11_display: None,
			held: HashSet::new(),
		}
	}
	pub fn set_x11_display(&mut self, display: Option<OsString>) {
		self.x11_display = display;
	}
	pub fn x11_display(&self) -> Option<&OsString> {
		self.x11_display.as_ref()
	}
	pub fn intercept(
		&mut self,
		code: u32,
		pressed: bool,
		mods: ModifiersState,
		standalone: bool,
	) -> (bool, Option<Action>) {
		if !pressed {
			return (self.held.remove(&code), None);
		}
		if self.held.contains(&code) {
			return (true, None);
		}
		let Some(action) = binding(code, mods, standalone) else {
			return (false, None);
		};
		self.held.insert(code);
		(true, Some(action))
	}

	pub fn launch(&self, program: OsString, args: &[&str]) {
		self.spawn(program, args, false);
	}

	pub fn launch_shell(&self, program: OsString) {
		self.spawn(
			program,
			&[],
			std::env::var_os("RCOMP_RESTART_SHELL").as_deref() == Some(std::ffi::OsStr::new("1")),
		);
	}

	fn spawn(&self, program: OsString, args: &[&str], supervise: bool) {
		let mut command = Command::new(&program);
		command
			.args(args)
			.env("WAYLAND_DISPLAY", &self.display)
			.env("XDG_SESSION_TYPE", "wayland")
			.env("XDG_CURRENT_DESKTOP", "rcomp")
			.env_remove("WAYLAND_SOCKET")
			.env_remove("HYPRLAND_INSTANCE_SIGNATURE")
			.stdin(Stdio::null());
		if let Some(display) = &self.x11_display {
			command.env("DISPLAY", display);
		} else {
			command.env_remove("DISPLAY");
		}
		// Spawn and reap outside the compositor thread. No periodic child polling.
		if let Err(error) = std::thread::Builder::new()
			.name("app-launch".into())
			.spawn(move || {
				if supervise {
					return recovery::supervise(command);
				}
				match command.status() {
					Ok(status) if !status.success() => {
						eprintln!("{program:?} exited with {status}")
					}
					Err(error) => eprintln!("Cannot launch {program:?}: {error}"),
					_ => {}
				}
			}) {
			eprintln!("Cannot start application worker: {error}");
		}
	}
}

#[test]
fn test_shortcuts_suppress_both_edges_and_leave_modified_keys_alone() {
	let mut keys = Shortcuts::new("test".into());
	let logo = ModifiersState {
		logo: true,
		..Default::default()
	};
	assert_eq!(
		keys.intercept(16, true, logo, true),
		(true, Some(Action::Close))
	);
	assert_eq!(keys.intercept(16, true, logo, true), (true, None));
	assert_eq!(
		keys.intercept(16, false, Default::default(), true),
		(true, None)
	);
	assert_eq!(
		binding(
			16,
			ModifiersState {
				shift: true,
				..logo
			},
			true
		),
		None
	);
	assert_eq!(
		binding(88, Default::default(), true),
		Some(Action::Terminal)
	);
	assert_eq!(binding(28, logo, true), Some(Action::Terminal));
	assert_eq!(binding(38, logo, false), None);
	assert_eq!(binding(38, logo, true), Some(Action::Run("swaylock", &[])));
	assert_eq!(binding(115, Default::default(), false), None);
	assert_eq!(
		binding(115, Default::default(), true),
		Some(Action::Run("pamixer", &["-i", "5"]))
	);
}

#[test]
fn test_shortcuts_x11_display_setter() {
	let mut keys = Shortcuts::new("test".into());
	assert_eq!(keys.x11_display, None);
	keys.set_x11_display(Some(":0".into()));
	assert_eq!(keys.x11_display, Some(OsString::from(":0")));
	keys.set_x11_display(None);
	assert_eq!(keys.x11_display, None);
}

#[test]
fn test_shortcuts_workspace_bindings_are_standalone() {
	use crate::workspace::Navigation;
	let mut mods = ModifiersState {
		ctrl: true,
		alt: true,
		..Default::default()
	};
	assert_eq!(binding(106, mods, false), None);
	assert_eq!(
		binding(106, mods, true),
		Some(Action::Workspace(Navigation::Step(1)))
	);
	mods.shift = true;
	assert_eq!(
		binding(105, mods, true),
		Some(Action::Workspace(Navigation::Move(-1)))
	);
	let logo = ModifiersState {
		logo: true,
		..Default::default()
	};
	assert_eq!(
		binding(11, logo, true),
		Some(Action::Workspace(Navigation::Number(10)))
	);
	assert_eq!(binding(2, logo, false), None);
}

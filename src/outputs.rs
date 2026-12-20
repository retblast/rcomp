//! One independently presented surface per output during desktop bring-up.
use crate::{
	scale::Scale,
	server::{App, FrameCallbacks},
};
use smithay::{
	output::{Mode, Output, PhysicalProperties, Subpixel},
	reexports::wayland_server::{
		DisplayHandle, backend::GlobalId, protocol::wl_surface::WlSurface,
	},
};
pub struct Scene {
	pub output: Output,
	global: GlobalId,
	pub scale: Scale,
	pub size: (i32, i32),
	pub mapped: Option<WlSurface>,
	pub direct: Option<std::rc::Rc<crate::direct::Frame>>,
	pub frame: Option<(u32, u32, Vec<u8>)>,
	pub dirty: bool,
}
impl Scene {
	pub fn new(dh: &DisplayHandle, name: &str) -> Self {
		let output = Output::new(
			name.into(),
			PhysicalProperties {
				size: (0, 0).into(),
				subpixel: Subpixel::Unknown,
				make: "rcomp".into(),
				model: name.into(),
			},
		);
		let global = output.create_global::<App>(dh);
		Self {
			output,
			global,
			scale: Scale::ONE,
			size: (800, 600),
			mapped: None,
			direct: None,
			frame: None,
			dirty: false,
		}
	}
	pub fn configure(&mut self, mode: Mode, scale: Scale, x: i32) {
		self.scale = scale;
		self.size = (
			scale.logical(mode.size.w as u32),
			scale.logical(mode.size.h as u32),
		);
		let old = self.output.current_mode();
		self.output.change_current_state(
			Some(mode),
			None,
			Some(smithay::output::Scale::Fractional(scale.factor())),
			Some((x, 0).into()),
		);
		self.output.set_preferred(mode);
		if let Some(old) = old
			&& old != mode
		{
			self.output.delete_mode(old);
		}
		if let Some(surface) = &self.mapped {
			scale.notify(surface);
		}
		self.dirty = true;
	}
	pub fn callbacks(&self) -> FrameCallbacks {
		let mut callbacks = FrameCallbacks::default();
		if let Some(surface) = &self.mapped {
			callbacks.collect(surface);
		}
		callbacks
	}
}
impl App {
	pub fn scene_index(&self, surface: &WlSurface) -> usize {
		self.scenes
			.iter()
			.position(|s| s.mapped.as_ref() == Some(surface))
			.or_else(|| self.scenes.iter().position(|s| s.mapped.is_none()))
			.unwrap_or(0)
	}
	pub fn at_x(&self, x: f64) -> &Scene {
		self.scenes
			.iter()
			.rev()
			.find(|s| x >= f64::from(s.output.current_location().x))
			.unwrap_or(&self.scenes[0])
	}
	pub fn output_size(&self) -> (u32, u32) {
		(
			self.scenes.iter().map(|s| s.size.0 as u32).sum(),
			self.scenes
				.iter()
				.map(|s| s.size.1 as u32)
				.max()
				.unwrap_or(1),
		)
	}
	pub fn arrange(&mut self, mut modes: Vec<(String, Mode, Scale)>) {
		if modes.is_empty() {
			if self.scenes[0].output.current_mode().is_none() {
				self.resize(800, 600);
			}
			modes.push((
				"headless-0".into(),
				self.scenes[0].output.current_mode().unwrap_or(Mode {
					size: (800, 600).into(),
					refresh: 60000,
				}),
				self.scenes[0].scale,
			));
		}
		let mut old = std::mem::take(&mut self.scenes);
		let mut x = 0;
		for (name, mode, scale) in modes {
			let mut scene = old
				.iter()
				.position(|s| s.output.name() == name)
				.map(|i| old.remove(i))
				.unwrap_or_else(|| Scene::new(&self.dh, &name));
			scene.configure(mode, scale, x);
			x += scene.size.0;
			self.scenes.push(scene);
		}
		for mut removed in old {
			if let Some(window) = removed.park() {
				self.parked.push(window);
			}
			self.dh.remove_global::<App>(removed.global);
		}
		self.restore_windows();
		self.configure_windows();
		self.refresh_pointer();
		if let Some(keyboard) = self.seat.get_keyboard()
			&& let Some(focus) = keyboard.current_focus()
			&& !self
				.scenes
				.iter()
				.any(|s| s.mapped.as_ref() == Some(&focus))
		{
			let next = self.scenes.iter().find_map(|s| s.mapped.clone());
			keyboard.set_focus(self, next, smithay::utils::SERIAL_COUNTER.next_serial());
		}
	}

	pub fn restore_windows(&mut self) {
		// Give returning connectors first choice before assigning overflow.
		for exact in [true, false] {
			for scene in &mut self.scenes {
				if scene.mapped.is_some() {
					continue;
				}
				let Some(index) = self
					.parked
					.iter()
					.rposition(|p| !exact || p.connector == scene.output.name())
				else {
					continue;
				};
				let window = self.parked.remove(index);
				scene.show(window);
			}
		}
	}
}

pub struct Parked {
	connector: String,
	pub surface: WlSurface,
	pub direct: Option<std::rc::Rc<crate::direct::Frame>>,
	pub frame: Option<(u32, u32, Vec<u8>)>,
}
impl Scene {
	pub fn park(&mut self) -> Option<Parked> {
		let surface = self.mapped.take()?;
		self.output.leave(&surface);
		Some(Parked {
			connector: self.output.name(),
			surface,
			direct: self.direct.take(),
			frame: self.frame.take(),
		})
	}
}

impl App {
	pub fn cycle_window(&mut self) {
		let Some(keyboard) = self.seat.get_keyboard() else {
			return;
		};
		let current = keyboard
			.current_focus()
			.as_ref()
			.map(|s| self.scene_index(s))
			.unwrap_or_default();
		let name = self.scenes[current].output.name();
		let target = if let Some(index) = self
			.parked
			.iter()
			.position(|p| p.connector == name)
			.or_else(|| (!self.parked.is_empty()).then_some(0))
		{
			let next = self.parked.remove(index);
			let scene = &mut self.scenes[current];
			if let Some(old) = scene.park() {
				self.parked.push(old);
			}
			scene.show(next);
			self.configure_windows();
			self.refresh_pointer();
			current
		} else {
			let Some(other) = (1..self.scenes.len())
				.map(|offset| (current + offset) % self.scenes.len())
				.find(|&i| self.scenes[i].mapped.is_some())
			else {
				return;
			};
			other
		};
		let focus = self.scenes[target].mapped.clone();
		keyboard.set_focus(self, focus, smithay::utils::SERIAL_COUNTER.next_serial());
	}
}

impl Scene {
	fn show(&mut self, window: Parked) {
		self.output.enter(&window.surface);
		self.scale.notify(&window.surface);
		self.mapped = Some(window.surface);
		self.frame = window.frame;
		self.direct = window.direct;
		self.dirty = true;
	}
}

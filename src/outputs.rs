//! Output state and workspace buffer ownership.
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
	pub color: crate::color::SceneColor,
	pub fullscreen: bool,
	/// Set while the mapped toplevel is gamescope (app_id "gamescope"), so the
	/// KMS backend can try direct scanout of its content layer.
	pub gamescope: bool,
	/// Cached flag indicating a gamescope child subsurface opaquely covers the
	/// whole output with no backdrop/glass regions.
	pub gamescope_covers_output: bool,
	pub panels: Vec<crate::layers::Panel>,
	/// Staged popups of toplevel windows on this output.
	pub popups: Vec<crate::layers::popups::Frame>,
	pub output: Output,
	global: GlobalId,
	pub enabled: bool,
	pub scale: Scale,
	pub size: (i32, i32),
	pub floating: bool,
	pub tiles: Vec<(WlSurface, crate::tiling::Rect)>,
	pub shrunk: Vec<WlSurface>,
	pub mapped: Option<WlSurface>,
	pub direct: Option<std::rc::Rc<crate::direct::Frame>>,
	pub frame: Option<(u32, u32, Vec<u8>)>,
	pub dirty: bool,
	pub rim_dirty: bool,
	pub rim_tiles: Vec<WlSurface>,
	pub changed_tiles: Vec<WlSurface>,
	pub changed_panels: Vec<WlSurface>,
	pub pending_damage: Vec<(WlSurface, Vec<crate::damage::Rect>)>,
	pub x11_overlays: Vec<crate::xwayland::X11Overlay>,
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
			color: crate::color::SceneColor::new(name.into()),
			output,
			global,
			enabled: true,
			panels: Vec::new(),
			popups: Vec::new(),
			fullscreen: false,
			gamescope: false,
			gamescope_covers_output: false,
			scale: Scale::ONE,
			size: (800, 600),
			floating: false,
			tiles: Vec::new(),
			shrunk: Vec::new(),
			mapped: None,
			direct: None,
			frame: None,
			dirty: false,
			rim_dirty: false,
			rim_tiles: Vec::new(),
			changed_tiles: Vec::new(),
			changed_panels: Vec::new(),
			pending_damage: Vec::new(),
			x11_overlays: Vec::new(),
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
		self.arrange_panels();
	}
	/// Apply a runtime output configuration while preserving omitted fields.
	pub fn apply_config(
		&mut self,
		mode: Option<Mode>,
		scale: Option<Scale>,
		position: Option<(i32, i32)>,
	) {
		if let Some(scale) = scale {
			self.scale = scale;
		}
		let old = self.output.current_mode();
		let effective = mode.or(old);
		if let Some(mode) = effective {
			self.size = (
				self.scale.logical(mode.size.w as u32),
				self.scale.logical(mode.size.h as u32),
			);
		}
		let location = position.unwrap_or_else(|| {
			let location = self.output.current_location();
			(location.x, location.y)
		});
		self.output.change_current_state(
			mode,
			None,
			Some(smithay::output::Scale::Fractional(self.scale.factor())),
			Some(location.into()),
		);
		if let Some(mode) = mode
			&& old != Some(mode)
		{
			self.output.add_mode(mode);
			self.output.set_preferred(mode);
			if let Some(old) = old {
				self.output.delete_mode(old);
			}
		}
		if let Some(surface) = &self.mapped {
			self.scale.notify(surface);
		}
		self.arrange_panels();
		self.invalidate();
	}
	pub fn invalidate(&mut self) {
		self.changed_tiles.clear();
		self.changed_panels.clear();
		self.pending_damage.clear();
		self.dirty = true;
		self.rim_dirty = false;
		self.rim_tiles.clear();
	}
	pub fn damage_surface(&mut self, surface: &WlSurface) {
		// Empty changed lists on a dirty scene request a full repaint. Never
		// narrow that request when more commits arrive before a pending flip.
		if self.floating || self.tiles.is_empty() || !self.contains(surface) {
			self.invalidate();
			return;
		}
		if (!self.dirty || !self.changed_tiles.is_empty() || !self.changed_panels.is_empty())
			&& !self.changed_tiles.contains(surface)
		{
			self.changed_tiles.push(surface.clone());
		}
		self.dirty = true;
		self.rim_dirty = false;
		self.rim_tiles.clear();
	}
	/// A panel left the scene. Force a full repaint so its pixels and
	/// blur halo are erased; a rim-only repaint would never touch them
	/// and would leave a stale panel edge until the next full frame.
	pub fn panel_removed(&mut self) {
		self.invalidate();
	}
	pub fn damage_panel(&mut self, surface: &WlSurface) {
		if self.floating || !self.panels.iter().any(|p| p.surface() == surface) {
			self.invalidate();
			return;
		}
		if (!self.dirty || !self.changed_tiles.is_empty() || !self.changed_panels.is_empty())
			&& !self.changed_panels.contains(surface)
		{
			self.changed_panels.push(surface.clone());
		}
		self.dirty = true;
		self.rim_dirty = false;
		self.rim_tiles.clear();
	}
	pub fn is_shrunk(&self, surface: &WlSurface) -> bool {
		self.shrunk.contains(surface)
	}
	pub fn record_panel_damage(&mut self, surface: &WlSurface, rects: Vec<crate::damage::Rect>) {
		if rects.is_empty() {
			return;
		}
		if let Some((_, existing)) = self.pending_damage.iter_mut().find(|(s, _)| s == surface) {
			if existing.len().saturating_add(rects.len()) <= 32 {
				existing.extend(rects);
			} else {
				existing.clear();
			}
		} else {
			self.pending_damage.push((surface.clone(), rects));
		}
	}
	pub fn front_surface(&self) -> Option<WlSurface> {
		if self.floating
			&& let Some((top, _)) = self.tiles.last()
		{
			return Some(top.clone());
		}
		self.mapped.clone()
	}
	pub fn callbacks(&self) -> FrameCallbacks {
		let mut callbacks = FrameCallbacks::default();
		for p in &self.panels {
			callbacks.collect(p.surface());
			for popup in &p.popups {
				callbacks.collect(&popup.surface);
			}
		}
		for (s, _) in &self.tiles {
			if self.mapped.as_ref() != Some(s) {
				callbacks.collect(s);
			}
		}
		for popup in &self.popups {
			callbacks.collect(&popup.surface);
		}
		if let Some(surface) = &self.mapped {
			callbacks.collect(surface);
		}
		for overlay in &self.x11_overlays {
			callbacks.collect(&overlay.surface);
		}
		callbacks
	}
}
impl App {
	pub fn scene_index(&self, surface: &WlSurface) -> usize {
		self.scenes
			.iter()
			.position(|s| {
				s.contains(surface)
					|| s.owns_window_popup(surface)
					|| s.panels.iter().any(|p| p.owns(surface))
			})
			.or_else(|| {
				self.scenes
					.iter()
					.position(|s| s.enabled && s.mapped.is_none())
			})
			.or_else(|| self.scenes.iter().position(|s| s.enabled))
			.unwrap_or(0)
	}
	pub fn at_x(&self, x: f64) -> &Scene {
		self.scenes
			.iter()
			.rev()
			.find(|s| s.enabled && x >= f64::from(s.output.current_location().x))
			.or_else(|| self.scenes.iter().find(|s| s.enabled))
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
		self.cancel_drag();
		self.swipe.cancel();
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
		self.park_visible();
		self.strip.fit(modes.len());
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
		for removed in old {
			for p in removed.panels {
				p.role.send_close();
			}
			self.dh.remove_global::<App>(removed.global);
		}
		self.restore_windows();
		self.sync_override_redirect_to_scenes();
		self.configure_windows();
		self.resize_lock_surfaces();
		self.refresh_pointer();
		self.sync_focus();
	}

	pub fn restore_windows(&mut self) {
		for (index, scene) in self.scenes.iter_mut().enumerate() {
			if scene.mapped.is_some() {
				continue;
			}
			let id = self.strip.at(index);
			if let Some(i) = self.parked.iter().rposition(|p| p.workspace == id) {
				scene.show(self.parked.remove(i));
			}
		}
	}
}

pub struct Parked {
	pub workspace: crate::workspace::Id,
	pub surface: WlSurface,
	pub direct: Option<std::rc::Rc<crate::direct::Frame>>,
	pub frame: Option<(u32, u32, Vec<u8>)>,
	pub gamescope: bool,
}
impl Scene {
	pub fn park(&mut self, workspace: crate::workspace::Id) -> Option<Parked> {
		let surface = self.mapped.take()?;
		self.output.leave(&surface);
		Some(Parked {
			workspace,
			surface,
			direct: self.direct.take(),
			frame: self.frame.take(),
			gamescope: std::mem::take(&mut self.gamescope),
		})
	}
}

impl App {
	pub(crate) fn show_parked(&mut self, current: usize, index: usize) {
		let workspace = self.strip.at(current);
		let next = self.parked.remove(index);
		let scene = &mut self.scenes[current];
		if let Some(old) = scene.park(workspace) {
			self.parked.push(old);
		}
		scene.show(next);
		self.configure_windows();
		self.refresh_pointer();
	}
	pub fn cycle_window(&mut self) {
		let current = self
			.window_focus()
			.as_ref()
			.map(|s| self.scene_index(s))
			.unwrap_or_default();
		if self.cycle_tile(current) {
			return;
		}
		let workspace = self.strip.at(current);
		let target = if let Some(index) = self.parked.iter().position(|p| p.workspace == workspace)
		{
			self.show_parked(current, index);
			current
		} else {
			let Some(other) = (1..self.scenes.len())
				.map(|offset| (current + offset) % self.scenes.len())
				.find(|&i| self.scenes[i].enabled && self.scenes[i].mapped.is_some())
			else {
				return;
			};
			other
		};
		let focus = self.scenes[target].front_surface();
		self.focus_window(focus);
	}
}

#[test]
fn test_scene_panel_removed_forces_full_repaint() -> crate::Result<()> {
	use smithay::reexports::wayland_server::Display;
	let display = Display::<App>::new()?;
	let mut scene = Scene::new(&display.handle(), "test");
	scene.rim_dirty = true;
	scene.panel_removed();
	assert!(scene.dirty);
	assert!(!scene.rim_dirty);
	assert!(scene.rim_tiles.is_empty());
	assert!(scene.changed_panels.is_empty());
	Ok(())
}

impl Scene {
	pub(crate) fn show(&mut self, window: Parked) {
		self.output.enter(&window.surface);
		self.scale.notify(&window.surface);
		self.mapped = Some(window.surface);
		self.frame = window.frame;
		self.direct = window.direct;
		self.gamescope = window.gamescope;
		self.gamescope_covers_output = false;
		self.invalidate();
	}
}

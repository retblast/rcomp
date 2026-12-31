//! A contiguous view onto stable workspace identities, ordered by output x.
use crate::server::App;

use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, serde::Serialize, serde::Deserialize)]
pub struct Id(u64);
impl Id {
	pub fn from_raw(value: u64) -> Self {
		Self(value)
	}
}

#[derive(Debug, PartialEq)]
pub enum Navigation {
	Step(i32),
	Number(usize),
	Move(i32),
}

pub enum FocusError {
	Unknown,
	Unavailable,
}

pub struct Strip {
	gaming: Option<Id>,
	gaming_visible: bool,
	pub floating: HashSet<Id>,
	pub splits: HashMap<Id, Vec<i32>>,
	slots: Vec<Id>,
	base: usize,
	next: u64,
	wheel: i32,
}
impl Default for Strip {
	fn default() -> Self {
		Self {
			gaming: None,
			gaming_visible: false,
			slots: vec![Id(0)],
			floating: HashSet::new(),
			splits: HashMap::new(),
			base: 0,
			next: 1,
			wheel: 0,
		}
	}
}
impl Strip {
	pub fn ids(&self) -> impl Iterator<Item = Id> + '_ {
		self.slots.iter().copied().chain(self.gaming)
	}
	pub fn relative(&self, output: usize, delta: isize) -> Option<Id> {
		self.slots
			.get((self.base + output).checked_add_signed(delta)?)
			.copied()
	}
	pub fn gaming(&self) -> Option<Id> {
		self.gaming
	}
	fn set_gaming(&mut self, visible: bool) {
		if visible && self.gaming.is_none() {
			self.gaming = Some(Id(self.next));
			self.next += 1;
		}
		self.gaming_visible = visible;
	}
	pub fn underlying(&self, output: usize) -> Id {
		self.slots[self.base + output]
	}
	pub fn at(&self, output: usize) -> Id {
		if output == 0
			&& self.gaming_visible
			&& let Some(id) = self.gaming
		{
			return id;
		}
		self.underlying(output)
	}
	pub fn fit(&mut self, count: usize) {
		while self.slots.len() < self.base + count {
			self.slots.push(Id(self.next));
			self.next += 1;
		}
	}
	fn limit(&self, occupied: &HashSet<Id>) -> usize {
		self.slots
			.iter()
			.rposition(|id| occupied.contains(id))
			.map_or(0, |i| i + 1)
	}
	fn compact(&mut self, count: usize, occupied: &HashSet<Id>) {
		let first = self.slots[self.base];
		let visible = &self.slots[self.base..self.base + count];
		let keep: HashSet<_> = visible
			.iter()
			.copied()
			.chain(occupied.iter().copied())
			.chain(self.gaming)
			.collect();
		self.slots.retain(|id| keep.contains(id));
		self.floating.retain(|id| keep.contains(id));
		self.splits.retain(|id, _| occupied.contains(id));
		self.base = self
			.slots
			.iter()
			.position(|id| *id == first)
			.unwrap_or_default();
	}
	fn target(&self, nav: &Navigation, output: usize, occupied: &HashSet<Id>) -> usize {
		let limit = self.limit(occupied);
		match *nav {
			Navigation::Number(n) => n.saturating_sub(1 + output).min(limit),
			Navigation::Step(delta) => self.base.saturating_add_signed(delta as isize).min(limit),
			Navigation::Move(delta) => self.base.saturating_add_signed(delta as isize),
		}
	}
	pub fn wheel_steps(&mut self, units: i32) -> i32 {
		self.wheel = self.wheel.saturating_add(units);
		let steps = self.wheel / 120;
		self.wheel %= 120;
		steps
	}
}

impl App {
	pub fn toggle_gaming(&mut self, move_focused: bool) {
		let focus = self.window_focus();
		if move_focused && focus.is_none() {
			return;
		}
		let visible = !self.strip.gaming_visible || (move_focused && self.navigation_output() != 0);
		self.swipe.cancel();
		self.park_visible();
		self.strip.set_gaming(visible);
		if move_focused
			&& let Some(index) = self
				.parked
				.iter()
				.position(|p| Some(&p.surface) == focus.as_ref())
		{
			let mut window = self.parked.remove(index);
			window.workspace = self.strip.at(0);
			self.parked.push(window);
		}
		self.restore_windows();
		self.compact_strip();
		self.configure_windows();
		self.refresh_pointer();
		self.focus_window(self.scenes[0].front_surface());
	}
	pub fn slide_progress(&self) -> f64 {
		if self.strip.gaming_visible {
			return 0.;
		}
		let progress = self.swipe.progress();
		if progress > 0. && self.strip.base == 0
			|| progress < 0. && self.strip.base >= self.strip.limit(&self.occupied())
		{
			0.
		} else {
			progress
		}
	}
	pub fn park_visible(&mut self) {
		for (index, scene) in self.scenes.iter_mut().enumerate() {
			for (surface, _) in scene.tiles.drain(..) {
				if scene.mapped.as_ref() != Some(&surface) {
					scene.output.leave(&surface);
				}
			}
			if let Some(window) = scene.park(self.strip.at(index)) {
				self.parked.push(window);
				scene.invalidate();
			}
		}
	}
	pub fn compact_strip(&mut self) {
		let occupied = self.occupied();
		self.strip.compact(self.scenes.len(), &occupied);
	}
	fn occupied(&self) -> HashSet<Id> {
		self.parked
			.iter()
			.map(|p| p.workspace)
			.chain(
				self.scenes
					.iter()
					.enumerate()
					.filter(|(_, s)| s.mapped.is_some())
					.map(|(i, _)| self.strip.at(i)),
			)
			.collect()
	}
	pub fn navigation_output(&self) -> usize {
		self.window_focus()
			.as_ref()
			.map(|s| self.scene_index(s))
			.unwrap_or_else(|| {
				let x = self.pointer_position().0;
				self.scenes
					.iter()
					.rposition(|s| x >= f64::from(s.output.current_location().x))
					.unwrap_or_default()
			})
	}
	pub fn focus_workspace(&mut self, id: Id) -> Result<(), FocusError> {
		if self.strip.gaming == Some(id) {
			if !self.strip.gaming_visible {
				self.toggle_gaming(false);
			} else {
				self.focus_window(self.scenes[0].front_surface());
			}
			return Ok(());
		}
		let index = self
			.strip
			.ids()
			.position(|candidate| candidate == id)
			.ok_or(FocusError::Unknown)?;
		if self.strip.gaming_visible && index == self.strip.base {
			self.toggle_gaming(false);
			return Ok(());
		}
		let output = self.navigation_output();
		if self.strip.at(output) == id {
			return Ok(());
		}
		// A workspace already on another display stays there. Empty outputs
		// follow the pointer, so there may be no keyboard target to select.
		if let Some(visible) = index
			.checked_sub(self.strip.base)
			.filter(|&i| i < self.scenes.len())
		{
			let next = self.scenes[visible].front_surface();
			if next.is_none()
				&& self.at_x(self.pointer_position().0).output != self.scenes[visible].output
			{
				return Err(FocusError::Unavailable);
			}
			self.swipe.cancel();
			self.focus_window(next);
			return Ok(());
		}
		let nav = Navigation::Number(index + 1);
		let base = self.strip.target(&nav, output, &self.occupied());
		let destination = index
			.checked_sub(base)
			.filter(|&i| i < self.scenes.len())
			.ok_or(FocusError::Unavailable)?;
		self.navigate(nav, false);
		if destination != output {
			let next = self.scenes[destination].front_surface();
			self.focus_window(next);
		}
		Ok(())
	}
	pub fn navigate(&mut self, nav: Navigation, preserve_drag: bool) {
		if !preserve_drag {
			self.cancel_drag();
		}
		if self.strip.gaming_visible && matches!(nav, Navigation::Step(_)) {
			self.toggle_gaming(false);
			return;
		}
		self.swipe.cancel();
		let focus = self.window_focus();
		let output = self.navigation_output();
		let mut base = self.strip.target(&nav, output, &self.occupied());
		let mut destination = output;
		let moving = if let Navigation::Move(delta) = nav {
			if focus.is_none() {
				return;
			}
			let index = self.strip.base + output;
			let Some(next) = index.checked_add_signed(delta as isize) else {
				return;
			};
			if next >= self.strip.base && next < self.strip.base + self.scenes.len() {
				base = self.strip.base;
			}
			destination = next - base;
			self.scenes[output].invalidate();
			if let Some(i) = self
				.parked
				.iter()
				.position(|p| Some(&p.surface) == focus.as_ref())
			{
				Some(self.parked.remove(i))
			} else {
				self.scenes[output].park(self.strip.at(output))
			}
		} else {
			if base == self.strip.base && !self.strip.gaming_visible {
				return;
			}
			None
		};
		self.park_visible();
		// Park under the old identity before restoring the numbered strip.
		self.strip.set_gaming(false);
		self.strip.base = base;
		self.strip.fit(self.scenes.len());
		if let Some(mut window) = moving {
			window.workspace = self.strip.at(destination);
			self.parked.push(window);
		}
		self.restore_windows();
		self.compact_strip();
		self.configure_windows();
		self.refresh_pointer();
		if matches!(nav, Navigation::Move(_))
			&& self.scenes[destination].floating
			&& let Some(surface) = focus
		{
			self.raise_float(&surface);
			return;
		}
		let next = self.scenes[destination].front_surface();
		self.focus_window(next);
	}
}

#[test]
fn test_workspace_compaction_preserves_identity() {
	let mut strip = Strip::default();
	strip.fit(5);
	let occupied = HashSet::from([strip.at(0), strip.at(3)]);
	assert_eq!(strip.target(&Navigation::Number(10), 1, &occupied), 4);
	assert_eq!(strip.target(&Navigation::Number(2), 1, &occupied), 0);
	strip.base = 3;
	let before = [strip.at(0), strip.at(1)];
	strip.splits.insert(before[0], vec![80]);
	strip.splits.insert(before[1], vec![-20]);
	strip.compact(2, &occupied);
	assert_eq!(strip.splits, HashMap::from([(before[0], vec![80])]));
	assert_eq!(strip.base, 1);
	assert_eq!([strip.at(0), strip.at(1)], before);
	assert_eq!(strip.limit(&occupied), 2);
	assert_eq!(strip.wheel_steps(60), 0);
	assert_eq!(strip.wheel_steps(60), 1);
	assert_eq!(strip.wheel_steps(-240), -2);
}

#[test]
fn test_workspace_gaming_survives_compaction_and_hotplug() {
	let mut strip = Strip::default();
	strip.fit(3);
	strip.base = 1;
	let desktop = strip.at(0);
	let right = strip.at(1);
	strip.set_gaming(true);
	let game = strip.at(0);
	assert_ne!(game, desktop);
	assert_eq!(strip.underlying(0), desktop);
	assert_eq!(strip.underlying(1), right);
	assert_eq!(strip.at(1), right);
	let occupied = HashSet::from([desktop, right, game]);
	strip.compact(1, &occupied);
	assert_eq!(strip.at(0), game);
	assert_eq!(strip.underlying(0), desktop);
	strip.fit(2);
	strip.set_gaming(false);
	assert_eq!(strip.underlying(0), strip.at(0));
	assert_eq!([strip.at(0), strip.at(1)], [desktop, right]);
	strip.set_gaming(true);
	assert_eq!(strip.at(0), game);
	assert_eq!(strip.ids().filter(|id| *id == game).count(), 1);
}

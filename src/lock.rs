//! ext-session-lock-v1 state. Locks stay active and blank if the locking client exits.
use crate::server::App;
use smithay::{
	delegate_session_lock,
	reexports::wayland_server::protocol::{
		wl_buffer::WlBuffer, wl_output::WlOutput, wl_surface::WlSurface,
	},
	wayland::{
		compositor::{BufferAssignment, SurfaceAttributes, get_role, with_states},
		session_lock::{LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker},
	},
};

const LOCK_SURFACE_ROLE: &str = "ext_session_lock_surface_v1";

pub type Pixels = (u32, u32, Vec<u8>);

pub struct Entry {
	pub output: WlOutput,
	pub surface: WlSurface,
	pub role: LockSurface,
	pub frame: Option<Pixels>,
}

/// Logical lock state machine. `Locking` becomes `Locked` only after every
/// active output has presented a cleared or lock frame.
#[derive(Default)]
pub enum Phase {
	#[default]
	Unlocked,
	Locking {
		locker: SessionLocker,
		presented: Vec<bool>,
	},
	Locked,
}

pub struct Lock {
	pub manager: SessionLockManagerState,
	pub phase: Phase,
	epoch: u64,
	pub surfaces: Vec<Entry>,
}

impl Lock {
	pub fn new(dh: &smithay::reexports::wayland_server::DisplayHandle, standalone: bool) -> Self {
		let manager = SessionLockManagerState::new::<App, _>(dh, move |_| standalone);
		Self {
			manager,
			phase: Phase::Unlocked,
			epoch: 0,
			surfaces: Vec::new(),
		}
	}
	pub fn is_locked(&self) -> bool {
		!matches!(self.phase, Phase::Unlocked)
	}
	/// Begin locking if currently unlocked. Returns false when already locked
	/// so the caller drops the incoming `SessionLocker` (sending `finished`).
	pub fn begin(&mut self, locker: SessionLocker, output_count: usize) -> bool {
		if self.is_locked() {
			return false;
		}
		self.surfaces.clear();
		self.epoch = self.epoch.wrapping_add(1);
		self.phase = Phase::Locking {
			locker,
			presented: vec![false; output_count],
		};
		true
	}
	/// Resize the pending confirmation mask when outputs connect or disconnect.
	pub fn resize_outputs(&mut self, output_count: usize) {
		if let Phase::Locking { presented, .. } = &mut self.phase {
			presented.clear();
			presented.resize(output_count, false);
		}
	}
	pub fn pending_epoch(&self) -> Option<u64> {
		matches!(self.phase, Phase::Locking { .. }).then_some(self.epoch)
	}
	pub fn mark_presented(&mut self, index: usize, submitted: Option<u64>) {
		if submitted == Some(self.epoch)
			&& let Phase::Locking { presented, .. } = &mut self.phase
			&& let Some(slot) = presented.get_mut(index)
		{
			*slot = true;
		}
	}
	/// Send `locked` once every active output has flipped a blank or lock frame.
	pub fn confirm_if_ready(&mut self) -> bool {
		let ready = match &self.phase {
			Phase::Locking { presented, .. } => presented.iter().all(|&done| done),
			_ => false,
		};
		if !ready {
			return false;
		}
		let Phase::Locking { locker, .. } = std::mem::replace(&mut self.phase, Phase::Locked)
		else {
			return false;
		};
		locker.lock();
		true
	}
	pub fn unlock(&mut self) {
		self.phase = Phase::Unlocked;
		self.surfaces.clear();
	}
	pub fn for_output(&self, output: &smithay::output::Output) -> Option<&Entry> {
		self.surfaces.iter().find(|e| output.owns(&e.output))
	}
	pub fn forget(&mut self, surface: &WlSurface) -> bool {
		let before = self.surfaces.len();
		self.surfaces.retain(|e| e.surface != *surface);
		self.surfaces.len() != before
	}
}

fn stage(buffer: &WlBuffer, previous: Option<Pixels>) -> Option<Pixels> {
	if let Some(direct) = crate::direct::Frame::attach(buffer, false, &None) {
		direct.copy().ok()
	} else {
		let frame = crate::server::copy_shm(buffer, previous);
		buffer.release();
		frame
	}
}

/// Pure lock-state model for unit tests without a Wayland client connection.
#[cfg(test)]
#[derive(Debug, Default, PartialEq)]
enum Model {
	#[default]
	Unlocked,
	Locking(Vec<bool>),
	Locked,
}

#[cfg(test)]
impl Model {
	fn begin(&mut self, outputs: usize) -> bool {
		if *self != Self::Unlocked {
			return false;
		}
		*self = Self::Locking(vec![false; outputs]);
		true
	}
	fn mark(&mut self, index: usize) {
		if let Self::Locking(presented) = self
			&& let Some(slot) = presented.get_mut(index)
		{
			*slot = true;
		}
	}
	fn confirm(&mut self) -> bool {
		if let Self::Locking(presented) = self
			&& presented.iter().all(|&done| done)
		{
			*self = Self::Locked;
			return true;
		}
		false
	}
	fn unlock(&mut self) {
		*self = Self::Unlocked;
	}
}

impl SessionLockHandler for App {
	fn lock_state(&mut self) -> &mut SessionLockManagerState {
		&mut self.lock.manager
	}
	fn lock(&mut self, confirmation: SessionLocker) {
		let count = self.scenes.len();
		if !self.lock.begin(confirmation, count) {
			// Dropping `confirmation` sends `finished` to the second client.
			return;
		}
		self.swipe.cancel();
		self.release_constraint();
		self.cancel_drag();
		let roots: Vec<_> = self
			.scenes
			.iter()
			.flat_map(|scene| scene.panels.iter().map(|p| p.surface().clone()))
			.collect();
		for root in roots {
			self.popups_dismiss(&root);
		}
		self.popups_dismiss_windows();
		for scene in &mut self.scenes {
			scene.invalidate();
		}
		self.sync_focus();
	}
	fn unlock(&mut self) {
		self.lock.unlock();
		for scene in &mut self.scenes {
			scene.invalidate();
		}
		self.sync_focus();
	}
	fn new_surface(&mut self, role: LockSurface, output: WlOutput) {
		let surface = role.wl_surface().clone();
		if let Some(scene) = self.scenes.iter().find(|s| s.output.owns(&output)) {
			let size = (scene.size.0.max(0) as u32, scene.size.1.max(0) as u32);
			role.with_pending_state(|state| state.size = Some(size.into()));
			role.send_configure();
			scene.output.enter(&surface);
			scene.scale.notify(&surface);
		}
		self.lock.surfaces.retain(|e| e.output != output);
		self.lock.surfaces.push(Entry {
			output,
			surface,
			role,
			frame: None,
		});
		self.sync_focus();
	}
}

delegate_session_lock!(App);

impl App {
	pub fn is_locked(&self) -> bool {
		self.lock.is_locked()
	}
	/// Reconfigure active lock surfaces when output geometry or scale changes.
	pub fn resize_lock_surfaces(&mut self) {
		if !self.lock.is_locked() {
			return;
		}
		self.lock.resize_outputs(self.scenes.len());
		for entry in &self.lock.surfaces {
			if let Some(scene) = self.scenes.iter().find(|s| s.output.owns(&entry.output)) {
				let size = (scene.size.0.max(0) as u32, scene.size.1.max(0) as u32);
				entry
					.role
					.with_pending_state(|state| state.size = Some(size.into()));
				entry.role.send_configure();
				scene.scale.notify(&entry.surface);
			}
		}
	}
	/// Handle a commit on an `ext_session_lock_surface_v1`. Returns false for
	/// other surfaces.
	pub fn lock_commit(&mut self, surface: &WlSurface) -> bool {
		if get_role(surface) != Some(LOCK_SURFACE_ROLE) {
			return false;
		}
		let buffer = with_states(surface, |states| {
			let mut attributes = states.cached_state.get::<SurfaceAttributes>();
			let current = attributes.current();
			current.damage.clear();
			current.buffer.take()
		});
		let Some(entry) = self
			.lock
			.surfaces
			.iter_mut()
			.find(|e| e.surface == *surface)
		else {
			return true;
		};
		match buffer {
			Some(BufferAssignment::NewBuffer(b)) => {
				crate::scale::record_format(surface, &b);
				entry.frame = stage(&b, entry.frame.take());
			}
			Some(BufferAssignment::Removed) => {
				entry.frame = None;
			}
			None => {}
		}
		let output = entry.output.clone();
		for scene in &mut self.scenes {
			if scene.output.owns(&output) {
				scene.invalidate();
			}
		}
		self.sync_focus();
		true
	}
	pub fn lock_forget(&mut self, surface: &WlSurface) {
		if self.lock.forget(surface) {
			for scene in &mut self.scenes {
				scene.invalidate();
			}
			self.sync_focus();
		}
	}
	pub fn lock_focus_surface(&self) -> Option<WlSurface> {
		if !self.is_locked() {
			return None;
		}
		let (x, _) = self.pointer_position();
		let scene = self.at_x(x);
		self.lock
			.for_output(&scene.output)
			.or_else(|| self.lock.surfaces.first())
			.map(|e| e.surface.clone())
	}
	pub fn lock_hit(&self, x: f64, y: f64) -> Option<(WlSurface, (f64, f64))> {
		let scene = self.at_x(x);
		let entry = self.lock.for_output(&scene.output)?;
		let origin = (f64::from(scene.output.current_location().x), 0.);
		let local = (x - origin.0, y - origin.1);
		if local.0 >= 0.
			&& local.1 >= 0.
			&& local.0 < f64::from(scene.size.0)
			&& local.1 < f64::from(scene.size.1)
		{
			Some((entry.surface.clone(), origin))
		} else {
			None
		}
	}
}

#[cfg(test)]
mod tests {
	use super::Model;

	#[test]
	fn test_lock_state_confirms_only_after_all_outputs_present() {
		let mut state = Model::default();
		assert!(state.begin(2));
		assert!(!state.confirm());
		state.mark(0);
		assert!(!state.confirm());
		state.mark(1);
		assert!(state.confirm());
		assert_eq!(state, Model::Locked);
	}

	#[test]
	fn test_lock_state_rejects_second_lock_until_unlock() {
		let mut state = Model::default();
		assert!(state.begin(1));
		assert!(!state.begin(1));
		state.mark(0);
		assert!(state.confirm());
		assert!(!state.begin(1));
		state.unlock();
		assert_eq!(state, Model::Unlocked);
		assert!(state.begin(1));
	}

	#[test]
	fn test_lock_state_headless_confirms_immediately() {
		let mut state = Model::default();
		assert!(state.begin(0));
		assert!(state.confirm());
		assert_eq!(state, Model::Locked);
	}
}

//! ext-idle-notify-v1 support for standalone sessions. The state has no
//! timers. The event loop asks `timeout` for its poll deadline and calls
//! `tick` after each wake.
mod visibility;
use crate::server::App;
use smithay::reexports::{
	wayland_protocols::{
		ext::idle_notify::v1::server::{
			ext_idle_notification_v1::{self, ExtIdleNotificationV1},
			ext_idle_notifier_v1::{self, ExtIdleNotifierV1},
		},
		wp::idle_inhibit::zv1::server::{
			zwp_idle_inhibit_manager_v1::{self, ZwpIdleInhibitManagerV1},
			zwp_idle_inhibitor_v1::{self, ZwpIdleInhibitorV1},
		},
	},
	wayland_server::{
		Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
		backend::ObjectId, protocol::wl_surface::WlSurface,
	},
};
use std::time::{Duration, Instant};

struct Entry<T> {
	resource: T,
	timeout: Duration,
	idle: bool,
	ignore_inhibitor: bool,
}

impl<T> Entry<T> {
	fn deadline(&self, activity: Instant, input: Instant) -> Instant {
		let start = if self.ignore_inhibitor {
			input
		} else {
			activity
		};
		start + self.timeout
	}
}

/// Protocol-independent idle bookkeeping. `T` is the notification handle.
pub struct Tracker<T> {
	last_activity: Instant,
	last_input: Instant,
	entries: Vec<Entry<T>>,
}

impl<T> Tracker<T> {
	pub fn new(now: Instant) -> Self {
		Self {
			last_activity: now,
			last_input: now,
			entries: Vec::new(),
		}
	}
	#[cfg(test)]
	pub fn add(&mut self, resource: T, timeout: Duration) {
		self.add_with_policy(resource, timeout, false);
	}
	pub fn add_with_policy(&mut self, resource: T, timeout: Duration, ignore_inhibitor: bool) {
		self.entries.push(Entry {
			resource,
			timeout,
			idle: false,
			ignore_inhibitor,
		});
	}
	pub fn retain(&mut self, mut keep: impl FnMut(&T) -> bool) {
		self.entries.retain(|e| keep(&e.resource));
	}
	/// Time until the next pending `idled` event. `None` when nothing waits.
	#[cfg(test)]
	pub fn timeout(&self, now: Instant) -> Option<Duration> {
		self.timeout_with_inhibit(now, false)
	}
	pub fn timeout_with_inhibit(&self, now: Instant, inhibited: bool) -> Option<Duration> {
		self.entries
			.iter()
			.filter(|e| !e.idle && (!inhibited || e.ignore_inhibitor))
			.map(|e| {
				e.deadline(self.last_activity, self.last_input)
					.saturating_duration_since(now)
			})
			.min()
	}
	/// Mark every entry whose timeout has passed and report it once.
	#[cfg(test)]
	pub fn tick(&mut self, now: Instant, idled: impl FnMut(&T)) {
		self.tick_with_inhibit(now, false, idled);
	}
	pub fn tick_with_inhibit(&mut self, now: Instant, inhibited: bool, mut idled: impl FnMut(&T)) {
		for entry in &mut self.entries {
			if !entry.idle
				&& (!inhibited || entry.ignore_inhibitor)
				&& now >= entry.deadline(self.last_activity, self.last_input)
			{
				entry.idle = true;
				idled(&entry.resource);
			}
		}
	}
	/// Record user input and report entries that were idle.
	pub fn activity(&mut self, now: Instant, mut resumed: impl FnMut(&T)) {
		self.last_activity = now;
		self.last_input = now;
		for entry in &mut self.entries {
			if entry.idle {
				entry.idle = false;
				resumed(&entry.resource);
			}
		}
	}
}

pub struct Idle {
	tracker: Tracker<ExtIdleNotificationV1>,
	inhibitors: Vec<(ObjectId, WlSurface)>,
	inhibited: bool,
}

impl Idle {
	pub fn new(dh: &DisplayHandle, standalone: bool) -> Self {
		dh.create_global::<App, ExtIdleNotifierV1, bool>(2, standalone);
		dh.create_global::<App, ZwpIdleInhibitManagerV1, bool>(1, standalone);
		Self {
			tracker: Tracker::new(Instant::now()),
			inhibitors: Vec::new(),
			inhibited: false,
		}
	}
	pub fn power_wait(&self, now: Instant, delay: Duration) -> Option<Duration> {
		if delay.is_zero() || self.inhibited {
			return None;
		}
		Some((self.tracker.last_activity + delay).saturating_duration_since(now))
	}
	pub fn timeout(&mut self, now: Instant) -> Option<Duration> {
		self.tracker.retain(Resource::is_alive);
		self.tracker.timeout_with_inhibit(now, self.inhibited)
	}
	pub fn tick(&mut self, now: Instant, visible: impl Fn(&WlSurface) -> bool) {
		self.tracker.retain(Resource::is_alive);
		self.inhibitors.retain(|(_, s)| s.is_alive());
		// Keep hidden requests so a workspace switch can reactivate them.
		let inhibited = self.inhibitors.iter().any(|(_, s)| visible(s));
		if self.inhibited && !inhibited {
			self.tracker.last_activity = now;
		}
		self.inhibited = inhibited;
		self.tracker
			.tick_with_inhibit(now, inhibited, |n| n.idled());
	}
	pub fn activity(&mut self, now: Instant) {
		self.tracker.activity(now, |n| n.resumed());
	}
	fn forget(&mut self, id: &ObjectId) {
		self.tracker.retain(|n| n.id() != *id);
	}
	fn drop_inhibitor(&mut self, id: &ObjectId) {
		self.inhibitors.retain(|(item, _)| item != id);
	}
}

impl App {
	pub fn tick_idle(&mut self, now: Instant, active: bool) {
		self.idle.tick(now, |surface| {
			active
				&& self.scenes.iter().any(|scene| {
					if self.lock.is_locked() {
						return self.lock.for_output(&scene.output).is_some_and(|entry| {
							entry.surface == *surface && entry.frame.is_some()
						});
					}
					visibility::window(scene, &self.parked, surface)
						|| scene
							.popups
							.iter()
							.any(|f| f.surface == *surface && f.frame.is_some())
						|| scene.panels.iter().any(|panel| {
							scene.visible_panel(panel)
								&& (panel.surface() == surface
									|| panel
										.popups
										.iter()
										.any(|f| f.surface == *surface && f.frame.is_some()))
						})
				})
		});
	}
}

impl GlobalDispatch<ExtIdleNotifierV1, bool> for App {
	fn bind(
		_state: &mut Self,
		_dh: &DisplayHandle,
		_client: &Client,
		resource: New<ExtIdleNotifierV1>,
		_data: &bool,
		data_init: &mut DataInit<'_, Self>,
	) {
		data_init.init(resource, ());
	}
	fn can_view(_client: Client, standalone: &bool) -> bool {
		*standalone
	}
}

impl Dispatch<ExtIdleNotifierV1, ()> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &ExtIdleNotifierV1,
		request: ext_idle_notifier_v1::Request,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		let (id, timeout, ignore_inhibitor) = match request {
			ext_idle_notifier_v1::Request::GetIdleNotification { id, timeout, .. } => {
				(id, timeout, false)
			}
			ext_idle_notifier_v1::Request::GetInputIdleNotification { id, timeout, .. } => {
				(id, timeout, true)
			}
			_ => return,
		};
		let resource = data_init.init(id, ());
		state.idle.tracker.add_with_policy(
			resource,
			Duration::from_millis(u64::from(timeout)),
			ignore_inhibitor,
		);
	}
}

impl Dispatch<ExtIdleNotificationV1, ()> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &ExtIdleNotificationV1,
		_request: ext_idle_notification_v1::Request,
		_data: &(),
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
	}
	fn destroyed(
		state: &mut Self,
		_client: smithay::reexports::wayland_server::backend::ClientId,
		resource: &ExtIdleNotificationV1,
		_data: &(),
	) {
		state.idle.forget(&resource.id());
	}
}

impl GlobalDispatch<ZwpIdleInhibitManagerV1, bool> for App {
	fn bind(
		_state: &mut Self,
		_dh: &DisplayHandle,
		_client: &Client,
		resource: New<ZwpIdleInhibitManagerV1>,
		_data: &bool,
		data_init: &mut DataInit<'_, Self>,
	) {
		data_init.init(resource, ());
	}
	fn can_view(_client: Client, standalone: &bool) -> bool {
		*standalone
	}
}

impl Dispatch<ZwpIdleInhibitManagerV1, ()> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &ZwpIdleInhibitManagerV1,
		request: zwp_idle_inhibit_manager_v1::Request,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		if let zwp_idle_inhibit_manager_v1::Request::CreateInhibitor { id, surface } = request {
			let inhibitor = data_init.init(id, ());
			state.idle.inhibitors.push((inhibitor.id(), surface));
		}
	}
}

impl Dispatch<ZwpIdleInhibitorV1, ()> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		resource: &ZwpIdleInhibitorV1,
		request: zwp_idle_inhibitor_v1::Request,
		_data: &(),
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		if matches!(request, zwp_idle_inhibitor_v1::Request::Destroy) {
			state.idle.drop_inhibitor(&resource.id());
		}
	}
	fn destroyed(
		state: &mut Self,
		_client: smithay::reexports::wayland_server::backend::ClientId,
		resource: &ZwpIdleInhibitorV1,
		_data: &(),
	) {
		state.idle.drop_inhibitor(&resource.id());
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn base() -> Instant {
		Instant::now()
	}
	fn ms(n: u64) -> Duration {
		Duration::from_millis(n)
	}

	#[test]
	fn test_idle_timeout_remaining_time() {
		let t0 = base();
		let mut tracker = Tracker::new(t0);
		tracker.add(1, ms(300));
		tracker.add(2, ms(100));
		assert_eq!(tracker.timeout(t0), Some(ms(100)));
		assert_eq!(tracker.timeout(t0 + ms(60)), Some(ms(40)));
		assert_eq!(tracker.timeout(t0 + ms(500)), Some(Duration::ZERO));
	}

	#[test]
	fn test_idle_timeout_none_when_empty() {
		let t0 = base();
		let tracker = Tracker::<u32>::new(t0);
		assert_eq!(tracker.timeout(t0), None);
	}

	#[test]
	fn test_idle_tick_idled_once() {
		let t0 = base();
		let mut tracker = Tracker::new(t0);
		tracker.add(1, ms(100));
		tracker.add(2, ms(300));
		let mut seen = Vec::new();
		tracker.tick(t0 + ms(99), |n| seen.push(*n));
		assert!(seen.is_empty());
		tracker.tick(t0 + ms(100), |n| seen.push(*n));
		assert_eq!(seen, vec![1]);
		tracker.tick(t0 + ms(200), |n| seen.push(*n));
		assert_eq!(seen, vec![1]);
		tracker.tick(t0 + ms(300), |n| seen.push(*n));
		assert_eq!(seen, vec![1, 2]);
	}

	#[test]
	fn test_idle_timeout_none_when_all_idle() {
		let t0 = base();
		let mut tracker = Tracker::new(t0);
		tracker.add(1, ms(100));
		tracker.tick(t0 + ms(100), |_| {});
		assert_eq!(tracker.timeout(t0 + ms(100)), None);
	}

	#[test]
	fn test_idle_activity_resumes_only_idle_entries() {
		let t0 = base();
		let mut tracker = Tracker::new(t0);
		tracker.add(1, ms(100));
		tracker.add(2, ms(300));
		tracker.tick(t0 + ms(150), |_| {});
		let mut resumed = Vec::new();
		tracker.activity(t0 + ms(200), |n| resumed.push(*n));
		assert_eq!(resumed, vec![1]);
		assert_eq!(tracker.timeout(t0 + ms(200)), Some(ms(100)));
		let mut again = Vec::new();
		tracker.activity(t0 + ms(210), |n| again.push(*n));
		assert!(again.is_empty());
	}

	#[test]
	fn test_idle_retain_drops_entries() {
		let t0 = base();
		let mut tracker = Tracker::new(t0);
		tracker.add(1, ms(100));
		tracker.add(2, ms(200));
		tracker.retain(|n| *n != 1);
		assert_eq!(tracker.timeout(t0), Some(ms(200)));
	}

	#[test]
	fn test_idle_inhibitor_blocks_only_standard_notifications() {
		let t0 = base();
		let mut tracker = Tracker::new(t0);
		tracker.add_with_policy(1, ms(100), false);
		tracker.add_with_policy(2, ms(200), true);
		assert_eq!(tracker.timeout_with_inhibit(t0, true), Some(ms(200)));
		let mut seen = Vec::new();
		tracker.tick_with_inhibit(t0 + ms(250), true, |n| seen.push(*n));
		assert_eq!(seen, vec![2]);
		tracker.tick_with_inhibit(t0 + ms(250), false, |n| seen.push(*n));
		assert_eq!(seen, vec![2, 1]);
	}

	#[test]
	fn test_idle_inhibitor_release_preserves_pending_input_deadline() {
		let t = base();
		let mut tracker = Tracker::new(t);
		tracker.add(1, ms(100));
		tracker.add_with_policy(2, ms(200), true);
		tracker.last_activity = t + ms(150);
		assert_eq!(tracker.timeout(t + ms(150)), Some(ms(50)));
		let mut seen = Vec::new();
		tracker.tick(t + ms(200), |id| seen.push(*id));
		assert_eq!(seen, [2]);
		tracker.tick(t + ms(250), |id| seen.push(*id));
		assert_eq!(seen, [2, 1]);
	}
	#[test]
	fn test_idle_inhibitor_timeout_none_when_all_inhibited() {
		let t0 = base();
		let mut tracker = Tracker::new(t0);
		tracker.add_with_policy(1, ms(100), false);
		assert_eq!(tracker.timeout_with_inhibit(t0, true), None);
		assert_eq!(tracker.timeout_with_inhibit(t0, false), Some(ms(100)));
	}
}

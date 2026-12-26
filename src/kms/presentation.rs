//! Keep feedback with the submitted buffer until its DRM page flip completes.
use crate::{lock::Entry, outputs::Scene, server::App};
use drm::control::{Mode, ModeFlags};
use rustix::time::{ClockId, clock_gettime};
use smithay::{
	reexports::wayland_server::protocol::wl_surface::WlSurface,
	wayland::{
		compositor::with_states,
		presentation::{PresentationFeedbackCachedState, Refresh},
	},
};
use std::time::Duration;
use wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind;

smithay::delegate_presentation!(App);

// Dropping the cached state discards callbacks on hotplug or VT recovery.
#[derive(Default)]
pub(super) struct Feedback(PresentationFeedbackCachedState);

impl Feedback {
	fn take(&mut self, surface: &WlSurface) {
		with_states(surface, |states| {
			if !states.cached_state.has::<PresentationFeedbackCachedState>() {
				return;
			}
			let mut state = states.cached_state.get::<PresentationFeedbackCachedState>();
			self.0.callbacks.append(&mut state.current().callbacks);
		});
	}

	pub fn submitted(
		scene: &Scene,
		lock: Option<Option<&Entry>>,
		children: &crate::layers::WindowChildren,
	) -> Self {
		let mut feedback = Self::default();
		if let Some(view) = lock {
			if let Some(entry) = view.filter(|e| e.frame.is_some()) {
				feedback.take(&entry.surface);
			}
			return feedback;
		}
		if let Some(surface) = &scene.mapped {
			feedback.take(surface);
		}
		for (surface, _) in &scene.tiles {
			if Some(surface) != scene.mapped.as_ref() {
				feedback.take(surface);
			}
		}
		for popup in scene.window_popups(children) {
			feedback.take(&popup.frame.surface);
		}
		for panel in scene.panels.iter().filter(|p| scene.visible_panel(p)) {
			feedback.take(panel.surface());
			for popup in crate::layers::popups::placed(panel.surface(), &panel.popups, (0, 0)) {
				feedback.take(&popup.frame.surface);
			}
		}
		feedback
	}

	pub fn complete(
		mut self,
		scene: &Scene,
		timestamp: Option<Duration>,
		sequence: u64,
		refresh: Refresh,
		direct: bool,
	) {
		if self.0.callbacks.is_empty() {
			return;
		}
		let time = timestamp.filter(|t| !t.is_zero()).unwrap_or_else(|| {
			let now = clock_gettime(ClockId::Monotonic);
			Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
		});
		let mut flags = Kind::Vsync;
		if direct {
			flags |= Kind::ZeroCopy;
		}
		for callback in self.0.callbacks.drain(..) {
			callback.presented(&scene.output, time, refresh, sequence, flags);
		}
	}
}

// Mode clocks use kHz. The integer vrefresh field loses fractional rates.
pub(super) fn refresh(mode: Mode) -> Refresh {
	let flags = mode.flags();
	let lines = u64::from(mode.vsync().2) * u64::from(mode.vscan().max(1));
	let pixels = u64::from(mode.hsync().2) * lines;
	let scans = if flags.contains(ModeFlags::DBLSCAN) {
		2
	} else {
		1
	};
	let fields = if flags.contains(ModeFlags::INTERLACE) {
		2
	} else {
		1
	};
	match interval(pixels * scans, u64::from(mode.clock()) * fields) {
		Some(ns) => Refresh::fixed(Duration::from_nanos(u64::from(ns))),
		None => Refresh::Unknown,
	}
}

fn interval(pixels: u64, khz: u64) -> Option<u32> {
	let ns = pixels
		.checked_mul(1_000_000)?
		.checked_add(khz / 2)?
		.checked_div(khz)?;
	u32::try_from(ns).ok().filter(|n| *n != 0)
}

#[derive(Default)]
pub(super) struct Sequence(u64);

impl Sequence {
	pub fn advance(&mut self, frame: u32) -> u64 {
		self.0 += u64::from(frame.wrapping_sub(self.0 as u32));
		self.0
	}
}

#[test]
fn test_presentation_fractional_refresh_and_invalid_timings() {
	assert_eq!(interval(2200 * 1125, 148_500), Some(16_666_667));
	assert_eq!(interval(2200 * 1125, 148_352), Some(16683294));
	assert_eq!(interval(0, 1), None);
	assert_eq!(interval(1, 0), None);
	assert_eq!(interval(u64::MAX, 1), None);
}

#[test]
fn test_presentation_sequence_wrap_and_unknown() {
	let mut sequence = Sequence::default();
	assert_eq!(sequence.advance(0), 0);
	assert_eq!(sequence.advance(0), 0);
	assert_eq!(sequence.advance(u32::MAX - 1), u64::from(u32::MAX - 1));
	assert_eq!(sequence.advance(1), (1 << 32) + 1);
}

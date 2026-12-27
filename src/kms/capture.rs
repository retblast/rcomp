//! Screen capture follows presentation. Waiting never schedules a redraw.
use super::{Card, DisplayHead, PendingFlip};
use crate::server::App;
use std::sync::atomic::{AtomicU64, Ordering};

// Replacing a head must invalidate history even if the connector name is reused.
fn next_scene() -> u64 {
	static SERIAL: AtomicU64 = AtomicU64::new(1);
	SERIAL.fetch_add(1, Ordering::Relaxed)
}

pub(super) struct Revisions {
	scene: u64,
	cursor: u64,
}
impl Default for Revisions {
	fn default() -> Self {
		Self {
			scene: next_scene(),
			cursor: 0,
		}
	}
}
impl Revisions {
	pub(super) fn pointer_moved(&mut self) {
		self.cursor = self.cursor.wrapping_add(1);
	}
	pub(super) fn presented(&mut self, flip: &PendingFlip) {
		if flip.scene_changed {
			self.scene = next_scene();
		}
		if flip.cursor_changed {
			self.pointer_moved();
		}
	}
}

pub(super) fn dispatch(app: &mut App, card: &Card, heads: &mut [DisplayHead], active: bool) {
	if app.screencopy.pending.is_empty() {
		return;
	}
	let locked = app.is_locked();
	app.screencopy.pending.retain(|req| {
		if !req.live() {
			return false;
		}
		let Some(scene_idx) = app.scenes.iter().position(|s| s.output.owns(&req.output)) else {
			req.frame.failed();
			return false;
		};
		let Some(head) = heads
			.get_mut(scene_idx)
			.filter(|h| active && !locked && !h.asleep && app.scenes[scene_idx].enabled)
		else {
			req.frame.failed();
			return false;
		};
		// The buffer index changes at submission, before the CRTC switches.
		if head.pending.is_some() {
			return true;
		}
		req.wait_or_copy(head.capture.scene, head.capture.cursor, || {
			let _capture_color = app.scenes[scene_idx].color.capture_info();
			head.copy_to(card, req.region, &req.buffer, req.overlay_cursor)
		})
	});
}

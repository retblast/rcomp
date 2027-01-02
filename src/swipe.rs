//! Three-finger strip navigation in libinput units, independent of output scale.
use std::{
	collections::VecDeque,
	time::{Duration, Instant},
};

const SLIDE: Duration = Duration::from_millis(180);
// Meniscus drag.slide and ease_out (0.33, 1, 0.68, 1).
fn remaining(elapsed: Duration) -> f64 {
	if elapsed >= SLIDE {
		return 0.;
	}
	let x = elapsed.as_secs_f64() / SLIDE.as_secs_f64();
	let mut t = x;
	for _ in 0..3 {
		let error = t * (0.99 + t * (0.06 - 0.05 * t)) - x;
		t -= error / (0.99 + t * (0.12 - 0.15 * t));
	}
	(1. - t).powi(3)
}

const WIDTH: f64 = 400.;
const HISTORY_MS: u32 = 150;

#[derive(Default)]
pub struct Swipe {
	device: Option<String>,
	settling: Option<(Instant, f64)>,
	x: f64,
	y: f64,
	samples: VecDeque<(u32, f64)>,
}

impl Swipe {
	pub fn progress(&self) -> f64 {
		if self.settling.is_some() {
			return self.x / WIDTH;
		}
		if self.x.abs() > self.y.abs() {
			self.x / WIDTH
		} else {
			0.
		}
	}
	pub fn cancel(&mut self) {
		self.settling = None;
		self.device = None;
		self.samples.clear();
		self.x = 0.;
		self.y = 0.;
	}
	fn settle(&mut self, offset: f64, now: Instant, reduced: bool) {
		if !reduced && offset != 0. {
			self.settling = Some((now, offset));
			self.x = offset * WIDTH;
		}
	}
	pub fn advance(&mut self, now: Instant) -> bool {
		let Some((start, offset)) = self.settling else {
			return false;
		};
		let left = remaining(now.saturating_duration_since(start));
		if left == 0. {
			self.cancel();
		} else {
			self.x = offset * WIDTH * left;
		}
		true
	}
	pub fn begin(&mut self, device: &str, fingers: i32) {
		self.cancel();
		if fingers == 3 {
			self.device = Some(device.to_owned());
		}
	}
	fn expire(&mut self, time: u32) {
		while self
			.samples
			.front()
			.is_some_and(|(t, _)| time.wrapping_sub(*t) > HISTORY_MS)
		{
			self.samples.pop_front();
		}
	}
	pub fn update(&mut self, device: &str, time: u32, dx: f64, dy: f64) {
		if self.device.as_deref() != Some(device) {
			return;
		}
		let next = (self.x + dx).clamp(-WIDTH, WIDTH);
		self.y += dy;
		if next.signum() != self.x.signum() || next == 0. {
			self.samples.clear();
		}
		self.x = next;
		self.expire(time);
		// Coalesce samples in the same millisecond. The history has at most 151 entries.
		if let Some((t, x)) = self.samples.back_mut()
			&& *t == time
		{
			*x = next;
		} else {
			self.samples.push_back((time, next));
		}
	}
	pub fn finish(&mut self, device: &str, time: u32, cancelled: bool) -> Option<i32> {
		if self.device.as_deref() != Some(device) {
			return None;
		}
		self.expire(time);
		let mut projected = self.x / WIDTH;
		if let (Some((start, x)), Some((end, last))) = (self.samples.front(), self.samples.back()) {
			let dt = end.wrapping_sub(*start);
			if dt > 0 {
				let velocity = (last - x) / f64::from(dt);
				if velocity.abs() >= 0.6 {
					projected += velocity * (0.997 / 0.003 / 1000.);
				}
			}
		}
		let step =
			(!cancelled && self.x.abs() > self.y.abs() && projected * self.x.signum() >= 0.4)
				.then_some(if self.x < 0. { 1 } else { -1 });
		self.cancel();
		step
	}
}

#[test]
fn test_swipe_distance_axis_and_cancellation() {
	let mut swipe = Swipe::default();
	for (fingers, x, y, cancel, expected) in [
		(3, -160., 0., false, Some(1)),
		(3, 160., 0., false, Some(-1)),
		(3, 159., 0., false, None),
		(3, 180., 210., false, None),
		(4, -300., 0., false, None),
		(3, -300., 0., true, None),
	] {
		swipe.begin("pad", fingers);
		swipe.update("pad", 0, x, y);
		assert_eq!(swipe.finish("pad", 300, cancel), expected);
		assert_eq!(swipe.finish("pad", 301, false), None);
	}
}

#[test]
fn test_swipe_flick_reversal_and_device_ownership() {
	let mut swipe = Swipe::default();
	swipe.begin("pad", 3);
	swipe.update("pad", u32::MAX - 39, -10., 0.);
	swipe.update("pad", 0, -55., 0.);
	swipe.update("other", 1, 300., 0.);
	assert_eq!(swipe.finish("other", 2, false), None);
	assert_eq!(swipe.finish("pad", 3, false), Some(1));
	swipe.begin("pad", 3);
	swipe.update("pad", 10, -10., 0.);
	swipe.update("pad", 50, -55., 0.);
	assert_eq!(swipe.finish("pad", 250, false), None);
	swipe.begin("pad", 3);
	swipe.update("pad", 10, -230., 0.);
	swipe.update("pad", 30, 60., 0.);
	assert_eq!(swipe.finish("pad", 35, false), None);
}

impl crate::server::App {
	pub fn release_swipe(&mut self, device: &str, time: u32, cancelled: bool) {
		if self.swipe.device.as_deref() != Some(device) {
			return;
		}
		let before = self.slide_progress();
		let step = self
			.swipe
			.finish(device, time, cancelled)
			.unwrap_or_default();
		if before == 0. {
			return;
		}
		if step != 0 {
			self.navigate(crate::workspace::Navigation::Step(step), false);
		}
		// The new base is one workspace closer to the fingers after a commit.
		// Rebase the preview to keep its physical position continuous.
		let offset = before + f64::from(step);
		self.swipe.settle(
			offset,
			Instant::now(),
			self.reduced_motion
				.load(std::sync::atomic::Ordering::Relaxed),
		);
	}
}

#[test]
fn test_swipe_settle_curve_and_interruptions() {
	let now = Instant::now();
	let mut swipe = Swipe::default();
	for offset in [-0.65, 0.25] {
		swipe.settle(offset, now, false);
		assert!(swipe.advance(now));
		assert_eq!(swipe.progress(), offset);
		let mut previous = offset.abs();
		for ms in 1..=180 {
			assert!(swipe.advance(now + Duration::from_millis(ms)));
			let value = swipe.progress();
			assert!(value.abs() < previous);
			assert!(value * offset >= 0.);
			if ms == 90 {
				assert!((value / offset - 0.1287).abs() < 0.001);
			}
			previous = value.abs();
		}
		assert_eq!(swipe.progress(), 0.);
		assert!(!swipe.advance(now + SLIDE));
	}
	swipe.settle(0.5, now, true);
	assert!(!swipe.advance(now));
	swipe.settle(-0.6, now, false);
	swipe.begin("pad", 3);
	assert!(!swipe.advance(now + SLIDE));
	assert_eq!(swipe.progress(), 0.);
}

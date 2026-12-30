use smithay::reexports::wayland_server::backend::ObjectId;
use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToneSample {
	pub luma: u16,
	pub spread: u16,
	pub hue: u16,
	pub chroma: u16,
}

pub const MIN_EVENT_DELTA: u16 = 50;
pub const SHARP_DELTA: u16 = 250;
pub const COOLDOWN: Duration = Duration::from_millis(150);
pub const INK_DARK_THRESHOLD: u16 = 420;
pub const INK_LIGHT_THRESHOLD: u16 = 580;

pub fn quantize_summary(
	mean_luma: f32,
	min_luma: f32,
	max_luma: f32,
	mean_chroma_x: f32,
	mean_chroma_y: f32,
) -> ToneSample {
	let luma = (mean_luma.clamp(0.0, 1.0) * 1000.0).round() as u16;
	let spread = ((max_luma - min_luma).clamp(0.0, 1.0) * 1000.0).round() as u16;
	let chroma = (mean_chroma_x.hypot(mean_chroma_y).clamp(0.0, 1.0) * 1000.0).round() as u16;
	let hue = if chroma == 0 {
		0
	} else {
		(mean_chroma_y
			.atan2(mean_chroma_x)
			.to_degrees()
			.rem_euclid(360.0)
			.round() as u16)
			% 360
	};
	ToneSample {
		luma,
		spread,
		hue,
		chroma,
	}
}

struct Entry {
	last_sent: ToneSample,
	last_time: Instant,
	ink_is_dark: bool,
}

pub struct ToneTracker {
	entries: HashMap<(ObjectId, u32), Entry>,
}

impl ToneTracker {
	pub fn new() -> Self {
		Self {
			entries: HashMap::new(),
		}
	}

	pub fn should_emit(
		&mut self,
		surface_id: ObjectId,
		region_id: u32,
		sample: ToneSample,
		now: Instant,
	) -> bool {
		let key = (surface_id, region_id);
		let entry = match self.entries.entry(key) {
			std::collections::hash_map::Entry::Vacant(vacant) => {
				vacant.insert(Entry {
					last_sent: sample,
					last_time: now,
					ink_is_dark: sample.luma >= 500,
				});
				return true;
			}
			std::collections::hash_map::Entry::Occupied(occupied) => occupied.into_mut(),
		};
		let last = entry.last_sent;
		let last_time = entry.last_time;
		let last_ink_dark = entry.ink_is_dark;

		let mut max_delta = sample.luma.abs_diff(last.luma);
		max_delta = max_delta.max(sample.spread.abs_diff(last.spread));
		max_delta = max_delta.max(sample.chroma.abs_diff(last.chroma));
		if sample.chroma > 0 && last.chroma > 0 {
			let diff = sample.hue.abs_diff(last.hue);
			let min_deg = diff.min(360 - diff);
			let hue_delta = (u32::from(min_deg) * 1000 / 360) as u16;
			max_delta = max_delta.max(hue_delta);
		}

		// Light backdrops (>= 580) take dark ink; dark backdrops (<= 420) take light ink.
		let mut new_ink_dark = last_ink_dark;
		if sample.luma <= INK_DARK_THRESHOLD {
			new_ink_dark = false;
		} else if sample.luma >= INK_LIGHT_THRESHOLD {
			new_ink_dark = true;
		}
		let ink_flipped = new_ink_dark != last_ink_dark;

		let cooldown_ok = now.saturating_duration_since(last_time) >= COOLDOWN;
		let emit = max_delta >= SHARP_DELTA
			|| (cooldown_ok && (max_delta >= MIN_EVENT_DELTA || ink_flipped));

		if emit {
			entry.last_sent = sample;
			entry.last_time = now;
			entry.ink_is_dark = new_ink_dark;
		}
		emit
	}

	pub fn retain_surfaces(&mut self, keep: impl Fn(&ObjectId) -> bool) {
		self.entries.retain(|(id, _), _| keep(id));
	}
}

impl Default for ToneTracker {
	fn default() -> Self {
		Self::new()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_tone_quantize_clamps_and_handles_neutral() {
		let s = quantize_summary(1.5, -0.5, 2.0, 0.0, 0.0);
		assert_eq!(s.luma, 1000);
		assert_eq!(s.spread, 1000);
		assert_eq!(s.chroma, 0);
		assert_eq!(s.hue, 0);
		let s2 = quantize_summary(-1.0, 0.0, 0.0, 0.0, 0.0);
		assert_eq!(s2.luma, 0);
		assert_eq!(s2.spread, 0);
	}

	#[test]
	fn test_tone_quantize_cartesian_hue_wraparound_near_red() {
		// average of +1 deg and -1 deg -> hue 0
		let x = 1.0_f32.to_radians().cos();
		let y_pos = 1.0_f32.to_radians().sin();
		let y_neg = (-1.0_f32).to_radians().sin();
		let mx = (x + x) / 2.0;
		let my = (y_pos + y_neg) / 2.0;
		let s = quantize_summary(0.5, 0.0, 0.0, mx, my);
		assert_eq!(s.hue, 0);
	}

	#[test]
	fn test_tone_tracker_hysteresis_and_cooldown() {
		let mut t = ToneTracker::new();
		let id = ObjectId::null();
		let base = ToneSample {
			luma: 500,
			spread: 0,
			hue: 0,
			chroma: 0,
		};
		let now = Instant::now();
		assert!(t.should_emit(id.clone(), 1, base, now));
		let small = ToneSample {
			luma: 510,
			spread: 0,
			hue: 0,
			chroma: 0,
		};
		assert!(!t.should_emit(id.clone(), 1, small, now));
		let med = ToneSample {
			luma: 560,
			spread: 0,
			hue: 0,
			chroma: 0,
		};
		assert!(!t.should_emit(id.clone(), 1, med, now));
		let later = now + COOLDOWN;
		assert!(t.should_emit(id.clone(), 1, med, later));
		let sharp = ToneSample {
			luma: 810,
			spread: 0,
			hue: 0,
			chroma: 0,
		};
		assert!(t.should_emit(id.clone(), 1, sharp, later));
	}

	#[test]
	fn test_tone_tracker_ink_deadband_prevents_oscillation() {
		let mut t = ToneTracker::new();
		let id = ObjectId::null();
		let base = ToneSample {
			luma: 500,
			spread: 0,
			hue: 0,
			chroma: 0,
		};
		let now = Instant::now();
		assert!(t.should_emit(id.clone(), 1, base, now));
		// oscillating 490..510 should never flip ink or emit
		for v in [490u16, 510, 495, 505] {
			let s = ToneSample {
				luma: v,
				spread: 0,
				hue: 0,
				chroma: 0,
			};
			assert!(!t.should_emit(id.clone(), 1, s, now + COOLDOWN));
		}
		// crossing thresholds emits
		let light = ToneSample {
			luma: 600,
			spread: 0,
			hue: 0,
			chroma: 0,
		};
		let t1 = now + COOLDOWN * 2;
		assert!(t.should_emit(id.clone(), 1, light, t1));
		let dark = ToneSample {
			luma: 400,
			spread: 0,
			hue: 0,
			chroma: 0,
		};
		let t2 = t1 + COOLDOWN;
		assert!(t.should_emit(id.clone(), 1, dark, t2));
	}
}

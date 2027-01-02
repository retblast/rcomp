use smithay::reexports::wayland_server::backend::ObjectId;
use std::collections::HashMap;

pub const MAX_INK_HINT_REQUESTS: usize = 64;
pub const MIN_RGB_DELTA: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum InkHintKind {
	BackdropRange = 0,
	#[expect(
		dead_code,
		reason = "mirrors meniscus_material_manager_v1::element_ink_hint_kind; compositor stays policy-free"
	)]
	SafeInk = 1,
	Insufficient = 2,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InkHintRequest {
	pub region_id: u32,
	pub revision: u32,
	pub rect: [f64; 4],
	pub min_ratio_x100: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InkHintSample {
	pub revision: u32,
	pub kind: InkHintKind,
	pub darkest_rgb: u32,
	pub lightest_rgb: u32,
	pub safe_rgb: u32,
	pub min_ratio_x100: u32,
}

pub fn pack_rgb(r: u8, g: u8, b: u8) -> u32 {
	(u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
}

pub fn encode_backdrop_range(revision: u32, darkest_rgb: u32, lightest_rgb: u32) -> InkHintSample {
	InkHintSample {
		revision,
		kind: InkHintKind::BackdropRange,
		darkest_rgb: darkest_rgb & 0x00FF_FFFF,
		lightest_rgb: lightest_rgb & 0x00FF_FFFF,
		safe_rgb: 0,
		min_ratio_x100: 0,
	}
}

pub fn encode_insufficient(revision: u32) -> InkHintSample {
	InkHintSample {
		revision,
		kind: InkHintKind::Insufficient,
		darkest_rgb: 0,
		lightest_rgb: 0,
		safe_rgb: 0,
		min_ratio_x100: 0,
	}
}

fn max_rgb_delta(a: u32, b: u32) -> u8 {
	let dr = (((a >> 16) & 0xFF) as u8).abs_diff(((b >> 16) & 0xFF) as u8);
	let dg = (((a >> 8) & 0xFF) as u8).abs_diff(((b >> 8) & 0xFF) as u8);
	let db = ((a & 0xFF) as u8).abs_diff((b & 0xFF) as u8);
	dr.max(dg).max(db)
}

pub struct InkHintTracker {
	entries: HashMap<(ObjectId, u32), InkHintSample>,
	coverage: HashMap<ObjectId, (u32, u32, u32)>,
}

impl InkHintTracker {
	pub fn new() -> Self {
		Self {
			entries: HashMap::new(),
			coverage: HashMap::new(),
		}
	}

	pub fn should_emit_coverage(
		&mut self,
		surface_id: ObjectId,
		revision: u32,
		sampled_count: u32,
		requested_count: u32,
	) -> bool {
		let value = (revision, sampled_count, requested_count);
		if self.coverage.get(&surface_id) == Some(&value) {
			return false;
		}
		self.coverage.insert(surface_id, value);
		true
	}

	pub fn should_emit(
		&mut self,
		surface_id: ObjectId,
		region_id: u32,
		sample: InkHintSample,
	) -> bool {
		let key = (surface_id, region_id);
		let Some(last) = self.entries.get_mut(&key) else {
			self.entries.insert(key, sample);
			return true;
		};

		let changed = sample.revision != last.revision
			|| sample.kind != last.kind
			|| match sample.kind {
				InkHintKind::BackdropRange => {
					max_rgb_delta(sample.darkest_rgb, last.darkest_rgb) >= MIN_RGB_DELTA
						|| max_rgb_delta(sample.lightest_rgb, last.lightest_rgb) >= MIN_RGB_DELTA
				}
				InkHintKind::SafeInk => {
					max_rgb_delta(sample.safe_rgb, last.safe_rgb) >= MIN_RGB_DELTA
						|| sample.min_ratio_x100 != last.min_ratio_x100
				}
				InkHintKind::Insufficient => false,
			};

		if changed {
			*last = sample;
		}
		changed
	}

	pub fn retain_surfaces(&mut self, keep: impl Fn(&ObjectId) -> bool) {
		self.entries.retain(|(id, _), _| keep(id));
		self.coverage.retain(|id, _| keep(id));
	}
}

impl Default for InkHintTracker {
	fn default() -> Self {
		Self::new()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_ink_hint_pack_rgb() {
		assert_eq!(pack_rgb(0x12, 0x34, 0x56), 0x0012_3456);
		assert_eq!(pack_rgb(0, 0, 0), 0);
		assert_eq!(pack_rgb(255, 255, 255), 0x00FF_FFFF);
	}

	#[test]
	fn test_ink_hint_encode_backdrop_range_and_insufficient() {
		let range = encode_backdrop_range(7, 0xFF10_2030, 0xFFE0_F0FF);
		assert_eq!(range.revision, 7);
		assert_eq!(range.kind, InkHintKind::BackdropRange);
		assert_eq!(range.darkest_rgb, 0x0010_2030);
		assert_eq!(range.lightest_rgb, 0x00E0_F0FF);
		assert_eq!(range.safe_rgb, 0);
		assert_eq!(range.min_ratio_x100, 0);

		let ins = encode_insufficient(9);
		assert_eq!(ins.revision, 9);
		assert_eq!(ins.kind, InkHintKind::Insufficient);
		assert_eq!(ins.darkest_rgb, 0);
		assert_eq!(ins.lightest_rgb, 0);
		assert_eq!(ins.safe_rgb, 0);
		assert_eq!(ins.min_ratio_x100, 0);
	}

	#[test]
	fn test_ink_hint_tracker_dedup_and_revision() {
		let mut tracker = InkHintTracker::new();
		let id = ObjectId::null();
		let s1 = encode_backdrop_range(1, pack_rgb(10, 20, 30), pack_rgb(200, 210, 220));
		assert!(tracker.should_emit(id.clone(), 42, s1));

		// Unchanged sample or sub-threshold delta does not emit.
		assert!(!tracker.should_emit(id.clone(), 42, s1));
		let tiny = encode_backdrop_range(1, pack_rgb(11, 20, 30), pack_rgb(200, 210, 220));
		assert!(!tracker.should_emit(id.clone(), 42, tiny));

		// Delta >= MIN_RGB_DELTA emits.
		let shifted = encode_backdrop_range(1, pack_rgb(12, 20, 30), pack_rgb(200, 210, 220));
		assert!(tracker.should_emit(id.clone(), 42, shifted));

		// Revision change always re-emits even with identical RGB.
		let next_rev = encode_backdrop_range(2, pack_rgb(12, 20, 30), pack_rgb(200, 210, 220));
		assert!(tracker.should_emit(id.clone(), 42, next_rev));

		// Kind change always emits; repeated insufficient does not.
		let ins = encode_insufficient(2);
		assert!(tracker.should_emit(id.clone(), 42, ins));
		assert!(!tracker.should_emit(id.clone(), 42, ins));
	}

	#[test]
	fn test_ink_hint_tracker_retain_surfaces() {
		let mut tracker = InkHintTracker::new();
		let id = ObjectId::null();
		let sample = encode_insufficient(1);
		assert!(tracker.should_emit(id.clone(), 1, sample));
		tracker.retain_surfaces(|_| false);
		assert!(tracker.should_emit(id, 1, sample));
	}
}

//! Immutable, hash-keyed Meniscus v5 FX, motion, and shadow profiles.
//!
//! Each client connection owns a bounded table (cap 64 per category). All
//! numeric fields are clamped to safe compositor bounds on insert.
use std::collections::HashMap;

pub const MAX_PROFILES_PER_CLIENT: usize = 64;
const MAX_DURATION_MS: u32 = 5_000;

fn clamp_finite(value: f64, min: f64, max: f64) -> f64 {
	if value.is_finite() {
		value.clamp(min, max)
	} else {
		min
	}
}

/// Parse `#rrggbb` into normalized `[r, g, b]` channels.
pub fn parse_hex_rgb(color: &str) -> Option<[f32; 3]> {
	let hex = color.strip_prefix('#')?;
	if hex.len() != 6 || !hex.is_ascii() {
		return None;
	}
	let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
	let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
	let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
	Some([
		f32::from(r) / 255.0,
		f32::from(g) / 255.0,
		f32::from(b) / 255.0,
	])
}

/// Compute axis-aligned `[x, y, width, height]` bounds for a 4-corner quad.
pub fn quad_bounds(corners: [[f64; 2]; 4]) -> Option<[f64; 4]> {
	if !corners.iter().all(|[x, y]| x.is_finite() && y.is_finite()) {
		return None;
	}
	let mut min_x = f64::INFINITY;
	let mut min_y = f64::INFINITY;
	let mut max_x = f64::NEG_INFINITY;
	let mut max_y = f64::NEG_INFINITY;
	for [x, y] in corners {
		min_x = min_x.min(x);
		min_y = min_y.min(y);
		max_x = max_x.max(x);
		max_y = max_y.max(y);
	}
	let width = max_x - min_x;
	let height = max_y - min_y;
	(width > 0.0 && height > 0.0).then_some([min_x, min_y, width, height])
}

#[derive(Clone, Debug, PartialEq)]
pub struct FxProfile {
	pub hash: u32,
	pub kind: u32,
	pub refraction_px: f32,
	pub chromatic_fringe: f32,
	pub absorption: f32,
	pub press_shade: f32,
	pub rest_x: f32,
	pub rest_y: f32,
	pub rim_reach: f32,
	pub halo_radius: f32,
	pub halo_opacity: f32,
	pub rim_opacity: f32,
	pub nested_rim_opacity: f32,
	pub move_duration_ms: u32,
	pub rest_duration_ms: u32,
	pub blur_levels: u32,
	pub prefs: u32,
	pub compositor_owned: bool,
}

impl FxProfile {
	#[expect(
		clippy::too_many_arguments,
		reason = "mirrors meniscus_material_manager_v1::set_profile fields"
	)]
	pub fn new(
		hash: u32,
		kind: u32,
		refraction_px: f64,
		chromatic_fringe: f64,
		absorption: f64,
		press_shade: f64,
		rest_x: f64,
		rest_y: f64,
		rim_reach: f64,
		halo_radius: f64,
		halo_opacity: f64,
		rim_opacity: f64,
		nested_rim_opacity: f64,
		move_duration_ms: u32,
		rest_duration_ms: u32,
		blur_levels: u32,
		prefs: u32,
		compositor_owned: u32,
	) -> Self {
		Self {
			hash,
			kind,
			refraction_px: clamp_finite(refraction_px, 0.0, 64.0) as f32,
			chromatic_fringe: clamp_finite(chromatic_fringe, 0.0, 2.0) as f32,
			absorption: clamp_finite(absorption, 0.0, 1.0) as f32,
			press_shade: clamp_finite(press_shade, 0.0, 1.0) as f32,
			rest_x: clamp_finite(rest_x, 0.0, 1.0) as f32,
			rest_y: clamp_finite(rest_y, 0.0, 1.0) as f32,
			rim_reach: clamp_finite(rim_reach, 0.0, 512.0) as f32,
			halo_radius: clamp_finite(halo_radius, 0.0, 512.0) as f32,
			halo_opacity: clamp_finite(halo_opacity, 0.0, 1.0) as f32,
			rim_opacity: clamp_finite(rim_opacity, 0.0, 1.0) as f32,
			nested_rim_opacity: clamp_finite(nested_rim_opacity, 0.0, 1.0) as f32,
			move_duration_ms: move_duration_ms.min(MAX_DURATION_MS),
			rest_duration_ms: rest_duration_ms.min(MAX_DURATION_MS),
			blur_levels,
			prefs,
			compositor_owned: compositor_owned != 0,
		}
	}
}

#[derive(Clone, Debug, PartialEq)]
pub struct MotionProfile {
	pub hash: u32,
	pub duration_ms: u32,
	pub curve: u32,
	pub x1: f32,
	pub y1: f32,
	pub x2: f32,
	pub y2: f32,
	pub omega: f32,
	pub damping: f32,
	pub reduced_motion: u32,
}

impl MotionProfile {
	#[expect(
		clippy::too_many_arguments,
		reason = "mirrors meniscus_material_manager_v1::set_motion_profile fields"
	)]
	pub fn new(
		hash: u32,
		duration_ms: u32,
		curve: u32,
		x1: f64,
		y1: f64,
		x2: f64,
		y2: f64,
		omega: f64,
		damping: f64,
		reduced_motion: u32,
	) -> Self {
		Self {
			hash,
			duration_ms: duration_ms.min(MAX_DURATION_MS),
			curve,
			x1: clamp_finite(x1, -4.0, 4.0) as f32,
			y1: clamp_finite(y1, -4.0, 4.0) as f32,
			x2: clamp_finite(x2, -4.0, 4.0) as f32,
			y2: clamp_finite(y2, -4.0, 4.0) as f32,
			omega: clamp_finite(omega, 0.0, 200.0) as f32,
			damping: clamp_finite(damping, 0.0, 200.0) as f32,
			reduced_motion,
		}
	}
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShadowProfile {
	pub hash: u32,
	pub offset_x: f32,
	pub offset_y: f32,
	pub sigma: f32,
	pub spread: f32,
	pub color_rgb: [f32; 3],
	pub focused_opacity: f32,
	pub unfocused_opacity: f32,
}

impl ShadowProfile {
	#[expect(
		clippy::too_many_arguments,
		reason = "mirrors meniscus_material_manager_v1::set_shadow_profile fields"
	)]
	pub fn new(
		hash: u32,
		offset_x: f64,
		offset_y: f64,
		sigma: f64,
		spread: f64,
		color: &str,
		focused_opacity: f64,
		unfocused_opacity: f64,
	) -> Self {
		Self {
			hash,
			offset_x: clamp_finite(offset_x, -128.0, 128.0) as f32,
			offset_y: clamp_finite(offset_y, -128.0, 128.0) as f32,
			sigma: clamp_finite(sigma, 0.0, 128.0) as f32,
			spread: clamp_finite(spread, -64.0, 64.0) as f32,
			color_rgb: parse_hex_rgb(color).unwrap_or([0.0, 0.0, 0.0]),
			focused_opacity: clamp_finite(focused_opacity, 0.0, 1.0) as f32,
			unfocused_opacity: clamp_finite(unfocused_opacity, 0.0, 1.0) as f32,
		}
	}
}

#[derive(Default)]
pub struct ProfileTable {
	fx: HashMap<String, FxProfile>,
	motion: HashMap<String, MotionProfile>,
	shadow: HashMap<String, ShadowProfile>,
}

impl ProfileTable {
	/// Insert an FX profile if `id` is new and the table is under the cap.
	/// Re-sending the same `(id, hash)` is a no-op.
	pub fn insert_fx(&mut self, id: String, profile: FxProfile) {
		if let Some(existing) = self.fx.get(&id) {
			if existing.hash == profile.hash {
				return;
			}
			return;
		}
		if self.fx.len() < MAX_PROFILES_PER_CLIENT {
			self.fx.insert(id, profile);
		}
	}

	pub fn insert_motion(&mut self, id: String, profile: MotionProfile) {
		if self.motion.contains_key(&id) {
			return;
		}
		if self.motion.len() < MAX_PROFILES_PER_CLIENT {
			self.motion.insert(id, profile);
		}
	}

	pub fn insert_shadow(&mut self, id: String, profile: ShadowProfile) {
		if self.shadow.contains_key(&id) {
			return;
		}
		if self.shadow.len() < MAX_PROFILES_PER_CLIENT {
			self.shadow.insert(id, profile);
		}
	}

	#[cfg_attr(
		not(test),
		expect(
			dead_code,
			reason = "profile lookups are used by tests now and by the v5 shader/shadow pass"
		)
	)]
	pub fn fx(&self, id: &str) -> Option<&FxProfile> {
		self.fx.get(id)
	}

	#[cfg_attr(
		not(test),
		expect(
			dead_code,
			reason = "profile lookups are used by tests now and by the v5 motion pass"
		)
	)]
	pub fn motion(&self, id: &str) -> Option<&MotionProfile> {
		self.motion.get(id)
	}

	#[cfg_attr(
		not(test),
		expect(
			dead_code,
			reason = "profile lookups are used by tests now and by the v5 shadow pass"
		)
	)]
	pub fn shadow(&self, id: &str) -> Option<&ShadowProfile> {
		self.shadow.get(id)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_profiles_safety_clamping_and_immutability() {
		let mut table = ProfileTable::default();
		let p1 = FxProfile::new(
			42, 1, 999.0, -5.0, 2.0, 3.0, -1.0, 2.0, 999.0, 999.0, 4.0, -2.0, 5.0, 99_999, 99_999,
			1, 0, 1,
		);
		assert_eq!(p1.refraction_px, 64.0);
		assert_eq!(p1.chromatic_fringe, 0.0);
		assert_eq!(p1.absorption, 1.0);
		assert_eq!(p1.press_shade, 1.0);
		assert_eq!(p1.rest_x, 0.0);
		assert_eq!(p1.rest_y, 1.0);
		assert_eq!(p1.move_duration_ms, MAX_DURATION_MS);
		assert!(p1.compositor_owned);

		table.insert_fx("glass".into(), p1.clone());
		// Same id with a different hash must remain immutable.
		let p2 = FxProfile::new(
			99, 2, 1.0, 0.0, 0.0, 0.0, 0.5, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 100, 100, 1, 0, 0,
		);
		table.insert_fx("glass".into(), p2);
		assert_eq!(table.fx("glass"), Some(&p1));
	}

	#[test]
	fn test_profiles_table_cap() {
		let mut table = ProfileTable::default();
		for i in 0..(MAX_PROFILES_PER_CLIENT + 10) {
			table.insert_fx(
				format!("p{i}"),
				FxProfile::new(
					i as u32, 1, 1.0, 0.0, 0.0, 0.0, 0.5, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 100, 100,
					1, 0, 0,
				),
			);
		}
		assert_eq!(table.fx.len(), MAX_PROFILES_PER_CLIENT);
	}

	#[test]
	fn test_profiles_parse_hex_and_quad_bounds() {
		assert_eq!(parse_hex_rgb("#0080ff"), Some([0.0, 128.0 / 255.0, 1.0]));
		assert_eq!(parse_hex_rgb("0080ff"), None);
		assert_eq!(parse_hex_rgb("#zzzzzz"), None);
		assert_eq!(
			quad_bounds([[10.0, 20.0], [50.0, 22.0], [48.0, 60.0], [8.0, 58.0]]),
			Some([8.0, 20.0, 42.0, 40.0])
		);
		assert_eq!(
			quad_bounds([[0.0, 0.0], [0.0, 0.0], [0.0, 0.0], [0.0, 0.0]]),
			None
		);
		assert_eq!(
			quad_bounds([[f64::NAN, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]]),
			None
		);
	}

	#[test]
	fn test_profiles_motion_and_shadow_clamping() {
		let mut table = ProfileTable::default();
		table.insert_motion(
			"spring".into(),
			MotionProfile::new(7, 99_999, 2, 0.0, 0.0, 0.0, 0.0, 999.0, -5.0, 0),
		);
		let m = table.motion("spring");
		assert_eq!(m.map(|v| v.duration_ms), Some(MAX_DURATION_MS));
		assert_eq!(m.map(|v| v.omega), Some(200.0));
		assert_eq!(m.map(|v| v.damping), Some(0.0));

		table.insert_shadow(
			"win".into(),
			ShadowProfile::new(11, 200.0, -200.0, 300.0, 100.0, "#102030", 1.5, -0.5),
		);
		let s = table.shadow("win");
		assert_eq!(s.map(|v| v.offset_x), Some(128.0));
		assert_eq!(s.map(|v| v.offset_y), Some(-128.0));
		assert_eq!(s.map(|v| v.sigma), Some(128.0));
		assert_eq!(s.map(|v| v.spread), Some(64.0));
		assert_eq!(s.map(|v| v.focused_opacity), Some(1.0));
		assert_eq!(s.map(|v| v.unfocused_opacity), Some(0.0));
	}
}

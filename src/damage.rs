//! Physical damage for the single, untransformed nested surface.
use smithay::wayland::compositor::Damage;
#[cfg(test)]
use smithay::wayland::compositor::SurfaceAttributes;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Rect(pub i32, pub i32, pub i32, pub i32);

impl Rect {
	fn clip(self, w: i32, h: i32) -> Option<Self> {
		let Self(x, y, width, height) = self;
		let right = x.saturating_add(width).min(w);
		let bottom = y.saturating_add(height).min(h);
		let left = x.max(0);
		let top = y.max(0);
		(right > left && bottom > top).then(|| Self(left, top, right - left, bottom - top))
	}
}

pub fn regions(changes: &[Damage], size: (i32, i32), full: bool) -> Vec<Rect> {
	let (w, h) = size;
	let all = Rect(0, 0, w, h);
	// Cap the number of requests forwarded per commit.
	if full || changes.is_empty() || changes.len() > 32 {
		return vec![all];
	}
	changes
		.iter()
		.filter_map(|d| {
			let r = match d {
				Damage::Buffer(r) => Rect(r.loc.x, r.loc.y, r.size.w, r.size.h),
				Damage::Surface(r) => Rect(r.loc.x, r.loc.y, r.size.w, r.size.h),
			};
			r.clip(w, h)
		})
		.collect()
}
/// Extract committed surface damage rects from Smithay surface attributes.
///
/// Buffer-local and surface-local damage are both converted to the same
/// buffer-coordinate rectangle list. Rects are clamped to `size`. A full
/// surface damage is returned when the buffer changed size/scale/transform,
/// or when damage is empty or missing.
#[cfg(test)]
pub fn committed_damage(
	attrs: &SurfaceAttributes,
	size: (i32, i32),
	buffer_changed: bool,
) -> Vec<Rect> {
	let full = buffer_changed
		|| attrs.damage.is_empty()
		|| attrs.buffer_scale != 1
		|| attrs.buffer_transform
			!= smithay::reexports::wayland_server::protocol::wl_output::Transform::Normal;
	regions(&attrs.damage, size, full)
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn clips_edges_without_overflow() {
		assert_eq!(Rect(-4, -2, 8, 8).clip(7, 7), Some(Rect(0, 0, 4, 6)));
		assert_eq!(
			Rect(1, 2, i32::MAX, i32::MAX).clip(800, 600),
			Some(Rect(1, 2, 799, 598))
		);
		assert_eq!(Rect(i32::MIN, 0, 1, 1).clip(1, 1), None);
		assert_eq!(Rect(0, 0, 0, 1).clip(1, 1), None);
	}
	#[test]
	fn a_new_buffer_size_forces_full_damage() {
		let d = Damage::Buffer(smithay::utils::Rectangle::new((2, 3).into(), (4, 5).into()));
		assert_eq!(
			regions(std::slice::from_ref(&d), (80, 60), true),
			[Rect(0, 0, 80, 60)]
		);
		assert_eq!(
			regions(std::slice::from_ref(&d), (80, 60), false),
			[Rect(2, 3, 4, 5)]
		);
		assert_eq!(
			regions(
				&std::array::from_fn::<_, 33, _>(|_| Damage::Buffer(Default::default())),
				(80, 60),
				false
			),
			[Rect(0, 0, 80, 60)]
		);
	}
	#[test]
	fn test_damage_committed_partial() {
		let mut attrs = SurfaceAttributes::default();
		attrs
			.damage
			.push(Damage::Buffer(smithay::utils::Rectangle::new(
				(2, 3).into(),
				(4, 5).into(),
			)));
		assert_eq!(
			committed_damage(&attrs, (80, 60), false),
			vec![Rect(2, 3, 4, 5)]
		);
	}
	#[test]
	fn test_damage_committed_empty_fallback() {
		let attrs = SurfaceAttributes::default();
		assert_eq!(
			committed_damage(&attrs, (80, 60), false),
			vec![Rect(0, 0, 80, 60)]
		);
	}
	#[test]
	fn test_damage_committed_multi_rect_union() {
		let mut attrs = SurfaceAttributes::default();
		attrs
			.damage
			.push(Damage::Buffer(smithay::utils::Rectangle::new(
				(0, 0).into(),
				(4, 4).into(),
			)));
		attrs
			.damage
			.push(Damage::Surface(smithay::utils::Rectangle::new(
				(10, 10).into(),
				(5, 5).into(),
			)));
		assert_eq!(
			committed_damage(&attrs, (80, 60), false),
			vec![Rect(0, 0, 4, 4), Rect(10, 10, 5, 5)]
		);
	}
	#[test]
	fn test_damage_committed_buffer_resize_full() {
		let mut attrs = SurfaceAttributes::default();
		attrs
			.damage
			.push(Damage::Buffer(smithay::utils::Rectangle::new(
				(2, 3).into(),
				(4, 5).into(),
			)));
		assert_eq!(
			committed_damage(&attrs, (80, 60), true),
			vec![Rect(0, 0, 80, 60)]
		);
	}
}

//! Physical damage for the single, untransformed nested surface.
use smithay::wayland::compositor::Damage;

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
}

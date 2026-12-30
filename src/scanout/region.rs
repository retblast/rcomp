//! Physical damage in the retained Vulkan output and the two KMS buffers.
use wgpu::{Extent3d, Origin3d};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Region {
	pub x: u32,
	pub y: u32,
	pub right: u32,
	pub bottom: u32,
}
impl Region {
	pub fn full(size: Extent3d) -> Self {
		Self {
			x: 0,
			y: 0,
			right: size.width,
			bottom: size.height,
		}
	}
	pub fn footprint(self, [width, height]: [u32; 2]) -> Self {
		Self {
			right: self.right.min(self.x.saturating_add(width)),
			bottom: self.bottom.min(self.y.saturating_add(height)),
			..self
		}
	}
	/// Clip all four edges without stretching the child's viewport.
	pub fn clip_child(self, mut blit: crate::scale::Blit) -> Option<crate::scale::Blit> {
		for (axis, (start, end)) in [(self.x, self.right), (self.y, self.bottom)]
			.into_iter()
			.enumerate()
		{
			let origin = i64::from(blit.origin[axis]);
			let left = origin.max(i64::from(start));
			let right =
				(origin + i64::from(blit.dst[axis].min(blit.clip[axis]))).min(i64::from(end));
			if left >= right {
				return None;
			}
			let ratio = blit.src[axis + 2] / blit.dst[axis] as f32;
			blit.src[axis] += (left - origin) as f32 * ratio;
			blit.src[axis + 2] = (right - left) as f32 * ratio;
			blit.origin[axis] = left as i32;
			blit.dst[axis] = (right - left) as u32;
		}
		blit.clip = blit.dst;
		Some(blit)
	}
	pub fn intersects(self, other: Self) -> bool {
		self.x < other.right
			&& self.right > other.x
			&& self.y < other.bottom
			&& self.bottom > other.y
	}
	pub fn union(self, other: Self) -> Self {
		Self {
			x: self.x.min(other.x),
			y: self.y.min(other.y),
			right: self.right.max(other.right),
			bottom: self.bottom.max(other.bottom),
		}
	}
	/// Subtract `other` from `self`, returning up to four disjoint pieces.
	pub fn subtract(self, other: Self) -> Vec<Self> {
		if !self.intersects(other) {
			return vec![self];
		}
		let mut out = Vec::new();
		let push = |out: &mut Vec<Self>, x: u32, y: u32, right: u32, bottom: u32| {
			if right > x && bottom > y {
				out.push(Self {
					x,
					y,
					right,
					bottom,
				});
			}
		};
		push(
			&mut out,
			self.x,
			self.y,
			self.right,
			other.y.min(self.bottom),
		);
		push(
			&mut out,
			self.x,
			other.bottom.max(self.y),
			self.right,
			self.bottom,
		);
		push(
			&mut out,
			self.x,
			self.y.max(other.y),
			other.x.min(self.right),
			self.bottom.min(other.bottom),
		);
		push(
			&mut out,
			other.right.max(self.x),
			self.y.max(other.y),
			self.right,
			self.bottom.min(other.bottom),
		);
		out
	}
	/// Make `rects` pairwise disjoint by subtracting earlier rects from later ones.
	pub fn disjoint(rects: &[Self]) -> Vec<Self> {
		let mut out: Vec<Self> = Vec::new();
		for rect in rects {
			let mut pieces = vec![*rect];
			for kept in &out {
				pieces = pieces.into_iter().flat_map(|p| p.subtract(*kept)).collect();
			}
			out.extend(pieces);
		}
		out
	}
	pub fn origin(self) -> Origin3d {
		Origin3d {
			x: self.x,
			y: self.y,
			z: 0,
		}
	}
	pub fn size(self) -> Extent3d {
		Extent3d {
			width: self.right - self.x,
			height: self.bottom - self.y,
			depth_or_array_layers: 1,
		}
	}
}

#[derive(Default)]
pub(super) struct History {
	primed: bool,
	previous: [Option<Region>; 2],
	current: Option<Region>,
	overlay_history: [Option<Region>; 3],
}
impl History {
	pub fn add(&mut self, rect: Region) {
		self.current = Some(self.current.map_or(rect, |r| r.union(rect)));
	}
	pub fn invalidate(&mut self) {
		self.primed = false;
		self.previous = [None, None];
		self.current = None;
		self.overlay_history = [None, None, None];
	}
	pub fn advance(&mut self, size: Extent3d, overlay: Option<Region>) -> Region {
		// With triple buffering, the next back buffer last appeared three
		// presentations ago. It must receive the last two frames of damage
		// plus current damage and the matching overlay footprints.
		let full = Region::full(size);
		let current = self.current.take();
		let old_overlay = self.overlay_history[2];
		let mid_overlay = self.overlay_history[1];
		let prev_overlay = self.overlay_history[0];
		self.overlay_history = [overlay, self.overlay_history[0], self.overlay_history[1]];
		if !self.primed {
			self.primed = true;
			// Prime all three KMS buffers so none display uninitialized memory.
			self.previous = [Some(full), Some(full)];
			return full;
		}
		if current.is_none()
			&& overlay.is_none()
			&& prev_overlay.is_none()
			&& mid_overlay.is_none()
			&& old_overlay.is_none()
		{
			self.previous = [Some(full), Some(full)];
			return full;
		}
		let prev1 = self.previous[1];
		let prev0 = self.previous[0];
		self.previous = [current, prev0];
		let mut out: Option<Region> = None;
		for region in [
			prev1,
			prev0,
			current,
			old_overlay,
			mid_overlay,
			prev_overlay,
			overlay,
		]
		.into_iter()
		.flatten()
		{
			out = Some(out.map_or(region, |r| r.union(region)));
		}
		out.unwrap_or(full)
	}
}

#[test]
fn test_region_clip_child_offset_viewport_and_tile_edges() {
	let tile = Region {
		x: 20,
		y: 30,
		right: 100,
		bottom: 90,
	};
	let child = crate::scale::Blit {
		opaque: false,
		origin: [12, 26],
		dst: [100, 80],
		clip: [100, 80],
		src: [4., 8., 150., 120.],
	};
	assert_eq!(
		tile.clip_child(child),
		Some(crate::scale::Blit {
			origin: [20, 30],
			dst: [80, 60],
			clip: [80, 60],
			src: [16., 14., 120., 90.],
			..child
		})
	);
	assert_eq!(
		tile.clip_child(crate::scale::Blit {
			origin: [100, 30],
			..child
		}),
		None
	);
}

#[test]
fn test_region_alternating_buffers_and_overlay() {
	let mut history = History::default();
	let size = Extent3d {
		width: 1280,
		height: 800,
		depth_or_array_layers: 1,
	};
	let full = Region::full(size);
	let left = Region {
		x: 13,
		y: 13,
		right: 633,
		bottom: 787,
	};
	let right = Region {
		x: 647,
		right: 1267,
		..left
	};
	let cur_a = Region {
		x: 100,
		y: 100,
		right: 132,
		bottom: 132,
	};
	let cur_b = Region {
		x: 110,
		y: 105,
		right: 142,
		bottom: 137,
	};
	// First three frames return full so all three KMS buffers are initialized.
	history.add(left);
	assert_eq!(history.advance(size, None), full);
	history.add(left);
	assert_eq!(history.advance(size, None), full);
	history.add(left);
	assert_eq!(history.advance(size, None), full);
	// Triple-buffered damage includes the previous two frames plus current.
	history.add(left);
	assert_eq!(history.advance(size, None), left);
	history.add(right);
	assert_eq!(history.advance(size, None), left.union(right));
	history.add(right);
	assert_eq!(history.advance(size, None), left.union(right));
	history.add(right);
	assert_eq!(history.advance(size, None), right);
	// Cursor-only frames track small overlay rects instead of forcing full damage.
	assert_eq!(history.advance(size, Some(cur_a)), right.union(cur_a));
	assert_eq!(
		history.advance(size, Some(cur_b)),
		right.union(cur_a).union(cur_b)
	);
	assert_eq!(history.advance(size, Some(cur_a)), cur_a.union(cur_b));
	// Empty advance (no damage, no overlay, no old overlay) returns full.
	history.invalidate();
	assert_eq!(history.advance(size, None), full);
	history.add(left);
	assert_eq!(history.advance(size, None), full);
	history.add(left);
	assert_eq!(history.advance(size, None), full);
	history.add(left);
	assert_eq!(history.advance(size, None), left);
	assert_eq!(history.advance(size, None), full);
	// invalidate() forces full on the next advance.
	history.invalidate();
	history.add(left);
	assert_eq!(history.advance(size, None), full);
}

#[test]
fn test_region_advance_full_composition_with_fixed_cursor() {
	let mut history = History::default();
	let size = Extent3d {
		width: 1280,
		height: 800,
		depth_or_array_layers: 1,
	};
	let full = Region::full(size);
	let tile = Region {
		x: 13,
		y: 13,
		right: 633,
		bottom: 787,
	};
	let cursor = Some(Region {
		x: 700,
		y: 100,
		right: 732,
		bottom: 132,
	});
	let scoped = Region { right: 732, ..tile };

	// Prime the ring and confirm that tile damage is scoped with the cursor.
	for _ in 0..3 {
		history.add(tile);
		assert_eq!(history.advance(size, cursor), full);
	}
	history.add(tile);
	assert_eq!(history.advance(size, cursor), scoped);

	// A full composition must reach each buffer before damage is scoped again.
	history.add(full);
	assert_eq!(history.advance(size, cursor), full);
	for _ in 0..2 {
		history.add(tile);
		assert_eq!(history.advance(size, cursor), full);
	}
	history.add(tile);
	assert_eq!(history.advance(size, cursor), scoped);
}

#[test]
fn test_region_tile_footprints_clip_and_clear_old_pixels() {
	let tile = Region {
		x: 13,
		y: 13,
		right: 633,
		bottom: 787,
	};
	let old = tile.footprint([333, 167]);
	let new = tile.footprint([167, 333]);
	assert_eq!(
		old.union(new),
		Region {
			right: 346,
			bottom: 346,
			..tile
		}
	);
	assert_eq!(tile.footprint([u32::MAX; 2]), tile);
}

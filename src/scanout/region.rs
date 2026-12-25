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
	pub fn union(self, other: Self) -> Self {
		Self {
			x: self.x.min(other.x),
			y: self.y.min(other.y),
			right: self.right.max(other.right),
			bottom: self.bottom.max(other.bottom),
		}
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
	previous: Option<Region>,
	current: Option<Region>,
	overlay_history: [Option<Region>; 2],
}
impl History {
	pub fn add(&mut self, rect: Region) {
		self.current = Some(self.current.map_or(rect, |r| r.union(rect)));
	}
	pub fn invalidate(&mut self) {
		self.primed = false;
		self.previous = None;
		self.current = None;
		self.overlay_history = [None, None];
	}
	pub fn advance(&mut self, size: Extent3d, overlay: Option<Region>) -> Region {
		// The next back buffer last appeared two presentations ago. It must
		// receive both changes plus the overlay footprints from two frames ago
		// and this frame.
		let full = Region::full(size);
		let current = self.current.take();
		let old_overlay = self.overlay_history[1];
		self.overlay_history = [overlay, self.overlay_history[0]];
		if !self.primed {
			self.primed = true;
			// Both KMS back buffers start uninitialized; force full damage on the
			// second call as well so the alternate buffer is fully populated.
			self.previous = Some(full);
			return full;
		}
		if current.is_none() && overlay.is_none() && old_overlay.is_none() {
			self.previous = Some(full);
			return full;
		}
		let prev = std::mem::replace(&mut self.previous, current);
		let mut out: Option<Region> = None;
		for region in [prev, current, old_overlay, overlay].into_iter().flatten() {
			out = Some(out.map_or(region, |r| r.union(region)));
		}
		out.unwrap_or(full)
	}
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
	// First two frames return full so both alternating KMS buffers are initialized.
	history.add(left);
	assert_eq!(history.advance(size, None), full);
	history.add(left);
	assert_eq!(history.advance(size, None), full);
	// Alternating left/right app damage with no overlay.
	history.add(left);
	assert_eq!(history.advance(size, None), left);
	history.add(right);
	assert_eq!(history.advance(size, None), left.union(right));
	history.add(right);
	assert_eq!(history.advance(size, None), right);
	// Cursor-only frames track small overlay rects instead of forcing full damage.
	assert_eq!(history.advance(size, Some(cur_a)), right.union(cur_a));
	assert_eq!(history.advance(size, Some(cur_b)), cur_b);
	assert_eq!(history.advance(size, Some(cur_a)), cur_a);
	// Empty advance (no damage, no overlay, no old overlay) returns full.
	history.invalidate();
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

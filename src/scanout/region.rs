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
	previous: Option<Region>,
	current: Option<Region>,
}
impl History {
	pub fn add(&mut self, rect: Region) {
		self.current = Some(self.current.map_or(rect, |r| r.union(rect)));
	}
	pub fn advance(&mut self, size: Extent3d, overlay: bool) -> Region {
		// The next back buffer last appeared two presentations ago. It must
		// receive both changes. Overlay motion and layout changes invalidate it.
		let full = Region::full(size);
		let current = self.current.take().filter(|_| !overlay).unwrap_or(full);
		self.previous
			.replace(current)
			.unwrap_or(full)
			.union(current)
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
	for (damage, overlay, expected) in [
		(left, false, full),
		(left, false, left),
		(right, false, left.union(right)),
		(right, false, right),
		(right, true, full),
		(left, false, full),
	] {
		history.add(damage);
		assert_eq!(history.advance(size, overlay), expected);
	}
	assert_eq!(history.advance(size, false), full);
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

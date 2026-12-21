//! Only opaque pixels above a floating window can hide its idle inhibitor.
use crate::outputs::{Parked, Scene};
use smithay::{
	backend::allocator::Buffer,
	reexports::wayland_server::protocol::wl_surface::WlSurface,
	utils::{Physical, Rectangle},
};

type Area = Rectangle<i32, Physical>;

fn visible(area: Area, covers: impl Iterator<Item = (Area, bool)>) -> bool {
	let mut remaining = Vec::new();
	for (cover, opaque) in covers {
		if !opaque || !area.overlaps(cover) {
			continue;
		}
		if cover.contains_rect(area) {
			return false;
		}
		if remaining.is_empty() {
			remaining.push(area);
		}
		remaining = Area::subtract_rects_many_in_place(remaining, [cover]);
		if remaining.is_empty() {
			return false;
		}
		// Bound fragmentation on complex stacks. Keep the inhibitor if unsure.
		if remaining.len() > 256 {
			return true;
		}
	}
	true
}

pub(super) fn window(scene: &Scene, parked: &[Parked], surface: &WlSurface) -> bool {
	if !scene.floating {
		return scene.contains(surface);
	}
	let Some(index) = scene.tiles.iter().position(|(s, _)| s == surface) else {
		return false;
	};
	if index + 1 == scene.tiles.len() {
		return true;
	}
	let image = |(s, rect): &(WlSurface, crate::tiling::Rect)| {
		let (frame, direct) = if scene.mapped.as_ref() == Some(s) {
			(&scene.frame, &scene.direct)
		} else {
			let p = parked.iter().find(|p| p.surface == *s)?;
			(&p.frame, &p.direct)
		};
		let (w, h) = direct
			.as_ref()
			.map(|d| (d.dma.width(), d.dma.height()))
			.or_else(|| frame.as_ref().map(|(w, h, _)| (*w, *h)))?;
		let blit = scene.surface_blit(s, w, h)?;
		let mut area = scene.scale.tile_bounds(*rect);
		area.size.w = area.size.w.min(i32::try_from(blit.dst[0]).ok()?);
		area.size.h = area.size.h.min(i32::try_from(blit.dst[1]).ok()?);
		Some((area, blit.opaque))
	};
	let Some((target, _)) = image(&scene.tiles[index]) else {
		return true;
	};
	visible(
		target,
		scene.tiles[index + 1..].iter().rev().filter_map(image),
	)
}

#[test]
fn test_idle_float_opaque_union_and_visible_sliver() {
	let area = |x, w| Area::new((x, 5).into(), (w, 20).into());
	let target = area(10, 30);
	let left = (area(0, 20), true);
	let right = (area(20, 25), true);
	assert!(!visible(target, [left, right].into_iter()));
	assert!(visible(target, [left, (area(21, 25), true)].into_iter()));
	assert!(visible(target, [left, (right.0, false)].into_iter()));
	assert!(!visible(target, [(target, true)].into_iter()));
}

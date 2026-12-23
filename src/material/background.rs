//! Standard background blur for clients that supply a surface-local mask.
use super::{App, Blit, Material, SurfaceTag, clip};
use smithay::{
	reexports::wayland_server::{
		Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
		protocol::wl_surface::WlSurface,
	},
	utils::{Logical, Rectangle},
	wayland::compositor::{
		Cacheable, RectangleKind, RegionAttributes, get_region_attributes, with_states,
	},
};
use std::{cell::Cell, sync::Arc};
use wayland_protocols::ext::background_effect::v1::server::{
	ext_background_effect_manager_v1::{self as manager, ExtBackgroundEffectManagerV1 as Manager},
	ext_background_effect_surface_v1::{self as effect, ExtBackgroundEffectSurfaceV1 as Effect},
};

#[derive(Default)]
struct Attached(Cell<bool>);

type Rect = Rectangle<i32, Logical>;
#[derive(Default, Clone)]
struct Mask(Arc<[Rect]>);

impl Cacheable for Mask {
	fn commit(&mut self, _: &DisplayHandle) -> Self {
		self.clone()
	}
	fn merge_into(self, into: &mut Self, _: &DisplayHandle) {
		*into = self;
	}
}

// Resolve ordered add/subtract operations once at request time. Decline
// excessively fragmented effects instead of submitting unbounded draw calls.
fn normalize(region: RegionAttributes) -> Mask {
	const LIMIT: usize = 512;
	if region.rects.len() > LIMIT {
		return Mask::default();
	}
	let mut rects = Vec::new();
	let quadrant = Rect::from_size((i32::MAX, i32::MAX).into());
	for (kind, rect) in region.rects {
		let Some(rect) = quadrant.intersection(rect) else {
			continue;
		};
		rects = Rect::subtract_rects_many_in_place(rects, [rect]);
		if matches!(kind, RectangleKind::Add) {
			rects.push(rect);
		}
		if rects.len() > LIMIT {
			return Mask::default();
		}
	}
	Mask(rects.into())
}

pub(super) fn init(dh: &DisplayHandle) {
	dh.create_global::<App, Manager, _>(1, ());
}

pub(super) fn active(surface: &WlSurface) -> bool {
	with_states(surface, |s| s.data_map.get::<Attached>().is_some())
}

impl GlobalDispatch<Manager, ()> for App {
	fn bind(
		_: &mut Self,
		_: &DisplayHandle,
		_: &Client,
		resource: New<Manager>,
		_: &(),
		init: &mut DataInit<'_, Self>,
	) {
		init.init(resource, ())
			.capabilities(manager::Capability::Blur);
	}
}

impl Dispatch<Manager, ()> for App {
	fn request(
		_: &mut Self,
		_: &Client,
		manager: &Manager,
		request: manager::Request,
		_: &(),
		_: &DisplayHandle,
		init: &mut DataInit<'_, Self>,
	) {
		if let manager::Request::GetBackgroundEffect { id, surface } = request {
			let duplicate = with_states(&surface, |s| {
				s.data_map.insert_if_missing(Attached::default);
				s.data_map
					.get::<Attached>()
					.is_some_and(|state| state.0.replace(true))
			});
			init.init(id, surface);
			if duplicate {
				manager.post_error(
					manager::Error::BackgroundEffectExists,
					"surface already has an effect",
				);
			}
		}
	}
}

impl Dispatch<Effect, WlSurface> for App {
	fn request(
		_: &mut Self,
		_: &Client,
		object: &Effect,
		request: effect::Request,
		surface: &WlSurface,
		_: &DisplayHandle,
		_: &mut DataInit<'_, Self>,
	) {
		if !surface.is_alive() {
			if matches!(request, effect::Request::SetBlurRegion { .. }) {
				object.post_error(effect::Error::SurfaceDestroyed, "surface was destroyed");
			}
			return;
		}
		with_states(surface, |s| {
			let mask = match request {
				effect::Request::SetBlurRegion { region } => region
					.as_ref()
					.map(get_region_attributes)
					.map(normalize)
					.unwrap_or_default(),
				effect::Request::Destroy => {
					if let Some(attached) = s.data_map.get::<Attached>() {
						attached.0.set(false);
					}
					Mask::default()
				}
				_ => return,
			};
			*s.cached_state.get::<Mask>().pending() = mask;
		});
	}
}

pub(super) fn region(
	surface: &WlSurface,
	blit: Blit,
	scale: f64,
) -> Option<(Material, Vec<[i32; 4]>)> {
	with_states(surface, |s| {
		s.data_map.get::<Attached>()?;
		let mut mask = s.cached_state.get::<Mask>();
		let parts: Vec<_> = mask
			.current()
			.0
			.iter()
			.filter_map(|r| clip([r.loc.x, r.loc.y, r.size.w, r.size.h], blit, scale))
			.collect();
		let rect = parts.iter().copied().reduce(|a, b| {
			[
				a[0].min(b[0]),
				a[1].min(b[1]),
				a[2].max(b[2]),
				a[3].max(b[3]),
			]
		})?;
		Some((
			Material {
				tag: SurfaceTag::Frost,
				rect,
				optics: false,
			},
			parts,
		))
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use RectangleKind::{Add, Subtract};

	#[test]
	fn test_background_normalize_ordered_disjoint_mask() {
		let region = RegionAttributes {
			rects: vec![
				(Add, Rect::new((-3, -2).into(), (10, 10).into())),
				(Subtract, Rect::new((1, 1).into(), (5, 5).into())),
				(Add, Rect::new((4, 4).into(), (6, 6).into())),
			],
		};
		let mask = normalize(region.clone());
		for y in -3..12 {
			for x in -4..12 {
				let hits = mask.0.iter().filter(|r| r.contains((x, y))).count();
				assert_eq!(
					hits,
					usize::from(x >= 0 && y >= 0 && region.contains((x, y)))
				);
			}
		}
	}
	#[test]
	fn test_background_normalize_fragment_limit() {
		let mut region = RegionAttributes {
			rects: vec![(Add, Rect::from_size((100, 100).into()))],
		};
		for i in (1..50).step_by(2) {
			region
				.rects
				.push((Subtract, Rect::new((i, 0).into(), (1, 100).into())));
			region
				.rects
				.push((Subtract, Rect::new((0, i).into(), (100, 1).into())));
		}
		assert!(normalize(region).0.is_empty());
	}
}

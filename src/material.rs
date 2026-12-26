//! Optional, double-buffered Meniscus backdrop hints.
use crate::{scale::Blit, server::App};
use meniscus_core::theme::{Preferences, SurfaceTag};
use smithay::{
	reexports::wayland_server::{
		Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
		backend::{ClientId, ObjectId},
		protocol::wl_surface::WlSurface,
	},
	wayland::{
		compositor::{Cacheable, get_role, with_states},
		shell::xdg::XDG_TOPLEVEL_ROLE,
	},
};

mod background;
mod wire {
	use smithay::reexports::wayland_server::{self, protocol::*};
	pub mod __interfaces {
		use smithay::reexports::wayland_server::protocol::__interfaces::*;
		wayland_scanner::generate_interfaces!("src/meniscus-v1.xml");
	}
	use self::__interfaces::*;
	wayland_scanner::generate_server_code!("src/meniscus-v1.xml");
}
use wire::meniscus_material_manager_v1::{MeniscusMaterialManagerV1 as Manager, Request};

#[derive(Default)]
pub struct Light {
	managers: std::collections::HashMap<ObjectId, Manager>,
	last: Option<(ObjectId, f64, f64)>,
}
impl Light {
	pub fn publish(&mut self, focus: Option<WlSurface>, x: f64, y: f64) {
		let Some(surface) = focus else {
			self.last = None;
			return;
		};
		let current = (surface.id(), x, y);
		if self.last.as_ref() == Some(&current) {
			return;
		}
		for manager in self.managers.values() {
			if manager.id().same_client_as(&current.0) {
				manager.cursor_light(x, y);
			}
		}
		self.last = Some(current);
	}
}

pub fn init(dh: &DisplayHandle) {
	background::init(dh);
	dh.create_global::<App, Manager, _>(2, ());
}
impl GlobalDispatch<Manager, ()> for App {
	fn bind(
		app: &mut Self,
		_: &DisplayHandle,
		_: &Client,
		resource: New<Manager>,
		_: &(),
		init: &mut DataInit<'_, Self>,
	) {
		let manager = init.init(resource, ());
		if manager.version() >= 2 {
			app.light.managers.insert(manager.id(), manager);
		}
	}
}
#[derive(Clone, Copy, Default)]
struct Hint(Option<Material>);
#[derive(Clone, Copy)]
pub struct Material {
	pub tag: SurfaceTag,
	pub rect: [i32; 4],
	pub optics: bool,
}
impl Cacheable for Hint {
	fn commit(&mut self, _: &DisplayHandle) -> Self {
		*self
	}
	fn merge_into(self, into: &mut Self, _: &DisplayHandle) {
		*into = self;
	}
}
impl Dispatch<Manager, ()> for App {
	fn destroyed(app: &mut Self, _: ClientId, manager: &Manager, _: &()) {
		app.light.managers.remove(&manager.id());
	}

	fn request(
		_: &mut Self,
		_: &Client,
		manager: &Manager,
		request: Request,
		_: &(),
		_: &DisplayHandle,
		_: &mut DataInit<'_, Self>,
	) {
		if let Request::SetMaterial {
			surface,
			role,
			x,
			y,
			width,
			height,
		} = request
		{
			let tag = [SurfaceTag::Glass, SurfaceTag::Frost, SurfaceTag::DarkFrost]
				.into_iter()
				.find(|t| t.as_str() == role);
			with_states(&surface, |s| {
				s.cached_state.get::<Hint>().pending().0 =
					tag.filter(|_| width > 0 && height > 0).map(|tag| Material {
						tag,
						rect: [x, y, width, height],
						optics: manager.version() >= 2,
					});
			});
		}
	}
}

pub fn region(
	surface: &WlSurface,
	blit: Blit,
	scale: f64,
	preferences: Preferences,
) -> Option<(Material, Vec<[i32; 4]>)> {
	if blit.opaque || !SurfaceTag::Frost.effective(preferences).wants_blur() {
		return None;
	}
	// Only toplevel blits are cropped to XDG window geometry.
	let origin = if get_role(surface) == Some(XDG_TOPLEVEL_ROLE) {
		crate::scale::window_geometry_origin(surface)
	} else {
		(0, 0)
	};
	let clip_rect = |rect| clip(rect, blit, scale, origin);
	let Some(mut material) = with_states(surface, |s| s.cached_state.get::<Hint>().current().0)
	else {
		return background::region(surface, clip_rect);
	};
	material.tag = material.tag.effective(preferences);
	if !material.tag.wants_blur() {
		return None;
	}
	material.rect = clip_rect(material.rect)?;
	Some((material, Vec::new()))
}

fn clip([x, y, w, h]: [i32; 4], blit: Blit, scale: f64, (gx, gy): (i32, i32)) -> Option<[i32; 4]> {
	let x = x.saturating_sub(gx);
	let y = y.saturating_sub(gy);
	let edge = |axis: usize, n: i32| {
		let limit = blit.dst[axis].min(blit.clip[axis]);
		let px = (f64::from(n) * scale).round().clamp(0., f64::from(limit));
		blit.origin[axis].saturating_add(px as i32)
	};
	let r = [
		edge(0, x),
		edge(1, y),
		edge(0, x.saturating_add(w)),
		edge(1, y.saturating_add(h)),
	];
	(r[2] > r[0] && r[3] > r[1]).then_some(r)
}

#[test]
fn test_material_clip_fractional_edges_and_extreme_requests() {
	let blit = Blit {
		opaque: false,
		origin: [-10, 20],
		clip: [120, 80],
		dst: [100, 90],
		src: [0.; 4],
	};
	assert_eq!(
		clip([-2, 6, 26, 24], blit, 200. / 120., (0, 0)),
		Some([-10, 30, 30, 70])
	);
	assert_eq!(
		clip([1, 1, i32::MAX, i32::MAX], blit, 1., (0, 0)),
		Some([-9, 21, 90, 100])
	);
	assert_eq!(clip([i32::MIN, 0, i32::MAX, 1], blit, 1., (0, 0)), None);
	assert_eq!(clip([100, 0, 5, 5], blit, 1., (0, 0)), None);
}

#[test]
fn test_material_clip_window_geometry_before_fractional_scale() {
	let blit = Blit {
		opaque: false,
		origin: [100, 50],
		clip: [12, 12],
		dst: [15, 15],
		src: [0.; 4],
	};
	assert_eq!(
		clip([4, 1, 10, 5], blit, 1.5, (3, 3)),
		Some([102, 50, 112, 55])
	);
	assert_eq!(clip([0, 0, 3, 3], blit, 1.5, (3, 3)), None);
}

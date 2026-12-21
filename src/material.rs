//! Optional, double-buffered Meniscus backdrop hints.
use crate::{scale::Blit, server::App};
use meniscus_core::theme::{Preferences, SurfaceTag};
use smithay::{
	reexports::wayland_server::{
		Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
		protocol::wl_surface::WlSurface,
	},
	wayland::compositor::{Cacheable, with_states},
};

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
	managers: Vec<Manager>,
	last: Option<(f64, f64)>,
}
impl Light {
	fn push(&mut self, manager: Manager) {
		if manager.version() < 2 {
			return;
		}
		if let Some((x, y)) = self.last {
			manager.cursor_light(x, y);
		}
		self.managers.push(manager);
	}
	pub fn publish(&mut self, x: f64, y: f64) {
		if self.last == Some((x, y)) {
			return;
		}
		self.last = Some((x, y));
		self.managers.retain(|m| {
			if m.is_alive() {
				m.cursor_light(x, y);
				true
			} else {
				false
			}
		});
	}
}

pub fn init(dh: &DisplayHandle) {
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
		app.light.push(manager);
	}
}
#[derive(Clone, Copy, Default)]
struct Hint(Option<(SurfaceTag, [i32; 4])>);
impl Cacheable for Hint {
	fn commit(&mut self, _: &DisplayHandle) -> Self {
		*self
	}
	fn merge_into(self, into: &mut Self, _: &DisplayHandle) {
		*into = self;
	}
}
impl Dispatch<Manager, ()> for App {
	fn request(
		_: &mut Self,
		_: &Client,
		_: &Manager,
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
				s.cached_state.get::<Hint>().pending().0 = tag
					.filter(|_| width > 0 && height > 0)
					.map(|t| (t, [x, y, width, height]));
			});
		}
	}
}

pub fn region(
	surface: &WlSurface,
	blit: Blit,
	scale: f64,
	preferences: Preferences,
) -> Option<([i32; 4], SurfaceTag)> {
	let (tag, rect) = with_states(surface, |s| s.cached_state.get::<Hint>().current().0)?;
	let tag = tag.effective(preferences);
	if !tag.wants_blur() || blit.opaque {
		return None;
	}
	clip(rect, blit, scale).map(|r| (r, tag))
}

fn clip([x, y, w, h]: [i32; 4], blit: Blit, scale: f64) -> Option<[i32; 4]> {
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
		clip([-2, 6, 26, 24], blit, 200. / 120.),
		Some([-10, 30, 30, 70])
	);
	assert_eq!(
		clip([1, 1, i32::MAX, i32::MAX], blit, 1.),
		Some([-9, 21, 90, 100])
	);
	assert_eq!(clip([i32::MIN, 0, i32::MAX, 1], blit, 1.), None);
	assert_eq!(clip([100, 0, 5, 5], blit, 1.), None);
}

use super::*;
use wayland_protocols::wp::pointer_constraints::zv1::client::{
	zwp_confined_pointer_v1::{self as confined, ZwpConfinedPointerV1 as Confined},
	zwp_locked_pointer_v1::{self as locked, ZwpLockedPointerV1 as Locked},
	zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1 as Manager},
};

delegate_noop!(State: ignore Manager);

pub struct Probe {
	pub manager: Manager,
	pub surface: wl_surface::WlSurface,
	pub pointer: wl_pointer::WlPointer,
	pub compositor: wl_compositor::WlCompositor,
}
impl Probe {
	pub fn lock(&self, q: &QueueHandle<State>) {
		self.manager.lock_pointer(
			&self.surface,
			&self.pointer,
			None,
			Lifetime::Persistent,
			q,
			(),
		);
	}
	pub fn confine(&self, q: &QueueHandle<State>) {
		let region = self.compositor.create_region(q, ());
		region.add(0, 0, 64, 64);
		self.manager.confine_pointer(
			&self.surface,
			&self.pointer,
			Some(&region),
			Lifetime::Oneshot,
			q,
			(),
		);
		region.destroy();
	}
}
impl Dispatch<Locked, ()> for State {
	fn event(
		state: &mut Self,
		obj: &Locked,
		event: locked::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			locked::Event::Locked => eprintln!("POINTER_LOCKED"),
			locked::Event::Unlocked => {
				state.pointer_releases += 1;
				if state.pointer_releases == 2 {
					obj.destroy();
				}
				eprintln!("POINTER_UNLOCKED");
			}
			_ => {}
		}
	}
}
impl Dispatch<Confined, ()> for State {
	fn event(
		_: &mut Self,
		_: &Confined,
		event: confined::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			confined::Event::Confined => eprintln!("POINTER_CONFINED"),
			confined::Event::Unconfined => eprintln!("POINTER_UNCONFINED"),
			_ => {}
		}
	}
}

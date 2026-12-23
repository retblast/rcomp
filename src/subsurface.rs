//! wl_subsurface frames and composition helpers for the standalone backend.
use crate::{outputs::Scene, server::App};
use smithay::{
	reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface},
	utils::IsAlive,
	wayland::{
		compositor::{
			BufferAssignment, SUBSURFACE_ROLE, SubsurfaceCachedState, SurfaceAttributes,
			get_children, get_parent, get_role, with_states,
		},
		viewporter::ViewportCachedState,
	},
};

pub type Pixels = (u32, u32, Vec<u8>);

pub struct Frame {
	pub surface: WlSurface,
	pub frame: Option<Pixels>,
	pub revision: u64,
	/// Logical surface size used for input hit testing.
	pub size: (i32, i32),
}

pub fn is_subsurface(surface: &WlSurface) -> bool {
	get_role(surface) == Some(SUBSURFACE_ROLE)
}

pub fn root(surface: &WlSurface) -> WlSurface {
	let mut current = surface.clone();
	while let Some(parent) = get_parent(&current) {
		if parent == current {
			break;
		}
		current = parent;
	}
	current
}

fn location(surface: &WlSurface) -> (i32, i32) {
	with_states(surface, |s| {
		let loc = s
			.cached_state
			.get::<SubsurfaceCachedState>()
			.current()
			.location;
		(loc.x, loc.y)
	})
}

fn walk(parent: &WlSurface, origin: (i32, i32), out: &mut Vec<(WlSurface, (i32, i32))>) {
	for child in get_children(parent) {
		let at = location(&child);
		let pos = (origin.0.saturating_add(at.0), origin.1.saturating_add(at.1));
		out.push((child.clone(), pos));
		walk(&child, pos, out);
	}
}

/// Direct and nested subsurfaces in bottom-to-top display order with their
/// accumulated logical offset relative to the root surface.
pub fn children(root: &WlSurface) -> Vec<(WlSurface, (i32, i32))> {
	let mut out = Vec::new();
	walk(root, (0, 0), &mut out);
	out
}

pub fn for_each(root: &WlSurface, mut f: impl FnMut(&WlSurface)) {
	f(root);
	for (child, _) in children(root) {
		f(&child);
	}
}

fn stage(buffer: &WlBuffer, previous: Option<Pixels>) -> Option<Pixels> {
	if let Some(direct) = crate::direct::Frame::attach(buffer, false, &None) {
		direct.copy().ok()
	} else {
		let frame = crate::server::copy_shm(buffer, previous);
		buffer.release();
		frame
	}
}

/// Apply a committed subsurface surface state. Returns true when `surface` is
/// a subsurface and its commit was consumed.
pub fn commit(app: &mut App, surface: &WlSurface) -> bool {
	if !is_subsurface(surface) {
		return false;
	}
	let root = root(surface);
	let index = app.scene_index(&root);
	let (buffer, viewport, scale) = with_states(surface, |s| {
		let scale = s
			.cached_state
			.get::<SurfaceAttributes>()
			.current()
			.buffer_scale
			.max(1);
		let viewport = s.cached_state.get::<ViewportCachedState>().current().size();
		let buffer = {
			let mut attrs = s.cached_state.get::<SurfaceAttributes>();
			let current = attrs.current();
			current.damage.clear();
			current.buffer.take()
		};
		(buffer, viewport, scale)
	});
	let old = if matches!(buffer, Some(BufferAssignment::NewBuffer(_))) {
		app.scenes
			.get_mut(index)
			.and_then(|scene| scene.subsurfaces.get_mut(surface))
			.and_then(|entry| entry.frame.take())
	} else {
		None
	};
	let mut changed = false;
	match buffer {
		Some(BufferAssignment::NewBuffer(buffer)) => {
			crate::scale::record_format(surface, &buffer);
			let frame = stage(&buffer, old);
			let size = viewport.map_or_else(
				|| {
					frame.as_ref().map_or((0, 0), |(w, h, _)| {
						(
							(*w as i32 + scale - 1) / scale,
							(*h as i32 + scale - 1) / scale,
						)
					})
				},
				|v| (v.w, v.h),
			);
			let scene = &mut app.scenes[index];
			let entry = scene
				.subsurfaces
				.entry(surface.clone())
				.or_insert_with(|| Frame {
					surface: surface.clone(),
					frame: None,
					revision: 0,
					size: (0, 0),
				});
			entry.revision = entry.revision.wrapping_add(1);
			entry.frame = frame;
			entry.size = size;
			changed = true;
		}
		Some(BufferAssignment::Removed) => {
			let scene = &mut app.scenes[index];
			changed = scene.subsurfaces.remove(surface).is_some();
		}
		None => {
			if let Some(entry) = app.scenes[index].subsurfaces.get_mut(surface)
				&& let Some(frame) = entry.frame.as_ref()
			{
				let size = viewport.map_or_else(
					|| {
						(
							(frame.0 as i32 + scale - 1) / scale,
							(frame.1 as i32 + scale - 1) / scale,
						)
					},
					|v| (v.w, v.h),
				);
				if entry.size != size {
					entry.size = size;
					changed = true;
				}
			}
		}
	}
	// A region-only commit can change whether a stationary pointer hits the
	// overlay subsurface or falls through to the base surface.
	if changed {
		app.scenes[index].invalidate();
	}
	if changed || app.standalone {
		app.refresh_pointer();
	}
	true
}

/// Drop frames for a destroyed surface or for children of a destroyed root.
pub fn forget(app: &mut App, surface: &WlSurface) {
	let mut changed = false;
	for scene in &mut app.scenes {
		let before = scene.subsurfaces.len();
		scene.subsurfaces.retain(|candidate, entry| {
			if candidate == surface || entry.surface == *surface {
				return false;
			}
			if !candidate.alive() || get_parent(candidate).is_none() {
				return false;
			}
			root(candidate) != *surface
		});
		if scene.subsurfaces.len() != before {
			scene.invalidate();
			changed = true;
		}
	}
	if changed {
		app.refresh_pointer();
	}
}

pub fn prune(app: &mut App) {
	for scene in &mut app.scenes {
		let before = scene.subsurfaces.len();
		scene
			.subsurfaces
			.retain(|surface, _| surface.alive() && get_parent(surface).is_some());
		if scene.subsurfaces.len() != before {
			scene.invalidate();
		}
	}
}

impl Scene {
	pub fn has_subsurfaces(&self) -> bool {
		self.subsurfaces.values().any(|entry| entry.frame.is_some())
	}

	pub fn subsurface_hit(
		&self,
		root: &WlSurface,
		origin: (f64, f64),
		x: f64,
		y: f64,
	) -> Option<(WlSurface, (f64, f64))> {
		for (child, offset) in children(root).into_iter().rev() {
			let Some(entry) = self.subsurfaces.get(&child) else {
				continue;
			};
			if entry.frame.is_none() {
				continue;
			}
			let at = (
				origin.0 + f64::from(offset.0),
				origin.1 + f64::from(offset.1),
			);
			let local = ((x - at.0).floor() as i32, (y - at.1).floor() as i32);
			if (0..entry.size.0).contains(&local.0)
				&& (0..entry.size.1).contains(&local.1)
				&& crate::layers::popups::accepts(&child, local)
			{
				return Some((child, at));
			}
		}
		None
	}
}

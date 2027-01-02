//! Optional, double-buffered Meniscus backdrop hints.
use crate::{scale::Blit, server::App};
#[cfg(test)]
use meniscus_core::theme::BlurCapability;
use meniscus_core::theme::{Meniscus, Preferences, SurfaceTag};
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
mod ink_hint;
mod profiles;
mod tone;
#[cfg(test)]
mod wire_tests;
pub use ink_hint::{
	InkHintKind, InkHintRequest, InkHintSample, MAX_INK_HINT_REQUESTS, encode_backdrop_range,
	encode_insufficient, pack_rgb,
};
pub type InkHintEvent = (WlSurface, u32, InkHintSample);
pub type InkCoverageEvent = (WlSurface, u32, u32, u32);
pub use profiles::{FxProfile, MotionProfile, ProfileTable, ShadowProfile};
pub use tone::{ToneSample, quantize_summary};
mod wire {
	use smithay::reexports::wayland_server::{self, protocol::*};
	pub mod __interfaces {
		use smithay::reexports::wayland_server::protocol::__interfaces::*;
		wayland_scanner::generate_interfaces!("src/meniscus-v1.xml");
	}
	use self::__interfaces::*;
	wayland_scanner::generate_server_code!("src/meniscus-v1.xml");
}
use wire::meniscus_material_manager_v1::{
	ElementInkHintKind, MeniscusMaterialManagerV1 as Manager, Request,
};

const MAX_REGIONS: usize = 64;

#[derive(Default)]
pub struct Light {
	managers: std::collections::HashMap<ObjectId, Manager>,
	last: Option<(ObjectId, f64, f64)>,
	last_surface: Option<WlSurface>,
	tone: tone::ToneTracker,
	ink_hints: ink_hint::InkHintTracker,
}
impl Light {
	/// Publish the cursor light position.
	///
	/// Version 5 managers receive `surface_local_cursor_light` when `local`
	/// is available and `cursor_light_leave` on focus loss or session lock.
	/// Legacy v2–v3 managers continue receiving global `cursor_light`.
	pub fn publish(&mut self, focus: Option<WlSurface>, x: f64, y: f64, local: Option<(f64, f64)>) {
		let Some(surface) = focus else {
			if self.last.is_some()
				&& let Some(prev) = self.last_surface.take()
			{
				for manager in self.managers.values() {
					if manager.version() >= 5 && manager.id().same_client_as(&prev.id()) {
						manager.cursor_light_leave(&prev);
					}
				}
			} else {
				self.last_surface.take();
			}
			self.last = None;
			return;
		};
		if self.last.is_some()
			&& let Some(prev) = self.last_surface.as_ref()
			&& prev != &surface
		{
			for manager in self.managers.values() {
				if manager.version() >= 5 && manager.id().same_client_as(&prev.id()) {
					manager.cursor_light_leave(prev);
				}
			}
			self.last = None;
		}
		let current = (surface.id(), x, y);
		let mut notified = false;
		if self.last.as_ref() != Some(&current) {
			for manager in self.managers.values() {
				if manager.id().same_client_as(&current.0) {
					if manager.version() >= 5 {
						if let Some((lx, ly)) = local {
							manager.surface_local_cursor_light(&surface, lx, ly);
							notified = true;
						}
					} else {
						manager.cursor_light(x, y);
						notified = true;
					}
				}
			}
			// Only record the position and surface when a manager was actually
			// notified: a v5 manager with `local == None` must not poison
			// `last_surface`, and `cursor_light_leave` is only valid for a
			// surface that received `surface_local_cursor_light` (or legacy
			// `cursor_light`).
			if notified {
				self.last = Some(current);
				self.last_surface = Some(surface);
			}
		}
	}

	pub fn publish_tones(
		&mut self,
		samples: Vec<(WlSurface, u32, ToneSample)>,
		now: std::time::Instant,
	) {
		for (surface, region_id, sample) in samples {
			if !surface.is_alive() {
				continue;
			}
			if !self.tone.should_emit(surface.id(), region_id, sample, now) {
				continue;
			}
			for manager in self.managers.values() {
				if manager.version() >= 7 && manager.id().same_client_as(&surface.id()) {
					manager.region_backdrop_tone(
						&surface,
						region_id,
						u32::from(sample.luma),
						u32::from(sample.spread),
						u32::from(sample.hue),
						u32::from(sample.chroma),
					);
				}
			}
		}
		self.tone
			.retain_surfaces(|id| self.managers.values().any(|m| m.id().same_client_as(id)));
	}

	pub fn publish_ink_hints(&mut self, samples: Vec<(WlSurface, u32, InkHintSample)>) {
		for (surface, region_id, sample) in samples {
			if !surface.is_alive() {
				continue;
			}
			if !self.ink_hints.should_emit(surface.id(), region_id, sample) {
				continue;
			}
			let kind = match sample.kind {
				InkHintKind::BackdropRange => ElementInkHintKind::BackdropRange,
				InkHintKind::SafeInk => ElementInkHintKind::SafeInk,
				InkHintKind::Insufficient => ElementInkHintKind::Insufficient,
			};
			for manager in self.managers.values() {
				if manager.version() >= 8 && manager.id().same_client_as(&surface.id()) {
					manager.element_ink_hint(
						&surface,
						region_id,
						sample.revision,
						kind,
						sample.darkest_rgb,
						sample.lightest_rgb,
						sample.safe_rgb,
						sample.min_ratio_x100,
					);
				}
			}
		}
		self.ink_hints
			.retain_surfaces(|id| self.managers.values().any(|m| m.id().same_client_as(id)));
	}

	pub fn publish_ink_coverage(&mut self, coverage: Vec<(WlSurface, u32, u32, u32)>) {
		for (surface, revision, sampled_count, requested_count) in coverage {
			if !surface.is_alive() {
				continue;
			}
			if !self.ink_hints.should_emit_coverage(
				surface.id(),
				revision,
				sampled_count,
				requested_count,
			) {
				continue;
			}
			for manager in self.managers.values() {
				if manager.version() >= 8 && manager.id().same_client_as(&surface.id()) {
					manager.element_ink_coverage(
						&surface,
						revision,
						sampled_count,
						requested_count,
					);
				}
			}
		}
		self.ink_hints
			.retain_surfaces(|id| self.managers.values().any(|m| m.id().same_client_as(id)));
	}
}

pub fn init(dh: &DisplayHandle) {
	background::init(dh);
	dh.create_global::<App, Manager, _>(8, ());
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

/// One resolved backdrop region, ready for the Kawase pass.
///
/// Regions paint bottom-to-top in z_order (stable on ties). `optics`
/// selects bevel refraction/fringe; `radius` is already clamped to half
/// the shorter side. `clip_rect`, when set, is the region's surface clip
/// rectangle already converted to output pixels and intersected with
/// `rect`, so the finish pass never writes outside it.
#[derive(Clone, Debug, PartialEq)]
pub struct Placement {
	pub tag: SurfaceTag,
	/// Clipped rectangle in output pixels. Each placement is its own
	/// scissored footprint; disjoint regions never share a bounding union.
	pub rect: [i32; 4],
	/// Optional clip rectangle in output pixels, intersected with `rect`.
	/// Pixels outside it are never written by the backdrop pass.
	pub clip_rect: Option<[i32; 4]>,
	/// Explicit z_order from add_managed_region_v6 (0 for legacy hints);
	/// higher values composite above lower values.
	pub z_order: i32,
	/// Stable region_id from add_managed_region[v6]; u32::MAX when unset.
	pub region_id: u32,
	/// Motion profile id carried from the request; empty when unset.
	pub motion_id: String,
	/// Clamped corner radius in logical surface pixels.
	pub radius: f32,
	pub optics: bool,
	/// Optional v5 FX profile override: `(refraction_px, chromatic_fringe)`.
	pub optics_override: Option<(f32, f32)>,
	/// Optional v5 Beer-Lambert interior absorption (0..1).
	pub absorption: f32,
	/// Optional v5 rim specular opacity (0 = use shader default 0.14).
	pub rim_opacity: f32,
	/// True when the v5 profile selects half-res blur only.
	pub blur_half_only: bool,
}

#[derive(Clone, Copy)]
pub struct Material {
	pub tag: SurfaceTag,
	pub rect: [i32; 4],
	pub optics: bool,
}

#[derive(Clone, Default)]
struct Hint {
	material: Option<Material>,
	regions: Vec<RegionHint>,
	managed: Vec<ManagedRegionHint>,
	intents: Vec<RegionIntent>,
	ink_requests: Vec<InkHintRequest>,
}
#[derive(Clone, Copy)]
struct RegionHint {
	tag: SurfaceTag,
	rect: [f64; 4],
	radius: f64,
}
#[derive(Clone)]
struct ManagedRegionHint {
	/// Stable region id, echoed on the resolved Placement.
	region_id: u32,
	tag: SurfaceTag,
	rect: [f64; 4],
	/// Optional surface-local clip rectangle in logical pixels
	/// (clip_x, clip_y, clip_w, clip_h). Nonpositive clip_w or clip_h
	/// means no clip beyond the surface.
	clip_rect: [f64; 4],
	radius: f64,
	/// Explicit z_order elevation; higher values composite above lower.
	z_order: i32,
	/// Motion profile id referenced by the request.
	motion_id: String,
	fx: Option<FxProfile>,
	shadow: Option<ShadowProfile>,
}
#[derive(Clone, Copy)]
#[expect(
	dead_code,
	reason = "intent fields are retained for the v5 spring/light-anchor pass"
)]
struct RegionIntent {
	region_id: u32,
	state: u32,
	timestamp_ms: u32,
	anchor: [f64; 2],
}

impl Cacheable for Hint {
	fn commit(&mut self, _: &DisplayHandle) -> Self {
		self.clone()
	}
	fn merge_into(self, into: &mut Self, _: &DisplayHandle) {
		*into = self;
	}
}

impl Hint {
	/// Replace the pending hint with one legacy rectangle, clearing the region list.
	fn set_material(&mut self, tag: Option<SurfaceTag>, rect: [i32; 4], optics: bool) {
		let ink_requests = std::mem::take(&mut self.ink_requests);
		*self = Hint::default();
		self.ink_requests = ink_requests;
		if let Some(tag) = tag.filter(|_| rect[2] > 0 && rect[3] > 0) {
			self.material = Some(Material { tag, rect, optics });
		}
	}
	/// Replace the pending hint with an empty region list.
	fn clear_regions(&mut self) {
		let ink_requests = std::mem::take(&mut self.ink_requests);
		*self = Hint::default();
		self.ink_requests = ink_requests;
	}
	/// Append one rounded tagged region, clearing the legacy single-rectangle hint.
	fn add_region(&mut self, tag: &str, rect: [f64; 4], radius: f64) {
		// add_region always replaces the legacy single-rectangle hint.
		self.material = None;
		let Some(tag) = parse_tag(tag).filter(|tag| tag.wants_blur()) else {
			return;
		};
		let [x, y, width, height] = rect;
		if !(x.is_finite() && y.is_finite() && width.is_finite() && height.is_finite())
			|| width <= 0.
			|| height <= 0.
		{
			return;
		}
		if self.regions.len() >= MAX_REGIONS {
			return;
		}
		let radius = if radius.is_finite() {
			radius.max(0.)
		} else {
			0.
		};
		self.regions.push(RegionHint { tag, rect, radius });
	}
	/// Append one v5 managed region with 4-corner quad geometry and resolved profiles.
	fn add_managed_region(
		&mut self,
		tag: &str,
		corners: [[f64; 2]; 4],
		radius: f64,
		fx: Option<FxProfile>,
		shadow: Option<ShadowProfile>,
	) {
		if self.managed.len() + self.regions.len() >= MAX_REGIONS {
			return;
		}
		self.material = None;
		let Some(tag) = parse_tag(tag).filter(|tag| tag.wants_blur()) else {
			return;
		};
		let Some(rect) = profiles::quad_bounds(corners) else {
			return;
		};
		let radius = if radius.is_finite() {
			radius.max(0.)
		} else {
			0.
		};
		self.managed.push(ManagedRegionHint {
			region_id: u32::MAX,
			tag,
			rect,
			clip_rect: [0., 0., 0., 0.],
			radius,
			z_order: 0,
			motion_id: String::new(),
			fx,
			shadow,
		});
	}
	/// Append one v6 managed region with clip rect and explicit z_order.
	#[expect(
		clippy::too_many_arguments,
		reason = "mirrors meniscus_material_manager_v1::add_managed_region_v6 fields"
	)]
	fn add_managed_region_v6(
		&mut self,
		region_id: u32,
		tag: &str,
		corners: [[f64; 2]; 4],
		radius: f64,
		clip: [f64; 4],
		z_order: i32,
		motion_id: &str,
		fx: Option<FxProfile>,
		shadow: Option<ShadowProfile>,
	) {
		if self.managed.len() + self.regions.len() >= MAX_REGIONS {
			return;
		}
		self.material = None;
		let Some(tag) = parse_tag(tag).filter(|tag| tag.wants_blur()) else {
			return;
		};
		let Some(rect) = profiles::quad_bounds(corners) else {
			return;
		};
		let radius = if radius.is_finite() {
			radius.max(0.)
		} else {
			0.
		};
		self.managed.push(ManagedRegionHint {
			region_id,
			tag,
			rect,
			clip_rect: clip,
			radius,
			z_order,
			motion_id: motion_id.to_string(),
			fx,
			shadow,
		});
	}
	/// Record the latest double-buffered interaction intent for `region_id`.
	fn set_intent(&mut self, region_id: u32, state: u32, timestamp_ms: u32, anchor: [f64; 2]) {
		let entry = RegionIntent {
			region_id,
			state,
			timestamp_ms,
			anchor,
		};
		if let Some(existing) = self.intents.iter_mut().find(|i| i.region_id == region_id) {
			*existing = entry;
		} else if self.intents.len() < MAX_REGIONS {
			self.intents.push(entry);
		}
	}
	/// Add, replace, or cancel (when width <= 0 or height <= 0) one v8 element ink hint request.
	fn set_ink_hint_request(
		&mut self,
		region_id: u32,
		revision: u32,
		rect: [f64; 4],
		min_ratio_x100: u32,
	) {
		let [x, y, width, height] = rect;
		if width <= 0. || height <= 0. {
			self.ink_requests.retain(|r| r.region_id != region_id);
			return;
		}
		if !(x.is_finite() && y.is_finite() && width.is_finite() && height.is_finite()) {
			return;
		}
		let entry = InkHintRequest {
			region_id,
			revision,
			rect,
			min_ratio_x100,
		};
		if let Some(existing) = self
			.ink_requests
			.iter_mut()
			.find(|r| r.region_id == region_id)
		{
			*existing = entry;
		} else if self.ink_requests.len() < MAX_INK_HINT_REQUESTS {
			self.ink_requests.push(entry);
		}
	}
}

fn parse_tag(role: &str) -> Option<SurfaceTag> {
	[
		SurfaceTag::None,
		SurfaceTag::Glass,
		SurfaceTag::Frost,
		SurfaceTag::DarkFrost,
		SurfaceTag::Paper,
	]
	.into_iter()
	.find(|tag| tag.as_str() == role)
}

/// Resolve the effective tag, also forcing opaque under `high_contrast` (which
/// the pinned meniscus-core `Preferences` does not gate on its own).
fn effective_tag(tag: SurfaceTag, preferences: Preferences) -> SurfaceTag {
	let tag = tag.effective(preferences);
	if preferences.high_contrast && tag.wants_blur() {
		SurfaceTag::None
	} else {
		tag
	}
}

impl Dispatch<Manager, ()> for App {
	fn destroyed(app: &mut Self, client: ClientId, manager: &Manager, _: &()) {
		app.light.managers.remove(&manager.id());
		// Only drop the client's profiles when no manager for that client
		// remains bound; another manager may still own them.
		if !app
			.light
			.managers
			.values()
			.any(|m| m.id().same_client_as(&manager.id()))
		{
			app.material_profiles.remove(&client);
			app.light.tone.retain_surfaces(|id| {
				app.light
					.managers
					.values()
					.any(|m| m.id().same_client_as(id))
			});
			app.light.ink_hints.retain_surfaces(|id| {
				app.light
					.managers
					.values()
					.any(|m| m.id().same_client_as(id))
			});
		}
	}

	fn request(
		app: &mut Self,
		client: &Client,
		manager: &Manager,
		request: Request,
		_: &(),
		_: &DisplayHandle,
		_: &mut DataInit<'_, Self>,
	) {
		match request {
			Request::SetMaterial {
				surface,
				role,
				x,
				y,
				width,
				height,
			} => {
				let tag = [SurfaceTag::Glass, SurfaceTag::Frost, SurfaceTag::DarkFrost]
					.into_iter()
					.find(|t| t.as_str() == role);
				with_states(&surface, |s| {
					s.cached_state.get::<Hint>().pending().set_material(
						tag,
						[x, y, width, height],
						manager.version() >= 2,
					);
				});
			}
			Request::ClearRegions { surface } => {
				with_states(&surface, |s| {
					s.cached_state.get::<Hint>().pending().clear_regions();
				});
			}
			Request::AddRegion {
				surface,
				tag,
				x,
				y,
				width,
				height,
				radius,
			} => {
				with_states(&surface, |s| {
					s.cached_state.get::<Hint>().pending().add_region(
						&tag,
						[x, y, width, height],
						radius,
					);
				});
			}
			Request::SetProfile {
				id,
				hash,
				kind,
				refraction_px,
				chromatic_fringe,
				absorption,
				press_shade,
				rest_x,
				rest_y,
				rim_reach,
				halo_radius,
				halo_opacity,
				rim_opacity,
				nested_rim_opacity,
				move_duration_ms,
				rest_duration_ms,
				blur_levels,
				prefs,
				compositor_owned,
			} => {
				app.material_profiles
					.entry(client.id())
					.or_default()
					.insert_fx(
						id,
						FxProfile::new(
							hash,
							kind.into(),
							refraction_px,
							chromatic_fringe,
							absorption,
							press_shade,
							rest_x,
							rest_y,
							rim_reach,
							halo_radius,
							halo_opacity,
							rim_opacity,
							nested_rim_opacity,
							move_duration_ms,
							rest_duration_ms,
							blur_levels.into(),
							prefs.into(),
							compositor_owned,
						),
					);
			}
			Request::SetMotionProfile {
				id,
				hash,
				duration_ms,
				curve,
				x1,
				y1,
				x2,
				y2,
				omega,
				damping,
				reduced_motion,
			} => {
				app.material_profiles
					.entry(client.id())
					.or_default()
					.insert_motion(
						id,
						MotionProfile::new(
							hash,
							duration_ms,
							curve.into(),
							x1,
							y1,
							x2,
							y2,
							omega,
							damping,
							reduced_motion.into(),
						),
					);
			}
			Request::SetShadowProfile {
				id,
				hash,
				offset_x,
				offset_y,
				sigma,
				spread,
				color,
				focused_opacity,
				unfocused_opacity,
			} => {
				app.material_profiles
					.entry(client.id())
					.or_default()
					.insert_shadow(
						id,
						ShadowProfile::new(
							hash,
							offset_x,
							offset_y,
							sigma,
							spread,
							&color,
							focused_opacity,
							unfocused_opacity,
						),
					);
			}
			Request::AddManagedRegion {
				surface,
				region_id: _,
				tag,
				x1,
				y1,
				x2,
				y2,
				x3,
				y3,
				x4,
				y4,
				radius,
				profile_id,
				motion_id: _,
				shadow_id,
			} => {
				let (fx, shadow) = app
					.material_profiles
					.get(&client.id())
					.map(|table| {
						(
							table.fx(&profile_id).cloned(),
							table.shadow(&shadow_id).cloned(),
						)
					})
					.unwrap_or((None, None));
				with_states(&surface, |s| {
					s.cached_state.get::<Hint>().pending().add_managed_region(
						&tag,
						[[x1, y1], [x2, y2], [x3, y3], [x4, y4]],
						radius,
						fx,
						shadow,
					);
				});
			}
			Request::AddManagedRegionV6 {
				surface,
				region_id,
				tag,
				x1,
				y1,
				x2,
				y2,
				x3,
				y3,
				x4,
				y4,
				radius,
				clip_x,
				clip_y,
				clip_w,
				clip_h,
				z_order,
				profile_id,
				motion_id,
				shadow_id,
			} => {
				let (fx, shadow) = app
					.material_profiles
					.get(&client.id())
					.map(|table| {
						(
							table.fx(&profile_id).cloned(),
							table.shadow(&shadow_id).cloned(),
						)
					})
					.unwrap_or((None, None));
				with_states(&surface, |s| {
					s.cached_state
						.get::<Hint>()
						.pending()
						.add_managed_region_v6(
							region_id,
							&tag,
							[[x1, y1], [x2, y2], [x3, y3], [x4, y4]],
							radius,
							[clip_x, clip_y, clip_w, clip_h],
							z_order,
							&motion_id,
							fx,
							shadow,
						);
				});
			}
			Request::SetIntent {
				surface,
				region_id,
				state,
				timestamp_ms,
				anchor_x,
				anchor_y,
			} => {
				with_states(&surface, |s| {
					s.cached_state.get::<Hint>().pending().set_intent(
						region_id,
						state.into(),
						timestamp_ms,
						[anchor_x, anchor_y],
					);
				});
			}
			Request::RequestElementInkHint {
				surface,
				region_id,
				revision,
				x,
				y,
				width,
				height,
				min_ratio_x100,
			} => {
				with_states(&surface, |s| {
					s.cached_state.get::<Hint>().pending().set_ink_hint_request(
						region_id,
						revision,
						[x, y, width, height],
						min_ratio_x100,
					);
				});
			}
			Request::Destroy => {}
		}
	}
}

/// Resolve the committed v5 shadow profile for `surface`, if any.
pub fn window_shadow(surface: &WlSurface) -> Option<(ShadowProfile, f32)> {
	with_states(surface, |s| {
		let mut state = s.cached_state.get::<Hint>();
		state
			.current()
			.managed
			.iter()
			.find_map(|m| m.shadow.clone().map(|sh| (sh, m.radius as f32)))
	})
}

/// Returns true when the surface or any subsurface currently has committed
/// material hint regions or an ext-background-effect mask.
pub fn has_hint_tree(surface: &WlSurface) -> bool {
	if has_hint(surface) || background::has_background_effect(surface) {
		return true;
	}
	smithay::wayland::compositor::get_children(surface)
		.iter()
		.any(has_hint_tree)
}

/// Resolve the committed v5 shadow profile for `surface` or any subsurface.
pub fn window_shadow_tree(surface: &WlSurface) -> Option<(ShadowProfile, f32)> {
	window_shadow(surface).or_else(|| {
		smithay::wayland::compositor::get_children(surface)
			.iter()
			.find_map(window_shadow_tree)
	})
}

/// Returns true when the surface currently has committed material hint regions.
pub fn has_hint(surface: &WlSurface) -> bool {
	with_states(surface, |s| {
		let mut state = s.cached_state.get::<Hint>();
		let current = state.current();
		current.material.is_some() || !current.regions.is_empty() || !current.managed.is_empty()
	})
}

/// One resolved v8 element ink hint request in output pixels.
#[derive(Clone, Debug)]
pub struct ResolvedInkRequest {
	pub surface: WlSurface,
	pub region_id: u32,
	pub revision: u32,
	pub rect: [i32; 4],
}

/// Resolve all committed v8 element ink hint requests for `surface` into
/// output pixel rectangles. Returns `(resolved, total_requested_count)`.
pub fn ink_hint_requests(
	surface: &WlSurface,
	blit: Blit,
	scale: f64,
) -> (Vec<ResolvedInkRequest>, u32) {
	let requests = with_states(surface, |s| {
		s.cached_state.get::<Hint>().current().ink_requests.clone()
	});
	if requests.is_empty() {
		return (Vec::new(), 0);
	}
	let requested_count = requests.len() as u32;
	let origin = if get_role(surface) == Some(XDG_TOPLEVEL_ROLE) {
		crate::scale::window_geometry_origin(surface)
	} else {
		(0, 0)
	};
	let resolved = requests
		.into_iter()
		.filter_map(|req| {
			let rect = clip_f64(req.rect, blit, scale, origin)?;
			Some(ResolvedInkRequest {
				surface: surface.clone(),
				region_id: req.region_id,
				revision: req.revision,
				rect,
			})
		})
		.collect();
	(resolved, requested_count)
}

/// Resolve all pending hint regions into output-pixel placements, bottom-to-top.
///
/// Returns empty when the surface is opaque or blur is disabled by
/// `reduced_transparency`, `power_saver` or `high_contrast`.
pub fn regions(
	surface: &WlSurface,
	blit: Blit,
	scale: f64,
	preferences: Preferences,
) -> Vec<Placement> {
	if blit.opaque || !SurfaceTag::Frost.effective(preferences).wants_blur() {
		return Vec::new();
	}
	// Only toplevel blits are cropped to XDG window geometry.
	let origin = if get_role(surface) == Some(XDG_TOPLEVEL_ROLE) {
		crate::scale::window_geometry_origin(surface)
	} else {
		(0, 0)
	};
	let hint = with_states(surface, |s| s.cached_state.get::<Hint>().current().clone());
	if !hint.managed.is_empty() {
		return resolve_managed(&hint.managed, blit, scale, preferences, origin);
	}
	if !hint.regions.is_empty() {
		return resolve_regions(&hint.regions, blit, scale, preferences, origin);
	}
	if let Some(material) = hint.material {
		let tag = effective_tag(material.tag, preferences);
		if !tag.wants_blur() {
			return Vec::new();
		}
		let Some(rect) = clip(material.rect, blit, scale, origin) else {
			return Vec::new();
		};
		return vec![Placement {
			tag,
			rect,
			radius: clamp_radius(Meniscus::default().radii.container as f64, rect, scale),
			optics: material.optics,
			clip_rect: None,
			z_order: 0,
			region_id: u32::MAX,
			motion_id: String::new(),
			optics_override: None,
			absorption: 0.0,
			rim_opacity: 0.0,
			blur_half_only: false,
		}];
	}
	let Some((tag, parts)) = background::region(surface, |rect| clip(rect, blit, scale, origin))
	else {
		return Vec::new();
	};
	let tag = effective_tag(tag, preferences);
	if !tag.wants_blur() {
		return Vec::new();
	}
	// Each mask part is its own scissored footprint instead of one bounding
	// union over every part, so disjoint regions do not waste blur passes on
	// the gaps between them and blur cannot bleed across a gap.
	parts
		.into_iter()
		.map(|rect| Placement {
			tag,
			rect,
			radius: clamp_radius(Meniscus::default().radii.container as f64, rect, scale),
			optics: false,
			clip_rect: None,
			z_order: 0,
			region_id: u32::MAX,
			motion_id: String::new(),
			optics_override: None,
			absorption: 0.0,
			rim_opacity: 0.0,
			blur_half_only: false,
		})
		.collect()
}

fn resolve_managed(
	regions: &[ManagedRegionHint],
	blit: Blit,
	scale: f64,
	preferences: Preferences,
	(gx, gy): (i32, i32),
) -> Vec<Placement> {
	let mut placements: Vec<Placement> = regions
		.iter()
		.filter_map(|region| {
			let tag = effective_tag(region.tag, preferences);
			if !tag.wants_blur() {
				return None;
			}
			let rect = clip_f64(region.rect, blit, scale, (gx, gy))?;
			let clip_rect = clip_rect_to_output(region.clip_rect, blit, scale, (gx, gy))
				.and_then(|clip| intersect_rect(rect, clip));
			Some(Placement {
				tag,
				rect,
				clip_rect,
				radius: clamp_radius(region.radius, rect, scale),
				z_order: region.z_order,
				region_id: region.region_id,
				motion_id: region.motion_id.clone(),
				optics: true,
				optics_override: region
					.fx
					.as_ref()
					.map(|fx| (fx.refraction_px, fx.chromatic_fringe)),
				absorption: region.fx.as_ref().map_or(0.0, |fx| fx.absorption),
				rim_opacity: region.fx.as_ref().map_or(0.0, |fx| fx.rim_opacity),
				blur_half_only: region.fx.as_ref().is_some_and(|fx| fx.blur_levels == 1),
			})
		})
		.collect();
	// Composite bottom-to-top by explicit z_order (stable on ties). Glass
	// and frost regions keep separate blur-depth batches in draw_backdrop,
	// so interleaved layers are not reordered across depth groups.
	placements.sort_by_key(|placement| placement.z_order);
	placements
}

/// Convert a surface-local logical clip rectangle to output pixels,
/// clamped to the blit destination. Returns None when no clip is set
/// (nonpositive width or height, or non-finite values).
fn clip_rect_to_output(
	[x, y, w, h]: [f64; 4],
	blit: Blit,
	scale: f64,
	(gx, gy): (i32, i32),
) -> Option<[i32; 4]> {
	if w <= 0. || h <= 0. || ![x, y, w, h].into_iter().all(f64::is_finite) {
		return None;
	}
	let x = x - f64::from(gx);
	let y = y - f64::from(gy);
	let edge = |axis: usize, n: f64| {
		let limit = blit.dst[axis].min(blit.clip[axis]);
		let px = (n * scale).round().clamp(0., f64::from(limit));
		blit.origin[axis].saturating_add(px as i32)
	};
	let r = [edge(0, x), edge(1, y), edge(0, x + w), edge(1, y + h)];
	(r[2] > r[0] && r[3] > r[1]).then_some(r)
}

/// Intersect `clip` with `rect` (both [left, top, right, bottom] in
/// output pixels), returning None when the intersection is empty.
fn intersect_rect([l, t, r, b]: [i32; 4], [cl, ct, cr, cb]: [i32; 4]) -> Option<[i32; 4]> {
	let x = l.max(cl);
	let y = t.max(ct);
	let right = r.min(cr);
	let bottom = b.min(cb);
	(right > x && bottom > y).then_some([x, y, right, bottom])
}

fn resolve_regions(
	regions: &[RegionHint],
	blit: Blit,
	scale: f64,
	preferences: Preferences,
	(gx, gy): (i32, i32),
) -> Vec<Placement> {
	regions
		.iter()
		.filter_map(|region| {
			let tag = effective_tag(region.tag, preferences);
			if !tag.wants_blur() {
				return None;
			}
			let rect = clip_f64(region.rect, blit, scale, (gx, gy))?;
			Some(Placement {
				tag,
				rect,
				clip_rect: None,
				z_order: 0,
				region_id: u32::MAX,
				motion_id: String::new(),
				radius: clamp_radius(region.radius, rect, scale),
				optics: true,
				optics_override: None,
				absorption: 0.0,
				rim_opacity: 0.0,
				blur_half_only: false,
			})
		})
		.collect()
}

/// Clamp a logical corner radius to half the shorter side of the clipped rect.
fn clamp_radius(radius: f64, [l, t, r, b]: [i32; 4], scale: f64) -> f32 {
	if !radius.is_finite() || radius <= 0. || scale <= 0. {
		return 0.;
	}
	let width = f64::from(r.saturating_sub(l)) / scale;
	let height = f64::from(b.saturating_sub(t)) / scale;
	radius.min(width.min(height) * 0.5) as f32
}

fn clip_f64(
	[x, y, w, h]: [f64; 4],
	blit: Blit,
	scale: f64,
	(gx, gy): (i32, i32),
) -> Option<[i32; 4]> {
	if ![x, y, w, h].into_iter().all(f64::is_finite) || w <= 0. || h <= 0. {
		return None;
	}
	let x = x - f64::from(gx);
	let y = y - f64::from(gy);
	let edge = |axis: usize, n: f64| {
		let limit = blit.dst[axis].min(blit.clip[axis]);
		let px = (n * scale).round().clamp(0., f64::from(limit));
		blit.origin[axis].saturating_add(px as i32)
	};
	let r = [edge(0, x), edge(1, y), edge(0, x + w), edge(1, y + h)];
	(r[2] > r[0] && r[3] > r[1]).then_some(r)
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

#[test]
fn test_material_tag_names_and_unknown_roles() {
	for (name, tag) in [
		("none", SurfaceTag::None),
		("glass", SurfaceTag::Glass),
		("frost", SurfaceTag::Frost),
		("dark-frost", SurfaceTag::DarkFrost),
		("paper", SurfaceTag::Paper),
	] {
		assert_eq!(parse_tag(name), Some(tag));
	}
	assert_eq!(parse_tag("unknown"), None);
	assert_eq!(parse_tag("GLASS"), None);
}

#[test]
fn test_material_hint_set_clear_add_and_limit() {
	let mut hint = Hint::default();
	hint.set_material(Some(SurfaceTag::Glass), [1, 2, 30, 40], true);
	hint.add_region("frost", [0., 0., 20., 10.], 5.);
	assert!(hint.material.is_none());
	assert_eq!(hint.regions.len(), 1);
	assert_eq!(hint.regions[0].tag, SurfaceTag::Frost);
	hint.set_material(Some(SurfaceTag::DarkFrost), [1, 2, 30, 40], false);
	assert!(hint.regions.is_empty());
	assert_eq!(hint.material.map(|m| m.tag), Some(SurfaceTag::DarkFrost));
	hint.clear_regions();
	assert!(hint.material.is_none() && hint.regions.is_empty());

	// Invalid and non-blur tags are dropped after clearing the legacy hint.
	hint.set_material(Some(SurfaceTag::Glass), [0, 0, 10, 10], true);
	hint.add_region("frost", [0., 0., 0., 10.], 5.);
	hint.add_region("unknown", [0., 0., 20., 10.], 5.);
	hint.add_region("none", [0., 0., 20., 10.], 5.);
	assert!(hint.material.is_none());
	assert!(hint.regions.is_empty());
	for i in 0..(MAX_REGIONS + 8) {
		hint.add_region("frost", [i as f64, 0., 20., 10.], 5.);
	}
	assert_eq!(hint.regions.len(), MAX_REGIONS);
	assert_eq!(hint.regions[0].rect[0], 0.);
	assert_eq!(
		hint.regions[MAX_REGIONS - 1].rect[0],
		MAX_REGIONS as f64 - 1.
	);
}

#[test]
fn test_material_add_managed_region_capacity_preserves_legacy_hint() {
	let mut hint = Hint::default();
	hint.set_material(Some(SurfaceTag::Glass), [0, 0, 10, 10], true);
	let legacy = hint.material;
	for i in 0..MAX_REGIONS {
		hint.add_region("frost", [i as f64, 0., 20., 10.], 5.);
	}
	// Restore legacy hint directly without clearing `regions` so we can
	// verify capacity rejection does not clear it.
	hint.material = legacy;
	let quad = [[0., 0.], [20., 0.], [20., 10.], [0., 10.]];
	hint.add_managed_region("glass", quad, 5., None, None);
	assert!(hint.material.is_some());
	assert!(hint.managed.is_empty());
	hint.add_managed_region_v6(1, "glass", quad, 5., [0., 0., 20., 10.], 0, "", None, None);
	assert!(hint.material.is_some());
	assert!(hint.managed.is_empty());
}

#[test]
fn test_material_region_clipping_radius_clamp_and_preference_gate() {
	let blit = Blit {
		opaque: false,
		origin: [10, 20],
		clip: [100, 100],
		dst: [200, 200],
		src: [0.; 4],
	};
	let mut hint = Hint::default();
	hint.add_region("glass", [0., 0., 80., 40.], 40.);
	let normal = Preferences {
		compositor_blur: BlurCapability::Supported,
		..Default::default()
	};
	let list = resolve_regions(&hint.regions, blit, 2., normal, (0, 0));
	assert_eq!(list.len(), 1);
	assert_eq!(list[0].rect, [10, 20, 110, 100]);
	// The clipped physical height is 80 px; half is 40 px and the logical
	// radius is clamped to 20 logical pixels at scale 2.
	assert_eq!(list[0].radius, 20.);
	assert_eq!(list[0].tag, SurfaceTag::Glass);
	assert!(list[0].optics);

	// Smaller output clip further bounds the radius.
	let small = Blit {
		clip: [40, 100],
		..blit
	};
	let list = resolve_regions(&hint.regions, small, 2., normal, (0, 0));
	assert_eq!(list[0].rect, [10, 20, 50, 100]);
	assert_eq!(list[0].radius, 10.);

	for prefs in [
		Preferences {
			high_contrast: true,
			..normal
		},
		Preferences {
			reduced_transparency: true,
			..normal
		},
		Preferences {
			power_saver: true,
			..normal
		},
	] {
		assert!(resolve_regions(&hint.regions, blit, 2., prefs, (0, 0)).is_empty());
	}
}

#[test]
fn test_material_legacy_material_stores_optics_flag() {
	let mut hint = Hint::default();
	hint.set_material(Some(SurfaceTag::Frost), [10, 20, 80, 24], true);
	assert_eq!(
		hint.material.map(|m| (m.tag, m.optics)),
		Some((SurfaceTag::Frost, true))
	);
	// v1 material keeps plain blur; v2 adds optics.
	hint.set_material(Some(SurfaceTag::Frost), [10, 20, 80, 24], false);
	assert_eq!(hint.material.map(|m| m.optics), Some(false));
	// Unknown role and nonpositive extents clear the legacy hint.
	hint.set_material(None, [10, 20, 80, 24], true);
	assert!(hint.material.is_none());
	hint.set_material(Some(SurfaceTag::Glass), [0, 0, 0, 10], true);
	assert!(hint.material.is_none());
	hint.set_material(Some(SurfaceTag::Glass), [0, 0, 10, 0], true);
	assert!(hint.material.is_none());
}

#[test]
fn test_managed_region_v6_preserves_region_id_motion_clip_and_z_order() {
	let mut hint = Hint::default();
	hint.set_material(Some(SurfaceTag::Glass), [0, 0, 100, 100], true);
	hint.add_managed_region_v6(
		7,
		"glass",
		[[0., 0.], [40., 0.], [40., 20.], [0., 20.]],
		4.0,
		[5., 5., 30., 10.],
		3,
		"motion-1",
		None,
		None,
	);
	// v6 replaces the legacy hint, like v5.
	assert!(hint.material.is_none());
	assert_eq!(hint.managed.len(), 1);
	let m = &hint.managed[0];
	assert_eq!(m.region_id, 7);
	assert_eq!(m.motion_id, "motion-1");
	assert_eq!(m.clip_rect, [5., 5., 30., 10.]);
	assert_eq!(m.z_order, 3);
	assert_eq!(m.radius, 4.0);
	assert_eq!(m.tag, SurfaceTag::Glass);

	// An invalid quad or a non-blur tag is dropped.
	let mut bad = Hint::default();
	bad.add_managed_region_v6(
		1,
		"unknown",
		[[0., 0.], [0., 0.], [0., 0.], [0., 0.]],
		0.,
		[0., 0., 0., 0.],
		0,
		"",
		None,
		None,
	);
	assert!(bad.managed.is_empty());
}

#[test]
fn test_managed_regions_sort_by_z_order_and_clip_rect() {
	let blit = Blit {
		opaque: false,
		origin: [0, 0],
		clip: [200, 200],
		dst: [200, 200],
		src: [0.; 4],
	};
	let normal = Preferences {
		compositor_blur: BlurCapability::Supported,
		..Default::default()
	};
	let quad = [[0., 0.], [40., 0.], [40., 20.], [0., 20.]];
	let mut hint = Hint::default();
	// Deliberately out of z_order.
	hint.add_managed_region_v6(1, "glass", quad, 0., [0., 0., 0., 0.], 5, "m1", None, None);
	hint.add_managed_region_v6(
		2,
		"glass",
		quad,
		0.,
		[5., 5., 30., 10.],
		1,
		"m2",
		None,
		None,
	);
	hint.add_managed_region_v6(3, "glass", quad, 0., [0., 0., 0., 0.], 3, "m3", None, None);
	let list = resolve_managed(&hint.managed, blit, 2., normal, (0, 0));
	assert_eq!(list.len(), 3);
	// Bottom-to-top by z_order, stable on ties.
	assert_eq!(list[0].region_id, 2);
	assert_eq!(list[0].z_order, 1);
	assert_eq!(list[0].motion_id, "m2");
	assert_eq!(list[0].rect, [0, 0, 80, 40]);
	assert_eq!(list[0].clip_rect, Some([10, 10, 70, 30]));
	assert_eq!(list[1].region_id, 3);
	assert_eq!(list[1].z_order, 3);
	assert_eq!(list[1].clip_rect, None);
	assert_eq!(list[2].region_id, 1);
	assert_eq!(list[2].z_order, 5);
	assert_eq!(list[2].clip_rect, None);

	// Equal z_order keeps insertion order (stable sort).
	let mut tie = Hint::default();
	tie.add_managed_region_v6(1, "glass", quad, 0., [0., 0., 0., 0.], 0, "a", None, None);
	tie.add_managed_region_v6(2, "glass", quad, 0., [0., 0., 0., 0.], 0, "b", None, None);
	let list = resolve_managed(&tie.managed, blit, 2., normal, (0, 0));
	assert_eq!(list[0].region_id, 1);
	assert_eq!(list[1].region_id, 2);

	// Nonpositive clip_w means no clip beyond the surface.
	let mut noclip = Hint::default();
	noclip.add_managed_region_v6(1, "glass", quad, 0., [2., 2., -1., 5.], 0, "", None, None);
	let list = resolve_managed(&noclip.managed, blit, 2., normal, (0, 0));
	assert_eq!(list[0].clip_rect, None);

	// Clip beyond the output clamps to the destination and an empty
	// intersection yields no clip.
	let mut beyond = Hint::default();
	beyond.add_managed_region_v6(
		1,
		"glass",
		quad,
		0.,
		[120., 0., 100., 20.],
		0,
		"",
		None,
		None,
	);
	let list = resolve_managed(&beyond.managed, blit, 2., normal, (0, 0));
	assert_eq!(list[0].clip_rect, None);

	// Clip partially outside the output is clamped to it.
	let mut partial = Hint::default();
	partial.add_managed_region_v6(1, "glass", quad, 0., [30., 0., 40., 20.], 0, "", None, None);
	let list = resolve_managed(&partial.managed, blit, 2., normal, (0, 0));
	assert_eq!(list[0].rect, [0, 0, 80, 40]);
	assert_eq!(list[0].clip_rect, Some([60, 0, 80, 40]));
}

#[test]
fn test_material_set_ink_hint_request_add_replace_cancel_cap() {
	let mut hint = Hint::default();
	hint.set_material(Some(SurfaceTag::Glass), [0, 0, 100, 100], true);
	hint.set_ink_hint_request(1, 10, [1.0, 2.0, 20.0, 12.0], 450);
	assert_eq!(hint.ink_requests.len(), 1);
	assert!(hint.material.is_some());

	// Replace existing region_id.
	hint.set_ink_hint_request(1, 11, [3.0, 4.0, 24.0, 14.0], 300);
	assert_eq!(hint.ink_requests.len(), 1);
	assert_eq!(hint.ink_requests[0].revision, 11);
	assert_eq!(hint.ink_requests[0].min_ratio_x100, 300);

	// Non-finite coordinates are ignored.
	hint.set_ink_hint_request(2, 12, [f64::NAN, 0.0, 10.0, 10.0], 450);
	assert_eq!(hint.ink_requests.len(), 1);

	// Non-positive width or height cancels region_id.
	hint.set_ink_hint_request(1, 13, [0.0, 0.0, 0.0, 10.0], 450);
	assert!(hint.ink_requests.is_empty());

	// Legacy clear_regions / set_material preserve ink_requests.
	hint.set_ink_hint_request(5, 1, [0.0, 0.0, 10.0, 10.0], 450);
	hint.clear_regions();
	assert_eq!(hint.ink_requests.len(), 1);
	hint.set_material(Some(SurfaceTag::Frost), [0, 0, 50, 50], false);
	assert_eq!(hint.ink_requests.len(), 1);

	// Cap at MAX_INK_HINT_REQUESTS (64).
	for id in 0..(MAX_INK_HINT_REQUESTS as u32 + 10) {
		hint.set_ink_hint_request(id + 100, 1, [0.0, 0.0, 10.0, 10.0], 450);
	}
	assert_eq!(hint.ink_requests.len(), MAX_INK_HINT_REQUESTS);
}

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
mod profiles;
pub use profiles::{FxProfile, MotionProfile, ProfileTable, ShadowProfile};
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

const MAX_REGIONS: usize = 64;

#[derive(Default)]
pub struct Light {
	managers: std::collections::HashMap<ObjectId, Manager>,
	last: Option<(ObjectId, f64, f64)>,
	last_surface: Option<WlSurface>,
}
impl Light {
	/// Publish the cursor light position.
	///
	/// Version 5 managers receive `surface_local_cursor_light` when `local`
	/// is available and `cursor_light_leave` on focus loss or session lock.
	/// Legacy v2–v3 managers continue receiving global `cursor_light`.
	pub fn publish(&mut self, focus: Option<WlSurface>, x: f64, y: f64, local: Option<(f64, f64)>) {
		let Some(surface) = focus else {
			if let Some(prev) = self.last_surface.take() {
				for manager in self.managers.values() {
					if manager.version() >= 5 && manager.id().same_client_as(&prev.id()) {
						manager.cursor_light_leave(&prev);
					}
				}
			}
			self.last = None;
			return;
		};
		if let Some(prev) = self.last_surface.as_ref()
			&& prev != &surface
		{
			for manager in self.managers.values() {
				if manager.version() >= 5 && manager.id().same_client_as(&prev.id()) {
					manager.cursor_light_leave(prev);
				}
			}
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
}

pub fn init(dh: &DisplayHandle) {
	background::init(dh);
	dh.create_global::<App, Manager, _>(5, ());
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
/// Regions paint bottom-to-top in list order. `optics` selects bevel
/// refraction/fringe; `radius` is already clamped to half the shorter side.
#[derive(Clone, Debug, PartialEq)]
pub struct Placement {
	pub tag: SurfaceTag,
	/// Clipped rectangle in output pixels. Each placement is its own
	/// scissored footprint; disjoint regions never share a bounding union.
	pub rect: [i32; 4],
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
}
#[derive(Clone, Copy)]
struct RegionHint {
	tag: SurfaceTag,
	rect: [f64; 4],
	radius: f64,
}
#[derive(Clone)]
struct ManagedRegionHint {
	tag: SurfaceTag,
	rect: [f64; 4],
	radius: f64,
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
		*self = Hint::default();
		if let Some(tag) = tag.filter(|_| rect[2] > 0 && rect[3] > 0) {
			self.material = Some(Material { tag, rect, optics });
		}
	}
	/// Replace the pending hint with an empty region list.
	fn clear_regions(&mut self) {
		*self = Hint::default();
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
		self.material = None;
		let Some(tag) = parse_tag(tag).filter(|tag| tag.wants_blur()) else {
			return;
		};
		let Some(rect) = profiles::quad_bounds(corners) else {
			return;
		};
		if self.managed.len() + self.regions.len() >= MAX_REGIONS {
			return;
		}
		let radius = if radius.is_finite() {
			radius.max(0.)
		} else {
			0.
		};
		self.managed.push(ManagedRegionHint {
			tag,
			rect,
			radius,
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

/// Returns true when the surface currently has committed material hint regions.
pub fn has_hint(surface: &WlSurface) -> bool {
	with_states(surface, |s| {
		let mut state = s.cached_state.get::<Hint>();
		let current = state.current();
		current.material.is_some() || !current.regions.is_empty() || !current.managed.is_empty()
	})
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
				radius: clamp_radius(region.radius, rect, scale),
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
		.collect()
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

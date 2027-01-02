//! Wayland fractional scales are expressed in units of 1/120.
use crate::server::App;
use smithay::{
	reexports::wayland_server::protocol::{wl_output::Transform, wl_surface::WlSurface},
	utils::{Logical, Rectangle, Size},
	wayland::{
		compositor::{RectangleKind, RegionAttributes, SurfaceAttributes, with_states},
		fractional_scale::{FractionalScaleHandler, with_fractional_scale},
		viewporter::{ViewportCachedState, ensure_viewport_valid},
	},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayProfile {
	CrtHdmi,
	Panel,
	Other,
}

impl DisplayProfile {
	pub fn default_scale(self) -> Scale {
		match self {
			Self::CrtHdmi => Scale(200),
			Self::Panel => Scale(160),
			Self::Other => Scale::ONE,
		}
	}

	pub fn detect(panel: bool, edid: &[u8]) -> Self {
		if panel {
			return Self::Panel;
		}
		let Some(block) = edid.get(..128) else {
			return Self::Other;
		};
		let vendor = u16::from_be_bytes([block[8], block[9]]);
		let crt = (3 << 10) | (18 << 5) | 20;
		if block[..8] == [0, 255, 255, 255, 255, 255, 255, 0]
			&& block.iter().fold(0u8, |a, b| a.wrapping_add(*b)) == 0
			&& vendor == crt
			&& block[54..126].as_chunks::<18>().0.iter().any(|d| {
				d[..5] == [0, 0, 0, 0xfc, 0]
					&& d[5..]
						.split(|b| *b == 10)
						.next()
						.is_some_and(|s| s.trim_ascii_end() == b"HDMI")
			}) {
			Self::CrtHdmi
		} else {
			Self::Other
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scale(pub u32);
impl Scale {
	pub const ONE: Self = Self(120);
	pub fn tile_bounds(
		self,
		rect: crate::tiling::Rect,
	) -> smithay::utils::Rectangle<i32, smithay::utils::Physical> {
		let px = |n: i32| (f64::from(n) * self.factor()).round() as i32;
		let (x, y) = (px(rect.x), px(rect.y));
		smithay::utils::Rectangle::new(
			(x, y).into(),
			(px(rect.x + rect.w) - x, px(rect.y + rect.h) - y).into(),
		)
	}
	pub fn factor(self) -> f64 {
		f64::from(self.0) / 120.
	}
	pub fn logical(self, n: u32) -> i32 {
		((n * 120 + self.0 / 2) / self.0) as i32
	}
	pub fn notify(self, surface: &WlSurface) {
		with_states(surface, |s| {
			with_fractional_scale(s, |f| f.set_preferred_scale(self.factor()))
		});
	}
}
impl FractionalScaleHandler for App {
	fn new_fractional_scale(&mut self, surface: WlSurface) {
		self.scenes[self.scene_index(&surface)]
			.scale
			.notify(&surface);
	}
}
smithay::delegate_fractional_scale!(App);
smithay::delegate_viewporter!(App);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Blit {
	pub opaque: bool,
	pub origin: [i32; 2],
	pub clip: [u32; 2],
	pub src: [f32; 4],
	pub dst: [u32; 2],
}
#[derive(Default)]
struct Opaque(std::cell::Cell<bool>);

pub fn record_format(
	surface: &WlSurface,
	buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
) {
	let opaque = smithay::backend::renderer::buffer_has_alpha(buffer) == Some(false);
	with_states(surface, |s| {
		s.data_map.insert_if_missing(Opaque::default);
		if let Some(value) = s.data_map.get::<Opaque>() {
			value.0.set(opaque);
		}
	});
}

// X11 clients do not distinguish opaque and translucent storage.
// Treat a committed X11 buffer as opaque so fullscreen windows can cover lower panels.
pub fn mark_x11_opaque(surface: &WlSurface) {
	with_states(surface, |s| {
		s.data_map.insert_if_missing(Opaque::default);
		if let Some(value) = s.data_map.get::<Opaque>() {
			value.0.set(true);
		}
	});
}

fn opaque_region_covers(region: Option<&RegionAttributes>, size: Size<i32, Logical>) -> bool {
	if size.w <= 0 || size.h <= 0 {
		return false;
	}
	let Some(region) = region else {
		return false;
	};
	let bounds = Rectangle::new((0, 0).into(), size);
	let mut covered = false;
	for &(kind, rect) in &region.rects {
		match kind {
			RectangleKind::Add => {
				if rect.contains_rect(bounds) {
					covered = true;
				}
			}
			RectangleKind::Subtract => {
				if rect.overlaps(bounds) {
					covered = false;
				}
			}
		}
	}
	covered
}

/// Convert a viewport source rectangle from post-transform logical surface
/// coordinates back into pre-transform logical buffer coordinates.
fn src_to_buffer(rect: [f64; 4], surface_size: (f64, f64), transform: Transform) -> [f64; 4] {
	let [x, y, rw, rh] = rect;
	let (sw, sh) = surface_size;
	match transform {
		Transform::Normal => [x, y, rw, rh],
		Transform::_90 => [sh - (y + rh), x, rh, rw],
		Transform::_180 => [sw - (x + rw), sh - (y + rh), rw, rh],
		Transform::_270 => [y, sw - (x + rw), rh, rw],
		Transform::Flipped => [sw - (x + rw), y, rw, rh],
		Transform::Flipped90 => [y, x, rh, rw],
		Transform::Flipped180 => [x, sh - (y + rh), rw, rh],
		Transform::Flipped270 => [sh - (y + rh), sw - (x + rw), rh, rw],
		_ => [x, y, rw, rh],
	}
}

impl crate::outputs::Scene {
	pub fn blit(&self, w: u32, h: u32) -> Option<Blit> {
		let blit = self.surface_blit(self.mapped.as_ref()?, w, h)?;
		(blit.src != [0., 0., w as f32, h as f32] || blit.dst != [w, h]).then_some(blit)
	}
	pub fn surface_blit(&self, surface: &WlSurface, w: u32, h: u32) -> Option<Blit> {
		with_states(surface, |s| {
			let (scale, transform, opaque_region) = {
				let mut attrs = s.cached_state.get::<SurfaceAttributes>();
				let current = attrs.current();
				(
					current.buffer_scale.max(1),
					current.buffer_transform,
					current.opaque_region.clone(),
				)
			};
			let raw_size: Size<i32, Logical> = (w as i32 / scale, h as i32 / scale).into();
			let surface_size = smithay::utils::Transform::from(transform).transform_size(raw_size);
			if !ensure_viewport_valid(s, surface_size) {
				return None;
			}
			let viewport = *s.cached_state.get::<ViewportCachedState>().current();
			let src = viewport
				.src
				.map(|r| {
					let mapped = src_to_buffer(
						[r.loc.x, r.loc.y, r.size.w, r.size.h],
						(f64::from(surface_size.w), f64::from(surface_size.h)),
						transform,
					);
					mapped.map(|v| (v * f64::from(scale)) as f32)
				})
				.unwrap_or([0., 0., w as f32, h as f32]);
			let logical = viewport.size().unwrap_or(surface_size);
			let dst = [logical.w, logical.h]
				.map(|v| (f64::from(v) * self.scale.factor()).round().max(1.) as u32);
			Some(Blit {
				opaque: s.data_map.get::<Opaque>().is_some_and(|v| v.0.get())
					|| opaque_region_covers(opaque_region.as_ref(), logical),
				src,
				dst,
				origin: [0, 0],
				clip: dst,
			})
		})
	}
}
/// Crops a surface blit to its `xdg_surface::set_window_geometry` rectangle
/// so client-side shadow margins do not offset or cut off tiled window edges.
pub fn crop_to_geometry(blit: &mut Blit, geo: [f32; 4], scale: f64, tex_w: u32, tex_h: u32) {
	let [gx_l, gy_l, gw_l, gh_l] = geo;
	if gw_l <= 0.0 || gh_l <= 0.0 || blit.dst[0] == 0 || blit.dst[1] == 0 {
		return;
	}
	let sx = blit.src[2] / blit.dst[0] as f32;
	let sy = blit.src[3] / blit.dst[1] as f32;
	let gx = (f64::from(gx_l) * scale) as f32;
	let gy = (f64::from(gy_l) * scale) as f32;
	let gw = (f64::from(gw_l) * scale) as f32;
	let gh = (f64::from(gh_l) * scale) as f32;
	let src_x = (blit.src[0] + gx * sx).clamp(0.0, tex_w.saturating_sub(1) as f32);
	let src_y = (blit.src[1] + gy * sy).clamp(0.0, tex_h.saturating_sub(1) as f32);
	let src_w = (gw * sx).min(tex_w as f32 - src_x).max(1.0);
	let src_h = (gh * sy).min(tex_h as f32 - src_y).max(1.0);
	blit.src = [src_x, src_y, src_w, src_h];
	blit.dst = [
		(src_w / sx).round().max(1.0) as u32,
		(src_h / sy).round().max(1.0) as u32,
	];
	blit.clip = blit.dst;
}

/// Returns the logical origin of `xdg_surface::set_window_geometry`, or `(0, 0)`.
pub fn window_geometry_origin(surface: &WlSurface) -> (i32, i32) {
	with_states(surface, |s| {
		s.cached_state
			.get::<smithay::wayland::shell::xdg::SurfaceCachedState>()
			.current()
			.geometry
			.map_or((0, 0), |g| (g.loc.x, g.loc.y))
	})
}

pub fn apply_window_geometry(
	blit: &mut Blit,
	surface: &WlSurface,
	scale: f64,
	tex_w: u32,
	tex_h: u32,
) {
	let geometry = with_states(surface, |s| {
		s.cached_state
			.get::<smithay::wayland::shell::xdg::SurfaceCachedState>()
			.current()
			.geometry
	});
	if let Some(geo) = geometry {
		crop_to_geometry(
			blit,
			[
				geo.loc.x as f32,
				geo.loc.y as f32,
				geo.size.w as f32,
				geo.size.h as f32,
			],
			scale,
			tex_w,
			tex_h,
		);
	}
}

#[test]
fn test_scale_crop_to_geometry() {
	let mut blit = Blit {
		opaque: false,
		src: [0.0, 0.0, 2320.0, 1500.0],
		dst: [2320, 1500],
		origin: [0, 0],
		clip: [2320, 1500],
	};
	crop_to_geometry(&mut blit, [16.0, 12.0, 2288.0, 1476.0], 1.0, 2320, 1500);
	assert_eq!(blit.src, [16.0, 12.0, 2288.0, 1476.0]);
	assert_eq!(blit.dst, [2288, 1476]);
	assert_eq!(blit.clip, [2288, 1476]);

	// Clamps safely when geometry extends beyond buffer bounds.
	let mut clamped = Blit {
		opaque: true,
		src: [0.0, 0.0, 100.0, 100.0],
		dst: [100, 100],
		origin: [0, 0],
		clip: [100, 100],
	};
	crop_to_geometry(&mut clamped, [10.0, 20.0, 200.0, 200.0], 1.0, 100, 100);
	assert_eq!(clamped.src, [10.0, 20.0, 90.0, 80.0]);
	assert_eq!(clamped.dst, [90, 80]);
}

#[test]
fn test_scale_display_profiles() {
	let panel = DisplayProfile::detect(true, &[]).default_scale();
	assert_eq!((panel.logical(1920), panel.logical(1200)), (1440, 900));
	let mut block = [0u8; 128];
	block[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
	block[8..10].copy_from_slice(&[0x0e, 0x54]);
	block[57] = 0xfc;
	block[59..64].copy_from_slice(b"HDMI\n");
	block[127] = block.iter().fold(0u8, |n, b| n.wrapping_sub(*b));
	let profile = DisplayProfile::detect(false, &block);
	assert_eq!(profile, DisplayProfile::CrtHdmi);
	let external = profile.default_scale();
	assert_eq!(
		(external.logical(2560), external.logical(1600)),
		(1536, 960)
	);
	block[127] ^= 1;
	assert_eq!(DisplayProfile::detect(false, &block), DisplayProfile::Other);
	block[59] = b'X';
	block[127] = 0;
	block[127] = block.iter().fold(0u8, |n, b| n.wrapping_sub(*b));
	assert_eq!(DisplayProfile::detect(false, &block), DisplayProfile::Other);
	assert_eq!(DisplayProfile::detect(false, &[]), DisplayProfile::Other);
}

#[test]
fn test_scale_src_to_buffer_all_transforms() {
	// Raw buffer 100x60, raw sub-rect [10, 5, 20, 15].
	let cases = [
		(Transform::Normal, (100.0, 60.0), [10.0, 5.0, 20.0, 15.0]),
		(Transform::_90, (60.0, 100.0), [5.0, 70.0, 15.0, 20.0]),
		(Transform::_180, (100.0, 60.0), [70.0, 40.0, 20.0, 15.0]),
		(Transform::_270, (60.0, 100.0), [40.0, 10.0, 15.0, 20.0]),
		(Transform::Flipped, (100.0, 60.0), [70.0, 5.0, 20.0, 15.0]),
		(Transform::Flipped90, (60.0, 100.0), [5.0, 10.0, 15.0, 20.0]),
		(
			Transform::Flipped180,
			(100.0, 60.0),
			[10.0, 40.0, 20.0, 15.0],
		),
		(
			Transform::Flipped270,
			(60.0, 100.0),
			[40.0, 70.0, 15.0, 20.0],
		),
	];
	for (transform, surface_size, surface_rect) in cases {
		assert_eq!(
			src_to_buffer(surface_rect, surface_size, transform),
			[10.0, 5.0, 20.0, 15.0],
			"transform={transform:?}"
		);
	}
}

#[test]
fn test_scale_opaque_region_covers_full() {
	let size: Size<i32, Logical> = (1920, 1080).into();
	let mut exact = RegionAttributes::default();
	exact
		.rects
		.push((RectangleKind::Add, Rectangle::new((0, 0).into(), size)));
	assert!(opaque_region_covers(Some(&exact), size));

	let mut oversized = RegionAttributes::default();
	oversized.rects.push((
		RectangleKind::Add,
		Rectangle::new((-10, -10).into(), (2000, 1200).into()),
	));
	assert!(opaque_region_covers(Some(&oversized), size));

	// Subtract outside bounds does not invalidate coverage.
	oversized.rects.push((
		RectangleKind::Subtract,
		Rectangle::new((1920, 0).into(), (100, 1080).into()),
	));
	assert!(opaque_region_covers(Some(&oversized), size));

	// A later full Add restores coverage after an earlier Subtract.
	let mut restored = RegionAttributes::default();
	restored
		.rects
		.push((RectangleKind::Add, Rectangle::new((0, 0).into(), size)));
	restored.rects.push((
		RectangleKind::Subtract,
		Rectangle::new((0, 0).into(), (10, 10).into()),
	));
	restored
		.rects
		.push((RectangleKind::Add, Rectangle::new((0, 0).into(), size)));
	assert!(opaque_region_covers(Some(&restored), size));
}

#[test]
fn test_scale_opaque_region_rejects_partial_and_subtract() {
	let size: Size<i32, Logical> = (1920, 1080).into();
	assert!(!opaque_region_covers(None, size));
	assert!(!opaque_region_covers(
		Some(&RegionAttributes::default()),
		size
	));

	let mut full = RegionAttributes::default();
	full.rects
		.push((RectangleKind::Add, Rectangle::new((0, 0).into(), size)));
	assert!(!opaque_region_covers(Some(&full), (0, 1080).into()));
	assert!(!opaque_region_covers(Some(&full), (1920, 0).into()));

	let mut partial = RegionAttributes::default();
	partial.rects.push((
		RectangleKind::Add,
		Rectangle::new((0, 0).into(), (1919, 1080).into()),
	));
	assert!(!opaque_region_covers(Some(&partial), size));

	let mut subtracted = full;
	subtracted.rects.push((
		RectangleKind::Subtract,
		Rectangle::new((100, 100).into(), (10, 10).into()),
	));
	assert!(!opaque_region_covers(Some(&subtracted), size));
}

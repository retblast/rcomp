//! Wayland fractional scales are expressed in units of 1/120.
use crate::server::App;
use smithay::{
	reexports::wayland_server::protocol::wl_surface::WlSurface,
	wayland::{
		compositor::{SurfaceAttributes, with_states},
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
		crate::subsurface::for_each(surface, |surface| {
			with_states(surface, |s| {
				with_fractional_scale(s, |f| f.set_preferred_scale(self.factor()))
			});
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

impl crate::outputs::Scene {
	pub fn blit(&self, w: u32, h: u32) -> Option<Blit> {
		let blit = self.surface_blit(self.mapped.as_ref()?, w, h)?;
		(blit.src != [0., 0., w as f32, h as f32] || blit.dst != [w, h]).then_some(blit)
	}
	pub fn surface_blit(&self, surface: &WlSurface, w: u32, h: u32) -> Option<Blit> {
		with_states(surface, |s| {
			let scale = s
				.cached_state
				.get::<SurfaceAttributes>()
				.current()
				.buffer_scale
				.max(1);
			let size = (w as i32 / scale, h as i32 / scale).into();
			if !ensure_viewport_valid(s, size) {
				return None;
			}
			let viewport = *s.cached_state.get::<ViewportCachedState>().current();
			let src = viewport
				.src
				.map(|r| {
					[r.loc.x, r.loc.y, r.size.w, r.size.h].map(|v| (v * f64::from(scale)) as f32)
				})
				.unwrap_or([0., 0., w as f32, h as f32]);
			let logical = viewport.size().unwrap_or(size);
			let dst = [logical.w, logical.h]
				.map(|v| (f64::from(v) * self.scale.factor()).round().max(1.) as u32);
			Some(Blit {
				opaque: s.data_map.get::<Opaque>().is_some_and(|v| v.0.get()),
				src,
				dst,
				origin: [0, 0],
				clip: dst,
			})
		})
	}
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

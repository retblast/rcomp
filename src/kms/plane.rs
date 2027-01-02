//! Atomic DRM scanout state: plane discovery, property-handle caching, and
//! commits.
//!
//! Atomic modesetting binds framebuffers explicitly to plane objects and
//! positions them with `SRC_*` / `CRTC_*` properties. This module discovers
//! dedicated primary and cursor planes per CRTC, caches property handles, and
//! builds atomic requests for modeset, page flip, hardware cursor, and power.
//!
//! Plane `SRC_*` values are 16.16 fixed point; `CRTC_X/Y` are signed integers
//! and `CRTC_W/H` are plain pixels. Page flips commit only the primary plane
//! with `PAGE_FLIP_EVENT | NONBLOCK` so the kernel still delivers
//! `Event::PageFlip` for frame timing and buffer retirement.

use super::Card;
use drm::control::{
	AtomicCommitFlags, Device, Mode, PlaneType, ResourceHandles, atomic::AtomicModeReq, connector,
	crtc, framebuffer, plane, property,
};
use std::collections::HashSet;

/// Encode a pixel count or offset as the 16.16 fixed point used by `SRC_*`.
pub(super) const fn to_fixed(value: u32) -> u64 {
	(value as u64) << 16
}

/// Encode a floating-point pixel value as 16.16 fixed point.
pub(super) fn f64_to_fixed(value: f64) -> u64 {
	(value.max(0.0) * 65536.0).round() as u64
}

/// DRM plane rotation bitmask for `ROTATE_0` (`linux/drm_mode.h`).
pub(super) const ROTATE_0: u64 = 1;
/// DRM plane rotation bitmask for `ROTATE_90`.
const ROTATE_90: u64 = 2;
/// DRM plane rotation bitmask for `ROTATE_180`.
const ROTATE_180: u64 = 4;
/// DRM plane rotation bitmask for `ROTATE_270`.
const ROTATE_270: u64 = 8;
/// DRM plane rotation bitmask for `REFLECT_X`.
const REFLECT_X: u64 = 16;

/// Map a `wl_output` transform to a DRM plane rotation bitmask.
///
/// Wayland `wl_surface.set_buffer_transform` specifies the transform already
/// applied by the client, so the compositor applies its inverse. `_90` and
/// `_270` swap to `ROTATE_270` and `ROTATE_90`; `Normal`, `_180`, and all
/// `Flipped*` variants are involutions.
///
/// `wl_output::Transform::Flipped` is a horizontal flip around the vertical
/// axis, matching `DRM_MODE_REFLECT_X`.
pub(super) const fn drm_rotation(
	transform: smithay::reexports::wayland_server::protocol::wl_output::Transform,
) -> Option<u64> {
	use smithay::reexports::wayland_server::protocol::wl_output::Transform;
	match transform {
		Transform::Normal => Some(ROTATE_0),
		Transform::_90 => Some(ROTATE_270),
		Transform::_180 => Some(ROTATE_180),
		Transform::_270 => Some(ROTATE_90),
		Transform::Flipped => Some(REFLECT_X | ROTATE_0),
		Transform::Flipped90 => Some(REFLECT_X | ROTATE_90),
		Transform::Flipped180 => Some(REFLECT_X | ROTATE_180),
		Transform::Flipped270 => Some(REFLECT_X | ROTATE_270),
		_ => None,
	}
}

/// Cached property handles for one plane.
#[derive(Clone, Copy, Debug)]
struct PlaneProps {
	crtc_id: property::Handle,
	fb_id: property::Handle,
	src_x: property::Handle,
	src_y: property::Handle,
	src_w: property::Handle,
	src_h: property::Handle,
	crtc_x: property::Handle,
	crtc_y: property::Handle,
	crtc_w: property::Handle,
	crtc_h: property::Handle,
	hotspot_x: Option<property::Handle>,
	hotspot_y: Option<property::Handle>,
	rotation: Option<property::Handle>,
}

/// Cached property handles for the CRTC and connector of one output.
#[derive(Clone, Copy, Debug)]
struct LinkProps {
	crtc_active: property::Handle,
	crtc_mode_id: property::Handle,
	conn_crtc_id: property::Handle,
}

/// A source rectangle in 16.16 fixed-point buffer pixels and the destination
/// rectangle in output pixels. The plane scales `src` onto `crtc`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PlaneRect {
	pub fb: framebuffer::Handle,
	/// Source sub-rectangle as (x, y, width, height) in 16.16 fixed point.
	pub src: (u64, u64, u64, u64),
	/// Destination rectangle as (x, y, width, height) in output pixels.
	pub crtc: (i32, i32, u32, u32),
	/// DRM rotation bitmask for the plane.
	pub rotation: u64,
}

impl PlaneRect {
	/// Full-output 1:1 rectangle covering `size` at `(0, 0)`.
	pub(super) const fn full(fb: framebuffer::Handle, size: (u32, u32)) -> Self {
		Self {
			fb,
			src: (0, 0, to_fixed(size.0), to_fixed(size.1)),
			crtc: (0, 0, size.0, size.1),
			rotation: ROTATE_0,
		}
	}

	/// Build a scaled rectangle, clipping the destination to the output and
	/// trimming the source proportionally. `src` is (x, y, width, height) in
	/// buffer pixels. Returns `None` for invalid source or empty destination.
	pub(super) fn clipped_scaled(
		fb: framebuffer::Handle,
		src: [f64; 4],
		buffer: (u32, u32),
		origin: (i32, i32),
		dst_size: (u32, u32),
		output: (u32, u32),
		rotation: u64,
	) -> Option<Self> {
		if !src.iter().all(|v| v.is_finite())
			|| src[0] < 0.0
			|| src[1] < 0.0
			|| src[2] <= 0.0
			|| src[3] <= 0.0
			|| src[0] + src[2] > f64::from(buffer.0) + 0.01
			|| src[1] + src[3] > f64::from(buffer.1) + 0.01
			|| dst_size.0 == 0
			|| dst_size.1 == 0
			|| output.0 == 0
			|| output.1 == 0
		{
			return None;
		}
		let ox = i64::from(origin.0);
		let oy = i64::from(origin.1);
		let x0 = ox.max(0);
		let y0 = oy.max(0);
		let x1 = (ox + i64::from(dst_size.0)).min(i64::from(output.0));
		let y1 = (oy + i64::from(dst_size.1)).min(i64::from(output.1));
		if x1 <= x0 || y1 <= y0 {
			return None;
		}
		if rotation != ROTATE_0
			&& (x0 != ox
				|| y0 != oy || x1 != ox + i64::from(dst_size.0)
				|| y1 != oy + i64::from(dst_size.1))
		{
			return None;
		}
		let visible_w = u32::try_from(x1 - x0).ok()?;
		let visible_h = u32::try_from(y1 - y0).ok()?;
		let left_frac = (x0 - ox) as f64 / f64::from(dst_size.0);
		let top_frac = (y0 - oy) as f64 / f64::from(dst_size.1);
		let width_frac = f64::from(visible_w) / f64::from(dst_size.0);
		let height_frac = f64::from(visible_h) / f64::from(dst_size.1);
		let clipped_src = [
			src[0] + left_frac * src[2],
			src[1] + top_frac * src[3],
			src[2] * width_frac,
			src[3] * height_frac,
		];
		let src_x = f64_to_fixed(clipped_src[0]).min(to_fixed(buffer.0));
		let src_y = f64_to_fixed(clipped_src[1]).min(to_fixed(buffer.1));
		let src_w = f64_to_fixed(clipped_src[2]).min(to_fixed(buffer.0) - src_x);
		let src_h = f64_to_fixed(clipped_src[3]).min(to_fixed(buffer.1) - src_y);
		if src_w == 0 || src_h == 0 {
			return None;
		}
		Some(Self {
			fb,
			src: (src_x, src_y, src_w, src_h),
			crtc: (
				i32::try_from(x0).ok()?,
				i32::try_from(y0).ok()?,
				visible_w,
				visible_h,
			),
			rotation,
		})
	}

	/// Build a rectangle from whole-pixel source and destination coordinates.
	pub(super) const fn from_pixels(
		fb: framebuffer::Handle,
		src: (u32, u32, u32, u32),
		crtc: (i32, i32, u32, u32),
	) -> Self {
		Self {
			fb,
			src: (
				to_fixed(src.0),
				to_fixed(src.1),
				to_fixed(src.2),
				to_fixed(src.3),
			),
			crtc,
			rotation: ROTATE_0,
		}
	}
}

/// Pending hardware cursor plane state for an atomic commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CursorPlaneUpdate {
	pub rect: Option<PlaneRect>,
	pub hotspot: (i32, i32),
}

/// Discover and cache everything needed to drive one output atomically.
pub(super) struct AtomicOutput {
	crtc: crtc::Handle,
	connector: connector::Handle,
	primary: plane::Handle,
	primary_props: PlaneProps,
	cursor: Option<(plane::Handle, PlaneProps)>,
	link: LinkProps,
	/// Mode blob for the active mode. Kept alive while the CRTC references it.
	mode_blob: Option<(Mode, u64)>,
}

/// True when an atomic `NONBLOCK` commit failed because another commit on the
/// same CRTC is still in flight (`EBUSY`).
pub(super) fn is_busy(error: &std::io::Error) -> bool {
	error.kind() == std::io::ErrorKind::ResourceBusy || error.raw_os_error() == Some(16)
}

/// Resolve one property handle by name on an object, if present.
fn property_by_name<O: drm::control::ResourceHandle>(
	card: &Card,
	object: O,
	name: &[u8],
) -> std::io::Result<Option<property::Handle>> {
	let props = card.get_properties(object)?;
	for (&handle, _) in props.iter() {
		let Ok(info) = card.get_property(handle) else {
			continue;
		};
		if info.name().to_bytes() == name {
			return Ok(Some(handle));
		}
	}
	Ok(None)
}

/// Require a property handle by name; error if the object lacks it.
fn require_property<O: drm::control::ResourceHandle>(
	card: &Card,
	object: O,
	name: &[u8],
) -> std::io::Result<property::Handle> {
	property_by_name(card, object, name)?.ok_or_else(|| {
		std::io::Error::new(
			std::io::ErrorKind::Unsupported,
			format!("missing {} property", String::from_utf8_lossy(name)),
		)
	})
}

/// Cache the plane properties required for scanout.
fn plane_props(card: &Card, handle: plane::Handle) -> std::io::Result<PlaneProps> {
	Ok(PlaneProps {
		crtc_id: require_property(card, handle, b"CRTC_ID")?,
		fb_id: require_property(card, handle, b"FB_ID")?,
		src_x: require_property(card, handle, b"SRC_X")?,
		src_y: require_property(card, handle, b"SRC_Y")?,
		src_w: require_property(card, handle, b"SRC_W")?,
		src_h: require_property(card, handle, b"SRC_H")?,
		crtc_x: require_property(card, handle, b"CRTC_X")?,
		crtc_y: require_property(card, handle, b"CRTC_Y")?,
		crtc_w: require_property(card, handle, b"CRTC_W")?,
		crtc_h: require_property(card, handle, b"CRTC_H")?,
		hotspot_x: property_by_name(card, handle, b"HOTSPOT_X")?,
		hotspot_y: property_by_name(card, handle, b"HOTSPOT_Y")?,
		rotation: property_by_name(card, handle, b"rotation")?,
	})
}

/// Plane type from the immutable `"type"` property.
fn plane_type(card: &Card, handle: plane::Handle) -> std::io::Result<PlaneType> {
	let props = card.get_properties(handle)?;
	for (&prop, &value) in props.iter() {
		let Ok(info) = card.get_property(prop) else {
			continue;
		};
		if info.name().to_bytes() == b"type" {
			return Ok(match value {
				v if v == PlaneType::Primary as u64 => PlaneType::Primary,
				v if v == PlaneType::Cursor as u64 => PlaneType::Cursor,
				_ => PlaneType::Overlay,
			});
		}
	}
	Ok(PlaneType::Overlay)
}

impl Card {
	/// Discover unused primary and cursor planes compatible with `crtc`, plus
	/// the CRTC and connector property handles needed for atomic commits.
	pub(super) fn atomic_output(
		&self,
		resources: &ResourceHandles,
		crtc_handle: crtc::Handle,
		connector_handle: connector::Handle,
		claimed: &mut HashSet<plane::Handle>,
	) -> std::io::Result<AtomicOutput> {
		let mut primary: Option<(plane::Handle, PlaneProps)> = None;
		let mut cursor: Option<(plane::Handle, PlaneProps)> = None;
		for handle in self.plane_handles()? {
			if claimed.contains(&handle) {
				continue;
			}
			let Ok(info) = self.get_plane(handle) else {
				continue;
			};
			if !resources
				.filter_crtcs(info.possible_crtcs())
				.contains(&crtc_handle)
			{
				continue;
			}
			match plane_type(self, handle)? {
				PlaneType::Primary if primary.is_none() => {
					if let Ok(props) = plane_props(self, handle) {
						primary = Some((handle, props));
					}
				}
				PlaneType::Cursor if cursor.is_none() => {
					if let Ok(props) = plane_props(self, handle) {
						cursor = Some((handle, props));
					}
				}
				_ => {}
			}
			if primary.is_some() && cursor.is_some() {
				break;
			}
		}
		let Some((primary, primary_props)) = primary else {
			return Err(std::io::Error::new(
				std::io::ErrorKind::NotFound,
				"no unused primary plane compatible with CRTC",
			));
		};
		claimed.insert(primary);
		if let Some((cursor_handle, _)) = cursor {
			claimed.insert(cursor_handle);
		}
		Ok(AtomicOutput {
			crtc: crtc_handle,
			connector: connector_handle,
			primary,
			primary_props,
			cursor,
			link: LinkProps {
				crtc_active: require_property(self, crtc_handle, b"ACTIVE")?,
				crtc_mode_id: require_property(self, crtc_handle, b"MODE_ID")?,
				conn_crtc_id: require_property(self, connector_handle, b"CRTC_ID")?,
			},
			mode_blob: None,
		})
	}
}

impl AtomicOutput {
	/// Add a plane's framebuffer and geometry (or detach it) to `req`.
	fn add_plane(
		&self,
		req: &mut AtomicModeReq,
		handle: plane::Handle,
		props: &PlaneProps,
		rect: Option<&PlaneRect>,
	) -> std::io::Result<()> {
		match rect {
			Some(rect) => {
				req.add_property(
					handle,
					props.crtc_id,
					property::Value::CRTC(Some(self.crtc)),
				);
				req.add_property(
					handle,
					props.fb_id,
					property::Value::Framebuffer(Some(rect.fb)),
				);
				req.add_property(
					handle,
					props.src_x,
					property::Value::UnsignedRange(rect.src.0),
				);
				req.add_property(
					handle,
					props.src_y,
					property::Value::UnsignedRange(rect.src.1),
				);
				req.add_property(
					handle,
					props.src_w,
					property::Value::UnsignedRange(rect.src.2),
				);
				req.add_property(
					handle,
					props.src_h,
					property::Value::UnsignedRange(rect.src.3),
				);
				req.add_property(
					handle,
					props.crtc_x,
					property::Value::SignedRange(i64::from(rect.crtc.0)),
				);
				req.add_property(
					handle,
					props.crtc_y,
					property::Value::SignedRange(i64::from(rect.crtc.1)),
				);
				req.add_property(
					handle,
					props.crtc_w,
					property::Value::UnsignedRange(u64::from(rect.crtc.2)),
				);
				req.add_property(
					handle,
					props.crtc_h,
					property::Value::UnsignedRange(u64::from(rect.crtc.3)),
				);
				if let Some(rot_prop) = props.rotation {
					req.add_property(handle, rot_prop, property::Value::Bitmask(rect.rotation));
				} else if rect.rotation != ROTATE_0 {
					return Err(std::io::Error::new(
						std::io::ErrorKind::Unsupported,
						"plane missing rotation property",
					));
				}
			}
			None => {
				req.add_property(handle, props.crtc_id, property::Value::CRTC(None));
				req.add_property(handle, props.fb_id, property::Value::Framebuffer(None));
				if let Some(rot_prop) = props.rotation {
					req.add_property(handle, rot_prop, property::Value::Bitmask(ROTATE_0));
				}
			}
		}
		Ok(())
	}

	/// Create or reuse the `MODE_ID` property blob for `mode`.
	/// Returns `(blob_id, created_new)`.
	fn create_or_reuse_mode_blob(&self, card: &Card, mode: &Mode) -> std::io::Result<(u64, bool)> {
		if let Some((cached, blob)) = self.mode_blob
			&& cached == *mode
		{
			return Ok((blob, false));
		}
		let value = card.create_property_blob(mode)?;
		let blob = match value {
			property::Value::Blob(id) => id,
			other => {
				return Err(std::io::Error::new(
					std::io::ErrorKind::InvalidData,
					format!("MODE_ID blob expected, got {other:?}"),
				));
			}
		};
		Ok((blob, true))
	}

	/// Destroy the cached `MODE_ID` blob after the CRTC no longer references it.
	pub(super) fn destroy_mode_blob(&mut self, card: &Card) {
		if let Some((_, blob)) = self.mode_blob.take()
			&& blob != 0
		{
			let _ = card.destroy_property_blob(blob);
		}
	}

	/// Perform an atomic modeset to enable the CRTC, link the connector, and
	/// attach the primary plane framebuffer.
	pub(super) fn enable(
		&mut self,
		card: &Card,
		mode: &Mode,
		rect: &PlaneRect,
	) -> std::io::Result<()> {
		let (blob, created) = self.create_or_reuse_mode_blob(card, mode)?;
		let mut req = AtomicModeReq::new();
		req.add_property(
			self.connector,
			self.link.conn_crtc_id,
			property::Value::CRTC(Some(self.crtc)),
		);
		req.add_property(
			self.crtc,
			self.link.crtc_mode_id,
			property::Value::Blob(blob),
		);
		req.add_property(
			self.crtc,
			self.link.crtc_active,
			property::Value::Boolean(true),
		);
		if let Err(err) = self.add_plane(&mut req, self.primary, &self.primary_props, Some(rect)) {
			if created && blob != 0 {
				let _ = card.destroy_property_blob(blob);
			}
			return Err(err);
		}
		let result = card.atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req);
		if result.is_ok() {
			if created {
				let old = self.mode_blob.replace((*mode, blob));
				if let Some((_, old_blob)) = old
					&& old_blob != 0
				{
					let _ = card.destroy_property_blob(old_blob);
				}
			}
		} else if created && blob != 0 {
			let _ = card.destroy_property_blob(blob);
		}
		result
	}

	/// Disable the CRTC, unlink the connector, detach primary and cursor
	/// planes, and release the `MODE_ID` blob once the commit succeeds.
	pub(super) fn disable(&mut self, card: &Card) -> std::io::Result<()> {
		let mut req = AtomicModeReq::new();
		req.add_property(
			self.crtc,
			self.link.crtc_active,
			property::Value::Boolean(false),
		);
		req.add_property(self.crtc, self.link.crtc_mode_id, property::Value::Blob(0));
		req.add_property(
			self.connector,
			self.link.conn_crtc_id,
			property::Value::CRTC(None),
		);
		self.add_plane(&mut req, self.primary, &self.primary_props, None)?;
		if let Some((cursor, props)) = self.cursor {
			self.add_plane(&mut req, cursor, &props, None)?;
		}
		let result = card.atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req);
		if result.is_ok() {
			self.destroy_mode_blob(card);
		}
		result
	}

	/// Toggle CRTC power (`ACTIVE`) without tearing down mode, connector link,
	/// or attached scanout framebuffer. Replaces legacy connector `DPMS`.
	pub(super) fn set_active(&self, card: &Card, active: bool) -> std::io::Result<()> {
		let mut req = AtomicModeReq::new();
		req.add_property(
			self.crtc,
			self.link.crtc_active,
			property::Value::Boolean(active),
		);
		card.atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req)
	}

	/// Report whether a dedicated hardware cursor plane is available.
	pub(super) fn has_cursor_plane(&self) -> bool {
		self.cursor.is_some()
	}

	/// Add a cursor plane update (or detach it) to `req`.
	fn add_cursor_plane(
		&self,
		req: &mut AtomicModeReq,
		update: &CursorPlaneUpdate,
	) -> std::io::Result<()> {
		let Some((cursor, props)) = self.cursor else {
			if update.rect.is_some() {
				return Err(std::io::Error::new(
					std::io::ErrorKind::Unsupported,
					"no hardware cursor plane available",
				));
			}
			return Ok(());
		};
		self.add_plane(req, cursor, &props, update.rect.as_ref())?;
		if update.rect.is_some()
			&& let (Some(hx), Some(hy)) = (props.hotspot_x, props.hotspot_y)
		{
			req.add_property(
				cursor,
				hx,
				property::Value::SignedRange(i64::from(update.hotspot.0)),
			);
			req.add_property(
				cursor,
				hy,
				property::Value::SignedRange(i64::from(update.hotspot.1)),
			);
		}
		Ok(())
	}

	/// Commit a primary-plane update and an optional cursor-plane update in
	/// one atomic request with `PAGE_FLIP_EVENT | NONBLOCK`.
	pub(super) fn flip_with_cursor(
		&self,
		card: &Card,
		rect: &PlaneRect,
		cursor: Option<&CursorPlaneUpdate>,
	) -> std::io::Result<()> {
		let mut req = AtomicModeReq::new();
		self.add_plane(&mut req, self.primary, &self.primary_props, Some(rect))?;
		if let Some(update) = cursor {
			self.add_cursor_plane(&mut req, update)?;
		}
		card.atomic_commit(
			AtomicCommitFlags::PAGE_FLIP_EVENT | AtomicCommitFlags::NONBLOCK,
			req,
		)
	}

	/// Validate a primary-plane rectangle without committing it.
	pub(super) fn test_plane(&self, card: &Card, rect: &PlaneRect) -> std::io::Result<()> {
		let mut req = AtomicModeReq::new();
		self.add_plane(&mut req, self.primary, &self.primary_props, Some(rect))?;
		card.atomic_commit(
			AtomicCommitFlags::TEST_ONLY | AtomicCommitFlags::NONBLOCK,
			req,
		)
	}

	/// Commit a decoupled cursor-plane update with `NONBLOCK`. Callers handle
	/// `is_busy` by deferring the latest cursor state until the next flip event.
	pub(super) fn set_cursor(
		&self,
		card: &Card,
		rect: Option<&PlaneRect>,
		hotspot: (i32, i32),
	) -> std::io::Result<()> {
		if self.cursor.is_none() {
			return Err(std::io::Error::new(
				std::io::ErrorKind::Unsupported,
				"no hardware cursor plane available",
			));
		}
		let mut req = AtomicModeReq::new();
		let update = CursorPlaneUpdate {
			rect: rect.copied(),
			hotspot,
		};
		self.add_cursor_plane(&mut req, &update)?;
		card.atomic_commit(AtomicCommitFlags::NONBLOCK, req)
	}
}

#[cfg(test)]
mod tests {
	use super::{PlaneRect, REFLECT_X, ROTATE_0, drm_rotation, is_busy, to_fixed};
	use drm::control::framebuffer;
	use smithay::reexports::wayland_server::protocol::wl_output::Transform;
	use std::io;
	use std::num::NonZeroU32;

	#[test]
	fn test_plane_to_fixed_encodes_16_16() {
		assert_eq!(to_fixed(0), 0);
		assert_eq!(to_fixed(1), 1 << 16);
		assert_eq!(to_fixed(2560), 2560u64 << 16);
		assert_eq!(to_fixed(1600), 1600u64 << 16);
	}

	#[test]
	fn test_plane_clipped_scaled_preserves_full_scaled_rect() {
		let fb = framebuffer::Handle::from(NonZeroU32::MIN);
		let rect = PlaneRect::clipped_scaled(
			fb,
			[0.0, 0.0, 1200.0, 800.0],
			(1200, 800),
			(0, 0),
			(2560, 1600),
			(2560, 1600),
			ROTATE_0,
		);
		assert_eq!(
			rect.map(|r| r.src),
			Some((0, 0, to_fixed(1200), to_fixed(800)))
		);
		assert_eq!(rect.map(|r| r.crtc), Some((0, 0, 2560, 1600)));
	}

	#[test]
	fn test_plane_clipped_scaled_trims_negative_origin_and_overscan() {
		let fb = framebuffer::Handle::from(NonZeroU32::MIN);
		let rect = PlaneRect::clipped_scaled(
			fb,
			[0.0, 0.0, 2600.0, 1620.0],
			(2600, 1620),
			(-20, -20),
			(2600, 1620),
			(2560, 1600),
			ROTATE_0,
		);
		assert_eq!(rect.map(|r| r.crtc), Some((0, 0, 2560, 1600)));
		let Some(rect) = rect else {
			panic!("expected clipped rect");
		};
		assert_eq!(rect.src.0, (20.0f64 * 65536.0).round() as u64);
		assert_eq!(rect.src.1, (20.0f64 * 65536.0).round() as u64);
		assert_eq!(rect.src.2, (2560.0f64 * 65536.0).round() as u64);
		assert_eq!(rect.src.3, (1600.0f64 * 65536.0).round() as u64);
	}

	#[test]
	fn test_plane_clipped_scaled_rejects_out_of_bounds_source() {
		let fb = framebuffer::Handle::from(NonZeroU32::MIN);
		assert_eq!(
			PlaneRect::clipped_scaled(
				fb,
				[100.0, 0.0, 1200.0, 800.0],
				(1200, 800),
				(0, 0),
				(2560, 1600),
				(2560, 1600),
				ROTATE_0
			),
			None
		);
		assert_eq!(
			PlaneRect::clipped_scaled(
				fb,
				[0.0, 0.0, 0.0, 800.0],
				(1200, 800),
				(0, 0),
				(2560, 1600),
				(2560, 1600),
				ROTATE_0
			),
			None
		);
		assert_eq!(
			PlaneRect::clipped_scaled(
				fb,
				[0.0, 0.0, f64::NAN, 800.0],
				(1200, 800),
				(0, 0),
				(2560, 1600),
				(2560, 1600),
				ROTATE_0
			),
			None
		);
	}

	#[test]
	fn test_plane_drm_rotation_maps_all_transforms() {
		assert_eq!(drm_rotation(Transform::Normal), Some(ROTATE_0));
		assert_eq!(drm_rotation(Transform::_90), Some(8));
		assert_eq!(drm_rotation(Transform::_180), Some(4));
		assert_eq!(drm_rotation(Transform::_270), Some(2));
		assert_eq!(drm_rotation(Transform::Flipped), Some(REFLECT_X | ROTATE_0));
		assert_eq!(drm_rotation(Transform::Flipped90), Some(REFLECT_X | 2));
		assert_eq!(drm_rotation(Transform::Flipped180), Some(REFLECT_X | 4));
		assert_eq!(drm_rotation(Transform::Flipped270), Some(REFLECT_X | 8));
	}

	#[test]
	fn test_plane_clipped_scaled_rejects_clipped_rotated_rect() {
		let fb = framebuffer::Handle::from(NonZeroU32::MIN);
		assert_eq!(
			PlaneRect::clipped_scaled(
				fb,
				[0.0, 0.0, 2600.0, 1620.0],
				(2600, 1620),
				(-20, -20),
				(2600, 1620),
				(2560, 1600),
				2,
			),
			None
		);
		let rect = PlaneRect::clipped_scaled(
			fb,
			[0.0, 0.0, 1200.0, 800.0],
			(1200, 800),
			(0, 0),
			(2560, 1600),
			(2560, 1600),
			2,
		);
		assert_eq!(rect.map(|r| r.rotation), Some(2));
	}

	#[test]
	fn test_plane_is_busy_detects_ebusy() {
		assert!(is_busy(&io::Error::from_raw_os_error(16)));
		assert!(!is_busy(&io::Error::from_raw_os_error(22)));
	}

	#[test]
	fn test_plane_clipped_scaled_clamps_epsilon_overshoot() {
		let fb = framebuffer::Handle::from(NonZeroU32::MIN);
		let rect = PlaneRect::clipped_scaled(
			fb,
			[0.0, 0.0, 1200.005, 800.0],
			(1200, 800),
			(0, 0),
			(2560, 1600),
			(2560, 1600),
			ROTATE_0,
		);
		assert_eq!(
			rect.map(|r| r.src),
			Some((0, 0, to_fixed(1200), to_fixed(800)))
		);
	}
}

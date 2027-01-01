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
}

impl PlaneRect {
	/// Full-output 1:1 rectangle covering `size` at `(0, 0)`.
	pub(super) const fn full(fb: framebuffer::Handle, size: (u32, u32)) -> Self {
		Self {
			fb,
			src: (0, 0, to_fixed(size.0), to_fixed(size.1)),
			crtc: (0, 0, size.0, size.1),
		}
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
		}
	}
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
	mode_blob: Option<u64>,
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
					primary = Some((handle, plane_props(self, handle)?));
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
	) {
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
			}
			None => {
				req.add_property(handle, props.crtc_id, property::Value::CRTC(None));
				req.add_property(handle, props.fb_id, property::Value::Framebuffer(None));
			}
		}
	}

	/// Create or reuse the `MODE_ID` property blob for `mode`.
	fn mode_blob(&mut self, card: &Card, mode: &Mode) -> std::io::Result<u64> {
		if let Some(blob) = self.mode_blob {
			return Ok(blob);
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
		self.mode_blob = Some(blob);
		Ok(blob)
	}

	/// Destroy the cached `MODE_ID` blob after the CRTC no longer references it.
	fn destroy_mode_blob(&mut self, card: &Card) {
		if let Some(blob) = self.mode_blob.take()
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
		let blob = self.mode_blob(card, mode)?;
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
		self.add_plane(&mut req, self.primary, &self.primary_props, Some(rect));
		card.atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req)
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
		self.add_plane(&mut req, self.primary, &self.primary_props, None);
		if let Some((cursor, props)) = self.cursor {
			self.add_plane(&mut req, cursor, &props, None);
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

	/// Commit a primary-plane update with `PAGE_FLIP_EVENT | NONBLOCK`.
	pub(super) fn flip(&self, card: &Card, rect: &PlaneRect) -> std::io::Result<()> {
		let mut req = AtomicModeReq::new();
		self.add_plane(&mut req, self.primary, &self.primary_props, Some(rect));
		card.atomic_commit(
			AtomicCommitFlags::PAGE_FLIP_EVENT | AtomicCommitFlags::NONBLOCK,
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
		let Some((cursor, props)) = self.cursor else {
			return Err(std::io::Error::new(
				std::io::ErrorKind::Unsupported,
				"no hardware cursor plane available",
			));
		};
		let mut req = AtomicModeReq::new();
		self.add_plane(&mut req, cursor, &props, rect);
		if rect.is_some()
			&& let (Some(hx), Some(hy)) = (props.hotspot_x, props.hotspot_y)
		{
			req.add_property(
				cursor,
				hx,
				property::Value::SignedRange(i64::from(hotspot.0)),
			);
			req.add_property(
				cursor,
				hy,
				property::Value::SignedRange(i64::from(hotspot.1)),
			);
		}
		card.atomic_commit(AtomicCommitFlags::NONBLOCK, req)
	}
}

#[cfg(test)]
mod tests {
	use super::{is_busy, to_fixed};
	use std::io;

	#[test]
	fn test_plane_to_fixed_encodes_16_16() {
		assert_eq!(to_fixed(0), 0);
		assert_eq!(to_fixed(1), 1 << 16);
		assert_eq!(to_fixed(2560), 2560u64 << 16);
		assert_eq!(to_fixed(1600), 1600u64 << 16);
	}

	#[test]
	fn test_plane_is_busy_detects_ebusy() {
		assert!(is_busy(&io::Error::from_raw_os_error(16)));
		assert!(!is_busy(&io::Error::from_raw_os_error(22)));
	}
}

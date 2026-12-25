//! Transactional DRM atomic color-property commits (`max bpc`, `Colorspace`,
//! `HDR_OUTPUT_METADATA`).

use super::Card;
use crate::color::{
	KmsColorState, KmsPlaneCaps,
	link::{ConnectorColorspace, KmsBackend, LinkError},
};
use drm::{
	ClientCapability,
	buffer::DrmFourcc,
	control::{AtomicCommitFlags, Device, atomic::AtomicModeReq, connector, crtc, property},
};

/// Known Linux DRM kernel driver families for color capability policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DrmDriver {
	Intel,
	Amdgpu,
	Nvidia,
	Other,
}

impl DrmDriver {
	pub(super) fn classify(name: &str) -> Self {
		match name {
			"i915" | "xe" => Self::Intel,
			"amdgpu" => Self::Amdgpu,
			"nvidia-drm" => Self::Nvidia,
			_ => Self::Other,
		}
	}

	pub(super) fn detect(card: &Card) -> Self {
		let Ok(driver) = drm::Device::get_driver(card) else {
			return Self::Other;
		};
		Self::classify(&driver.name().to_string_lossy())
	}

	pub(super) const fn supports_pipe_dither(self) -> bool {
		matches!(self, Self::Intel | Self::Amdgpu | Self::Nvidia)
	}
}

/// Probes real connector, CRTC, plane, and driver color capabilities.
pub(super) fn probe_plane_caps(
	card: &Card,
	connector: connector::Handle,
	crtc: Option<crtc::Handle>,
) -> KmsPlaneCaps {
	let driver = DrmDriver::detect(card);
	let mut caps = KmsPlaneCaps::default();
	if let Ok(props) = card.get_properties(connector) {
		for (&handle, _) in props.iter() {
			let Ok(info) = card.get_property(handle) else {
				continue;
			};
			match info.name().to_bytes() {
				b"max bpc" => {
					caps.has_max_bpc_prop = true;
					if let property::ValueType::UnsignedRange(min, max) = info.value_type() {
						caps.min_bpc = (min as u8).max(6);
						caps.max_bpc = (max as u8).max(8);
					}
				}
				b"Colorspace" => {
					if let property::ValueType::Enum(values) = info.value_type() {
						caps.has_colorspace_prop = values
							.values()
							.1
							.iter()
							.any(|item| item.name().to_bytes() == b"BT2020_RGB");
					}
				}
				b"HDR_OUTPUT_METADATA" => {
					caps.has_hdr_metadata_prop = true;
				}
				_ => {}
			}
		}
	}
	if let Some(crtc_handle) = crtc
		&& let Ok(props) = card.get_properties(crtc_handle)
	{
		let mut has_ctm = false;
		let mut has_lut = false;
		for (&handle, _) in props.iter() {
			let Ok(info) = card.get_property(handle) else {
				continue;
			};
			match info.name().to_bytes() {
				b"CTM" => has_ctm = true,
				b"DEGAMMA_LUT" | b"GAMMA_LUT" => has_lut = true,
				_ => {}
			}
		}
		caps.supports_hw_csc = has_ctm;
		caps.supports_hw_lut = has_lut;
	}
	if let Ok(planes) = card.plane_handles() {
		caps.supports_10bit_buffer = planes.iter().any(|&plane| {
			card.get_plane(plane).is_ok_and(|info| {
				info.formats().iter().any(|&fmt| {
					fmt == DrmFourcc::Xrgb2101010 as u32 || fmt == DrmFourcc::Argb2101010 as u32
				})
			})
		});
	}
	// i915/xe, amdgpu, and recent nvidia-drm perform hardware pipe dithering when
	// reducing bit depth to max_bpc; other drivers fall back to shader dithering.
	caps.supports_hw_dither = caps.has_max_bpc_prop && driver.supports_pipe_dither();
	caps
}

/// Cached connector color property handles and active HDR metadata blob ID.
pub(super) struct ColorProps {
	max_bpc_prop: Option<property::Handle>,
	colorspace_prop: Option<(property::Handle, Option<u64>, Option<u64>)>,
	hdr_metadata_prop: Option<property::Handle>,
	atomic_enabled: bool,
	previous_blob: Option<u64>,
}

impl ColorProps {
	pub(super) fn destroy_previous_blob(&mut self, card: &Card) {
		if let Some(id) = self.previous_blob.take()
			&& id != 0
		{
			let _ = card.destroy_property_blob(id);
		}
	}

	pub(super) fn new(card: &Card, connector: connector::Handle) -> Self {
		let atomic_enabled =
			drm::Device::set_client_capability(card, ClientCapability::Atomic, true).is_ok();
		let mut max_bpc_prop = None;
		let mut colorspace_prop = None;
		let mut hdr_metadata_prop = None;
		if let Ok(props) = card.get_properties(connector) {
			for (&handle, _) in props.iter() {
				let Ok(info) = card.get_property(handle) else {
					continue;
				};
				match info.name().to_bytes() {
					b"max bpc" => max_bpc_prop = Some(handle),
					b"Colorspace" => {
						let mut default_val = None;
						let mut bt2020_val = None;
						if let property::ValueType::Enum(values) = info.value_type() {
							for item in values.values().1 {
								match item.name().to_bytes() {
									b"Default" => default_val = Some(item.value()),
									b"BT2020_RGB" => bt2020_val = Some(item.value()),
									_ => {}
								}
							}
						}
						colorspace_prop = Some((handle, default_val, bt2020_val));
					}
					b"HDR_OUTPUT_METADATA" => hdr_metadata_prop = Some(handle),
					_ => {}
				}
			}
		}
		Self {
			max_bpc_prop,
			colorspace_prop,
			hdr_metadata_prop,
			atomic_enabled,
			previous_blob: None,
		}
	}
}

/// Resolves connector color properties and executes atomic `TEST_ONLY` + commit.
pub(super) struct DrmColorBackend<'a> {
	card: &'a Card,
	connector: connector::Handle,
	props: &'a mut ColorProps,
}

impl<'a> DrmColorBackend<'a> {
	pub(super) fn with_props(
		card: &'a Card,
		connector: connector::Handle,
		props: &'a mut ColorProps,
	) -> Self {
		Self {
			card,
			connector,
			props,
		}
	}

	fn build_request(&self, state: &KmsColorState, blob_id: u64) -> AtomicModeReq {
		let mut req = AtomicModeReq::new();
		if let Some(prop) = self.props.max_bpc_prop {
			req.add_property(
				self.connector,
				prop,
				property::Value::UnsignedRange(u64::from(state.max_bpc)),
			);
		}
		if let Some((prop, default_val, bt2020_val)) = self.props.colorspace_prop {
			let value = match state.colorspace {
				ConnectorColorspace::Bt2020Rgb => bt2020_val.or(default_val),
				ConnectorColorspace::Default => default_val,
			};
			if let Some(v) = value {
				req.add_property(self.connector, prop, property::Value::Unknown(v));
			}
		}
		if let Some(prop) = self.props.hdr_metadata_prop {
			req.add_property(self.connector, prop, property::Value::Blob(blob_id));
		}
		req
	}

	fn create_blob(&self, state: &KmsColorState) -> Result<Option<u64>, LinkError> {
		let Some(meta) = state.hdr_metadata else {
			return Ok(None);
		};
		if self.props.hdr_metadata_prop.is_none() {
			return Ok(None);
		}
		let bytes = meta.to_drm_blob();
		let value = self
			.card
			.create_property_blob(&bytes)
			.map_err(|e| LinkError {
				message: format!("create HDR_OUTPUT_METADATA blob failed: {e}"),
			})?;
		Ok(match value {
			property::Value::Blob(id) => Some(id),
			_ => None,
		})
	}

	fn destroy_blob(&self, id: u64) {
		if id != 0 {
			let _ = self.card.destroy_property_blob(id);
		}
	}
}

impl KmsBackend for DrmColorBackend<'_> {
	fn test_atomic(&self, state: &KmsColorState) -> Result<(), LinkError> {
		if !self.props.atomic_enabled {
			return Ok(());
		}
		let blob = self.create_blob(state)?;
		let req = self.build_request(state, blob.unwrap_or(0));
		let res = self
			.card
			.atomic_commit(
				AtomicCommitFlags::TEST_ONLY | AtomicCommitFlags::ALLOW_MODESET,
				req,
			)
			.map_err(|e| LinkError {
				message: format!("atomic color test failed: {e}"),
			});
		if let Some(id) = blob {
			self.destroy_blob(id);
		}
		res
	}

	fn commit_atomic(&mut self, state: &KmsColorState) -> Result<(), LinkError> {
		let blob = self.create_blob(state)?;
		let blob_id = blob.unwrap_or(0);
		if self.props.atomic_enabled {
			let req = self.build_request(state, blob_id);
			let res = self
				.card
				.atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req)
				.map_err(|e| LinkError {
					message: format!("atomic color commit failed: {e}"),
				});
			if res.is_err() {
				if let Some(id) = blob {
					self.destroy_blob(id);
				}
				return res;
			}
		} else {
			if let Some(prop) = self.props.max_bpc_prop
				&& let Err(e) =
					self.card
						.set_property(self.connector, prop, u64::from(state.max_bpc))
			{
				if let Some(id) = blob {
					self.destroy_blob(id);
				}
				return Err(LinkError {
					message: format!("set max bpc failed: {e}"),
				});
			}
			if let Some((prop, default_val, bt2020_val)) = self.props.colorspace_prop {
				let value = match state.colorspace {
					ConnectorColorspace::Bt2020Rgb => bt2020_val.or(default_val),
					ConnectorColorspace::Default => default_val,
				};
				if let Some(v) = value
					&& let Err(e) = self.card.set_property(self.connector, prop, v)
				{
					if let Some(id) = blob {
						self.destroy_blob(id);
					}
					return Err(LinkError {
						message: format!("set Colorspace failed: {e}"),
					});
				}
			}
			if let Some(prop) = self.props.hdr_metadata_prop
				&& let Err(e) = self.card.set_property(self.connector, prop, blob_id)
			{
				if let Some(id) = blob {
					self.destroy_blob(id);
				}
				return Err(LinkError {
					message: format!("set HDR_OUTPUT_METADATA failed: {e}"),
				});
			}
		}
		if let Some(old) = self.props.previous_blob.replace(blob_id) {
			self.destroy_blob(old);
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::DrmDriver;

	#[test]
	fn test_atomic_driver_classification() {
		assert_eq!(DrmDriver::classify("i915"), DrmDriver::Intel);
		assert_eq!(DrmDriver::classify("xe"), DrmDriver::Intel);
		assert_eq!(DrmDriver::classify("amdgpu"), DrmDriver::Amdgpu);
		assert_eq!(DrmDriver::classify("nvidia-drm"), DrmDriver::Nvidia);
		assert_eq!(DrmDriver::classify("virtio_gpu"), DrmDriver::Other);
		assert!(DrmDriver::Intel.supports_pipe_dither());
		assert!(DrmDriver::Amdgpu.supports_pipe_dither());
		assert!(DrmDriver::Nvidia.supports_pipe_dither());
		assert!(!DrmDriver::Other.supports_pipe_dither());
	}
}

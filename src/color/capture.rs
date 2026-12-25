//! Color-space semantics for screenshots and screencast capture.
//!
//! Captures are taken from a defined pre-LUT color state (never raw post-LUT
//! wire pixels) and carry explicit HDR metadata when capturing HDR outputs.

use super::{
	link::{EdidCapabilities, HdrOutputMetadata},
	state::{ColorPrimaries, OutputColorState, TransferFunction},
};
use serde::{Deserialize, Serialize};

/// Color description attached to captured screenshot/screencast frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureColorInfo {
	pub primaries: ColorPrimaries,
	pub transfer: TransferFunction,
	pub pre_lut_scene_space: bool,
	pub hdr_metadata: Option<HdrOutputMetadata>,
}

impl CaptureColorInfo {
	pub fn from_output(output: &OutputColorState, edid: &EdidCapabilities) -> Self {
		if output.mode.is_hdr() {
			Self {
				primaries: ColorPrimaries::Bt2020,
				transfer: output.transfer,
				pre_lut_scene_space: true,
				hdr_metadata: HdrOutputMetadata::from_output(output, edid),
			}
		} else {
			Self {
				primaries: ColorPrimaries::Srgb,
				transfer: TransferFunction::Srgb,
				pre_lut_scene_space: true,
				hdr_metadata: None,
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_color_capture_info_sdr_and_hdr_semantics() {
		let edid = EdidCapabilities {
			supports_bt2020_rgb: true,
			supports_pq: true,
			static_hdr_max_nits: Some(1000),
			static_hdr_min_nits_milli: Some(1),
			static_hdr_max_fall_nits: Some(400),
			..Default::default()
		};
		let sdr = CaptureColorInfo::from_output(&OutputColorState::sdr_default(), &edid);
		assert!(sdr.pre_lut_scene_space);
		assert_eq!(sdr.primaries, ColorPrimaries::Srgb);
		assert_eq!(sdr.transfer, TransferFunction::Srgb);
		assert!(sdr.hdr_metadata.is_none());

		let hdr = CaptureColorInfo::from_output(&OutputColorState::bt2100_pq(203.0, 1000.0), &edid);
		assert!(hdr.pre_lut_scene_space);
		assert_eq!(hdr.primaries, ColorPrimaries::Bt2020);
		assert_eq!(hdr.transfer, TransferFunction::Pq);
		assert!(hdr.hdr_metadata.is_some());
	}
}

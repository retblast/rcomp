//! Immutable value types for source, blending, and output color states.
//!
//! Buffer pixel format describes memory layout and bit depth only. Color space
//! is never inferred from buffer format.

use serde::{Deserialize, Serialize};
use std::hash::{Hash, Hasher};

/// Total-order, hashable wrapper around a finite `f32`.
///
/// Negative zero is normalized to positive zero so equal numeric values share
/// the same equality and hash.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OrderedF32(f32);

impl OrderedF32 {
	pub const ZERO: Self = Self(0.0);

	/// Constructs a normalized value. Replaces non-finite values with `0.0`.
	pub fn new(value: f32) -> Self {
		if !value.is_finite() {
			return Self(0.0);
		}
		if value == 0.0 { Self(0.0) } else { Self(value) }
	}

	pub const fn get(self) -> f32 {
		self.0
	}
}

impl Default for OrderedF32 {
	fn default() -> Self {
		Self::ZERO
	}
}

impl PartialEq for OrderedF32 {
	fn eq(&self, other: &Self) -> bool {
		self.0.to_bits() == other.0.to_bits()
	}
}

impl Eq for OrderedF32 {}

impl Hash for OrderedF32 {
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.0.to_bits().hash(state);
	}
}

/// CIE 1931 xy chromaticity coordinates for RGB primaries and white point.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Chromaticities {
	pub red: [OrderedF32; 2],
	pub green: [OrderedF32; 2],
	pub blue: [OrderedF32; 2],
	pub white: [OrderedF32; 2],
}

impl Chromaticities {
	pub fn new(red: [f32; 2], green: [f32; 2], blue: [f32; 2], white: [f32; 2]) -> Self {
		Self {
			red: [OrderedF32::new(red[0]), OrderedF32::new(red[1])],
			green: [OrderedF32::new(green[0]), OrderedF32::new(green[1])],
			blue: [OrderedF32::new(blue[0]), OrderedF32::new(blue[1])],
			white: [OrderedF32::new(white[0]), OrderedF32::new(white[1])],
		}
	}

	pub fn as_f32(self) -> ([f32; 2], [f32; 2], [f32; 2], [f32; 2]) {
		(
			[self.red[0].get(), self.red[1].get()],
			[self.green[0].get(), self.green[1].get()],
			[self.blue[0].get(), self.blue[1].get()],
			[self.white[0].get(), self.white[1].get()],
		)
	}
}

/// Named or custom color primaries with their associated white point.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ColorPrimaries {
	Srgb,
	Bt2020,
	DisplayP3,
	Bt601Ntsc,
	Bt601Pal,
	AdobeRgb,
	Custom(Chromaticities),
}

impl ColorPrimaries {
	pub fn chromaticities(self) -> Chromaticities {
		match self {
			Self::Srgb => Chromaticities::new(
				[0.640, 0.330],
				[0.300, 0.600],
				[0.150, 0.060],
				[0.3127, 0.3290],
			),
			Self::Bt2020 => Chromaticities::new(
				[0.708, 0.292],
				[0.170, 0.797],
				[0.131, 0.046],
				[0.3127, 0.3290],
			),
			Self::DisplayP3 => Chromaticities::new(
				[0.680, 0.320],
				[0.265, 0.690],
				[0.150, 0.060],
				[0.3127, 0.3290],
			),
			Self::Bt601Ntsc => Chromaticities::new(
				[0.630, 0.340],
				[0.310, 0.595],
				[0.155, 0.070],
				[0.3127, 0.3290],
			),
			Self::Bt601Pal => Chromaticities::new(
				[0.640, 0.330],
				[0.290, 0.600],
				[0.150, 0.060],
				[0.3127, 0.3290],
			),
			Self::AdobeRgb => Chromaticities::new(
				[0.640, 0.330],
				[0.210, 0.710],
				[0.150, 0.060],
				[0.3127, 0.3290],
			),
			Self::Custom(c) => c,
		}
	}
}

/// Electro-optical transfer function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransferFunction {
	Linear,
	Srgb,
	Gamma22,
	Pq,
	Hlg,
	Gamma(OrderedF32),
}

impl TransferFunction {
	pub const fn is_hdr(self) -> bool {
		matches!(self, Self::Pq | Self::Hlg)
	}
}

/// Matrix coefficients for YCbCr-to-RGB decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MatrixCoefficients {
	Bt709,
	Bt601,
	Bt2020Ncl,
}

/// Quantization range for YCbCr buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ColorRange {
	Full,
	Limited,
}

/// Chroma sample siting convention for subsampled YCbCr buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChromaSiting {
	Left,
	Center,
	TopLeft,
}

/// Optional YCbCr buffer encoding parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct YcbcrState {
	pub matrix: MatrixCoefficients,
	pub range: ColorRange,
	pub siting: ChromaSiting,
}

/// Alpha premultiplication convention of a source image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AlphaMode {
	Premultiplied,
	Straight,
	Opaque,
}

/// Luminance range and content light levels in cd/m^2 (nits).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Luminance {
	pub min_nits: OrderedF32,
	pub max_nits: OrderedF32,
	pub reference_nits: OrderedF32,
	pub mastering_max_nits: OrderedF32,
	pub max_cll: Option<u32>,
	pub max_fall: Option<u32>,
}

impl Luminance {
	/// Standard SDR reference luminance defaults (ref = 80 nits, max = 80 nits).
	pub const SDR_REF_NITS: f32 = 80.0;
	pub const SDR_MAX_NITS: f32 = 80.0;
	/// Standard BT.2100 PQ reference and peak defaults (ref = 203 nits, max = 10000 nits).
	pub const PQ_REF_NITS: f32 = 203.0;
	pub const PQ_MAX_NITS: f32 = 10000.0;

	pub fn sdr_default() -> Self {
		Self {
			min_nits: OrderedF32::new(0.0),
			max_nits: OrderedF32::new(Self::SDR_MAX_NITS),
			reference_nits: OrderedF32::new(Self::SDR_REF_NITS),
			mastering_max_nits: OrderedF32::new(Self::SDR_MAX_NITS),
			max_cll: None,
			max_fall: None,
		}
	}

	pub fn pq_default() -> Self {
		Self {
			min_nits: OrderedF32::new(0.0),
			max_nits: OrderedF32::new(Self::PQ_MAX_NITS),
			reference_nits: OrderedF32::new(Self::PQ_REF_NITS),
			mastering_max_nits: OrderedF32::new(Self::PQ_MAX_NITS),
			max_cll: None,
			max_fall: None,
		}
	}

	pub fn hlg_default() -> Self {
		Self {
			min_nits: OrderedF32::new(0.0),
			max_nits: OrderedF32::new(1000.0),
			reference_nits: OrderedF32::new(Self::PQ_REF_NITS),
			mastering_max_nits: OrderedF32::new(1000.0),
			max_cll: None,
			max_fall: None,
		}
	}
}

/// HDR mastering display primaries, white point, and luminance range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MasteringDisplay {
	pub primaries: Chromaticities,
	pub min_nits: OrderedF32,
	pub max_nits: OrderedF32,
}

/// Immutable description of a source surface or layer's color state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceColorState {
	pub primaries: ColorPrimaries,
	pub transfer: TransferFunction,
	pub ycbcr: Option<YcbcrState>,
	pub alpha: AlphaMode,
	pub luminance: Luminance,
	pub mastering: Option<MasteringDisplay>,
	pub icc_profile_hash: Option<u64>,
}

impl SourceColorState {
	/// Default state for legacy clients: full-range sRGB, premultiplied alpha.
	pub fn srgb_default() -> Self {
		Self {
			primaries: ColorPrimaries::Srgb,
			transfer: TransferFunction::Srgb,
			ycbcr: None,
			alpha: AlphaMode::Premultiplied,
			luminance: Luminance::sdr_default(),
			mastering: None,
			icc_profile_hash: None,
		}
	}

	pub fn srgb_opaque() -> Self {
		Self {
			alpha: AlphaMode::Opaque,
			..Self::srgb_default()
		}
	}

	#[cfg(test)]
	pub fn bt2100_pq() -> Self {
		Self {
			primaries: ColorPrimaries::Bt2020,
			transfer: TransferFunction::Pq,
			ycbcr: None,
			alpha: AlphaMode::Premultiplied,
			luminance: Luminance::pq_default(),
			mastering: Some(MasteringDisplay {
				primaries: ColorPrimaries::Bt2020.chromaticities(),
				min_nits: OrderedF32::new(0.0001),
				max_nits: OrderedF32::new(1000.0),
			}),
			icc_profile_hash: None,
		}
	}

	#[cfg(test)]
	pub fn bt2100_hlg() -> Self {
		Self {
			primaries: ColorPrimaries::Bt2020,
			transfer: TransferFunction::Hlg,
			ycbcr: None,
			alpha: AlphaMode::Premultiplied,
			luminance: Luminance::hlg_default(),
			mastering: Some(MasteringDisplay {
				primaries: ColorPrimaries::Bt2020.chromaticities(),
				min_nits: OrderedF32::new(0.005),
				max_nits: OrderedF32::new(1000.0),
			}),
			icc_profile_hash: None,
		}
	}

	pub const fn is_hdr(&self) -> bool {
		self.transfer.is_hdr()
	}

	#[cfg(test)]
	pub fn as_target(&self) -> TargetColorState {
		TargetColorState {
			primaries: self.primaries,
			transfer: self.transfer,
			alpha: self.alpha,
			luminance: self.luminance,
		}
	}
}

impl Default for SourceColorState {
	fn default() -> Self {
		Self::srgb_default()
	}
}

/// Target color state for a render pass, blending buffer, or output encode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TargetColorState {
	pub primaries: ColorPrimaries,
	pub transfer: TransferFunction,
	pub alpha: AlphaMode,
	pub luminance: Luminance,
}

/// Explicit output-owned blending color state.
///
/// All alpha blending, antialiasing, blur, shadows, transitions, and UI
/// compositing happen in linear BT.2020 D65 with FP16 precision (`>= 10-bit`).
/// The blend state never depends on the focused surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlendColorState {
	pub primaries: ColorPrimaries,
	pub transfer: TransferFunction,
	pub luminance: Luminance,
	pub min_precision_bits: u8,
	pub fp16: bool,
}

impl BlendColorState {
	pub fn linear_bt2020_sdr() -> Self {
		Self {
			primaries: ColorPrimaries::Bt2020,
			transfer: TransferFunction::Linear,
			luminance: Luminance::sdr_default(),
			min_precision_bits: 16,
			fp16: true,
		}
	}

	pub fn linear_bt2020_hdr(sdr_white_nits: f32, peak_nits: f32) -> Self {
		Self {
			primaries: ColorPrimaries::Bt2020,
			transfer: TransferFunction::Linear,
			luminance: Luminance {
				min_nits: OrderedF32::new(0.0),
				max_nits: OrderedF32::new(peak_nits.max(Luminance::PQ_REF_NITS)),
				reference_nits: OrderedF32::new(sdr_white_nits.max(1.0)),
				mastering_max_nits: OrderedF32::new(Luminance::PQ_MAX_NITS),
				max_cll: None,
				max_fall: None,
			},
			min_precision_bits: 16,
			fp16: true,
		}
	}

	#[cfg(test)]
	pub fn as_target(&self) -> TargetColorState {
		TargetColorState {
			primaries: self.primaries,
			transfer: self.transfer,
			alpha: AlphaMode::Premultiplied,
			luminance: self.luminance,
		}
	}

	#[cfg(test)]
	pub fn as_source(&self) -> SourceColorState {
		SourceColorState {
			primaries: self.primaries,
			transfer: self.transfer,
			ycbcr: None,
			alpha: AlphaMode::Premultiplied,
			luminance: self.luminance,
			mastering: None,
			icc_profile_hash: None,
		}
	}
}

impl Default for BlendColorState {
	fn default() -> Self {
		Self::linear_bt2020_sdr()
	}
}

/// Persistent per-connector color mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ColorMode {
	#[default]
	Default,
	SdrNative,
	Bt2100Pq,
	Bt2100Hlg,
	Custom,
}

impl ColorMode {
	pub const fn is_hdr(self) -> bool {
		matches!(self, Self::Bt2100Pq | Self::Bt2100Hlg)
	}
}

/// Tone-mapping preference applied only to content above output capability.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToneMapMode {
	Clip,
	Reinhard,
	#[default]
	Bt2390,
}

/// Calibration metadata bound to an output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CalibrationState {
	pub enabled: bool,
	pub shaper_1d_hash: Option<u64>,
	pub lut_3d_hash: Option<u64>,
	pub icc_profile_hash: Option<u64>,
}

/// Persistent per-monitor output color state.
///
/// Output color mode and HDR metadata are functions of monitor configuration
/// and capability, never focus or arbitrary window changes.
fn default_brightness() -> OrderedF32 {
	OrderedF32::new(1.0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OutputColorState {
	pub mode: ColorMode,
	pub primaries: ColorPrimaries,
	pub transfer: TransferFunction,
	pub sdr_white_in_hdr_nits: OrderedF32,
	pub peak_luminance_nits: OrderedF32,
	/// Optional explicit user override for peak luminance. When `None`, EDID
	/// static HDR / DisplayID peak values take precedence.
	pub peak_luminance_override: Option<OrderedF32>,
	pub min_luminance_nits: OrderedF32,
	pub tone_map: ToneMapMode,
	pub night_light_kelvin: u32,
	#[serde(default = "default_brightness")]
	pub brightness: OrderedF32,
	pub calibration: CalibrationState,
}

impl OutputColorState {
	pub fn sdr_default() -> Self {
		Self {
			mode: ColorMode::SdrNative,
			primaries: ColorPrimaries::Srgb,
			transfer: TransferFunction::Srgb,
			sdr_white_in_hdr_nits: OrderedF32::new(Luminance::PQ_REF_NITS),
			peak_luminance_nits: OrderedF32::new(Luminance::SDR_MAX_NITS),
			peak_luminance_override: None,
			min_luminance_nits: OrderedF32::new(0.0),
			tone_map: ToneMapMode::Bt2390,
			night_light_kelvin: 6500,
			brightness: default_brightness(),
			calibration: CalibrationState::default(),
		}
	}

	pub fn bt2100_pq(sdr_white_nits: f32, peak_nits: f32) -> Self {
		Self {
			mode: ColorMode::Bt2100Pq,
			primaries: ColorPrimaries::Bt2020,
			transfer: TransferFunction::Pq,
			sdr_white_in_hdr_nits: OrderedF32::new(sdr_white_nits),
			peak_luminance_nits: OrderedF32::new(peak_nits),
			peak_luminance_override: None,
			min_luminance_nits: OrderedF32::new(0.0001),
			tone_map: ToneMapMode::Bt2390,
			night_light_kelvin: 6500,
			brightness: default_brightness(),
			calibration: CalibrationState::default(),
		}
	}

	pub fn bt2100_hlg(sdr_white_nits: f32, peak_nits: f32) -> Self {
		Self {
			mode: ColorMode::Bt2100Hlg,
			primaries: ColorPrimaries::Bt2020,
			transfer: TransferFunction::Hlg,
			sdr_white_in_hdr_nits: OrderedF32::new(sdr_white_nits),
			peak_luminance_nits: OrderedF32::new(peak_nits),
			peak_luminance_override: None,
			min_luminance_nits: OrderedF32::new(0.005),
			tone_map: ToneMapMode::Bt2390,
			night_light_kelvin: 6500,
			brightness: default_brightness(),
			calibration: CalibrationState::default(),
		}
	}

	pub fn blend_state(&self) -> BlendColorState {
		if self.mode.is_hdr() {
			BlendColorState::linear_bt2020_hdr(
				self.sdr_white_in_hdr_nits.get(),
				self.peak_luminance_nits.get(),
			)
		} else {
			BlendColorState::linear_bt2020_sdr()
		}
	}

	pub fn luminance(&self) -> Luminance {
		match self.transfer {
			TransferFunction::Pq => Luminance {
				min_nits: self.min_luminance_nits,
				max_nits: OrderedF32::new(Luminance::PQ_MAX_NITS),
				reference_nits: self.sdr_white_in_hdr_nits,
				mastering_max_nits: self.peak_luminance_nits,
				max_cll: None,
				max_fall: None,
			},
			TransferFunction::Hlg => Luminance {
				min_nits: self.min_luminance_nits,
				max_nits: self.peak_luminance_nits,
				reference_nits: self.sdr_white_in_hdr_nits,
				mastering_max_nits: self.peak_luminance_nits,
				max_cll: None,
				max_fall: None,
			},
			_ => Luminance::sdr_default(),
		}
	}

	pub fn as_target(&self) -> TargetColorState {
		TargetColorState {
			primaries: self.primaries,
			transfer: self.transfer,
			alpha: AlphaMode::Opaque,
			luminance: self.luminance(),
		}
	}
}

impl Default for OutputColorState {
	fn default() -> Self {
		Self::sdr_default()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::collections::HashSet;

	#[test]
	fn test_color_state_ordered_f32_normalizes_zero() {
		let pos = OrderedF32::new(0.0);
		let neg = OrderedF32::new(-0.0);
		assert_eq!(pos, neg);
		let mut set = HashSet::new();
		set.insert(pos);
		assert!(set.contains(&neg));
	}

	#[test]
	fn test_color_state_source_equality_and_hash() {
		let a = SourceColorState::srgb_default();
		let b = SourceColorState::srgb_default();
		let c = SourceColorState::bt2100_pq();
		let d = SourceColorState::bt2100_hlg();
		let mut set = HashSet::new();
		set.insert(a);
		assert!(set.contains(&b));
		assert!(!set.contains(&c));
		assert!(!set.contains(&d));
		assert!(c.is_hdr());
		assert!(d.is_hdr());
	}
}

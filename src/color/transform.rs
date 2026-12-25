//! Transform op graph, compiled transform cache, alpha semantics, and final
//! quantization dithering.

#[cfg(test)]
use super::math::{
	decode_eotf, encode_oetf, gamut_map_rgb, mat3_mul_vec, tone_map_rgb, ycbcr_to_rgb,
};
use super::{
	math::{IDENTITY_MAT3, Mat3, luminance_scale_factor, night_light_matrix, primaries_matrix},
	state::{
		AlphaMode, SourceColorState, TargetColorState, ToneMapMode, TransferFunction, YcbcrState,
	},
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};

/// Dithering assignment for final quantization.
///
/// Dithering is assigned to at most one stage: shader OR hardware pipe, never both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DitherMode {
	#[default]
	None,
	ShaderBlueNoise,
	ShaderTemporal,
	HardwarePipe,
}

impl DitherMode {
	pub const fn uses_shader_dither(self) -> bool {
		matches!(self, Self::ShaderBlueNoise | Self::ShaderTemporal)
	}
}

/// Flags controlling optional stages of a compiled color transform.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TransformFlags {
	pub tone_map: ToneMapMode,
	pub night_light_kelvin: u32,
	pub target_bpc: u8,
	pub dither: DitherMode,
	pub apply_calibration: bool,
	pub preserve_hdr_headroom: bool,
}

impl TransformFlags {
	#[cfg(test)]
	pub fn for_blend() -> Self {
		Self {
			tone_map: ToneMapMode::Bt2390,
			night_light_kelvin: 6500,
			target_bpc: 16,
			dither: DitherMode::None,
			apply_calibration: false,
			preserve_hdr_headroom: true,
		}
	}

	pub fn for_output(
		tone_map: ToneMapMode,
		night_light_kelvin: u32,
		target_bpc: u8,
		dither: DitherMode,
		apply_calibration: bool,
	) -> Self {
		Self {
			tone_map,
			night_light_kelvin,
			target_bpc,
			dither,
			apply_calibration,
			preserve_hdr_headroom: false,
		}
	}
}

/// Individual operation in the compiled color pipeline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ColorOp {
	Unpremultiply,
	YcbcrToRgb(YcbcrState),
	Decode(TransferFunction),
	Matrix3(Mat3),
	LuminanceScale(f32),
	ToneMap {
		mode: ToneMapMode,
		source_max: f32,
		target_max: f32,
	},
	GamutMap {
		max_value: f32,
	},
	WhitePointAdapt(Mat3),
	CalibrationLut,
	Encode(TransferFunction),
	Premultiply,
	Dither {
		target_bpc: u8,
		mode: DitherMode,
	},
}

/// Cache key identifying a unique transform graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TransformKey {
	pub source: SourceColorState,
	pub target: TargetColorState,
	pub flags: TransformFlags,
}

/// Compiled, immutable sequence of color operations.
#[derive(Clone, Debug)]
pub struct CompiledTransform {
	pub ops: Vec<ColorOp>,
	pub is_identity: bool,
}

impl CompiledTransform {
	pub fn compile(key: TransformKey) -> Self {
		let src = key.source;
		let dst = key.target;
		let flags = key.flags;
		let mut ops = Vec::with_capacity(12);

		let non_opaque = src.alpha != AlphaMode::Opaque;
		let transfer_changes = src.transfer != dst.transfer;
		let primaries_change = src.primaries != dst.primaries;
		let luminance_factor = luminance_scale_factor(src.luminance, dst.luminance);
		let luminance_changes = (luminance_factor - 1.0).abs() > 1e-6;
		let night_light_active = flags.night_light_kelvin != 0 && flags.night_light_kelvin != 6500;
		let needs_linear = transfer_changes
			|| primaries_change
			|| luminance_changes
			|| night_light_active
			|| flags.apply_calibration
			|| src.ycbcr.is_some();

		// Preserve alpha across nonlinear boundaries: unpremultiply in source encoding.
		if non_opaque && src.alpha == AlphaMode::Premultiplied && needs_linear {
			ops.push(ColorOp::Unpremultiply);
		}

		if let Some(ycbcr) = src.ycbcr {
			ops.push(ColorOp::YcbcrToRgb(ycbcr));
		}

		if needs_linear && src.transfer != TransferFunction::Linear {
			ops.push(ColorOp::Decode(src.transfer));
		}

		if primaries_change {
			let matrix = primaries_matrix(src.primaries, dst.primaries);
			if matrix != IDENTITY_MAT3 {
				ops.push(ColorOp::Matrix3(matrix));
			}
		}

		if luminance_changes {
			ops.push(ColorOp::LuminanceScale(luminance_factor));
		}

		// Tone-map only when content peak exceeds output capability (never SDR UI).
		let src_peak = src.luminance.max_nits.get() * luminance_factor;
		let dst_peak = dst.luminance.max_nits.get();
		let normalized_src_peak = if dst.luminance.max_nits.get() > 0.0 {
			src_peak / dst.luminance.max_nits.get()
		} else {
			1.0
		};
		if !flags.preserve_hdr_headroom && src_peak > dst_peak + 1e-3 && dst_peak > 0.0 {
			ops.push(ColorOp::ToneMap {
				mode: flags.tone_map,
				source_max: normalized_src_peak,
				target_max: 1.0,
			});
		}

		if !flags.preserve_hdr_headroom && (primaries_change || luminance_changes) {
			ops.push(ColorOp::GamutMap { max_value: 1.0 });
		}

		// Night-light white-point adaptation happens in linear light before final encode.
		if night_light_active {
			let adapt = night_light_matrix(flags.night_light_kelvin, dst.primaries);
			if adapt != IDENTITY_MAT3 {
				ops.push(ColorOp::WhitePointAdapt(adapt));
			}
		}

		if flags.apply_calibration {
			ops.push(ColorOp::CalibrationLut);
		}

		if needs_linear && dst.transfer != TransferFunction::Linear {
			ops.push(ColorOp::Encode(dst.transfer));
		}

		// Re-premultiply in target/blend encoding when target uses premultiplied alpha.
		if non_opaque
			&& dst.alpha == AlphaMode::Premultiplied
			&& (needs_linear || src.alpha == AlphaMode::Straight)
		{
			ops.push(ColorOp::Premultiply);
		}

		// Dither only at the final quantization stage when shader dithering is selected.
		if flags.dither.uses_shader_dither() && flags.target_bpc > 0 && flags.target_bpc <= 12 {
			ops.push(ColorOp::Dither {
				target_bpc: flags.target_bpc,
				mode: flags.dither,
			});
		}

		let is_identity = ops.is_empty();
		Self { ops, is_identity }
	}

	/// Software reference evaluation for a single RGBA pixel at integer position `(x, y)`
	/// and frame index `frame` (used for deterministic testing and CPU verification).
	#[cfg(test)]
	pub fn evaluate_pixel(&self, rgba: [f32; 4], x: u32, y: u32, frame: u32) -> [f32; 4] {
		let mut c = [rgba[0], rgba[1], rgba[2]];
		let a = rgba[3].clamp(0.0, 1.0);

		for op in &self.ops {
			match *op {
				ColorOp::Unpremultiply => {
					if a > 1e-6 {
						c = [c[0] / a, c[1] / a, c[2] / a];
					} else {
						c = [0.0, 0.0, 0.0];
					}
				}
				ColorOp::YcbcrToRgb(ycbcr) => {
					c = ycbcr_to_rgb(ycbcr, c);
				}
				ColorOp::Decode(tf) => {
					c = c.map(|v| decode_eotf(tf, v));
				}
				ColorOp::Matrix3(m) => {
					c = mat3_mul_vec(m, c);
				}
				ColorOp::LuminanceScale(f) => {
					c = c.map(|v| v * f);
				}
				ColorOp::ToneMap {
					mode,
					source_max,
					target_max,
				} => {
					c = tone_map_rgb(c, mode, source_max, target_max);
				}
				ColorOp::GamutMap { max_value } => {
					c = gamut_map_rgb(c, max_value);
				}
				ColorOp::WhitePointAdapt(m) => {
					c = mat3_mul_vec(m, c);
				}
				ColorOp::CalibrationLut => {
					// Calibration LUT hook; identity when no LUT buffer is bound.
				}
				ColorOp::Encode(tf) => {
					c = c.map(|v| encode_oetf(tf, v));
				}
				ColorOp::Premultiply => {
					c = c.map(|v| v * a);
				}
				ColorOp::Dither { target_bpc, mode } => {
					let levels = ((1u32 << target_bpc) - 1) as f32;
					let t = match mode {
						DitherMode::ShaderTemporal => frame,
						_ => 0,
					};
					// Deterministic TPDF-like noise from interleaved gradient noise.
					let n = interleaved_gradient_noise(x, y, t) - 0.5;
					c = c.map(|v| ((v * levels + n).round() / levels).clamp(0.0, 1.0));
				}
			}
		}
		[c[0], c[1], c[2], a]
	}

	/// Returns whether this transform contains any dither op.
	#[cfg(test)]
	pub fn has_shader_dither(&self) -> bool {
		self.ops
			.iter()
			.any(|op| matches!(op, ColorOp::Dither { .. }))
	}
}

/// Deterministic interleaved gradient noise in `[0.0, 1.0)`.
#[cfg(test)]
pub fn interleaved_gradient_noise(x: u32, y: u32, frame: u32) -> f32 {
	let fx = x.wrapping_add(frame.wrapping_mul(17)) as f32;
	let fy = y.wrapping_add(frame.wrapping_mul(31)) as f32;
	let v = (52.982_918 * ((0.067_110_56 * fx + 0.005_837_15 * fy).fract())).fract();
	v.clamp(0.0, 1.0)
}

/// Cache of compiled color transforms keyed by `(source, target, flags)`.
///
/// Prevents per-frame shader/pipeline rebuilds.
#[derive(Default)]
pub struct TransformCache {
	entries: HashMap<TransformKey, Arc<CompiledTransform>>,
	pub hits: u64,
	pub misses: u64,
}

impl TransformCache {
	pub fn new() -> Self {
		Self::default()
	}

	pub fn get_or_compile(
		&mut self,
		source: SourceColorState,
		target: TargetColorState,
		flags: TransformFlags,
	) -> Arc<CompiledTransform> {
		let key = TransformKey {
			source,
			target,
			flags,
		};
		if let Some(existing) = self.entries.get(&key) {
			self.hits += 1;
			return Arc::clone(existing);
		}
		self.misses += 1;
		let compiled = Arc::new(CompiledTransform::compile(key));
		self.entries.insert(key, Arc::clone(&compiled));
		compiled
	}

	#[cfg(test)]
	pub fn len(&self) -> usize {
		self.entries.len()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::color::state::BlendColorState;

	#[test]
	fn test_transform_cache_reuses_compiled_pipeline() {
		let mut cache = TransformCache::new();
		let src = SourceColorState::srgb_default();
		let blend = BlendColorState::linear_bt2020_sdr().as_target();
		let flags = TransformFlags::for_blend();

		let first = cache.get_or_compile(src, blend, flags);
		let second = cache.get_or_compile(src, blend, flags);
		assert!(Arc::ptr_eq(&first, &second));
		assert_eq!(cache.misses, 1);
		assert_eq!(cache.hits, 1);
		assert_eq!(cache.len(), 1);
	}

	#[test]
	fn test_transform_identity_has_no_ops() {
		let src = SourceColorState::srgb_opaque();
		let dst = src.as_target();
		let compiled = CompiledTransform::compile(TransformKey {
			source: src,
			target: dst,
			flags: TransformFlags {
				dither: DitherMode::None,
				night_light_kelvin: 6500,
				target_bpc: 8,
				..TransformFlags::default()
			},
		});
		assert!(compiled.is_identity);
		assert!(compiled.ops.is_empty());
	}

	#[test]
	fn test_transform_alpha_round_trip_no_halos() {
		let srgb_pm = SourceColorState::srgb_default();
		let linear_blend = BlendColorState::linear_bt2020_sdr();
		let to_blend = CompiledTransform::compile(TransformKey {
			source: srgb_pm,
			target: linear_blend.as_target(),
			flags: TransformFlags::for_blend(),
		});
		let back_to_srgb = CompiledTransform::compile(TransformKey {
			source: linear_blend.as_source(),
			target: srgb_pm.as_target(),
			flags: TransformFlags::for_output(ToneMapMode::Clip, 6500, 16, DitherMode::None, false),
		});
		// Premultiplied edge pixel at 50% alpha (sRGB 0.5 straight -> ~0.25 premul).
		let input = [0.25, 0.4, 0.1, 0.5];
		let blended = to_blend.evaluate_pixel(input, 0, 0, 0);
		let out = back_to_srgb.evaluate_pixel(blended, 0, 0, 0);
		for i in 0..4 {
			assert!(
				(out[i] - input[i]).abs() < 1e-3,
				"channel {i}: expected {}, got {}",
				input[i],
				out[i]
			);
		}
		assert!(!to_blend.has_shader_dither());
	}

	#[test]
	fn test_transform_opaque_skips_unpremultiply() {
		let src = SourceColorState::srgb_opaque();
		let dst = BlendColorState::linear_bt2020_sdr().as_target();
		let compiled = CompiledTransform::compile(TransformKey {
			source: src,
			target: dst,
			flags: TransformFlags::for_blend(),
		});
		assert!(
			!compiled
				.ops
				.iter()
				.any(|op| matches!(op, ColorOp::Unpremultiply | ColorOp::Premultiply))
		);
	}

	#[test]
	fn test_transform_dither_smooth_gradient_reduces_quantization_error() {
		let src = SourceColorState {
			primaries: crate::color::state::ColorPrimaries::Bt2020,
			transfer: TransferFunction::Linear,
			alpha: AlphaMode::Opaque,
			..SourceColorState::srgb_opaque()
		};
		let dst = src.as_target();
		let dithered = CompiledTransform::compile(TransformKey {
			source: src,
			target: dst,
			flags: TransformFlags::for_output(
				ToneMapMode::Clip,
				6500,
				8,
				DitherMode::ShaderBlueNoise,
				false,
			),
		});
		let undithered = CompiledTransform::compile(TransformKey {
			source: src,
			target: dst,
			flags: TransformFlags::for_output(ToneMapMode::Clip, 6500, 8, DitherMode::None, false),
		});
		assert!(dithered.has_shader_dither());
		assert!(!undithered.has_shader_dither());

		// Across a subtle 10-bit ramp spanning half an 8-bit code step, dithering
		// must produce multiple distinct 8-bit values whose mean tracks the true value.
		let target_val = 0.501_96; // between 128/255 and 129/255
		let mut sum = 0.0_f32;
		let mut unique = std::collections::HashSet::new();
		for y in 0..32 {
			for x in 0..32 {
				let px =
					dithered.evaluate_pixel([target_val, target_val, target_val, 1.0], x, y, 0);
				sum += px[0];
				unique.insert((px[0] * 255.0).round() as u32);
			}
		}
		let mean = sum / (32.0 * 32.0);
		assert!(unique.len() >= 2, "dither should break banding");
		assert!(
			(mean - target_val).abs() < 0.004,
			"dithered mean drifted: {mean} vs {target_val}"
		);
	}
}

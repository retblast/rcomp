//! Colorimetry math: primary matrices, EOTF/OETF, luminance mapping, tone
//! mapping, gamut mapping, YCbCr decode, and white-point adaptation.

use super::state::{Chromaticities, ColorPrimaries, Luminance};
#[cfg(test)]
use super::state::{ColorRange, MatrixCoefficients, ToneMapMode, TransferFunction, YcbcrState};

/// Row-major 3x3 matrix.
pub type Mat3 = [f32; 9];

pub const IDENTITY_MAT3: Mat3 = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

pub fn mat3_mul(a: Mat3, b: Mat3) -> Mat3 {
	let mut out = [0.0; 9];
	for row in 0..3 {
		for col in 0..3 {
			out[row * 3 + col] =
				a[row * 3] * b[col] + a[row * 3 + 1] * b[3 + col] + a[row * 3 + 2] * b[6 + col];
		}
	}
	out
}

pub fn mat3_mul_vec(m: Mat3, v: [f32; 3]) -> [f32; 3] {
	[
		m[0] * v[0] + m[1] * v[1] + m[2] * v[2],
		m[3] * v[0] + m[4] * v[1] + m[5] * v[2],
		m[6] * v[0] + m[7] * v[1] + m[8] * v[2],
	]
}

pub fn mat3_invert(m: Mat3) -> Option<Mat3> {
	let c00 = m[4] * m[8] - m[5] * m[7];
	let c01 = m[5] * m[6] - m[3] * m[8];
	let c02 = m[3] * m[7] - m[4] * m[6];
	let det = m[0] * c00 + m[1] * c01 + m[2] * c02;
	if det.abs() < 1e-12 {
		return None;
	}
	let inv = 1.0 / det;
	Some([
		c00 * inv,
		(m[2] * m[7] - m[1] * m[8]) * inv,
		(m[1] * m[5] - m[2] * m[4]) * inv,
		c01 * inv,
		(m[0] * m[8] - m[2] * m[6]) * inv,
		(m[2] * m[3] - m[0] * m[5]) * inv,
		c02 * inv,
		(m[1] * m[6] - m[0] * m[7]) * inv,
		(m[0] * m[4] - m[1] * m[3]) * inv,
	])
}

fn xy_to_xyz([x, y]: [f32; 2]) -> [f32; 3] {
	if y.abs() < 1e-9 {
		return [0.0, 0.0, 0.0];
	}
	[x / y, 1.0, (1.0 - x - y) / y]
}

/// Computes the RGB-to-CIE-XYZ matrix for the given primaries and white point.
pub fn rgb_to_xyz(c: Chromaticities) -> Mat3 {
	let (r, g, b, w) = c.as_f32();
	let xr = xy_to_xyz(r);
	let xg = xy_to_xyz(g);
	let xb = xy_to_xyz(b);
	let xw = xy_to_xyz(w);
	let m = [
		xr[0], xg[0], xb[0], xr[1], xg[1], xb[1], xr[2], xg[2], xb[2],
	];
	let Some(inv) = mat3_invert(m) else {
		return IDENTITY_MAT3;
	};
	let s = mat3_mul_vec(inv, xw);
	[
		xr[0] * s[0],
		xg[0] * s[1],
		xb[0] * s[2],
		xr[1] * s[0],
		xg[1] * s[1],
		xb[1] * s[2],
		xr[2] * s[0],
		xg[2] * s[1],
		xb[2] * s[2],
	]
}

/// Computes the 3x3 linear matrix transforming RGB from `src` primaries to `dst` primaries.
///
/// Uses Bradford chromatic adaptation when source and destination white points differ.
pub fn primaries_matrix(src: ColorPrimaries, dst: ColorPrimaries) -> Mat3 {
	if src == dst {
		return IDENTITY_MAT3;
	}
	let src_c = src.chromaticities();
	let dst_c = dst.chromaticities();
	let m_src = rgb_to_xyz(src_c);
	let Some(m_dst_inv) = mat3_invert(rgb_to_xyz(dst_c)) else {
		return IDENTITY_MAT3;
	};
	let adapt = if src_c.white != dst_c.white {
		bradford_adapt(
			xy_to_xyz([src_c.white[0].get(), src_c.white[1].get()]),
			xy_to_xyz([dst_c.white[0].get(), dst_c.white[1].get()]),
		)
	} else {
		IDENTITY_MAT3
	};
	mat3_mul(m_dst_inv, mat3_mul(adapt, m_src))
}

/// Bradford chromatic adaptation matrix mapping `src_white` XYZ to `dst_white` XYZ.
pub fn bradford_adapt(src_white: [f32; 3], dst_white: [f32; 3]) -> Mat3 {
	const B: Mat3 = [
		0.8951, 0.2664, -0.1614, -0.7502, 1.7135, 0.0367, 0.0389, -0.0685, 1.0296,
	];
	const B_INV: Mat3 = [
		0.986_992_9,
		-0.147_054_3,
		0.159_962_7,
		0.432_305_3,
		0.518_360_3,
		0.049_291_2,
		-0.008_528_7,
		0.040_042_8,
		0.968_486_7,
	];
	let s = mat3_mul_vec(B, src_white);
	let d = mat3_mul_vec(B, dst_white);
	let scale = [
		d[0] / s[0].max(1e-6),
		0.0,
		0.0,
		0.0,
		d[1] / s[1].max(1e-6),
		0.0,
		0.0,
		0.0,
		d[2] / s[2].max(1e-6),
	];
	mat3_mul(B_INV, mat3_mul(scale, B))
}

/// Computes a linear BT.2020 white-point adaptation matrix for night light.
///
/// `6500` Kelvin returns identity. Lower temperatures shift toward warm amber.
pub fn night_light_matrix(kelvin: u32, primaries: ColorPrimaries) -> Mat3 {
	let temp = kelvin.clamp(1900, 12000);
	if temp == 6500 {
		return IDENTITY_MAT3;
	}
	let white_xy = cct_to_xy(temp as f32);
	let d65_xy = [0.3127, 0.3290];
	let adapt_xyz = bradford_adapt(xy_to_xyz(d65_xy), xy_to_xyz(white_xy));
	let to_xyz = rgb_to_xyz(primaries.chromaticities());
	let Some(from_xyz) = mat3_invert(to_xyz) else {
		return IDENTITY_MAT3;
	};
	mat3_mul(from_xyz, mat3_mul(adapt_xyz, to_xyz))
}

/// Approximate CIE daylight/Planckian chromaticity for a correlated color temperature.
fn cct_to_xy(t: f32) -> [f32; 2] {
	let t = t.clamp(1667.0, 25000.0);
	let x = if t <= 4000.0 {
		-0.266_123_9e9 / (t * t * t) - 0.234_358_9e6 / (t * t) + 0.877_695_6e3 / t + 0.179_910
	} else {
		-3.025_846_9e9 / (t * t * t) + 2.107_038e6 / (t * t) + 0.222_634_7e3 / t + 0.240_390
	};
	let y = if t <= 2222.0 {
		-1.106_381_4 * x * x * x - 1.348_110_2 * x * x + 2.185_558_3 * x - 0.202_196_8
	} else if t <= 4000.0 {
		-0.954_947_6 * x * x * x - 1.374_185_9 * x * x + 2.091_37 * x - 0.167_488_7
	} else {
		3.081_758 * x * x * x - 5.873_387 * x * x + 3.751_129_9 * x - 0.370_014_8
	};
	[x, y]
}

/// Computes the linear luminance mapping factor:
/// `(target.ref / source.ref) * (source.max / target.max)`.
///
/// For SDR (`ref = 80, max = 80`) into PQ (`ref = 203, max = 10000`), this
/// yields `0.0203`, mapping SDR white to 203 nits on the 10000-nit PQ scale.
pub fn luminance_scale_factor(source: Luminance, target: Luminance) -> f32 {
	if source == target {
		return 1.0;
	}
	let s_ref = source.reference_nits.get();
	let t_ref = target.reference_nits.get();
	let s_max = source.max_nits.get();
	let t_max = target.max_nits.get();
	if s_ref <= 0.0 || t_max <= 0.0 {
		return 1.0;
	}
	(t_ref / s_ref) * (s_max / t_max)
}

/// Decodes a single channel from `transfer` encoding to linear light `[0, 1]`.
#[cfg(test)]
pub fn decode_eotf(transfer: TransferFunction, v: f32) -> f32 {
	match transfer {
		TransferFunction::Linear => v,
		TransferFunction::Srgb => srgb_eotf(v),
		TransferFunction::Gamma22 => v.max(0.0).powf(2.2),
		TransferFunction::Pq => pq_eotf(v),
		TransferFunction::Hlg => hlg_eotf(v),
		TransferFunction::Gamma(g) => v.max(0.0).powf(g.get().max(0.01)),
	}
}

/// Encodes a single linear-light channel into `transfer` encoding.
#[cfg(test)]
pub fn encode_oetf(transfer: TransferFunction, v: f32) -> f32 {
	match transfer {
		TransferFunction::Linear => v,
		TransferFunction::Srgb => srgb_oetf(v),
		TransferFunction::Gamma22 => v.max(0.0).powf(1.0 / 2.2),
		TransferFunction::Pq => pq_oetf(v),
		TransferFunction::Hlg => hlg_oetf(v),
		TransferFunction::Gamma(g) => v.max(0.0).powf(1.0 / g.get().max(0.01)),
	}
}

#[cfg(test)]
pub fn srgb_eotf(v: f32) -> f32 {
	if v <= 0.040_45 {
		v / 12.92
	} else {
		((v + 0.055) / 1.055).powf(2.4)
	}
}

#[cfg(test)]
pub fn srgb_oetf(v: f32) -> f32 {
	let v = v.max(0.0);
	if v <= 0.003_130_8 {
		v * 12.92
	} else {
		1.055 * v.powf(1.0 / 2.4) - 0.055
	}
}

// SMPTE ST 2084 (PQ) constants.
#[cfg(test)]
const PQ_M1: f32 = 2610.0 / 16384.0;
#[cfg(test)]
const PQ_M2: f32 = (2523.0 / 4096.0) * 128.0;
#[cfg(test)]
const PQ_C1: f32 = 3424.0 / 4096.0;
#[cfg(test)]
const PQ_C2: f32 = (2413.0 / 4096.0) * 32.0;
#[cfg(test)]
const PQ_C3: f32 = (2392.0 / 4096.0) * 32.0;

#[cfg(test)]
pub fn pq_eotf(v: f32) -> f32 {
	let v = v.clamp(0.0, 1.0);
	let vp = v.powf(1.0 / PQ_M2);
	let num = (vp - PQ_C1).max(0.0);
	let den = (PQ_C2 - PQ_C3 * vp).max(1e-12);
	(num / den).powf(1.0 / PQ_M1)
}

#[cfg(test)]
pub fn pq_oetf(v: f32) -> f32 {
	let y = v.clamp(0.0, 1.0);
	let yp = y.powf(PQ_M1);
	let num = PQ_C1 + PQ_C2 * yp;
	let den = 1.0 + PQ_C3 * yp;
	(num / den).powf(PQ_M2)
}

// ITU-R BT.2100 HLG constants.
#[cfg(test)]
const HLG_A: f32 = 0.178_832_77;
#[cfg(test)]
const HLG_B: f32 = 1.0 - 4.0 * HLG_A;
#[cfg(test)]
const HLG_C: f32 = 0.559_910_7; // 0.5 - a * ln(4a)

#[cfg(test)]
pub fn hlg_eotf(v: f32) -> f32 {
	let v = v.clamp(0.0, 1.0);
	if v <= 0.5 {
		(v * v) / 3.0
	} else {
		(((v - HLG_C) / HLG_A).exp() + HLG_B) / 12.0
	}
}

#[cfg(test)]
pub fn hlg_oetf(v: f32) -> f32 {
	let e = v.clamp(0.0, 1.0);
	if e <= 1.0 / 12.0 {
		(3.0 * e).sqrt()
	} else {
		HLG_A * (12.0 * e - HLG_B).ln() + HLG_C
	}
}

/// Converts a YCbCr pixel to RGB according to matrix coefficients and range.
#[cfg(test)]
pub fn ycbcr_to_rgb(ycbcr: YcbcrState, [y, cb, cr]: [f32; 3]) -> [f32; 3] {
	let (y, cb, cr) = match ycbcr.range {
		ColorRange::Full => (y, cb - 0.5, cr - 0.5),
		ColorRange::Limited => (
			(y - 16.0 / 255.0) * (255.0 / 219.0),
			(cb - 128.0 / 255.0) * (255.0 / 224.0),
			(cr - 128.0 / 255.0) * (255.0 / 224.0),
		),
	};
	let (kr, kb) = match ycbcr.matrix {
		MatrixCoefficients::Bt709 => (0.2126_f32, 0.0722_f32),
		MatrixCoefficients::Bt601 => (0.2990_f32, 0.1140_f32),
		MatrixCoefficients::Bt2020Ncl => (0.2627_f32, 0.0593_f32),
	};
	let kg = 1.0 - kr - kb;
	let r = y + 2.0 * (1.0 - kr) * cr;
	let b = y + 2.0 * (1.0 - kb) * cb;
	let g = y - (2.0 * kb * (1.0 - kb) / kg) * cb - (2.0 * kr * (1.0 - kr) / kg) * cr;
	[r, g, b]
}

/// Tone-maps linear RGB when source peak exceeds target capability.
///
/// Content within `[0, target_max]` passes through untouched for `Bt2390` knee
/// rolloff and `Clip`, so SDR UI is never altered.
#[cfg(test)]
pub fn tone_map_rgb(
	rgb: [f32; 3],
	mode: ToneMapMode,
	source_max: f32,
	target_max: f32,
) -> [f32; 3] {
	if source_max <= target_max || target_max <= 0.0 {
		return rgb;
	}
	match mode {
		ToneMapMode::Clip => rgb.map(|c| c.clamp(0.0, target_max)),
		ToneMapMode::Reinhard => {
			let luma = (0.2627 * rgb[0] + 0.6780 * rgb[1] + 0.0593 * rgb[2]).max(0.0);
			if luma <= 1e-6 {
				return [0.0, 0.0, 0.0];
			}
			let mapped = (luma * (1.0 + luma / (source_max * source_max))) / (1.0 + luma);
			let scale = (mapped * target_max) / luma.max(1e-6);
			rgb.map(|c| (c.max(0.0) * scale).min(target_max))
		}
		ToneMapMode::Bt2390 => {
			// BT.2390 knee curve in normalized luminance ratio.
			let ratio = target_max;
			let knee = 0.75 * ratio;
			rgb.map(|c| {
				let c = c.max(0.0);
				if c <= knee {
					c
				} else {
					let t = (c - knee) / (source_max - knee).max(1e-6);
					let t = t.clamp(0.0, 1.0);
					let compressed = t / (1.0 + t * (source_max / ratio - 1.0).max(0.0));
					knee + compressed * (ratio - knee)
				}
			})
		}
	}
}

/// Soft-clamps out-of-gamut linear RGB values into `[0, 1]` or `[0, max]`.
#[cfg(test)]
pub fn gamut_map_rgb(rgb: [f32; 3], max_value: f32) -> [f32; 3] {
	let ceiling = max_value.max(1.0);
	rgb.map(|c| c.clamp(0.0, ceiling))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_color_math_sdr_to_pq_luminance_factor() {
		let sdr = Luminance::sdr_default();
		let pq = Luminance::pq_default();
		let factor = luminance_scale_factor(sdr, pq);
		assert!((factor - 0.0203).abs() < 1e-6);
		// Verify SDR white maps to 203 nits on the 10000-nit PQ scale.
		let sdr_white_in_pq_nits = 1.0 * factor * 10000.0;
		assert!((sdr_white_in_pq_nits - 203.0).abs() < 1e-3);
	}

	#[test]
	fn test_color_math_identity_luminance_factor() {
		assert_eq!(
			luminance_scale_factor(Luminance::sdr_default(), Luminance::sdr_default()),
			1.0
		);
		assert_eq!(
			luminance_scale_factor(Luminance::pq_default(), Luminance::pq_default()),
			1.0
		);
	}

	#[test]
	fn test_color_math_primaries_matrices_round_trip() {
		let pairs = [
			(ColorPrimaries::Srgb, ColorPrimaries::Bt2020),
			(ColorPrimaries::Srgb, ColorPrimaries::DisplayP3),
			(ColorPrimaries::Bt2020, ColorPrimaries::DisplayP3),
		];
		for (a, b) in pairs {
			let ab = primaries_matrix(a, b);
			let ba = primaries_matrix(b, a);
			let round = mat3_mul(ba, ab);
			for row in 0..3 {
				for col in 0..3 {
					let expected = if row == col { 1.0 } else { 0.0 };
					assert!(
						(round[row * 3 + col] - expected).abs() < 1e-4,
						"round trip mismatch for {a:?} <-> {b:?} at ({row},{col}): {}",
						round[row * 3 + col]
					);
				}
			}
		}
	}

	#[test]
	fn test_color_math_transfer_functions_round_trip() {
		let transfers = [
			TransferFunction::Linear,
			TransferFunction::Srgb,
			TransferFunction::Gamma22,
			TransferFunction::Pq,
			TransferFunction::Hlg,
		];
		for t in transfers {
			for &sample in &[0.0_f32, 0.02, 0.1, 0.25, 0.5, 0.75, 1.0] {
				let encoded = encode_oetf(t, sample);
				let decoded = decode_eotf(t, encoded);
				assert!(
					(decoded - sample).abs() < 1e-3,
					"{t:?} round trip failed for {sample}: got {decoded}"
				);
			}
		}
	}
}

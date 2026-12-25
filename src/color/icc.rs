//! Pure-Rust ICC v2/v4 tag reader for extracting `Shaper1D` TRC curves.
//!
//! All reads are strictly bounds-checked with zero panics on malformed input.

use super::lut::Shaper1D;

const ICC_HEADER_LEN: usize = 128;
const MAX_TAGS: usize = 256;
const SHAPER_SAMPLES: usize = 64;

/// Parses a `Shaper1D` tone reproduction curve from ICC v2/v4 `rTRC`/`gTRC`/`bTRC`
/// tags (`curv` or `para` types). Returns `None` if the profile header is invalid
/// or no supported TRC tag is present.
pub fn parse_icc_shaper(bytes: &[u8]) -> Option<Shaper1D> {
	if bytes.len() < ICC_HEADER_LEN + 4 || &bytes[36..40] != b"acsp" {
		return None;
	}
	let tag_count = u32::from_be_bytes([bytes[128], bytes[129], bytes[130], bytes[131]]) as usize;
	let tag_count = tag_count.min(MAX_TAGS);
	let table_end = ICC_HEADER_LEN
		.checked_add(4)?
		.checked_add(tag_count.checked_mul(12)?)?;
	if table_end > bytes.len() {
		return None;
	}

	let mut r_trc = None;
	let mut g_trc = None;
	let mut b_trc = None;
	for i in 0..tag_count {
		let entry = &bytes[132 + i * 12..132 + (i + 1) * 12];
		let sig = &entry[0..4];
		let offset = u32::from_be_bytes([entry[4], entry[5], entry[6], entry[7]]) as usize;
		let size = u32::from_be_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
		let end = offset.checked_add(size)?;
		if end > bytes.len() || size < 8 {
			continue;
		}
		let payload = &bytes[offset..end];
		match sig {
			b"rTRC" => r_trc = parse_trc_tag(payload),
			b"gTRC" => g_trc = parse_trc_tag(payload),
			b"bTRC" => b_trc = parse_trc_tag(payload),
			_ => {}
		}
	}

	let r = r_trc?;
	let g = g_trc.unwrap_or_else(|| r.clone());
	let b = b_trc.unwrap_or_else(|| r.clone());
	let table = (0..SHAPER_SAMPLES).map(|i| [r[i], g[i], b[i]]).collect();
	Some(Shaper1D { table })
}

fn s15fixed16(bytes: &[u8]) -> f32 {
	i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32 / 65536.0
}

fn parse_trc_tag(tag: &[u8]) -> Option<Vec<f32>> {
	if tag.len() < 12 {
		return None;
	}
	match &tag[0..4] {
		b"curv" => {
			let count = u32::from_be_bytes([tag[8], tag[9], tag[10], tag[11]]) as usize;
			let denom = (SHAPER_SAMPLES - 1) as f32;
			if count == 0 {
				return Some((0..SHAPER_SAMPLES).map(|i| i as f32 / denom).collect());
			}
			if count == 1 {
				if tag.len() < 14 {
					return None;
				}
				let gamma = f32::from(u16::from_be_bytes([tag[12], tag[13]])) / 256.0;
				let gamma = gamma.max(0.01);
				return Some(
					(0..SHAPER_SAMPLES)
						.map(|i| (i as f32 / denom).powf(gamma))
						.collect(),
				);
			}
			let end = 12usize.checked_add(count.checked_mul(2)?)?;
			if end > tag.len() {
				return None;
			}
			let lut: Vec<f32> = tag[12..end]
				.as_chunks::<2>()
				.0
				.iter()
				.map(|b| f32::from(u16::from_be_bytes(*b)) / 65535.0)
				.collect();
			let max_idx = (lut.len() - 1) as f32;
			Some(
				(0..SHAPER_SAMPLES)
					.map(|i| {
						let pos = (i as f32 / denom) * max_idx;
						let lo = pos.floor() as usize;
						let hi = (lo + 1).min(lut.len() - 1);
						let frac = pos - lo as f32;
						lut[lo] + (lut[hi] - lut[lo]) * frac
					})
					.collect(),
			)
		}
		b"para" => {
			if tag.len() < 16 {
				return None;
			}
			let func_type = u16::from_be_bytes([tag[8], tag[9]]);
			let denom = (SHAPER_SAMPLES - 1) as f32;
			let g = s15fixed16(&tag[12..16]).max(0.01);
			let param = |idx: usize| -> f32 {
				let off = 12 + idx * 4;
				if off + 4 <= tag.len() {
					s15fixed16(&tag[off..off + 4])
				} else {
					0.0
				}
			};
			let eval = |x: f32| -> f32 {
				match func_type {
					0 => x.powf(g),
					1 => {
						let (a, b) = (param(1), param(2));
						if x >= -b / a.max(1e-6) {
							(a * x + b).max(0.0).powf(g)
						} else {
							0.0
						}
					}
					3 => {
						let (a, b, c, d) = (param(1), param(2), param(3), param(4));
						if x >= d {
							(a * x + b).max(0.0).powf(g)
						} else {
							(c * x).max(0.0)
						}
					}
					4 => {
						let (a, b, c, d, e, f) =
							(param(1), param(2), param(3), param(4), param(5), param(6));
						if x >= d {
							((a * x + b).max(0.0).powf(g) + e).max(0.0)
						} else {
							(c * x + f).max(0.0)
						}
					}
					_ => x.powf(g),
				}
				.clamp(0.0, 1.0)
			};
			Some(
				(0..SHAPER_SAMPLES)
					.map(|i| eval(i as f32 / denom))
					.collect(),
			)
		}
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_icc_parses_curv_gamma_and_rejects_bad_header() {
		assert!(parse_icc_shaper(b"not an icc profile").is_none());

		let mut profile = vec![0u8; 160];
		profile[36..40].copy_from_slice(b"acsp");
		profile[128..132].copy_from_slice(&1u32.to_be_bytes());
		// rTRC at offset 144, length 14
		profile[132..136].copy_from_slice(b"rTRC");
		profile[136..140].copy_from_slice(&144u32.to_be_bytes());
		profile[140..144].copy_from_slice(&14u32.to_be_bytes());
		// curv with 1 entry = gamma 2.20 (2.2 * 256 = 563)
		profile[144..148].copy_from_slice(b"curv");
		profile[152..156].copy_from_slice(&1u32.to_be_bytes());
		profile[156..158].copy_from_slice(&563u16.to_be_bytes());

		let shaper = parse_icc_shaper(&profile);
		assert!(shaper.is_some());
		let mid = shaper
			.as_ref()
			.map(|s| s.sample([0.5, 0.5, 0.5])[0])
			.unwrap_or(0.0);
		let expected = 0.5_f32.powf(563.0 / 256.0);
		assert!(
			(mid - expected).abs() < 0.02,
			"mid={mid} expected={expected}"
		);
	}
}

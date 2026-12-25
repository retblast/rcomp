//! Physical link capability planner, HDR metadata builder, direct-scanout
//! validator, and transactional atomic KMS color state.

use super::{
	state::{ColorMode, OutputColorState, SourceColorState, TransferFunction},
	transform::{CompiledTransform, DitherMode},
};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Physical wire bit depth per color component.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum WireBpc {
	Bpc8 = 8,
	Bpc10 = 10,
	Bpc12 = 12,
}

impl WireBpc {
	pub const CANDIDATES_DESC: [Self; 3] = [Self::Bpc12, Self::Bpc10, Self::Bpc8];

	pub const fn bits(self) -> u8 {
		self as u8
	}
}

/// Physical link encoding overhead model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WireEncoding {
	/// HDMI TMDS (pixel clock is compared directly against max TMDS clock in MHz).
	HdmiTmds,
	/// DisplayPort 8b/10b link coding (overhead factor 1.25).
	Dp8b10b,
	/// DisplayPort 128b/132b UHBR link coding (overhead factor 132/128).
	Dp128b132b,
}

impl WireEncoding {
	pub const fn overhead_factor(self) -> f64 {
		match self {
			Self::HdmiTmds => 1.0,
			Self::Dp8b10b => 1.25,
			Self::Dp128b132b => 132.0 / 128.0,
		}
	}
}

/// Port-independent monitor identity derived from EDID base block header and
/// text descriptors (`0xFC` name, `0xFF` serial).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorIdentity {
	pub manufacturer: String,
	pub product_code: u16,
	pub serial_number: Option<String>,
	pub model_name: Option<String>,
}

/// Display capabilities extracted from EDID base, CTA-861, and DisplayID blocks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdidCapabilities {
	pub supports_bt2020_rgb: bool,
	pub supports_dci_p3: bool,
	pub supports_pq: bool,
	pub supports_hlg: bool,
	/// Whether the sink advertises selectable RGB quantization range (CTA-861 VCDB QS bit).
	pub selectable_rgb_quant_range: bool,
	/// Maximum color depth per component reported by EDID 1.4 byte 20 (6..=16).
	pub max_bpc: Option<u8>,
	/// Native panel gamma * 100 from EDID byte 23 (for example 220 = gamma 2.20).
	pub native_gamma_centi: Option<u16>,
	/// Exact CIE 1931 primaries and white point from EDID base block bytes 25..34.
	pub native_primaries: Option<super::state::Chromaticities>,
	/// Maximum TMDS clock in MHz (0 if unknown or non-HDMI).
	pub max_tmds_clock_mhz: u32,
	pub static_hdr_max_nits: Option<u32>,
	pub static_hdr_min_nits_milli: Option<u32>,
	pub static_hdr_max_fall_nits: Option<u32>,
	/// Whether a valid DisplayID extension block (`0x70`) was parsed.
	pub displayid_present: bool,
	/// Optional DisplayID-reported peak luminance in nits when present.
	pub displayid_max_nits: Option<u32>,
	/// Port-independent monitor identity (manufacturer, product code, model, serial).
	pub identity: Option<MonitorIdentity>,
}

impl EdidCapabilities {
	/// Parses base EDID and any CTA-861 extension blocks for colorimetry, EOTF,
	/// static HDR metadata, and HDMI max TMDS clock.
	pub fn parse(edid: &[u8]) -> Self {
		let mut caps = Self::default();
		if edid.len() < 128 {
			return caps;
		}
		// Validate base block checksum before trusting extension count.
		if edid[..128].iter().fold(0u8, |acc, b| acc.wrapping_add(*b)) != 0 {
			return caps;
		}
		// Base block: EDID 1.4 color bit depth (byte 20, digital input flag bit 7).
		let input = edid[20];
		if input & 0x80 != 0 && edid[19] >= 4 {
			caps.max_bpc = match (input >> 4) & 0x07 {
				1 => Some(6),
				2 => Some(8),
				3 => Some(10),
				4 => Some(12),
				5 => Some(14),
				6 => Some(16),
				_ => None,
			};
		}

		// Base block: display transfer characteristic / native gamma (byte 23).
		if edid[23] != 0xff {
			caps.native_gamma_centi = Some(u16::from(edid[23]) + 100);
		}

		// Base block: CIE 1931 chromaticity coordinates (bytes 25..34, 10-bit fixed point / 1024).
		let coord = |msb: u8, lsb_bits: u8| -> f32 {
			let raw = (u16::from(msb) << 2) | u16::from(lsb_bits & 0x03);
			f32::from(raw) / 1024.0
		};
		let rg_lsb = edid[25];
		let bw_lsb = edid[26];
		let rx = coord(edid[27], rg_lsb >> 6);
		let ry = coord(edid[28], rg_lsb >> 4);
		let gx = coord(edid[29], rg_lsb >> 2);
		let gy = coord(edid[30], rg_lsb);
		let bx = coord(edid[31], bw_lsb >> 6);
		let by = coord(edid[32], bw_lsb >> 4);
		let wx = coord(edid[33], bw_lsb >> 2);
		let wy = coord(edid[34], bw_lsb);
		if rx > 0.0
			&& ry > 0.0
			&& gx > 0.0
			&& gy > 0.0
			&& bx > 0.0
			&& by > 0.0
			&& wx > 0.0
			&& wy > 0.0
		{
			caps.native_primaries = Some(super::state::Chromaticities::new(
				[rx, ry],
				[gx, gy],
				[bx, by],
				[wx, wy],
			));
		}

		// Base block: port-independent monitor identity (PNP ID, product, serial, descriptors).
		let mfg_raw = u16::from_be_bytes([edid[8], edid[9]]);
		let mfg_char = |shift: u32| -> char {
			let v = ((mfg_raw >> shift) & 0x1f) as u8;
			if (1..=26).contains(&v) {
				(b'A' + v - 1) as char
			} else {
				'?'
			}
		};
		let manufacturer: String = [mfg_char(10), mfg_char(5), mfg_char(0)]
			.into_iter()
			.collect();
		let product_code = u16::from_le_bytes([edid[10], edid[11]]);
		let numeric_serial = u32::from_le_bytes([edid[12], edid[13], edid[14], edid[15]]);
		let mut model_name = None;
		let mut serial_number = None;
		for desc in edid[54..126].as_chunks::<18>().0 {
			if desc[0..3] != [0, 0, 0] || desc[4] != 0 {
				continue;
			}
			let text = || {
				let end = desc[5..]
					.iter()
					.position(|&b| b == 0x0a)
					.unwrap_or(desc[5..].len());
				String::from_utf8_lossy(&desc[5..5 + end]).trim().to_owned()
			};
			match desc[3] {
				0xfc => {
					let s = text();
					if !s.is_empty() {
						model_name = Some(s);
					}
				}
				0xff => {
					let s = text();
					if !s.is_empty() {
						serial_number = Some(s);
					}
				}
				_ => {}
			}
		}
		if serial_number.is_none() && numeric_serial != 0 {
			serial_number = Some(numeric_serial.to_string());
		}
		caps.identity = Some(MonitorIdentity {
			manufacturer,
			product_code,
			serial_number,
			model_name,
		});

		let ext_count = usize::from(edid[126]);
		for ext_idx in 0..ext_count {
			let start = 128 + ext_idx * 128;
			let Some(block) = edid.get(start..start + 128) else {
				break;
			};
			if block.iter().fold(0u8, |acc, b| acc.wrapping_add(*b)) != 0 {
				continue;
			}
			// DisplayID 1.3 / 2.0 extension block (tag 0x70).
			if block[0] == 0x70 {
				let sec_len = usize::from(block[2]);
				let sec_end = (5 + sec_len).min(126);
				let sec_check_end = (sec_end + 1).min(127);
				if block[1..sec_check_end]
					.iter()
					.fold(0u8, |acc, b| acc.wrapping_add(*b))
					== 0
				{
					caps.displayid_present = true;
					let mut pos = 5;
					while pos + 3 <= sec_end {
						let tag = block[pos];
						let len = usize::from(block[pos + 2]);
						let p_start = pos + 3;
						let p_end = p_start + len;
						if p_end > sec_end {
							break;
						}
						let payload = &block[p_start..p_end];
						// DisplayID 2.0 Dynamic Video Timing / Display Parameters (0x21)
						// or 1.x Display Parameters (0x01): gamma at byte 13 when present.
						if (tag == 0x01 || tag == 0x21)
							&& payload.len() >= 14
							&& caps.native_gamma_centi.is_none()
							&& payload[13] != 0xff
						{
							caps.native_gamma_centi = Some(u16::from(payload[13]) + 100);
						}
						// DisplayID 2.0 Vendor/CTA HDR-style static metadata block (0x26 / 0x81)
						// carrying a 16-bit LE peak luminance hint in nits at bytes 0..2.
						if (tag == 0x26 || tag == 0x81) && payload.len() >= 2 {
							let nits = u32::from(u16::from_le_bytes([payload[0], payload[1]]));
							if nits >= 100 {
								caps.displayid_max_nits = Some(nits);
							}
						}
						pos = p_end;
					}
				}
				continue;
			}
			// CTA-861 extension tag is 0x02.
			if block[0] != 0x02 {
				continue;
			}
			let dtd_offset = usize::from(block[2]).clamp(4, 127);
			let mut cursor = 4;
			while cursor < dtd_offset {
				let header = block[cursor];
				let tag = (header >> 5) & 0x07;
				let len = usize::from(header & 0x1f);
				let payload_start = cursor + 1;
				let payload_end = payload_start + len;
				if payload_end > dtd_offset {
					break;
				}
				let payload = &block[payload_start..payload_end];
				match tag {
					// Vendor-Specific Data Block (HDMI 1.4 / HDMI Forum 2.0).
					3 if payload.len() >= 3 => {
						let oui = [payload[0], payload[1], payload[2]];
						// HDMI 1.4 VSDB (0x000C03): byte 7 is max TMDS clock / 5 MHz.
						if oui == [0x03, 0x0c, 0x00] && payload.len() >= 7 {
							let mhz = u32::from(payload[6]) * 5;
							if mhz > caps.max_tmds_clock_mhz {
								caps.max_tmds_clock_mhz = mhz;
							}
						}
						// HDMI Forum VSDB (0xC45DD8): byte 4 is max TMDS character rate / 5 MHz.
						if oui == [0xd8, 0x5d, 0xc4] && payload.len() >= 5 {
							let mhz = u32::from(payload[4]) * 5;
							if mhz > caps.max_tmds_clock_mhz {
								caps.max_tmds_clock_mhz = mhz;
							}
						}
					}
					// Extended tag block.
					7 if !payload.is_empty() => {
						let ext_tag = payload[0];
						match ext_tag {
							// Video Capability Data Block (0x00): bit 6 is QS (selectable RGB quant range).
							0x00 if payload.len() >= 2 => {
								if payload[1] & 0x40 != 0 {
									caps.selectable_rgb_quant_range = true;
								}
							}
							// Colorimetry Data Block (0x05).
							0x05 if payload.len() >= 3 => {
								let flags = payload[2];
								// Bit 0: BT2020_cYCC, Bit 1: BT2020_YCC, Bit 2: BT2020_RGB.
								if flags & 0x04 != 0 || flags & 0x02 != 0 {
									caps.supports_bt2020_rgb = true;
								}
								// Byte 3 bit 7: DCI-P3 (CTA-861.3).
								if payload.len() >= 4 && payload[3] & 0x80 != 0 {
									caps.supports_dci_p3 = true;
								}
							}
							// HDR Static Metadata Data Block (0x06).
							0x06 if payload.len() >= 2 => {
								let eotf = payload[1];
								if eotf & 0x04 != 0 {
									caps.supports_pq = true;
								}
								if eotf & 0x08 != 0 {
									caps.supports_hlg = true;
								}
								if payload.len() >= 4 && payload[3] != 0 {
									let nits = (50.0 * 2.0_f64.powf(f64::from(payload[3]) / 32.0))
										.round() as u32;
									caps.static_hdr_max_nits = Some(nits);
								}
								if payload.len() >= 5 && payload[4] != 0 {
									let nits = (50.0 * 2.0_f64.powf(f64::from(payload[4]) / 32.0))
										.round() as u32;
									caps.static_hdr_max_fall_nits = Some(nits);
								}
								if payload.len() >= 6 && payload[5] != 0 {
									let max_l = caps.static_hdr_max_nits.unwrap_or(1000) as f64;
									let min_l =
										max_l * (f64::from(payload[5]) / 255.0).powi(2) / 100.0;
									caps.static_hdr_min_nits_milli =
										Some((min_l * 1000.0).round() as u32);
								}
							}
							_ => {}
						}
					}
					_ => {}
				}
				cursor = payload_end;
			}
		}
		caps
	}

	pub const fn supports_hdr(&self) -> bool {
		self.supports_bt2020_rgb && (self.supports_pq || self.supports_hlg)
	}
}

/// DisplayPort link capabilities extracted from DPCD.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DpcdCapabilities {
	/// Link symbol clock per lane in MHz (e.g., 162, 270, 540, 810).
	pub link_rate_mhz: u32,
	pub lane_count: u8,
	pub supports_dsc: bool,
	/// Optional DSC compression ratio numerator/denominator as percentage (e.g. 33 = 1/3 rate).
	pub dsc_ratio_percent: u8,
	pub max_bpc: u8,
}

impl DpcdCapabilities {
	pub fn total_bandwidth_mhz(self) -> f64 {
		f64::from(self.link_rate_mhz) * f64::from(self.lane_count)
	}
}

/// DRM/KMS plane and connector property capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KmsPlaneCaps {
	pub has_max_bpc_prop: bool,
	pub min_bpc: u8,
	pub max_bpc: u8,
	pub has_colorspace_prop: bool,
	pub has_hdr_metadata_prop: bool,
	pub supports_10bit_buffer: bool,
	pub supports_hw_csc: bool,
	pub supports_hw_lut: bool,
	pub supports_hw_dither: bool,
}

impl Default for KmsPlaneCaps {
	fn default() -> Self {
		Self {
			has_max_bpc_prop: true,
			min_bpc: 8,
			max_bpc: 10,
			has_colorspace_prop: false,
			has_hdr_metadata_prop: false,
			supports_10bit_buffer: false,
			supports_hw_csc: false,
			supports_hw_lut: false,
			supports_hw_dither: false,
		}
	}
}

/// Link bandwidth math for a given mode and wire encoding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinkBudget {
	pub pixel_clock_mhz: f64,
	pub encoding: WireEncoding,
	pub max_capacity_mhz: f64,
	pub dsc_ratio: f64,
}

impl LinkBudget {
	/// Computes the required link rate in MHz for `bpc` bits per component.
	///
	/// Formula: `pixel_clock_mhz * (bpc / 8) * encoding_overhead * dsc_ratio`.
	pub fn required_mhz(&self, bpc: WireBpc) -> f64 {
		let bpc_factor = f64::from(bpc.bits()) / 8.0;
		self.pixel_clock_mhz * bpc_factor * self.encoding.overhead_factor() * self.dsc_ratio
	}

	pub fn is_feasible(&self, bpc: WireBpc) -> bool {
		if self.max_capacity_mhz <= 0.0 {
			return true;
		}
		self.required_mhz(bpc) <= self.max_capacity_mhz + 1e-6
	}
}

/// Request passed to [`LinkPlanner::plan`].
#[derive(Clone, Debug)]
pub struct LinkRequest {
	pub pixel_clock_mhz: f64,
	pub encoding: WireEncoding,
	pub requested_bpc: WireBpc,
	pub output: OutputColorState,
	pub internal_buffer_bpc: u8,
}

/// Reason a fallback was chosen by the link planner or atomic KMS commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FallbackReason {
	RequestedBpcExceedsLinkBudget,
	SinkLacksHdrCapability,
	DriverLacksHdrProperties,
	AtomicCommitFailedRolledBack,
}

impl fmt::Display for FallbackReason {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let text = match self {
			Self::RequestedBpcExceedsLinkBudget => "requested bpc exceeds link budget",
			Self::SinkLacksHdrCapability => "sink lacks HDR capability",
			Self::DriverLacksHdrProperties => "driver lacks HDR KMS properties",
			Self::AtomicCommitFailedRolledBack => "atomic KMS commit failed, rolled back to SDR",
		};
		f.write_str(text)
	}
}

/// DRM connector `Colorspace` property value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConnectorColorspace {
	#[default]
	Default,
	Bt2020Rgb,
}

/// CTA-861.3 static HDR metadata Type 1 payload (24 bytes on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HdrOutputMetadata {
	/// 0 = Traditional gamma SDR, 2 = PQ (ST 2084), 3 = HLG.
	pub eotf: u8,
	/// CIE xy scaled by 50000 for R, G, B primaries.
	pub display_primaries: [[u16; 2]; 3],
	/// CIE xy scaled by 50000 for white point.
	pub white_point: [u16; 2],
	/// Maximum mastering display luminance in cd/m^2 (nits).
	pub max_display_mastering_luminance: u16,
	/// Minimum mastering display luminance in 0.0001 cd/m^2 units.
	pub min_display_mastering_luminance: u16,
	/// MaxCLL in cd/m^2.
	pub max_cll: u16,
	/// MaxFALL in cd/m^2.
	pub max_fall: u16,
}

impl HdrOutputMetadata {
	/// Builds complete HDR metadata from output config and EDID static values.
	///
	/// Always populates mastering primaries, white point, and luminance fields
	/// so active HDR signaling never transmits all-zero metadata.
	pub fn from_output(output: &OutputColorState, edid: &EdidCapabilities) -> Option<Self> {
		let eotf = match output.transfer {
			TransferFunction::Pq => 2,
			TransferFunction::Hlg => 3,
			_ => return None,
		};
		let c = output.primaries.chromaticities();
		let scale_xy = |[x, y]: [f32; 2]| {
			[
				(x.clamp(0.0, 1.0) * 50000.0).round() as u16,
				(y.clamp(0.0, 1.0) * 50000.0).round() as u16,
			]
		};
		let (r, g, b, w) = c.as_f32();
		let peak = output
			.peak_luminance_override
			.map(|v| v.get().round().max(100.0) as u32)
			.or(edid.static_hdr_max_nits)
			.or(edid.displayid_max_nits)
			.unwrap_or_else(|| output.peak_luminance_nits.get().round().max(100.0) as u32)
			.min(u16::MAX as u32) as u16;
		let min_nits_0001 = edid
			.static_hdr_min_nits_milli
			.map(|m| m.saturating_mul(10))
			.unwrap_or_else(|| {
				(output.min_luminance_nits.get().max(0.0001) * 10000.0).round() as u32
			})
			.max(1)
			.min(u16::MAX as u32) as u16;
		let max_fall = edid
			.static_hdr_max_fall_nits
			.unwrap_or_else(|| (f32::from(peak) * 0.4).round().max(100.0) as u32)
			.min(u16::MAX as u32) as u16;
		Some(Self {
			eotf,
			display_primaries: [scale_xy(r), scale_xy(g), scale_xy(b)],
			white_point: scale_xy(w),
			max_display_mastering_luminance: peak,
			min_display_mastering_luminance: min_nits_0001,
			max_cll: peak,
			max_fall,
		})
	}

	/// Serializes to the Linux kernel `struct hdr_output_metadata` ABI (32 bytes,
	/// 4-byte aligned `metadata_type` + `struct hdr_metadata_infoframe` + trailing pad).
	pub fn to_drm_blob(self) -> [u8; 32] {
		let mut out = [0u8; 32];
		// u32 metadata_type = 0 (HDMI_STATIC_METADATA_TYPE1)
		out[0..4].copy_from_slice(&0u32.to_le_bytes());
		// struct hdr_metadata_infoframe:
		out[4] = self.eotf;
		out[5] = 0; // infoframe metadata_type = 0
		let mut offset = 6;
		for pair in self.display_primaries {
			out[offset..offset + 2].copy_from_slice(&pair[0].to_le_bytes());
			out[offset + 2..offset + 4].copy_from_slice(&pair[1].to_le_bytes());
			offset += 4;
		}
		out[offset..offset + 2].copy_from_slice(&self.white_point[0].to_le_bytes());
		out[offset + 2..offset + 4].copy_from_slice(&self.white_point[1].to_le_bytes());
		offset += 4;
		out[offset..offset + 2]
			.copy_from_slice(&self.max_display_mastering_luminance.to_le_bytes());
		out[offset + 2..offset + 4]
			.copy_from_slice(&self.min_display_mastering_luminance.to_le_bytes());
		out[offset + 4..offset + 6].copy_from_slice(&self.max_cll.to_le_bytes());
		out[offset + 6..offset + 8].copy_from_slice(&self.max_fall.to_le_bytes());
		out
	}
}

/// Effective plan computed by [`LinkPlanner`] for one output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkPlan {
	pub wire_bpc: WireBpc,
	pub buffer_bpc: u8,
	pub effective_mode: ColorMode,
	pub colorspace: ConnectorColorspace,
	pub hdr_metadata: Option<HdrOutputMetadata>,
	pub dither_mode: DitherMode,
	pub fallback_reason: Option<FallbackReason>,
}

/// Physical link capability planner combining EDID, DPCD, and KMS plane caps.
#[derive(Clone, Debug, Default)]
pub struct LinkPlanner {
	pub edid: EdidCapabilities,
	pub dpcd: DpcdCapabilities,
	pub kms: KmsPlaneCaps,
}

impl LinkPlanner {
	pub fn new(edid: EdidCapabilities, dpcd: DpcdCapabilities, kms: KmsPlaneCaps) -> Self {
		Self { edid, dpcd, kms }
	}

	pub fn budget(&self, pixel_clock_mhz: f64, encoding: WireEncoding) -> LinkBudget {
		let max_capacity_mhz = match encoding {
			WireEncoding::HdmiTmds => f64::from(self.edid.max_tmds_clock_mhz),
			WireEncoding::Dp8b10b | WireEncoding::Dp128b132b => self.dpcd.total_bandwidth_mhz(),
		};
		let dsc_ratio = if self.dpcd.supports_dsc && self.dpcd.dsc_ratio_percent > 0 {
			f64::from(self.dpcd.dsc_ratio_percent).clamp(10.0, 100.0) / 100.0
		} else {
			1.0
		};
		LinkBudget {
			pixel_clock_mhz,
			encoding,
			max_capacity_mhz,
			dsc_ratio,
		}
	}

	/// Computes the highest feasible wire bpc, buffer format depth, dithering
	/// assignment, and HDR metadata signaling.
	pub fn plan(&self, req: &LinkRequest) -> LinkPlan {
		let budget = self.budget(req.pixel_clock_mhz, req.encoding);
		let max_allowed_bpc = {
			let mut cap = self.kms.max_bpc.max(8);
			if self.dpcd.max_bpc > 0 {
				cap = cap.min(self.dpcd.max_bpc);
			}
			if let Some(edid_bpc) = self.edid.max_bpc {
				cap = cap.min(edid_bpc.max(8));
			}
			cap
		};
		let mut fallback_reason = None;
		let mut chosen_bpc = WireBpc::Bpc8;
		for candidate in WireBpc::CANDIDATES_DESC {
			if candidate > req.requested_bpc || candidate.bits() > max_allowed_bpc {
				continue;
			}
			if budget.is_feasible(candidate) {
				chosen_bpc = candidate;
				break;
			}
		}
		if chosen_bpc < req.requested_bpc {
			fallback_reason = Some(FallbackReason::RequestedBpcExceedsLinkBudget);
		}

		// Determine effective color mode and HDR metadata following the fallback ladder.
		let (effective_mode, colorspace, hdr_metadata) = if req.output.mode.is_hdr() {
			if !self.edid.supports_hdr() {
				fallback_reason = Some(FallbackReason::SinkLacksHdrCapability);
				(ColorMode::SdrNative, ConnectorColorspace::Default, None)
			} else if !self.kms.has_colorspace_prop || !self.kms.has_hdr_metadata_prop {
				fallback_reason = Some(FallbackReason::DriverLacksHdrProperties);
				(ColorMode::SdrNative, ConnectorColorspace::Default, None)
			} else {
				let meta = HdrOutputMetadata::from_output(&req.output, &self.edid);
				(req.output.mode, ConnectorColorspace::Bt2020Rgb, meta)
			}
		} else {
			(req.output.mode, ConnectorColorspace::Default, None)
		};

		// Keep scanout buffer depth independent of wire bpc.
		let buffer_bpc = if self.kms.supports_10bit_buffer && req.internal_buffer_bpc >= 10 {
			10
		} else {
			8
		};

		// Assign dithering to exactly one place: hardware pipe OR shader, never both.
		let needs_dither =
			req.internal_buffer_bpc > chosen_bpc.bits() || buffer_bpc > chosen_bpc.bits();
		let dither_mode = if !needs_dither {
			DitherMode::None
		} else if self.kms.supports_hw_dither {
			DitherMode::HardwarePipe
		} else {
			DitherMode::ShaderBlueNoise
		};

		LinkPlan {
			wire_bpc: chosen_bpc,
			buffer_bpc,
			effective_mode,
			colorspace,
			hdr_metadata,
			dither_mode,
			fallback_reason,
		}
	}
}

/// Reason a direct scanout attempt was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectScanoutRejectReason {
	TransformRequiredWithoutPlaneCsc,
	DitherRequiredWithoutHardwareDither,
	BufferDepthExceedsWireWithoutDither,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectScanoutDecision {
	Allowed,
	Rejected(DirectScanoutRejectReason),
}

/// Validates whether a surface buffer can bypass compositing directly to a KMS plane.
///
/// Direct scanout is permitted only when the color transform is identity (or the
/// plane's exact CSC/LUT pipeline is verified) AND any depth reduction to wire bpc
/// is covered by hardware dithering.
pub fn validate_direct_scanout(
	_source: &SourceColorState,
	buffer_bpc: u8,
	transform: &CompiledTransform,
	plan: &LinkPlan,
	plane_caps: &KmsPlaneCaps,
) -> DirectScanoutDecision {
	let needs_dither = buffer_bpc > plan.wire_bpc.bits();
	if needs_dither && !plane_caps.supports_hw_dither {
		return DirectScanoutDecision::Rejected(
			DirectScanoutRejectReason::BufferDepthExceedsWireWithoutDither,
		);
	}
	if !transform.is_identity {
		let only_shader_dither = transform
			.ops
			.iter()
			.all(|op| matches!(op, super::transform::ColorOp::Dither { .. }));
		if only_shader_dither {
			if !plane_caps.supports_hw_dither {
				return DirectScanoutDecision::Rejected(
					DirectScanoutRejectReason::DitherRequiredWithoutHardwareDither,
				);
			}
		} else if !(plane_caps.supports_hw_csc && plane_caps.supports_hw_lut) {
			return DirectScanoutDecision::Rejected(
				DirectScanoutRejectReason::TransformRequiredWithoutPlaneCsc,
			);
		}
	}
	DirectScanoutDecision::Allowed
}

/// Snapshot of atomic KMS color properties committed for an output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KmsColorState {
	pub connector: String,
	pub max_bpc: u8,
	pub colorspace: ConnectorColorspace,
	pub hdr_metadata: Option<HdrOutputMetadata>,
	pub buffer_format_fourcc: u32,
}

impl KmsColorState {
	pub fn from_plan(connector: String, plan: &LinkPlan, buffer_format_fourcc: u32) -> Self {
		Self {
			connector,
			max_bpc: plan.wire_bpc.bits(),
			colorspace: plan.colorspace,
			hdr_metadata: plan.hdr_metadata,
			buffer_format_fourcc,
		}
	}

	pub fn safe_sdr(connector: String, buffer_format_fourcc: u32) -> Self {
		Self {
			connector,
			max_bpc: 8,
			colorspace: ConnectorColorspace::Default,
			hdr_metadata: None,
			buffer_format_fourcc,
		}
	}

	pub fn metadata_differs(&self, other: &Self) -> bool {
		self.colorspace != other.colorspace
			|| self.hdr_metadata != other.hdr_metadata
			|| self.max_bpc != other.max_bpc
	}
}

/// Error returned by an atomic KMS test or commit backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkError {
	pub message: String,
}

impl fmt::Display for LinkError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.message)
	}
}

impl std::error::Error for LinkError {}

/// Abstraction over atomic DRM/KMS test and commit transactions.
pub trait KmsBackend {
	fn test_atomic(&self, state: &KmsColorState) -> Result<(), LinkError>;
	fn commit_atomic(&mut self, state: &KmsColorState) -> Result<(), LinkError>;
}

/// Outcome of a transactional KMS color update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitOutcome {
	/// Desired state matched the committed state; no KMS commit was issued.
	Unchanged,
	/// Desired state was committed atomically.
	Committed,
	/// Test/commit failed and safe SDR state was restored.
	RolledBack(FallbackReason),
}

/// Stateful atomic KMS transaction manager with deduplication and rollback.
pub struct KmsTransaction {
	committed: Option<KmsColorState>,
	pub commit_count: u64,
	pub metadata_change_count: u64,
	pub rollback_count: u64,
}

impl KmsTransaction {
	pub fn new(initial: KmsColorState) -> Self {
		Self {
			committed: Some(initial),
			commit_count: 0,
			metadata_change_count: 0,
			rollback_count: 0,
		}
	}

	#[cfg(test)]
	pub fn committed(&self) -> Option<&KmsColorState> {
		self.committed.as_ref()
	}

	/// Diffs `desired` against the committed state, tests atomically, commits
	/// once if changed, and rolls back to safe SDR on failure.
	pub fn apply(
		&mut self,
		backend: &mut dyn KmsBackend,
		desired: KmsColorState,
	) -> Result<CommitOutcome, LinkError> {
		if self.committed.as_ref() == Some(&desired) {
			return Ok(CommitOutcome::Unchanged);
		}
		let metadata_changed = self
			.committed
			.as_ref()
			.is_none_or(|prev| prev.metadata_differs(&desired));
		let test_res = backend.test_atomic(&desired);
		let commit_res = match test_res {
			Ok(()) => backend.commit_atomic(&desired),
			Err(e) => Err(e),
		};
		match commit_res {
			Ok(()) => {
				self.committed = Some(desired);
				self.commit_count += 1;
				if metadata_changed {
					self.metadata_change_count += 1;
				}
				Ok(CommitOutcome::Committed)
			}
			Err(_) => {
				let safe = KmsColorState::safe_sdr(
					desired.connector.clone(),
					desired.buffer_format_fourcc,
				);
				backend.commit_atomic(&safe)?;
				self.committed = Some(safe);
				self.rollback_count += 1;
				self.commit_count += 1;
				Ok(CommitOutcome::RolledBack(
					FallbackReason::AtomicCommitFailedRolledBack,
				))
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::color::state::BlendColorState;
	use crate::color::transform::{TransformFlags, TransformKey};

	struct MockKmsBackend {
		fail_next: bool,
		history: Vec<KmsColorState>,
	}

	impl KmsBackend for MockKmsBackend {
		fn test_atomic(&self, _state: &KmsColorState) -> Result<(), LinkError> {
			Ok(())
		}

		fn commit_atomic(&mut self, state: &KmsColorState) -> Result<(), LinkError> {
			if self.fail_next {
				self.fail_next = false;
				return Err(LinkError {
					message: "injected atomic commit failure".into(),
				});
			}
			self.history.push(state.clone());
			Ok(())
		}
	}

	#[test]
	fn test_link_planner_2560x1600_60_tmds_300mhz_selects_8bpc() {
		let edid = EdidCapabilities {
			supports_bt2020_rgb: true,
			supports_pq: true,
			max_tmds_clock_mhz: 300,
			..Default::default()
		};
		let kms = KmsPlaneCaps {
			has_colorspace_prop: true,
			has_hdr_metadata_prop: true,
			supports_10bit_buffer: true,
			supports_hw_dither: false,
			..Default::default()
		};
		let planner = LinkPlanner::new(edid, DpcdCapabilities::default(), kms);
		let budget = planner.budget(268.45, WireEncoding::HdmiTmds);
		assert!(budget.is_feasible(WireBpc::Bpc8));
		assert!(!budget.is_feasible(WireBpc::Bpc10));
		assert!((budget.required_mhz(WireBpc::Bpc10) - 335.5625).abs() < 0.01);

		let plan = planner.plan(&LinkRequest {
			pixel_clock_mhz: 268.45,
			encoding: WireEncoding::HdmiTmds,
			requested_bpc: WireBpc::Bpc10,
			output: OutputColorState::bt2100_pq(203.0, 1000.0),
			internal_buffer_bpc: 16,
		});
		assert_eq!(plan.wire_bpc, WireBpc::Bpc8);
		assert_eq!(plan.buffer_bpc, 10);
		assert_eq!(plan.dither_mode, DitherMode::ShaderBlueNoise);
		assert_eq!(
			plan.fallback_reason,
			Some(FallbackReason::RequestedBpcExceedsLinkBudget)
		);
	}

	#[test]
	fn test_link_planner_capable_10bit_link_selects_10bpc() {
		let edid = EdidCapabilities {
			supports_bt2020_rgb: true,
			supports_pq: true,
			max_tmds_clock_mhz: 600,
			static_hdr_max_nits: Some(1000),
			static_hdr_min_nits_milli: Some(1),
			static_hdr_max_fall_nits: Some(400),
			..Default::default()
		};
		let kms = KmsPlaneCaps {
			has_colorspace_prop: true,
			has_hdr_metadata_prop: true,
			supports_10bit_buffer: true,
			supports_hw_dither: true,
			..Default::default()
		};
		let planner = LinkPlanner::new(edid, DpcdCapabilities::default(), kms);
		let plan = planner.plan(&LinkRequest {
			pixel_clock_mhz: 268.45,
			encoding: WireEncoding::HdmiTmds,
			requested_bpc: WireBpc::Bpc10,
			output: OutputColorState::bt2100_pq(203.0, 1000.0),
			internal_buffer_bpc: 10,
		});
		assert_eq!(plan.wire_bpc, WireBpc::Bpc10);
		assert_eq!(plan.buffer_bpc, 10);
		assert_eq!(plan.effective_mode, ColorMode::Bt2100Pq);
		assert_eq!(plan.colorspace, ConnectorColorspace::Bt2020Rgb);
		assert_eq!(plan.dither_mode, DitherMode::None);
		assert_eq!(plan.fallback_reason, None);
		let meta = plan.hdr_metadata.unwrap_or(HdrOutputMetadata {
			eotf: 0,
			display_primaries: [[0; 2]; 3],
			white_point: [0; 2],
			max_display_mastering_luminance: 0,
			min_display_mastering_luminance: 0,
			max_cll: 0,
			max_fall: 0,
		});
		assert_eq!(meta.eotf, 2);
		assert_eq!(meta.max_display_mastering_luminance, 1000);
		let blob = meta.to_drm_blob();
		assert_eq!(&blob[0..4], &0u32.to_le_bytes());
		assert_eq!(blob[4], 2);
		assert_eq!(blob[5], 0);
		assert_eq!(u16::from_le_bytes([blob[22], blob[23]]), 1000);
		assert_eq!(u16::from_le_bytes([blob[28], blob[29]]), 400);
	}

	#[test]
	fn test_link_direct_scanout_rejects_unverified_transform_and_dither() {
		let srgb = SourceColorState::srgb_opaque();
		let identity = CompiledTransform::compile(TransformKey {
			source: srgb,
			target: srgb.as_target(),
			flags: TransformFlags::for_output(
				crate::color::state::ToneMapMode::Clip,
				6500,
				8,
				DitherMode::None,
				false,
			),
		});
		let non_identity = CompiledTransform::compile(TransformKey {
			source: srgb,
			target: BlendColorState::linear_bt2020_sdr().as_target(),
			flags: TransformFlags::for_blend(),
		});
		let plan_8bpc = LinkPlan {
			wire_bpc: WireBpc::Bpc8,
			buffer_bpc: 10,
			effective_mode: ColorMode::SdrNative,
			colorspace: ConnectorColorspace::Default,
			hdr_metadata: None,
			dither_mode: DitherMode::ShaderBlueNoise,
			fallback_reason: None,
		};
		let no_hw = KmsPlaneCaps::default();
		assert_eq!(
			validate_direct_scanout(&srgb, 8, &identity, &plan_8bpc, &no_hw),
			DirectScanoutDecision::Allowed
		);
		assert_eq!(
			validate_direct_scanout(&srgb, 10, &identity, &plan_8bpc, &no_hw),
			DirectScanoutDecision::Rejected(
				DirectScanoutRejectReason::BufferDepthExceedsWireWithoutDither
			)
		);
		assert_eq!(
			validate_direct_scanout(&srgb, 8, &non_identity, &plan_8bpc, &no_hw),
			DirectScanoutDecision::Rejected(
				DirectScanoutRejectReason::TransformRequiredWithoutPlaneCsc
			)
		);
	}

	#[test]
	fn test_link_atomic_failure_rolls_back_to_safe_sdr() {
		let initial = KmsColorState::safe_sdr("HDMI-A-1".into(), 0x3432_5258);
		let mut tx = KmsTransaction::new(initial.clone());
		let mut backend = MockKmsBackend {
			fail_next: false,
			history: Vec::new(),
		};

		// Identical state is deduplicated.
		assert_eq!(
			tx.apply(&mut backend, initial.clone()),
			Ok(CommitOutcome::Unchanged)
		);
		assert_eq!(tx.commit_count, 0);

		// Inject failure during HDR switch -> rolls back to safe SDR.
		let hdr = KmsColorState {
			connector: "HDMI-A-1".into(),
			max_bpc: 10,
			colorspace: ConnectorColorspace::Bt2020Rgb,
			hdr_metadata: Some(HdrOutputMetadata {
				eotf: 2,
				display_primaries: [[35400, 14600], [8500, 39850], [6550, 2300]],
				white_point: [15635, 16450],
				max_display_mastering_luminance: 1000,
				min_display_mastering_luminance: 1,
				max_cll: 1000,
				max_fall: 400,
			}),
			buffer_format_fourcc: 0x3432_5258,
		};
		backend.fail_next = true;
		assert_eq!(
			tx.apply(&mut backend, hdr),
			Ok(CommitOutcome::RolledBack(
				FallbackReason::AtomicCommitFailedRolledBack
			))
		);
		assert_eq!(tx.rollback_count, 1);
		assert_eq!(tx.committed(), Some(&initial));
	}

	#[test]
	fn test_link_edid_parses_base_and_cta861_capabilities() {
		let mut edid = vec![0u8; 256];
		// Base block header + EDID 1.4 + digital 10 bpc + gamma 2.20.
		edid[0..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
		edid[18] = 1;
		edid[19] = 4;
		edid[20] = 0x80 | (3 << 4); // digital, 10 bpc
		edid[23] = 120; // gamma 2.20
		// Approximate sRGB chromaticities: R(0.64,0.33), G(0.30,0.60), B(0.15,0.06), W(0.3127,0.3290)
		edid[27] = 164; // 164*4/1024 = 0.6406
		edid[28] = 84;
		edid[29] = 77;
		edid[30] = 154;
		edid[31] = 38;
		edid[32] = 15;
		edid[33] = 80;
		edid[34] = 84;
		edid[126] = 1; // 1 extension block
		edid[127] = edid[..127].iter().fold(0u8, |a, b| a.wrapping_sub(*b));

		// CTA-861 extension block with VCDB, Colorimetry, HDR Static Metadata, and HDMI VSDB.
		let ext = &mut edid[128..256];
		ext[0] = 0x02; // CTA-861
		ext[1] = 0x03; // revision 3
		// VCDB (ext tag 0x00, len 2): QS=1
		ext[4] = (7 << 5) | 2;
		ext[5] = 0x00;
		ext[6] = 0x40;
		// Colorimetry (ext tag 0x05, len 4): BT2020_RGB + DCI-P3
		ext[7] = (7 << 5) | 4;
		ext[8] = 0x05;
		ext[9] = 0x00;
		ext[10] = 0x04;
		ext[11] = 0x80;
		// HDR Static Metadata (ext tag 0x06, len 6): PQ + HLG, max~1000, maxFALL~400, min>0
		ext[12] = (7 << 5) | 6;
		ext[13] = 0x06;
		ext[14] = 0x0c; // PQ (bit 2) | HLG (bit 3)
		ext[15] = 0x01; // Type 1
		ext[16] = 138; // ~997 nits
		ext[17] = 96; // 400 nits
		ext[18] = 20;
		// HDMI 1.4 VSDB (tag 3, len 7): max TMDS = 300 MHz (60 * 5)
		ext[19] = (3 << 5) | 7;
		ext[20] = 0x03;
		ext[21] = 0x0c;
		ext[22] = 0x00;
		ext[26] = 60;
		ext[2] = 27; // dtd offset
		ext[127] = ext[..127].iter().fold(0u8, |a, b| a.wrapping_sub(*b));

		let caps = EdidCapabilities::parse(&edid);
		assert_eq!(caps.max_bpc, Some(10));
		assert_eq!(caps.native_gamma_centi, Some(220));
		assert!(caps.native_primaries.is_some());
		assert!(caps.selectable_rgb_quant_range);
		assert!(caps.supports_bt2020_rgb);
		assert!(caps.supports_dci_p3);
		assert!(caps.supports_pq);
		assert!(caps.supports_hlg);
		assert_eq!(caps.max_tmds_clock_mhz, 300);
		assert!(
			caps.static_hdr_max_nits
				.is_some_and(|n| (990..=1010).contains(&n))
		);
		assert_eq!(caps.static_hdr_max_fall_nits, Some(400));
		assert!(caps.static_hdr_min_nits_milli.is_some());
	}

	#[test]
	fn test_link_edid_parses_monitor_identity_and_displayid() {
		let mut edid = vec![0u8; 256];
		edid[0..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
		// PNP ID "CRT" = (3 << 10) | (18 << 5) | 20 = 0x0e54.
		edid[8..10].copy_from_slice(&0x0e54u16.to_be_bytes());
		edid[10..12].copy_from_slice(&0x1234u16.to_le_bytes());
		edid[18] = 1;
		edid[19] = 4;
		// Descriptor 0: monitor name (0xFC) = "HDMI"
		edid[57] = 0xfc;
		edid[59..64].copy_from_slice(b"HDMI\n");
		// Descriptor 1: serial string (0xFF) = "SN42"
		edid[75] = 0xff;
		edid[77..82].copy_from_slice(b"SN42\n");
		edid[126] = 1;
		edid[127] = edid[..127].iter().fold(0u8, |a, b| a.wrapping_sub(*b));

		// DisplayID 2.0 extension block (tag 0x70) with a 0x26 peak-luminance block.
		let ext = &mut edid[128..256];
		ext[0] = 0x70; // DisplayID extension tag
		ext[1] = 0x20; // version 2.0
		ext[2] = 5; // section data length
		ext[3] = 0x00; // product type
		ext[4] = 0x00; // ext count
		ext[5] = 0x26; // data block tag
		ext[6] = 0x00; // revision
		ext[7] = 2; // payload length
		ext[8..10].copy_from_slice(&1200u16.to_le_bytes()); // 1200 nits
		ext[10] = ext[1..10].iter().fold(0u8, |a, b| a.wrapping_sub(*b)); // section checksum
		ext[127] = ext[..127].iter().fold(0u8, |a, b| a.wrapping_sub(*b)); // block checksum

		let caps = EdidCapabilities::parse(&edid);
		let id = caps.identity.as_ref();
		assert_eq!(id.map(|i| i.manufacturer.as_str()), Some("CRT"));
		assert_eq!(id.map(|i| i.product_code), Some(0x1234));
		assert_eq!(id.and_then(|i| i.model_name.as_deref()), Some("HDMI"));
		assert_eq!(id.and_then(|i| i.serial_number.as_deref()), Some("SN42"));
		assert!(caps.displayid_present);
		assert_eq!(caps.displayid_max_nits, Some(1200));
	}
}

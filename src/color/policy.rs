//! Per-monitor color configuration persistence, opt-in Auto-HDR hysteresis
//! state machine, and runtime telemetry snapshots.

use super::{
	link::{FallbackReason, HdrOutputMetadata, LinkPlan, WireBpc},
	state::{ColorMode, Luminance, OutputColorState, ToneMapMode},
	transform::DitherMode,
};
use serde::{Deserialize, Serialize};
use std::{
	collections::BTreeMap,
	fs,
	io::{self, Write},
	path::{Path, PathBuf},
	sync::atomic::{AtomicU64, Ordering},
	time::{Duration, Instant},
};

/// Persistent color configuration for a single connector identity.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MonitorColorConfig {
	pub connector: String,
	#[serde(default)]
	pub mode: ColorMode,
	#[serde(default = "default_sdr_white")]
	pub sdr_white_in_hdr_nits: f32,
	/// Optional explicit peak luminance override in nits. `None` uses EDID
	/// (`static_hdr_max_nits` -> `displayid_max_nits` -> `1000.0`).
	#[serde(default)]
	pub peak_luminance_nits: Option<f32>,
	#[serde(default)]
	pub tone_map: ToneMapMode,
	#[serde(default = "default_night_light")]
	pub night_light_kelvin: u32,
	#[serde(default)]
	pub auto_hdr: AutoHdrConfig,
	/// When true, temporarily render with EDID defaults for A/B comparison
	/// without discarding saved overrides.
	#[serde(default)]
	pub use_edid_defaults: bool,
}

fn default_sdr_white() -> f32 {
	Luminance::PQ_REF_NITS
}

fn default_night_light() -> u32 {
	6500
}

impl MonitorColorConfig {
	pub fn sdr_default(connector: String) -> Self {
		Self {
			connector,
			mode: ColorMode::SdrNative,
			sdr_white_in_hdr_nits: Luminance::PQ_REF_NITS,
			peak_luminance_nits: None,
			tone_map: ToneMapMode::Bt2390,
			night_light_kelvin: 6500,
			auto_hdr: AutoHdrConfig::default(),
			use_edid_defaults: false,
		}
	}

	/// Clamps out-of-range user inputs and returns warning strings for any
	/// adjusted field so invalid config is never silently ignored.
	pub fn validate_and_clamp(&mut self) -> Vec<String> {
		let mut warnings = Vec::new();
		if !self.sdr_white_in_hdr_nits.is_finite()
			|| !(80.0..=500.0).contains(&self.sdr_white_in_hdr_nits)
		{
			warnings.push(format!(
				"clamped sdr_white_in_hdr_nits from {} to [80, 500]",
				self.sdr_white_in_hdr_nits
			));
			self.sdr_white_in_hdr_nits = self.sdr_white_in_hdr_nits.clamp(80.0, 500.0);
			if !self.sdr_white_in_hdr_nits.is_finite() {
				self.sdr_white_in_hdr_nits = Luminance::PQ_REF_NITS;
			}
		}
		if let Some(peak) = &mut self.peak_luminance_nits
			&& (!peak.is_finite() || !(80.0..=10000.0).contains(peak))
		{
			warnings.push(format!(
				"clamped peak_luminance_nits from {peak} to [80, 10000]"
			));
			*peak = peak.clamp(80.0, 10000.0);
			if !peak.is_finite() {
				*peak = 1000.0;
			}
		}
		if !(1900..=12000).contains(&self.night_light_kelvin) {
			warnings.push(format!(
				"clamped night_light_kelvin from {} to [1900, 12000]",
				self.night_light_kelvin
			));
			self.night_light_kelvin = self.night_light_kelvin.clamp(1900, 12000);
		}
		warnings
	}

	pub fn to_output_state_with_edid(
		&self,
		edid: &super::link::EdidCapabilities,
	) -> OutputColorState {
		let edid_peak = edid
			.static_hdr_max_nits
			.or(edid.displayid_max_nits)
			.unwrap_or(1000) as f32;
		if self.use_edid_defaults {
			let mut state = match self.mode {
				ColorMode::Bt2100Pq => {
					OutputColorState::bt2100_pq(Luminance::PQ_REF_NITS, edid_peak)
				}
				ColorMode::Bt2100Hlg => {
					OutputColorState::bt2100_hlg(Luminance::PQ_REF_NITS, edid_peak)
				}
				ColorMode::Default | ColorMode::SdrNative | ColorMode::Custom => {
					OutputColorState::sdr_default()
				}
			};
			state.peak_luminance_override = None;
			return state;
		}
		let effective_peak = self.peak_luminance_nits.unwrap_or(edid_peak);
		let mut state = match self.mode {
			ColorMode::Bt2100Pq => {
				OutputColorState::bt2100_pq(self.sdr_white_in_hdr_nits, effective_peak)
			}
			ColorMode::Bt2100Hlg => {
				OutputColorState::bt2100_hlg(self.sdr_white_in_hdr_nits, effective_peak)
			}
			ColorMode::Default | ColorMode::SdrNative | ColorMode::Custom => {
				OutputColorState::sdr_default()
			}
		};
		state.peak_luminance_override = self.peak_luminance_nits.map(super::state::OrderedF32::new);
		state.tone_map = self.tone_map;
		state.night_light_kelvin = self.night_light_kelvin;
		state
	}
}

/// Persisted store of per-connector color configs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ColorConfigStore {
	pub monitors: BTreeMap<String, MonitorColorConfig>,
}

impl ColorConfigStore {
	pub fn default_path() -> PathBuf {
		let base = std::env::var_os("XDG_CONFIG_HOME")
			.map(PathBuf::from)
			.or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
			.unwrap_or_else(|| PathBuf::from("/tmp"));
		base.join("rcomp/color.json")
	}

	pub fn load(path: &Path) -> io::Result<Self> {
		let bytes = match fs::read(path) {
			Ok(b) => b,
			Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
			Err(e) => return Err(e),
		};
		serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
	}

	pub fn save(&self, path: &Path) -> io::Result<()> {
		static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
		let parent = path.parent().unwrap_or_else(|| Path::new("."));
		fs::create_dir_all(parent)?;
		let bytes = serde_json::to_vec_pretty(self)
			.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
		let (pending, mut file) = loop {
			let id = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
			let pending = parent.join(format!(".rcomp-color-{}-{id}.tmp", std::process::id()));
			match fs::File::create_new(&pending) {
				Ok(file) => break (pending, file),
				Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
				Err(error) => return Err(error),
			}
		};
		let result = file
			.write_all(&bytes)
			.and_then(|()| file.sync_all())
			.and_then(|()| fs::rename(&pending, path));
		if result.is_err() {
			let _ = fs::remove_file(&pending);
		}
		result
	}
}

/// Explicit per-output Auto-HDR opt-in configuration (disabled by default).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoHdrConfig {
	pub enabled: bool,
	pub enter_debounce_ms: u64,
	pub exit_grace_ms: u64,
}

impl Default for AutoHdrConfig {
	fn default() -> Self {
		Self {
			enabled: false,
			enter_debounce_ms: 500,
			exit_grace_ms: 1500,
		}
	}
}

/// Action emitted by [`AutoHdrState::update`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoHdrEvent {
	None,
	EnterHdr,
	ExitToSdr,
}

/// Debounced hysteresis state machine for opt-in Auto-HDR.
///
/// Never toggles output metadata per window or focus event. Only qualifying
/// fullscreen HDR content triggers a switch after `enter_debounce_ms`, and
/// reverts after `exit_grace_ms`.
#[derive(Clone, Debug)]
pub struct AutoHdrState {
	pub config: AutoHdrConfig,
	hdr_active: bool,
	pending_enter_since: Option<Instant>,
	pending_exit_since: Option<Instant>,
}

impl AutoHdrState {
	pub fn new(config: AutoHdrConfig) -> Self {
		Self {
			config,
			hdr_active: false,
			pending_enter_since: None,
			pending_exit_since: None,
		}
	}

	#[cfg(test)]
	pub const fn is_hdr_active(&self) -> bool {
		self.hdr_active
	}

	pub fn update(&mut self, qualifying_fullscreen_hdr: bool, now: Instant) -> AutoHdrEvent {
		if !self.config.enabled {
			self.pending_enter_since = None;
			self.pending_exit_since = None;
			return AutoHdrEvent::None;
		}
		if qualifying_fullscreen_hdr {
			self.pending_exit_since = None;
			if self.hdr_active {
				return AutoHdrEvent::None;
			}
			let since = *self.pending_enter_since.get_or_insert(now);
			if now.duration_since(since) >= Duration::from_millis(self.config.enter_debounce_ms) {
				self.hdr_active = true;
				self.pending_enter_since = None;
				return AutoHdrEvent::EnterHdr;
			}
		} else {
			self.pending_enter_since = None;
			if !self.hdr_active {
				return AutoHdrEvent::None;
			}
			let since = *self.pending_exit_since.get_or_insert(now);
			if now.duration_since(since) >= Duration::from_millis(self.config.exit_grace_ms) {
				self.hdr_active = false;
				self.pending_exit_since = None;
				return AutoHdrEvent::ExitToSdr;
			}
		}
		AutoHdrEvent::None
	}
}

/// Runtime telemetry snapshot exported over IPC/debug interfaces.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColorTelemetry {
	pub mode: ColorMode,
	pub effective_wire_bpc: WireBpc,
	pub buffer_bpc: u8,
	pub dither_mode: DitherMode,
	pub luminance_factor: f32,
	pub use_edid_defaults: bool,
	pub sdr_white_in_hdr_nits: f32,
	pub peak_luminance_nits: Option<f32>,
	pub tone_map: ToneMapMode,
	pub night_light_kelvin: u32,
	pub auto_hdr: AutoHdrConfig,
	pub hdr_metadata: Option<HdrOutputMetadata>,
	pub fallback_reason: Option<FallbackReason>,
	pub edid: super::link::EdidCapabilities,
	pub cache_hits: u64,
	pub cache_misses: u64,
	pub metadata_changes: u64,
	pub atomic_commits: u64,
	pub rollbacks: u64,
}

impl ColorTelemetry {
	#[expect(clippy::too_many_arguments, reason = "flat telemetry snapshot builder")]
	pub fn from_state(
		plan: &LinkPlan,
		requested: &MonitorColorConfig,
		luminance_factor: f32,
		edid: &super::link::EdidCapabilities,
		cache_hits: u64,
		cache_misses: u64,
		metadata_changes: u64,
		atomic_commits: u64,
		rollbacks: u64,
	) -> Self {
		Self {
			mode: plan.effective_mode,
			effective_wire_bpc: plan.wire_bpc,
			buffer_bpc: plan.buffer_bpc,
			dither_mode: plan.dither_mode,
			luminance_factor,
			use_edid_defaults: requested.use_edid_defaults,
			sdr_white_in_hdr_nits: requested.sdr_white_in_hdr_nits,
			peak_luminance_nits: requested.peak_luminance_nits,
			tone_map: requested.tone_map,
			night_light_kelvin: requested.night_light_kelvin,
			auto_hdr: requested.auto_hdr,
			hdr_metadata: plan.hdr_metadata,
			fallback_reason: plan.fallback_reason,
			edid: edid.clone(),
			cache_hits,
			cache_misses,
			metadata_changes,
			atomic_commits,
			rollbacks,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_policy_auto_hdr_disabled_never_switches() {
		let mut state = AutoHdrState::new(AutoHdrConfig::default());
		let t0 = Instant::now();
		assert_eq!(state.update(true, t0), AutoHdrEvent::None);
		assert_eq!(
			state.update(true, t0 + Duration::from_secs(10)),
			AutoHdrEvent::None
		);
		assert!(!state.is_hdr_active());
	}

	#[test]
	fn test_policy_auto_hdr_hysteresis_single_enter_and_revert() {
		let mut state = AutoHdrState::new(AutoHdrConfig {
			enabled: true,
			enter_debounce_ms: 500,
			exit_grace_ms: 1500,
		});
		let t0 = Instant::now();
		// Brief fullscreen HDR flicker shorter than debounce causes no switch.
		assert_eq!(state.update(true, t0), AutoHdrEvent::None);
		assert_eq!(
			state.update(false, t0 + Duration::from_millis(200)),
			AutoHdrEvent::None
		);
		// Sustained fullscreen HDR enters exactly once.
		assert_eq!(
			state.update(true, t0 + Duration::from_millis(300)),
			AutoHdrEvent::None
		);
		assert_eq!(
			state.update(true, t0 + Duration::from_millis(850)),
			AutoHdrEvent::EnterHdr
		);
		assert_eq!(
			state.update(true, t0 + Duration::from_millis(2000)),
			AutoHdrEvent::None
		);
		// Leaving fullscreen waits for grace period before reverting once.
		assert_eq!(
			state.update(false, t0 + Duration::from_millis(2100)),
			AutoHdrEvent::None
		);
		assert_eq!(
			state.update(false, t0 + Duration::from_millis(3000)),
			AutoHdrEvent::None
		);
		assert_eq!(
			state.update(false, t0 + Duration::from_millis(3650)),
			AutoHdrEvent::ExitToSdr
		);
		assert!(!state.is_hdr_active());
	}

	#[test]
	fn test_policy_config_validation_clamps_invalid_values() {
		let mut cfg = MonitorColorConfig {
			connector: "HDMI-A-1".into(),
			mode: ColorMode::Bt2100Pq,
			sdr_white_in_hdr_nits: 9999.0,
			peak_luminance_nits: Some(10.0),
			tone_map: ToneMapMode::Bt2390,
			night_light_kelvin: 500,
			auto_hdr: AutoHdrConfig::default(),
			use_edid_defaults: false,
		};
		let warnings = cfg.validate_and_clamp();
		assert_eq!(warnings.len(), 3);
		assert_eq!(cfg.sdr_white_in_hdr_nits, 500.0);
		assert_eq!(cfg.peak_luminance_nits, Some(80.0));
		assert_eq!(cfg.night_light_kelvin, 1900);
	}

	#[test]
	fn test_policy_peak_override_precedence_and_edid_compare_toggle() {
		let edid = super::super::link::EdidCapabilities {
			supports_bt2020_rgb: true,
			supports_pq: true,
			static_hdr_max_nits: Some(1000),
			..Default::default()
		};
		let mut cfg = MonitorColorConfig {
			connector: "HDMI-A-1".into(),
			mode: ColorMode::Bt2100Pq,
			sdr_white_in_hdr_nits: 260.0,
			peak_luminance_nits: None,
			tone_map: ToneMapMode::Reinhard,
			night_light_kelvin: 4500,
			auto_hdr: AutoHdrConfig::default(),
			use_edid_defaults: false,
		};
		// None uses EDID peak (1000 nits).
		let from_edid = cfg.to_output_state_with_edid(&edid);
		assert_eq!(from_edid.peak_luminance_nits.get(), 1000.0);
		assert_eq!(
			HdrOutputMetadata::from_output(&from_edid, &edid)
				.map(|m| m.max_display_mastering_luminance),
			Some(1000)
		);

		// Explicit Some(400) overrides EDID everywhere.
		cfg.peak_luminance_nits = Some(400.0);
		let overridden = cfg.to_output_state_with_edid(&edid);
		assert_eq!(overridden.peak_luminance_nits.get(), 400.0);
		assert_eq!(
			HdrOutputMetadata::from_output(&overridden, &edid)
				.map(|m| m.max_display_mastering_luminance),
			Some(400)
		);

		// Compare toggle temporarily restores EDID defaults without losing saved overrides.
		cfg.use_edid_defaults = true;
		let compared = cfg.to_output_state_with_edid(&edid);
		assert_eq!(compared.peak_luminance_nits.get(), 1000.0);
		assert_eq!(compared.sdr_white_in_hdr_nits.get(), Luminance::PQ_REF_NITS);
		assert_eq!(compared.night_light_kelvin, 6500);
		assert_eq!(cfg.peak_luminance_nits, Some(400.0));
	}

	#[test]
	fn test_policy_config_store_round_trip() -> io::Result<()> {
		let path =
			std::env::temp_dir().join(format!("rcomp-color-test-{}.json", std::process::id()));
		let mut store = ColorConfigStore::default();
		store.monitors.insert(
			"eDP-1".into(),
			MonitorColorConfig::sdr_default("eDP-1".into()),
		);
		store.save(&path)?;
		let loaded = ColorConfigStore::load(&path)?;
		assert_eq!(
			loaded.monitors.get("eDP-1").map(|c| c.mode),
			Some(ColorMode::SdrNative)
		);
		let _ = fs::remove_file(&path);
		fs::create_dir(&path)?;
		assert!(store.save(&path).is_err());
		fs::remove_dir(path)?;
		Ok(())
	}
}

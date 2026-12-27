//! Color-management architecture for rcomp.
//!
//! Organizes image color into four explicit, immutable or transactional states:
//! - Source color state per surface/layer ([`state::SourceColorState`]).
//! - Output-owned blending color state ([`state::BlendColorState`]).
//! - Persistent per-connector output color state ([`state::OutputColorState`]).
//! - Physical link capability plan and atomic KMS state ([`link::LinkPlan`]).

pub mod capture;
pub mod icc;
pub mod link;
pub mod lut;
pub mod math;
pub mod policy;
pub mod protocol;
pub mod state;
pub mod transform;

pub use link::{
	DirectScanoutDecision, DpcdCapabilities, EdidCapabilities, KmsColorState, KmsPlaneCaps,
	KmsTransaction, LinkPlan, LinkPlanner, LinkRequest, WireBpc, WireEncoding,
	validate_direct_scanout,
};
pub use policy::{
	AutoHdrConfig, AutoHdrState, ColorConfigStore, ColorTelemetry, MonitorColorConfig,
};
pub use state::{BlendColorState, ColorMode, OutputColorState, SourceColorState, ToneMapMode};
pub use transform::{DitherMode, TransformCache, TransformFlags};

/// Per-output color state owned by each `outputs::Scene`.
pub struct SceneColor {
	pub output: OutputColorState,
	pub blend: BlendColorState,
	pub edid: EdidCapabilities,
	pub plane_caps: KmsPlaneCaps,
	pub plan: LinkPlan,
	pub auto_hdr: AutoHdrState,
	pub cache: TransformCache,
	pub tx: KmsTransaction,
	pub requested: MonitorColorConfig,
	pub needs_apply: bool,
}

impl SceneColor {
	pub fn new(connector: String) -> Self {
		let output = OutputColorState::sdr_default();
		let blend = output.blend_state();
		let edid = EdidCapabilities::default();
		let plane_caps = KmsPlaneCaps::default();
		let plan = LinkPlan {
			wire_bpc: WireBpc::Bpc8,
			buffer_bpc: 8,
			effective_mode: output.mode,
			colorspace: link::ConnectorColorspace::Default,
			hdr_metadata: None,
			dither_mode: DitherMode::None,
			fallback_reason: None,
		};
		let requested = MonitorColorConfig::sdr_default(connector.clone());
		let tx = KmsTransaction::new(KmsColorState::safe_sdr(connector, 0x3432_5258));
		Self {
			output,
			blend,
			edid,
			plane_caps,
			plan,
			auto_hdr: AutoHdrState::new(AutoHdrConfig::default()),
			cache: TransformCache::new(),
			tx,
			requested,
			needs_apply: false,
		}
	}

	/// Builds a persistable `MonitorColorConfig` snapshot from the requested
	/// settings, keeping saved overrides while EDID comparison mode is active.
	pub fn to_config(&self, connector: String) -> MonitorColorConfig {
		let mut config = self.requested.clone();
		config.connector = connector;
		config
	}

	/// Applies validated requested settings to the active output state.
	pub fn apply_config(&mut self, config: MonitorColorConfig) {
		self.output = config.to_output_state_with_edid(&self.edid);
		self.blend = self.output.blend_state();
		self.auto_hdr = AutoHdrState::new(config.auto_hdr);
		self.requested = config;
	}

	/// Recomputes blend state and link plan for the current monitor mode.
	pub fn replan(
		&mut self,
		pixel_clock_mhz: f64,
		encoding: WireEncoding,
		requested_bpc: WireBpc,
		internal_buffer_bpc: u8,
	) {
		self.blend = self.output.blend_state();
		let planner = LinkPlanner::new(
			self.edid.clone(),
			DpcdCapabilities::default(),
			self.plane_caps,
		);
		self.plan = planner.plan(&LinkRequest {
			pixel_clock_mhz,
			encoding,
			requested_bpc,
			output: self.output,
			internal_buffer_bpc,
		});
	}

	pub fn capture_info(&self) -> capture::CaptureColorInfo {
		capture::CaptureColorInfo::from_output(&self.output, &self.edid)
	}

	pub fn telemetry(&self) -> ColorTelemetry {
		let luminance_factor =
			math::luminance_scale_factor(state::Luminance::sdr_default(), self.output.luminance());
		ColorTelemetry::from_state(
			&self.plan,
			&self.requested,
			luminance_factor,
			&self.edid,
			self.cache.hits,
			self.cache.misses,
			self.tx.metadata_change_count,
			self.tx.commit_count,
			self.tx.rollback_count,
		)
	}

	/// Evaluates opt-in Auto-HDR hysteresis for the current output.
	/// Returns `true` only when an output color-mode transition occurs.
	pub fn tick_auto_hdr(
		&mut self,
		qualifying_fullscreen_hdr: bool,
		now: std::time::Instant,
	) -> bool {
		match self.auto_hdr.update(qualifying_fullscreen_hdr, now) {
			policy::AutoHdrEvent::None => false,
			policy::AutoHdrEvent::EnterHdr => {
				self.output = OutputColorState::bt2100_pq(
					state::Luminance::PQ_REF_NITS,
					self.edid.static_hdr_max_nits.unwrap_or(1000) as f32,
				);
				self.blend = self.output.blend_state();
				true
			}
			policy::AutoHdrEvent::ExitToSdr => {
				self.output = OutputColorState::sdr_default();
				self.blend = self.output.blend_state();
				true
			}
		}
	}

	/// Applies the current link plan through `KmsTransaction` using `backend`.
	pub fn commit_kms_state(
		&mut self,
		connector: String,
		buffer_format_fourcc: u32,
		backend: &mut dyn link::KmsBackend,
	) -> Result<link::CommitOutcome, link::LinkError> {
		let desired = KmsColorState::from_plan(connector, &self.plan, buffer_format_fourcc);
		self.tx.apply(backend, desired)
	}
}

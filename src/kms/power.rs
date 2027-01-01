//! Atomic KMS CRTC power control. Retain mode, connector link, and locked scanout
//! across sleep by toggling CRTC `ACTIVE`.
use super::{Card, DisplayHead};
use std::time::Duration;

pub(super) fn delay() -> crate::Result<Duration> {
	match std::env::var("RCOMP_DPMS_MS") {
		Ok(s) => Ok(Duration::from_millis(u64::from(s.parse::<u32>()?))),
		Err(std::env::VarError::NotPresent) => Ok(Duration::from_secs(600)),
		Err(e) => Err(e.into()),
	}
}

impl DisplayHead {
	pub(super) fn set_sleep(&mut self, card: &Card, sleep: bool) -> crate::Result<()> {
		self.atomic.set_active(card, !sleep)?;
		self.asleep = sleep;
		eprintln!(
			"KMS power {} {}",
			self.output.name,
			if sleep { "off" } else { "on" }
		);
		Ok(())
	}
}

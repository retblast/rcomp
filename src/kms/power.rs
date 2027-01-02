//! Atomic KMS CRTC power control. Retain mode, connector link, and locked scanout
//! across sleep by toggling CRTC `ACTIVE`.
use super::{DisplayHead, thread::CommitHandle};
use std::time::Duration;

pub(super) fn delay() -> crate::Result<Duration> {
	match std::env::var("RCOMP_DPMS_MS") {
		Ok(s) => Ok(Duration::from_millis(u64::from(s.parse::<u32>()?))),
		Err(std::env::VarError::NotPresent) => Ok(Duration::from_secs(600)),
		Err(e) => Err(e.into()),
	}
}

impl DisplayHead {
	pub(super) fn set_sleep(&mut self, commit: &CommitHandle, sleep: bool) -> crate::Result<()> {
		commit.set_power(self.output.crtc, !sleep)?;
		self.asleep = sleep;
		eprintln!(
			"KMS power {} {}",
			self.output.name,
			if sleep { "off" } else { "on" }
		);
		Ok(())
	}
}

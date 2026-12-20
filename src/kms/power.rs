//! Legacy KMS connector power control. Retain the locked scanout across sleep.
use super::{Card, DisplayHead};
use drm::control::Device;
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
		let connector = self.output.connector;
		let props = card.get_properties(connector)?;
		for (&key, _) in props.iter() {
			if card.get_property(key)?.name().to_bytes() != b"DPMS" {
				continue;
			}
			// DRM_MODE_DPMS_OFF and DRM_MODE_DPMS_ON.
			let value = if sleep { 3 } else { 0 };
			card.set_property(connector, key, value)?;
			self.asleep = sleep;
			eprintln!(
				"KMS DPMS {} {}",
				self.output.name,
				if sleep { "off" } else { "on" }
			);
			return Ok(());
		}
		Err("missing connector DPMS property".into())
	}
}

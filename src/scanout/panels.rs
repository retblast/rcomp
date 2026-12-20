//! Keep unchanged panel textures on the output device across application frames.
use super::blit::Scaler;
use crate::{layers::Panel, outputs::Scene};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Cache {
	entries: HashMap<WlSurface, Entry>,
	bytes: usize,
}
struct Entry {
	revision: u64,
	bytes: usize,
	group: wgpu::BindGroup,
}
impl Cache {
	pub(super) fn prune(&mut self, scene: &Scene) {
		self.entries.retain(|surface, entry| {
			let keep = scene.panels.iter().any(|p| {
				p.surface() == surface && p.frame.is_some() && p.revision == entry.revision
			});
			if !keep {
				self.bytes -= entry.bytes;
			}
			keep
		});
	}
	pub(super) fn texture(
		&mut self,
		panel: &Panel,
		scaler: &mut Scaler,
		device: &wgpu::Device,
		queue: &wgpu::Queue,
		stats: bool,
	) -> Option<wgpu::BindGroup> {
		let frame = panel.frame.as_ref()?;
		let bytes = frame.2.len();
		if let Some(entry) = self.entries.get(panel.surface()) {
			if stats {
				eprintln!("KMS panel upload_bytes=0 reused_bytes={bytes}");
			}
			return Some(entry.group.clone());
		}
		scaler.upload(device, queue, frame);
		let group = scaler.take_group()?;
		if stats {
			eprintln!("KMS panel upload_bytes={bytes} reused_bytes=0");
		}
		if self.entries.len() < 64 && self.bytes + bytes <= 64 * 1024 * 1024 {
			self.entries.insert(
				panel.surface().clone(),
				Entry {
					revision: panel.revision,
					bytes,
					group: group.clone(),
				},
			);
			self.bytes += bytes;
		}
		Some(group)
	}
}

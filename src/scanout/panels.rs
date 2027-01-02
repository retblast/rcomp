//! Keep unchanged panel, popup, and subsurface textures across application frames.
use super::blit::Scaler;
use crate::{
	layers::{Subsurface, WindowChildren},
	outputs::Scene,
};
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
/// A staged surface that the cache can upload. A popup has its own texture
/// because it can extend outside the panel rectangle.
pub(super) struct Source<'a> {
	pub surface: &'a WlSurface,
	pub frame: &'a (u32, u32, Vec<u8>),
	pub revision: u64,
}
impl Cache {
	pub(super) fn prune(&mut self, scene: &Scene, children: &WindowChildren) {
		self.entries.retain(|surface, entry| {
			let matches_child = |sub: &Subsurface| {
				&sub.surface == surface
					&& (sub.frame.is_some() || sub.direct.is_some())
					&& sub.revision == entry.revision
			};
			let keep = scene.panels.iter().any(|p| {
				(p.surface() == surface && p.has_content() && p.revision == entry.revision)
					|| p.subsurfaces.iter().any(matches_child)
					|| p.popups.iter().any(|f| {
						f.surface == *surface && f.frame.is_some() && f.revision == entry.revision
					})
			}) || scene.popups.iter().any(|f| {
				f.surface == *surface && f.frame.is_some() && f.revision == entry.revision
			}) || scene.x11_overlays.iter().any(|o| {
				o.surface == *surface && o.frame.is_some() && o.revision == entry.revision
			}) || children
				.iter()
				.any(|(root, subs)| subs.iter().any(matches_child) && scene.contains(root));
			if !keep {
				self.bytes -= entry.bytes;
			}
			keep
		});
	}
	pub(super) fn texture(
		&mut self,
		source: Source<'_>,
		scaler: &mut Scaler,
		device: &wgpu::Device,
		queue: &wgpu::Queue,
		stats: bool,
	) -> Option<wgpu::BindGroup> {
		let bytes = source.frame.2.len();
		if let Some(entry) = self.entries.get(source.surface) {
			if stats {
				eprintln!("KMS panel upload_bytes=0 reused_bytes={bytes}");
			}
			return Some(entry.group.clone());
		}
		scaler.upload(device, queue, source.frame);
		let group = scaler.take_group()?;
		if stats {
			eprintln!("KMS panel upload_bytes={bytes} reused_bytes=0");
		}
		if self.entries.len() < 64 && self.bytes + bytes <= 64 * 1024 * 1024 {
			self.entries.insert(
				source.surface.clone(),
				Entry {
					revision: source.revision,
					bytes,
					group: group.clone(),
				},
			);
			self.bytes += bytes;
		}
		Some(group)
	}
}

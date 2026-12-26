//! `zwlr_output_manager_v1` server implementation advertising active outputs
//! and supporting runtime position and scale reconfiguration.
use crate::{scale::Scale, server::App};
use smithay::reexports::wayland_server::{
	Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
	protocol::wl_output::Transform as WlTransform,
};
use std::sync::{Arc, Mutex};
use wayland_protocols_wlr::output_management::v1::server::{
	zwlr_output_configuration_head_v1::{
		Request as ConfigHeadRequest, ZwlrOutputConfigurationHeadV1,
	},
	zwlr_output_configuration_v1::{Request as ConfigRequest, ZwlrOutputConfigurationV1},
	zwlr_output_head_v1::ZwlrOutputHeadV1,
	zwlr_output_manager_v1::{Request as ManagerRequest, ZwlrOutputManagerV1},
	zwlr_output_mode_v1::ZwlrOutputModeV1,
};

#[derive(Default)]
pub struct OutputManagementState {
	serial: u32,
}

#[derive(Clone)]
pub struct HeadData {
	name: String,
}

#[derive(Clone)]
pub struct ModeData {
	size: (i32, i32),
	refresh: i32,
}

#[derive(Default)]
pub struct ConfigInner {
	heads: Vec<PendingHead>,
	unsupported: bool,
}

struct PendingHead {
	name: String,
	position: Option<(i32, i32)>,
	scale_120: Option<u32>,
	mode: Option<(i32, i32, i32)>,
}

#[derive(Clone, Default)]
pub struct ConfigData(Arc<Mutex<ConfigInner>>);

#[derive(Clone)]
pub struct ConfigHeadData {
	name: String,
	config: ConfigData,
}

fn scale_to_120(scale: f64) -> Option<u32> {
	if !scale.is_finite() || scale <= 0.0 {
		return None;
	}
	Some((scale * 120.0).round().clamp(120.0, 480.0) as u32)
}

fn validate_config(state: &App, config: &ConfigInner) -> bool {
	if config.unsupported {
		return false;
	}
	for pending in &config.heads {
		let Some(scene) = state
			.scenes
			.iter()
			.find(|s| s.output.name() == pending.name)
		else {
			return false;
		};
		if let Some((w, h, refresh)) = pending.mode {
			let Some(current) = scene.output.current_mode() else {
				return false;
			};
			if current.size.w != w || current.size.h != h || current.refresh != refresh {
				return false;
			}
		}
	}
	true
}

impl OutputManagementState {
	pub fn new(dh: &DisplayHandle, standalone: bool) -> Self {
		if standalone {
			dh.create_global::<App, ZwlrOutputManagerV1, ()>(4, ());
		}
		Self { serial: 1 }
	}

	fn next_serial(&mut self) -> u32 {
		let current = self.serial;
		self.serial = self.serial.wrapping_add(1).max(1);
		current
	}
}

impl GlobalDispatch<ZwlrOutputManagerV1, ()> for App {
	fn bind(
		state: &mut Self,
		dh: &DisplayHandle,
		client: &Client,
		resource: New<ZwlrOutputManagerV1>,
		_global_data: &(),
		data_init: &mut DataInit<'_, Self>,
	) {
		let manager = data_init.init(resource, ());
		let version = manager.version();
		for scene in &state.scenes {
			let name = scene.output.name();
			let Ok(head) = client.create_resource::<ZwlrOutputHeadV1, _, App>(
				dh,
				version,
				HeadData { name: name.clone() },
			) else {
				continue;
			};
			manager.head(&head);
			head.name(name.clone());
			head.description(format!("rcomp - {name}"));
			let location = scene.output.current_location();
			head.enabled(1);
			head.position(location.x, location.y);
			head.transform(WlTransform::Normal);
			head.scale(scene.scale.factor());
			if let Some(current_mode) = scene.output.current_mode()
				&& let Ok(mode) = client.create_resource::<ZwlrOutputModeV1, _, App>(
					dh,
					version,
					ModeData {
						size: (current_mode.size.w, current_mode.size.h),
						refresh: current_mode.refresh,
					},
				) {
				head.mode(&mode);
				mode.size(current_mode.size.w, current_mode.size.h);
				mode.refresh(current_mode.refresh);
				mode.preferred();
				head.current_mode(&mode);
			}
		}
		let serial = state.output_management.next_serial();
		manager.done(serial);
	}
}

impl Dispatch<ZwlrOutputManagerV1, ()> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		resource: &ZwlrOutputManagerV1,
		request: ManagerRequest,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			ManagerRequest::CreateConfiguration { id, .. } => {
				data_init.init(id, ConfigData::default());
			}
			ManagerRequest::Stop => {
				resource.finished();
			}
			_ => {}
		}
	}
}

impl Dispatch<ZwlrOutputConfigurationV1, ConfigData> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		resource: &ZwlrOutputConfigurationV1,
		request: ConfigRequest,
		data: &ConfigData,
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			ConfigRequest::EnableHead { id, head } => {
				let name = head
					.data::<HeadData>()
					.map(|h| h.name.clone())
					.unwrap_or_default();
				if let Ok(mut inner) = data.0.lock() {
					inner.heads.push(PendingHead {
						name: name.clone(),
						position: None,
						scale_120: None,
						mode: None,
					});
				}
				data_init.init(
					id,
					ConfigHeadData {
						name,
						config: data.clone(),
					},
				);
			}
			ConfigRequest::DisableHead { .. } => {
				if let Ok(mut inner) = data.0.lock() {
					inner.unsupported = true;
				}
			}
			ConfigRequest::Test => {
				let ok = data
					.0
					.lock()
					.map(|inner| validate_config(state, &inner))
					.unwrap_or(false);
				if ok {
					resource.succeeded();
				} else {
					resource.failed();
				}
			}
			ConfigRequest::Apply => {
				let snapshot = data
					.0
					.lock()
					.ok()
					.filter(|inner| validate_config(state, inner))
					.map(|inner| {
						inner
							.heads
							.iter()
							.map(|h| (h.name.clone(), h.position, h.scale_120))
							.collect::<Vec<_>>()
					});
				let Some(updates) = snapshot else {
					resource.failed();
					return;
				};
				let mut changed = false;
				for (name, pos, scale_120) in updates {
					let Some(scene) = state.scenes.iter_mut().find(|s| s.output.name() == name)
					else {
						continue;
					};
					if let Some((x, y)) = pos {
						scene
							.output
							.change_current_state(None, None, None, Some((x, y).into()));
						changed = true;
					}
					if let Some(units) = scale_120 {
						scene.scale = Scale(units);
						scene.invalidate();
						changed = true;
					}
				}
				if changed {
					state.configure_windows();
					for scene in &mut state.scenes {
						scene.arrange_panels();
					}
					state.refresh_pointer();
				}
				resource.succeeded();
			}
			ConfigRequest::Destroy => {}
			_ => {}
		}
	}
}

impl Dispatch<ZwlrOutputConfigurationHeadV1, ConfigHeadData> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &ZwlrOutputConfigurationHeadV1,
		request: ConfigHeadRequest,
		data: &ConfigHeadData,
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		let Ok(mut inner) = data.config.0.lock() else {
			return;
		};
		match request {
			ConfigHeadRequest::SetPosition { x, y } => {
				if let Some(head) = inner.heads.iter_mut().find(|h| h.name == data.name) {
					head.position = Some((x, y));
				}
			}
			ConfigHeadRequest::SetScale { scale } => {
				if let Some(units) = scale_to_120(scale) {
					if let Some(head) = inner.heads.iter_mut().find(|h| h.name == data.name) {
						head.scale_120 = Some(units);
					}
				} else {
					inner.unsupported = true;
				}
			}
			ConfigHeadRequest::SetMode { mode } => {
				if let Some(md) = mode.data::<ModeData>() {
					if let Some(head) = inner.heads.iter_mut().find(|h| h.name == data.name) {
						head.mode = Some((md.size.0, md.size.1, md.refresh));
					}
				} else {
					inner.unsupported = true;
				}
			}
			ConfigHeadRequest::SetCustomMode { .. } => {
				inner.unsupported = true;
			}
			_ => {}
		}
	}
}

impl Dispatch<ZwlrOutputHeadV1, HeadData> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &ZwlrOutputHeadV1,
		_request: wayland_protocols_wlr::output_management::v1::server::zwlr_output_head_v1::Request,
		_data: &HeadData,
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
	}
}

impl Dispatch<ZwlrOutputModeV1, ModeData> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &ZwlrOutputModeV1,
		_request: wayland_protocols_wlr::output_management::v1::server::zwlr_output_mode_v1::Request,
		_data: &ModeData,
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_output_management_scale_to_120() {
		assert_eq!(scale_to_120(1.0), Some(120));
		assert_eq!(scale_to_120(1.5), Some(180));
		assert_eq!(scale_to_120(2.0), Some(240));
		assert_eq!(scale_to_120(10.0), Some(480));
		assert_eq!(scale_to_120(0.0), None);
		assert_eq!(scale_to_120(f64::NAN), None);
	}
}

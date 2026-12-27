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
	enabled: bool,
	position: Option<(i32, i32)>,
	scale_120: Option<u32>,
	mode: Option<(i32, i32, i32)>,
}

#[derive(Clone)]
struct AppliedHead {
	name: String,
	enabled: bool,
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

const MAX_REFRESH_MHZ: i32 = 1_000_000;

fn valid_custom_mode(width: i32, height: i32, refresh: i32) -> bool {
	width > 0
		&& height > 0
		&& refresh > 0
		&& refresh <= MAX_REFRESH_MHZ
		&& crate::direct::valid_size(width as u32, height as u32)
}

fn validate_state(config: &ConfigInner, heads: &[(String, bool)]) -> bool {
	if config.unsupported {
		return false;
	}
	for (index, pending) in config.heads.iter().enumerate() {
		if config.heads[..index]
			.iter()
			.any(|earlier| earlier.name == pending.name)
		{
			return false;
		}
		if !heads.iter().any(|(name, _)| *name == pending.name) {
			return false;
		}
		if pending.enabled
			&& let Some((w, h, refresh)) = pending.mode
			&& !valid_custom_mode(w, h, refresh)
		{
			return false;
		}
	}
	if config.heads.len() != heads.len() {
		return false;
	}
	let active = heads
		.iter()
		.filter(|(name, scene_enabled)| {
			config
				.heads
				.iter()
				.find(|pending| pending.name == *name)
				.map_or(*scene_enabled, |pending| pending.enabled)
		})
		.count();
	active > 0
}

fn validate_config(state: &App, config: &ConfigInner) -> bool {
	let heads = state
		.scenes
		.iter()
		.map(|scene| (scene.output.name(), scene.enabled))
		.collect::<Vec<_>>();
	validate_state(config, &heads)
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
			head.enabled(i32::from(scene.enabled));
			if scene.enabled {
				head.position(location.x, location.y);
				head.transform(WlTransform::Normal);
				head.scale(scene.scale.factor());
			}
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
				if scene.enabled {
					head.current_mode(&mode);
				}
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
					if inner.heads.iter().any(|h| h.name == name) {
						inner.unsupported = true;
					} else {
						inner.heads.push(PendingHead {
							name: name.clone(),
							enabled: true,
							position: None,
							scale_120: None,
							mode: None,
						});
					}
				}
				data_init.init(
					id,
					ConfigHeadData {
						name,
						config: data.clone(),
					},
				);
			}
			ConfigRequest::DisableHead { head } => {
				let name = head
					.data::<HeadData>()
					.map(|h| h.name.clone())
					.unwrap_or_default();
				if let Ok(mut inner) = data.0.lock() {
					if inner.heads.iter().any(|h| h.name == name) {
						inner.unsupported = true;
					} else {
						inner.heads.push(PendingHead {
							name,
							enabled: false,
							position: None,
							scale_120: None,
							mode: None,
						});
					}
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
							.map(|h| AppliedHead {
								name: h.name.clone(),
								enabled: h.enabled,
								position: h.position,
								scale_120: h.scale_120,
								mode: h.mode,
							})
							.collect::<Vec<_>>()
					});
				let Some(updates) = snapshot else {
					resource.failed();
					return;
				};
				let mut changed = false;
				for head in updates {
					let Some(scene) = state
						.scenes
						.iter_mut()
						.find(|s| s.output.name() == head.name)
					else {
						continue;
					};
					if !head.enabled {
						if scene.enabled {
							scene.enabled = false;
							scene.invalidate();
							changed = true;
						}
						continue;
					}
					if !scene.enabled {
						scene.enabled = true;
						scene.invalidate();
						changed = true;
					}
					let mode = head.mode.map(|(w, h, refresh)| smithay::output::Mode {
						size: (w, h).into(),
						refresh,
					});
					let mode = mode.filter(|mode| scene.output.current_mode() != Some(*mode));
					let scale = head
						.scale_120
						.map(Scale)
						.filter(|scale| *scale != scene.scale);
					if mode.is_some() || scale.is_some() || head.position.is_some() {
						scene.apply_config(mode, scale, head.position);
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
				if let Some(md) = mode.data::<ModeData>()
					&& valid_custom_mode(md.size.0, md.size.1, md.refresh)
				{
					if let Some(head) = inner.heads.iter_mut().find(|h| h.name == data.name)
						&& head.mode.is_none()
					{
						head.mode = Some((md.size.0, md.size.1, md.refresh));
					} else {
						inner.unsupported = true;
					}
				} else {
					inner.unsupported = true;
				}
			}
			ConfigHeadRequest::SetCustomMode {
				width,
				height,
				refresh,
			} => {
				if valid_custom_mode(width, height, refresh) {
					if let Some(head) = inner.heads.iter_mut().find(|h| h.name == data.name)
						&& head.mode.is_none()
					{
						head.mode = Some((width, height, refresh));
					} else {
						inner.unsupported = true;
					}
				} else {
					inner.unsupported = true;
				}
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

	#[test]
	fn test_output_management_custom_mode_validation_bounds() {
		assert!(valid_custom_mode(1920, 1080, 60_000));
		assert!(valid_custom_mode(1, 1, 1));
		assert!(valid_custom_mode(8192, 8192, 1_000_000));
		assert!(!valid_custom_mode(0, 1080, 60_000));
		assert!(!valid_custom_mode(1920, 0, 60_000));
		assert!(!valid_custom_mode(-1, 1080, 60_000));
		assert!(!valid_custom_mode(1920, -1, 60_000));
		assert!(!valid_custom_mode(1920, 1080, 0));
		assert!(!valid_custom_mode(1920, 1080, -1));
		assert!(!valid_custom_mode(1920, 1080, 1_000_001));
		assert!(!valid_custom_mode(8193, 1080, 60_000));
		assert!(!valid_custom_mode(1920, 8193, 60_000));
	}

	#[test]
	fn test_output_management_disable_last_active_head_rejected() {
		let heads = vec![("eDP-1".to_string(), true)];
		let mut config = ConfigInner::default();
		config.heads.push(PendingHead {
			name: "eDP-1".into(),
			enabled: false,
			position: None,
			scale_120: None,
			mode: None,
		});
		assert!(!validate_state(&config, &heads));

		let two = vec![("eDP-1".to_string(), true), ("HDMI-A-1".to_string(), false)];
		assert!(!validate_state(&config, &two));

		config.heads.push(PendingHead {
			name: "HDMI-A-1".into(),
			enabled: true,
			position: None,
			scale_120: None,
			mode: Some((1920, 1080, 60_000)),
		});
		assert!(validate_state(&config, &two));
	}

	#[test]
	fn test_output_management_custom_mode_validation_and_duplicates() {
		let heads = vec![("eDP-1".to_string(), true)];
		let mut config = ConfigInner::default();
		config.heads.push(PendingHead {
			name: "eDP-1".into(),
			enabled: true,
			position: None,
			scale_120: None,
			mode: Some((2560, 1600, 120_000)),
		});
		assert!(validate_state(&config, &heads));

		config.heads[0].mode = Some((2560, 0, 120_000));
		assert!(!validate_state(&config, &heads));

		config.heads[0].mode = None;
		config.heads.push(PendingHead {
			name: "eDP-1".into(),
			enabled: false,
			position: None,
			scale_120: None,
			mode: None,
		});
		assert!(!validate_state(&config, &heads));

		let two = vec![("eDP-1".to_string(), true), ("HDMI-A-1".to_string(), true)];
		assert!(!validate_state(&config, &two));
	}
}

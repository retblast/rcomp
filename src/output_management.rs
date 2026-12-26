//! Minimal `zwlr_output_manager_v1` server implementation advertising active
//! outputs, their current mode, position, and scale.
use crate::server::App;
use smithay::reexports::wayland_server::{
	Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
	protocol::wl_output::Transform as WlTransform,
};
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
			let Ok(head) = client.create_resource::<ZwlrOutputHeadV1, _, App>(dh, version, ())
			else {
				continue;
			};
			manager.head(&head);
			let name = scene.output.name();
			head.name(name.clone());
			head.description(format!("rcomp - {name}"));
			let location = scene.output.current_location();
			head.enabled(1);
			head.position(location.x, location.y);
			head.transform(WlTransform::Normal);
			head.scale(scene.scale.factor());
			if let Some(current_mode) = scene.output.current_mode()
				&& let Ok(mode) =
					client.create_resource::<ZwlrOutputModeV1, _, App>(dh, version, ())
			{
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
				data_init.init(id, ());
			}
			ManagerRequest::Stop => {
				resource.finished();
			}
			_ => {}
		}
	}
}

impl Dispatch<ZwlrOutputConfigurationV1, ()> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		resource: &ZwlrOutputConfigurationV1,
		request: ConfigRequest,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			ConfigRequest::EnableHead { id, .. } => {
				data_init.init(id, ());
			}
			ConfigRequest::DisableHead { .. } => {}
			ConfigRequest::Apply => {
				// Dynamic runtime reconfiguration is not wired yet; report failure cleanly.
				resource.failed();
			}
			ConfigRequest::Test => {
				resource.failed();
			}
			ConfigRequest::Destroy => {}
			_ => {}
		}
	}
}

impl Dispatch<ZwlrOutputConfigurationHeadV1, ()> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &ZwlrOutputConfigurationHeadV1,
		request: ConfigHeadRequest,
		_data: &(),
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		if matches!(request, ConfigHeadRequest::SetCustomMode { .. }) {}
	}
}

impl Dispatch<ZwlrOutputHeadV1, ()> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &ZwlrOutputHeadV1,
		_request: wayland_protocols_wlr::output_management::v1::server::zwlr_output_head_v1::Request,
		_data: &(),
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
	}
}

impl Dispatch<ZwlrOutputModeV1, ()> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &ZwlrOutputModeV1,
		_request: wayland_protocols_wlr::output_management::v1::server::zwlr_output_mode_v1::Request,
		_data: &(),
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
	}
}

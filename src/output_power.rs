//! Minimal `zwlr_output_power_manager_v1` server implementation.
use crate::server::App;
use smithay::reexports::wayland_server::{
	Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
	protocol::wl_output::WlOutput,
};
use std::collections::HashMap;
use wayland_protocols_wlr::output_power_management::v1::server::{
	zwlr_output_power_manager_v1::{Request as ManagerRequest, ZwlrOutputPowerManagerV1},
	zwlr_output_power_v1::{Mode, Request as PowerRequest, ZwlrOutputPowerV1},
};

#[derive(Default)]
pub struct OutputPowerState {
	modes: HashMap<String, Mode>,
}

impl OutputPowerState {
	pub fn new(dh: &DisplayHandle, standalone: bool) -> Self {
		if standalone {
			dh.create_global::<App, ZwlrOutputPowerManagerV1, ()>(1, ());
		}
		Self::default()
	}

	pub fn mode(&self, name: &str) -> Mode {
		self.modes.get(name).copied().unwrap_or(Mode::On)
	}

	pub fn set_mode(&mut self, name: String, mode: Mode) {
		self.modes.insert(name, mode);
	}
}

pub struct OutputPowerData {
	output_name: Option<String>,
}

impl GlobalDispatch<ZwlrOutputPowerManagerV1, ()> for App {
	fn bind(
		_state: &mut Self,
		_dh: &DisplayHandle,
		_client: &Client,
		resource: New<ZwlrOutputPowerManagerV1>,
		_global_data: &(),
		data_init: &mut DataInit<'_, Self>,
	) {
		data_init.init(resource, ());
	}
}

impl Dispatch<ZwlrOutputPowerManagerV1, ()> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &ZwlrOutputPowerManagerV1,
		request: ManagerRequest,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			ManagerRequest::GetOutputPower { id, output } => {
				let output_name = find_output_name(state, &output);
				let mode = output_name
					.as_deref()
					.map_or(Mode::On, |name| state.output_power.mode(name));
				let power = data_init.init(id, OutputPowerData { output_name });
				power.mode(mode);
			}
			ManagerRequest::Destroy => {}
			_ => {}
		}
	}
}

impl Dispatch<ZwlrOutputPowerV1, OutputPowerData> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		resource: &ZwlrOutputPowerV1,
		request: PowerRequest,
		data: &OutputPowerData,
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			PowerRequest::SetMode { mode } => {
				let Some(name) = data.output_name.clone() else {
					resource.failed();
					return;
				};
				let WEnum::Value(mode) = mode else {
					resource.post_error(
						wayland_protocols_wlr::output_power_management::v1::server::zwlr_output_power_v1::Error::InvalidMode,
						"invalid output power mode",
					);
					return;
				};
				state.output_power.set_mode(name, mode);
				if resource.is_alive() {
					resource.mode(mode);
				}
			}
			PowerRequest::Destroy => {}
			_ => {}
		}
	}
}

fn find_output_name(state: &App, wl_output: &WlOutput) -> Option<String> {
	let target = smithay::output::Output::from_resource(wl_output)?;
	state
		.scenes
		.iter()
		.find(|scene| scene.output == target)
		.map(|scene| scene.output.name())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_output_power_state_defaults_on_and_tracks_mode() {
		let mut state = OutputPowerState::default();
		assert_eq!(state.mode("HDMI-A-1"), Mode::On);
		state.set_mode("HDMI-A-1".into(), Mode::Off);
		assert_eq!(state.mode("HDMI-A-1"), Mode::Off);
	}
}

//! Smithay handles the v4 requests and surface lifetime. Add the v5 edge request.
use super::{Anchor, App, WlrLayerShellState};
use smithay::{
	reexports::{
		wayland_protocols_wlr::layer_shell::v1::server::{
			zwlr_layer_shell_v1::ZwlrLayerShellV1 as Shell,
			zwlr_layer_surface_v1::{Error, Request, ZwlrLayerSurfaceV1 as Surface},
		},
		wayland_server::{
			Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
			backend::ClientId, delegate_dispatch, delegate_global_dispatch,
		},
	},
	wayland::shell::wlr_layer::{WlrLayerShellGlobalData, WlrLayerSurfaceUserData as Data},
};

pub(crate) fn init(dh: &DisplayHandle, standalone: bool) -> WlrLayerShellState {
	let state = WlrLayerShellState::new_with_filter::<App, _>(dh, |_| false);
	dh.remove_global::<App>(state.shell_global());
	if standalone {
		dh.create_global::<App, Shell, _>(5, ());
	}
	state
}
delegate_global_dispatch!(App: [Shell: WlrLayerShellGlobalData] => WlrLayerShellState);
delegate_dispatch!(App: [Shell: ()] => WlrLayerShellState);
impl GlobalDispatch<Shell, ()> for App {
	fn bind(
		_: &mut Self,
		_: &DisplayHandle,
		_: &Client,
		resource: New<Shell>,
		_: &(),
		init: &mut DataInit<'_, Self>,
	) {
		init.init(resource, ());
	}
}
type Handler = WlrLayerShellState;
impl Dispatch<Surface, Data> for App {
	fn request(
		app: &mut Self,
		client: &Client,
		role: &Surface,
		request: Request,
		data: &Data,
		dh: &DisplayHandle,
		init: &mut DataInit<'_, Self>,
	) {
		if let Request::SetExclusiveEdge { edge } = request {
			let Ok(edge) = Anchor::try_from(edge) else {
				role.post_error(Error::InvalidExclusiveEdge, "unknown edge");
				return;
			};
			if edge.bits().count_ones() != 1 {
				role.post_error(Error::InvalidExclusiveEdge, "expected one edge");
				return;
			}
			if let Some(panel) = app
				.scenes
				.iter_mut()
				.flat_map(|s| &mut s.panels)
				.find(|p| p.role.shell_surface() == role)
			{
				panel.pending_edge = Some(edge);
			}
		} else {
			<Handler as Dispatch<Surface, Data, App>>::request(
				app, client, role, request, data, dh, init,
			);
		}
	}
	fn destroyed(app: &mut Self, client: ClientId, role: &Surface, data: &Data) {
		<Handler as Dispatch<Surface, Data, App>>::destroyed(app, client, role, data);
	}
}

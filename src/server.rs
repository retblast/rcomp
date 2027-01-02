// Protocol delegates adapted from Smithay minimal.rs. See LICENSE.smithay.
use smithay::reexports::{wayland_protocols, wayland_server};
use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::compositor::{BufferAssignment, with_states};
use smithay::wayland::selection::{
	data_device::set_data_device_focus,
	primary_selection::{PrimarySelectionHandler, PrimarySelectionState, set_primary_focus},
};
use smithay::{
	delegate_compositor, delegate_data_device, delegate_seat, delegate_shm, delegate_xdg_shell,
	input::{Seat, SeatHandler, SeatState, keyboard::FilterResult},
	reexports::wayland_server::{Display, protocol::wl_seat},
	utils::Serial,
	wayland::{
		buffer::BufferHandler,
		compositor::{
			CompositorClientState, CompositorHandler, CompositorState, SurfaceAttributes,
			TraversalAction, with_surface_tree_downward,
		},
		selection::{
			SelectionHandler,
			data_device::{
				ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
			},
		},
		shell::xdg::{
			PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
		},
		shm::{ShmHandler, ShmState},
	},
};
use std::os::unix::io::OwnedFd;
use wayland_protocols::xdg::shell::server::xdg_toplevel;
use wayland_server::Resource;
use wayland_server::{
	Client, ListeningSocket,
	backend::{ClientData, ClientId, DisconnectReason},
	protocol::{
		wl_buffer,
		wl_surface::{self, WlSurface},
	},
};

impl BufferHandler for App {
	fn buffer_destroyed(&mut self, buffer: &wl_buffer::WlBuffer) {
		if let Some(r) = &mut self.relay {
			r.forget(buffer)
		}
	}
}

impl XdgShellHandler for App {
	fn xdg_shell_state(&mut self) -> &mut XdgShellState {
		&mut self.xdg_shell_state
	}

	fn new_toplevel(&mut self, surface: ToplevelSurface) {
		let parent = surface.parent();
		let size =
			self.scenes[self.scene_index(parent.as_ref().unwrap_or(surface.wl_surface()))].size;
		surface.with_pending_state(|state| {
			state.size = Some(size.into());
			state.states.set(xdg_toplevel::State::Activated);
		});
		surface.send_configure();
	}

	fn parent_changed(&mut self, surface: ToplevelSurface) {
		if self
			.scenes
			.iter()
			.any(|s| s.floating && s.contains(surface.wl_surface()))
		{
			self.reflow();
			self.refresh_pointer();
		}
	}
	fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
		self.client_drag(
			surface.wl_surface(),
			seat,
			serial,
			xdg_toplevel::ResizeEdge::None,
		);
	}
	fn resize_request(
		&mut self,
		surface: ToplevelSurface,
		seat: wl_seat::WlSeat,
		serial: Serial,
		edges: xdg_toplevel::ResizeEdge,
	) {
		if edges != xdg_toplevel::ResizeEdge::None {
			self.client_drag(surface.wl_surface(), seat, serial, edges);
		}
	}
	fn fullscreen_request(
		&mut self,
		surface: ToplevelSurface,
		_output: Option<wayland_server::protocol::wl_output::WlOutput>,
	) {
		self.set_fullscreen(&surface, true);
	}
	fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
		self.set_fullscreen(&surface, false);
	}
	fn title_changed(&mut self, surface: ToplevelSurface) {
		self.windows.update(surface.wl_surface());
	}
	fn app_id_changed(&mut self, surface: ToplevelSurface) {
		self.windows.update(surface.wl_surface());
	}
	fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
		self.unmap(surface.wl_surface());
	}
	fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
		// A layer popup gets its parent later and attaches from the layer handler.
		self.popup_attach(surface);
	}

	fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
		self.popup_grab(surface, seat, serial);
	}

	fn reposition_request(
		&mut self,
		surface: PopupSurface,
		positioner: PositionerState,
		token: u32,
	) {
		self.popup_reposition(surface, positioner, token);
	}

	fn popup_destroyed(&mut self, surface: PopupSurface) {
		self.popup_forget(surface.wl_surface());
	}
}

impl SelectionHandler for App {
	type SelectionUserData = ();

	fn new_selection(
		&mut self,
		ty: smithay::wayland::selection::SelectionTarget,
		source: Option<smithay::wayland::selection::SelectionSource>,
		_seat: Seat<Self>,
	) {
		if self.standalone {
			self.xwayland_new_selection(ty, source);
		}
	}

	fn send_selection(
		&mut self,
		ty: smithay::wayland::selection::SelectionTarget,
		mime_type: String,
		fd: OwnedFd,
		_seat: Seat<Self>,
		_user_data: &Self::SelectionUserData,
	) {
		if self.standalone {
			self.xwayland_send_selection(ty, mime_type, fd);
		}
	}
}

impl PrimarySelectionHandler for App {
	fn primary_selection_state(&self) -> &PrimarySelectionState {
		&self.primary_selection
	}
}
smithay::delegate_primary_selection!(App);
impl DataDeviceHandler for App {
	fn data_device_state(&self) -> &DataDeviceState {
		&self.data_device_state
	}
}

impl ClientDndGrabHandler for App {}
impl ServerDndGrabHandler for App {
	fn send(&mut self, _mime_type: String, _fd: OwnedFd, _seat: Seat<Self>) {}
}

impl CompositorHandler for App {
	fn compositor_state(&mut self) -> &mut CompositorState {
		&mut self.compositor_state
	}

	#[expect(
		clippy::expect_used,
		reason = "Smithay requires a reference and every socket is registered with ClientState or XWaylandClientData"
	)]
	fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
		if let Some(state) = client.get_data::<ClientState>() {
			return &state.compositor_state;
		}
		&client
			.get_data::<smithay::xwayland::XWaylandClientData>()
			.expect("all accepted connections use ClientState or XWaylandClientData")
			.compositor_state
	}

	fn destroyed(&mut self, surface: &WlSurface) {
		self.lock_forget(surface);
		self.popup_forget(surface);
		self.remove_subsurface(surface);
		self.remove_panel(surface);
	}
	fn commit(&mut self, surface: &WlSurface) {
		if self.lock_commit(surface)
			|| self.popup_commit(surface)
			|| self.panel_commit(surface)
			|| self.subsurface_commit(surface)
		{
			return;
		}
		let changed = self.standalone && crate::tiling::minimum_changed(surface);
		self.attach(surface);
		if self.standalone && !self.scenes.is_empty() {
			self.refresh_window_input(surface);
		}
		if changed
			&& self
				.scenes
				.iter()
				.any(|scene| !scene.floating && scene.tiles.iter().any(|(s, _)| s == surface))
		{
			self.configure_windows();
			self.refresh_pointer();
		}
		if self.swipe.progress() != 0. {
			for scene in &mut self.scenes {
				scene.invalidate();
			}
		}
	}
}

impl ShmHandler for App {
	fn shm_state(&self) -> &ShmState {
		&self.shm_state
	}
}

smithay::delegate_relative_pointer!(App);
impl SeatHandler for App {
	type KeyboardFocus = WlSurface;
	type PointerFocus = WlSurface;
	type TouchFocus = WlSurface;

	fn seat_state(&mut self) -> &mut SeatState<Self> {
		&mut self.seat_state
	}

	fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
		if self.captured.as_ref() != focused {
			self.release_constraint();
		}
		// Smithay can restore keyboard focus while still holding the pointer
		// mutex during popup dismissal. Check pointer focus after dispatch.
		self.constraint_focus_dirty = self.standalone && focused.is_some();
		// A lock surface needs keyboard input without desktop selection offers.
		let client = focused
			.filter(|_| !self.is_locked())
			.and_then(Resource::client);
		set_data_device_focus(&self.dh, seat, client.clone());
		set_primary_focus(&self.dh, seat, client);
		// A popup keeps its window active.
		let owner = focused.map(|s| self.popup_root_of(s));
		let focused = owner.as_ref().or(focused);
		self.windows.sync_management(focused, &self.fullscreen);
		for top in self.xdg_shell_state.toplevel_surfaces() {
			let mut changed = false;
			top.with_pending_state(|state| {
				let want = focused == Some(top.wl_surface());
				let has = state.states.contains(xdg_toplevel::State::Activated);
				if want && !has {
					state.states.set(xdg_toplevel::State::Activated);
					changed = true;
				} else if !want && has {
					state.states.unset(xdg_toplevel::State::Activated);
					changed = true;
				}
			});
			if changed {
				top.send_pending_configure();
			}
		}
		let next_x11 = focused.filter(|s| self.xwayland.is_x11_surface(s)).cloned();
		if self.active_x11 != next_x11 {
			if let Some(prev) = self.active_x11.take() {
				self.set_window_activated(&prev, false);
			}
			if let Some(next) = &next_x11 {
				self.set_window_activated(next, true);
			}
			self.active_x11 = next_x11;
		}
	}
	fn cursor_image(
		&mut self,
		_seat: &Seat<Self>,
		image: smithay::input::pointer::CursorImageStatus,
	) {
		self.cursor = image;
		// Smithay can invoke cursor_image() while holding the pointer mutex
		// during motion; never call current_location() re-entrantly here.
		self.cursor_capture_dirty = true;
	}
}

use smithay::output::Mode;
impl smithay::wayland::output::OutputHandler for App {}
smithay::delegate_output!(App);
pub struct App {
	pub windows: crate::windows::Windows,
	pub focus: crate::layers::Focus,
	pub layer_shell: smithay::wayland::shell::wlr_layer::WlrLayerShellState,
	pub lock: crate::lock::Lock,
	pub screencopy: crate::screencopy::Screencopy,
	pub idle: crate::idle::Idle,
	pub output_management: crate::output_management::OutputManagementState,
	pub output_power: crate::output_power::OutputPowerState,
	pub image_capture: crate::image_capture::ImageCaptureState,
	pub pending_color_info: Vec<crate::color::protocol::PendingImageInfo>,
	pub cursor: smithay::input::pointer::CursorImageStatus,
	pub light: crate::material::Light,
	rim_active: Vec<WlSurface>,
	pub material_profiles: std::collections::HashMap<
		smithay::reexports::wayland_server::backend::ClientId,
		crate::material::ProfileTable,
	>,
	pub(crate) shortcuts: crate::shortcuts::Shortcuts,
	pub xwayland: crate::xwayland::XWaylandState,
	pub(crate) active_x11: Option<WlSurface>,
	pub captured: Option<WlSurface>,
	pub(crate) constraint_focus_dirty: bool,
	pub(crate) cursor_capture_dirty: bool,
	pub clipboard: crate::clipboard::Clipboard,
	pub floating: crate::floating::Floating,
	pub stacked: bool,
	pub fullscreen: Vec<WlSurface>,
	pub reduced_motion: std::sync::Arc<std::sync::atomic::AtomicBool>,
	pub swipe: crate::swipe::Swipe,
	pub strip: crate::workspace::Strip,
	pub parked: Vec<crate::outputs::Parked>,
	pub window_children: crate::layers::WindowChildren,
	pub scenes: Vec<crate::outputs::Scene>,
	pub standalone: bool,
	pub logout_requested: bool,
	layouts: crate::keyboard::Layouts,
	intercepted_vts: u16,
	scroll: crate::scroll::Scroll,
	pub relay: Option<crate::relay::Relay>,
	pub dmabuf: smithay::wayland::dmabuf::DmabufState,
	pub dh: wayland_server::DisplayHandle,
	compositor_state: CompositorState,
	pub(crate) xdg_shell_state: XdgShellState,
	pub(crate) activation: smithay::wayland::xdg_activation::XdgActivationState,
	pub(crate) popups: smithay::desktop::PopupManager,
	pub(crate) active_popup: Option<(WlSurface, smithay::desktop::PopupGrab<App>)>,
	shm_state: ShmState,
	seat_state: SeatState<Self>,
	data_device_state: DataDeviceState,
	primary_selection: PrimarySelectionState,

	pub(crate) seat: Seat<Self>,
}
pub fn init(standalone: bool) -> crate::Result<(Display<App>, App, ListeningSocket)> {
	init_with(standalone, None)
}

pub fn init_with(
	standalone: bool,
	socket: Option<std::ffi::OsString>,
) -> crate::Result<(Display<App>, App, ListeningSocket)> {
	let listener = match socket {
		Some(name) => ListeningSocket::bind(name)?,
		None => ListeningSocket::bind_auto("rcomp", 0..32)?,
	};
	let socket_name = listener.socket_name().ok_or("missing socket")?.to_owned();
	let (display, state) = init_state(standalone, socket_name)?;
	Ok((display, state, listener))
}

#[cfg(test)]
pub(crate) fn init_without_socket(
	standalone: bool,
	socket_name: std::ffi::OsString,
) -> crate::Result<(Display<App>, App)> {
	init_state(standalone, socket_name)
}

fn init_state(
	standalone: bool,
	socket_name: std::ffi::OsString,
) -> crate::Result<(Display<App>, App)> {
	let shortcuts = crate::shortcuts::Shortcuts::new(socket_name);
	let display: Display<App> = Display::new()?;
	let dh = display.handle();
	let scenes = vec![crate::outputs::Scene::new(&dh, "nested-0")];
	smithay::wayland::output::OutputManagerState::new_with_xdg_output::<App>(&dh);

	let compositor_state = CompositorState::new::<App>(&dh);
	let shm_state = ShmState::new::<App>(&dh, vec![]);
	let mut seat_state = SeatState::new();
	let seat_name = if standalone {
		std::env::var("XDG_SEAT")
			.ok()
			.filter(|s| !s.is_empty())
			.unwrap_or_else(|| "seat0".into())
	} else {
		"winit".into()
	};
	let seat = seat_state.new_wl_seat(&dh, seat_name);
	smithay::wayland::shell::xdg::decoration::XdgDecorationState::new::<App>(&dh);
	smithay::wayland::cursor_shape::CursorShapeManagerState::new::<App>(&dh);
	smithay::wayland::text_input::TextInputManagerState::new::<App>(&dh);
	let activation = smithay::wayland::xdg_activation::XdgActivationState::new::<App>(&dh);

	if standalone {
		smithay::wayland::relative_pointer::RelativePointerManagerState::new::<App>(&dh);
		smithay::wayland::pointer_constraints::PointerConstraintsState::new::<App>(&dh);
		crate::color::protocol::init(&dh);
	}
	let primary_selection = PrimarySelectionState::new::<App>(&dh);
	let mut state = {
		App {
			windows: crate::windows::Windows::new(&dh, standalone),
			focus: Default::default(),
			cursor: smithay::input::pointer::CursorImageStatus::default_named(),
			light: Default::default(),
			rim_active: Vec::new(),
			material_profiles: Default::default(),
			floating: Default::default(),
			stacked: std::env::var("RCOMP_LAYOUT").as_deref() == Ok("stack"),
			fullscreen: Vec::new(),
			reduced_motion: Default::default(),
			swipe: Default::default(),
			strip: Default::default(),
			parked: Vec::new(),
			window_children: Default::default(),
			shortcuts,
			scenes,
			compositor_state,
			xdg_shell_state: XdgShellState::new::<App>(&dh),
			activation,
			popups: Default::default(),
			active_popup: None,
			shm_state,
			seat_state,
			data_device_state: DataDeviceState::new::<App>(&dh),
			captured: None,
			constraint_focus_dirty: false,
			cursor_capture_dirty: false,
			clipboard: crate::clipboard::Clipboard::new(&dh, &primary_selection),
			primary_selection,
			seat,
			scroll: Default::default(),
			intercepted_vts: 0,
			layouts: Default::default(),
			standalone,
			logout_requested: false,
			layer_shell: crate::layers::protocol::init(&dh, standalone),
			lock: crate::lock::Lock::new(&dh, standalone),
			screencopy: Default::default(),
			idle: crate::idle::Idle::new(&dh, standalone),
			output_management: crate::output_management::OutputManagementState::new(
				&dh, standalone,
			),
			output_power: crate::output_power::OutputPowerState::new(&dh, standalone),
			image_capture: crate::image_capture::ImageCaptureState::new(&dh, standalone),
			pending_color_info: Vec::new(),
			relay: None,
			dmabuf: smithay::wayland::dmabuf::DmabufState::new(),
			xwayland: crate::xwayland::XWaylandState::new(&dh, standalone),
			active_x11: None,
			dh: dh.clone(),
		}
	};
	state.seat.add_keyboard(
		smithay::input::keyboard::XkbConfig {
			layout: "es,us",
			..Default::default()
		},
		400,
		25,
	)?;
	state.seat.add_pointer();
	Ok((display, state))
}
#[derive(Default)]
pub struct FrameCallbacks(Vec<wayland_server::protocol::wl_callback::WlCallback>);
impl FrameCallbacks {
	pub fn complete(self, time: u32) {
		for callback in self.0 {
			callback.done(time);
		}
	}
	pub(crate) fn collect(&mut self, surface: &wl_surface::WlSurface) {
		with_surface_tree_downward(
			surface,
			(),
			|_, _, &()| TraversalAction::DoChildren(()),
			|_surf, states, &()| {
				self.0.append(
					&mut states
						.cached_state
						.get::<SurfaceAttributes>()
						.current()
						.frame_callbacks,
				);
			},
			|_, _, &()| true,
		);
	}
}

#[derive(Default)]
pub struct ClientState {
	pub clipboard_control: bool,
	compositor_state: CompositorClientState,
}
impl App {
	pub fn connect_client(&self, stream: std::os::unix::net::UnixStream) -> crate::Result<()> {
		let state = ClientState {
			clipboard_control: self.clipboard.permits(&stream),
			..Default::default()
		};
		self.dh
			.clone()
			.insert_client(stream, std::sync::Arc::new(state))?;
		Ok(())
	}
}
impl ClientData for ClientState {
	fn initialized(&self, _client_id: ClientId) {}

	fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

// Macros used to delegate protocol handling to types in the app state.
impl smithay::wayland::shell::xdg::decoration::XdgDecorationHandler for App {
	fn new_decoration(&mut self, toplevel: ToplevelSurface) {
		use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
		toplevel.with_pending_state(|state| state.decoration_mode = Some(Mode::ServerSide));
		toplevel.send_pending_configure();
	}
	fn request_mode(
		&mut self,
		toplevel: ToplevelSurface,
		_mode: smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode,
	) {
		use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
		toplevel.with_pending_state(|state| state.decoration_mode = Some(Mode::ServerSide));
		toplevel.send_pending_configure();
	}
	fn unset_mode(&mut self, toplevel: ToplevelSurface) {
		use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
		toplevel.with_pending_state(|state| state.decoration_mode = Some(Mode::ServerSide));
		toplevel.send_pending_configure();
	}
}
impl smithay::wayland::xdg_activation::XdgActivationHandler for App {
	fn activation_state(&mut self) -> &mut smithay::wayland::xdg_activation::XdgActivationState {
		&mut self.activation
	}
	fn request_activation(
		&mut self,
		_token: smithay::wayland::xdg_activation::XdgActivationToken,
		token_data: smithay::wayland::xdg_activation::XdgActivationTokenData,
		surface: WlSurface,
	) {
		if allow_activation(
			token_data.serial.is_some(),
			token_data.timestamp.elapsed().as_secs(),
		) {
			self.activate_window(surface);
		}
	}
}
impl smithay::wayland::tablet_manager::TabletSeatHandler for App {}
delegate_xdg_shell!(App);
smithay::delegate_xdg_decoration!(App);
smithay::delegate_xdg_activation!(App);
smithay::delegate_cursor_shape!(App);
smithay::delegate_text_input_manager!(App);
delegate_compositor!(App);
delegate_shm!(App);
delegate_seat!(App);
delegate_data_device!(App);

/// Choose the scene for a new toplevel: explicit parents keep parent
/// placement (handled by the caller), fullscreen requests keep the
/// fallback, otherwise prefer the scene under the cursor.
fn placement_target(
	has_parent: bool,
	requests_fullscreen: bool,
	cursor_index: usize,
	fallback: usize,
) -> usize {
	if has_parent || requests_fullscreen {
		fallback
	} else {
		cursor_index
	}
}

#[test]
fn test_server_placement_target_prefers_cursor_unless_explicit() {
	assert_eq!(placement_target(false, false, 1, 0), 1);
	assert_eq!(placement_target(true, false, 1, 0), 0);
	assert_eq!(placement_target(false, true, 1, 0), 0);
	assert_eq!(placement_target(false, false, 0, 0), 0);
}

fn background_workspace(
	parent: Option<crate::workspace::Id>,
	fullscreen_owner: Option<crate::workspace::Id>,
	requests_fullscreen: bool,
) -> Option<crate::workspace::Id> {
	parent.or(fullscreen_owner.filter(|_| !requests_fullscreen))
}

/// Decide whether an xdg-activation token may steal focus.
///
/// A token only activates its surface when it carries a real user-initiated
/// input serial and is still fresh (younger than 10 seconds). Tokens without a
/// serial (background notification / self-activation) never steal focus or
/// switch workspaces.
fn allow_activation(has_serial: bool, age_secs: u64) -> bool {
	has_serial && age_secs < 10
}

/// True when `(x, y)` lies within `reach` logical pixels of any edge of `rect`
/// (either inside or outside), so static windows only redraw their rim glint
/// while the cursor actually moves inside the border band.
fn pointer_near_border(x: f64, y: f64, rect: crate::tiling::Rect, reach: f64) -> bool {
	let left = f64::from(rect.x);
	let top = f64::from(rect.y);
	let right = left + f64::from(rect.w);
	let bottom = top + f64::from(rect.h);
	if x < left - reach || x > right + reach || y < top - reach || y > bottom + reach {
		return false;
	}
	let inside = x >= left && x <= right && y >= top && y <= bottom;
	if !inside {
		return true;
	}
	let edge_dist = (x - left).min(right - x).min(y - top).min(bottom - y);
	edge_dist <= reach
}

#[test]
fn test_server_pointer_near_border_checks_perimeter_band() {
	let rect = crate::tiling::Rect {
		x: 100,
		y: 100,
		w: 600,
		h: 500,
	};
	// Deep inside center: skip redraw.
	assert!(!pointer_near_border(400.0, 350.0, rect, 140.0));
	// Just inside left edge: redraw.
	assert!(pointer_near_border(150.0, 350.0, rect, 140.0));
	// Just outside top edge: redraw.
	assert!(pointer_near_border(400.0, 40.0, rect, 140.0));
	// Far outside: skip redraw.
	assert!(!pointer_near_border(400.0, -200.0, rect, 140.0));
}

#[test]
fn test_server_allow_activation_requires_serial_and_fresh_token() {
	assert!(!allow_activation(false, 0));
	assert!(!allow_activation(false, 5));
	assert!(!allow_activation(true, 10));
	assert!(!allow_activation(true, 11));
	assert!(allow_activation(true, 0));
	assert!(allow_activation(true, 9));
}

#[test]
fn test_server_background_workspace_preserves_fullscreen() {
	use crate::workspace::Id;
	let active = Some(Id::from_raw(1));
	let hidden = Some(Id::from_raw(2));
	assert_eq!(background_workspace(None, active, false), active);
	assert_eq!(background_workspace(None, active, true), None);
	assert_eq!(background_workspace(hidden, active, false), hidden);
	assert_eq!(background_workspace(None, None, false), None);
}

impl App {
	fn unmap(&mut self, surface: &WlSurface) {
		self.window_children.remove(surface);
		self.popups_dismiss(surface);
		self.floating.forget(
			surface,
			self.windows.get(surface).as_ref().map(|w| w.id.as_str()),
		);
		self.windows.unmap(surface);
		self.fullscreen.retain(|s| s != surface);
		let i = self.scene_index(surface);
		let len = self.parked.len();
		self.parked.retain(|p| p.surface != *surface);
		if self.parked.len() != len {
			self.compact_strip();
			if self.scenes[i].contains(surface) {
				self.configure_windows();
				self.refresh_pointer();
				if self.window_focus().as_ref() == Some(surface) {
					self.focus_window(self.scenes[i].front_surface());
				}
			}
		}
		if self.scenes[i].mapped.as_ref() != Some(surface) {
			return;
		}
		self.scenes[i].output.leave(surface);
		self.scenes[i].mapped = None;
		self.scenes[i].gamescope = false;
		self.scenes[i].gamescope_covers_output = false;
		self.scenes[i].direct = None;
		self.scenes[i].frame = None;
		self.scenes[i].invalidate();
		if !self.parked.is_empty() {
			self.restore_windows();
		}
		self.configure_windows();
		self.refresh_pointer();
		if let Some(r) = &mut self.relay {
			r.hide()
		}
		if self.window_focus().as_ref() == Some(surface) {
			let next = self.scenes[i].front_surface().or_else(|| {
				self.scenes
					.iter()
					.find_map(crate::outputs::Scene::front_surface)
			});
			self.focus_window(next);
		}
	}
	// A transient belongs on its parent's workspace. Stage background maps in
	// the ordinary parked list so they cannot displace the fullscreen owner.
	fn map_output(&mut self, surface: &WlSurface, fallback: usize) -> usize {
		let top = self
			.xdg_shell_state
			.toplevel_surfaces()
			.iter()
			.find(|t| t.wl_surface() == surface);
		if top.is_none() && !self.xwayland.is_x11_surface(surface) {
			return fallback;
		}
		let parent = self.window_parent(surface);
		let is_x11 = top.is_none();
		if let Some(index) = parent
			.as_ref()
			.and_then(|p| self.scenes.iter().position(|s| s.contains(p)))
		{
			return index;
		}
		let hidden_parent = parent
			.as_ref()
			.and_then(|p| self.parked.iter().find(|w| w.surface == *p));
		let fullscreen = self.fullscreen.contains(surface);
		if !fullscreen && parent.is_none() {
			let cursor_index = self
				.scenes
				.iter()
				.position(|s| s.output == self.at_x(self.pointer_position().0).output)
				.unwrap_or(fallback);
			return placement_target(false, false, cursor_index, fallback);
		}
		let owner = self.scenes[fallback]
			.fullscreen
			.then(|| self.strip.at(fallback));
		if let Some(workspace) =
			background_workspace(hidden_parent.map(|p| p.workspace), owner, fullscreen)
		{
			if let Some((title, app_id)) = self.xwayland.title_and_class(surface) {
				self.windows.map_x11(surface, &title, &app_id, fullscreen);
			} else if !is_x11 {
				self.windows.map(surface, fullscreen);
			}
			self.parked.push(crate::outputs::Parked {
				workspace,
				surface: surface.clone(),
				direct: None,
				frame: None,
				gamescope: false,
			});
			if let Some(top) = top {
				top.with_pending_state(|s| s.states.unset(xdg_toplevel::State::Activated));
				top.send_pending_configure();
			} else if is_x11 {
				self.set_window_activated(surface, false);
			}
		}
		fallback
	}

	fn attach(&mut self, surface: &WlSurface) {
		let (buffer, damage, plain) = with_states(surface, |s| {
			let mut cached = s.cached_state.get::<SurfaceAttributes>();
			let current = cached.current();
			(
				current.buffer.take(),
				std::mem::take(&mut current.damage),
				current.buffer_scale == 1
					&& current.buffer_transform
						== wayland_server::protocol::wl_output::Transform::Normal,
			)
		});
		let Some(BufferAssignment::NewBuffer(buffer)) = buffer else {
			if matches!(buffer, Some(BufferAssignment::Removed)) {
				if self.standalone && self.xwayland.is_override_redirect(surface) {
					self.remove_x11_overlay(surface);
					return;
				}
				if self.standalone {
					crate::pointer_image::commit(surface, None);
				}
				self.unmap(surface);
			} else {
				let i = self.scene_index(surface);
				if self.scenes[i].contains(surface) {
					self.scenes[i].damage_surface(surface);
				}
			}
			return;
		};
		let mut i = self.scene_index(surface);
		let top = self.is_window_surface(surface);
		if self.standalone && self.xwayland.is_override_redirect(surface) {
			crate::scale::record_format(surface, &buffer);
			let frame = copy_shm(&buffer, None).or_else(|| {
				crate::direct::Frame::attach(&buffer, plain, &None)
					.and_then(|direct| direct.copy().ok())
			});
			buffer.release();
			self.commit_x11_overlay(surface, frame);
			return;
		}
		if top {
			if self.standalone {
				crate::scanout::slide::new_buffer(surface);
				crate::scale::record_format(surface, &buffer);
				if self.xwayland.is_x11_surface(surface) {
					crate::scale::mark_x11_opaque(surface);
				}
				if !self.scenes[i].contains(surface)
					&& !self.parked.iter().any(|p| p.surface == *surface)
				{
					i = self.map_output(surface, i);
				}
			}
			if let Some(hidden) = self.parked.iter_mut().find(|p| p.surface == *surface) {
				if self.scenes[i].contains(surface) {
					self.scenes[i].damage_surface(surface);
				}
				hidden.direct = crate::direct::Frame::attach(&buffer, plain, &hidden.direct);
				if hidden.direct.is_none() {
					hidden.frame = copy_shm(&buffer, hidden.frame.take());
					buffer.release();
				} else {
					hidden.frame = None;
				}
				return;
			}
			self.scenes[i].output.enter(surface);
			self.scenes[i].damage_surface(surface);
			if self.scenes[i].mapped.as_ref() != Some(surface) {
				if let Some(old) = self.scenes[i].park(self.strip.at(i)) {
					self.parked.push(old);
				}
				self.scenes[i].mapped = Some(surface.clone());
				if self.standalone {
					if let Some((title, app_id)) = self.xwayland.title_and_class(surface) {
						self.windows.map_x11(
							surface,
							&title,
							&app_id,
							self.fullscreen.contains(surface),
						);
					} else {
						self.windows.map(surface, self.fullscreen.contains(surface));
					}
				}
				self.scenes[i].gamescope = self
					.windows
					.get(surface)
					.is_some_and(|w| crate::gamescope::is_gamescope(&w.app_id));
				self.scenes[i].update_gamescope_coverage(&self.window_children);
				self.scenes[i].scale.notify(surface);
				if self.scenes[i].floating {
					let size = smithay::wayland::shm::with_buffer_contents(&buffer, |_, _, d| {
						(d.width, d.height)
					})
					.ok();
					let work = self.scenes[i].work_area();
					let pos = self.pointer_position();
					let cursor = (
						(pos.0
							- f64::from(self.scenes[i].output.current_location().x)
							- f64::from(work.x))
						.round() as i32,
						(pos.1 - f64::from(work.y)).round() as i32,
					);
					self.floating.remember_at_cursor(
						surface,
						self.scenes[i].tiles.len(),
						(work.w, work.h),
						size,
						Some(cursor),
					);
				}
				self.configure_windows();
				self.refresh_pointer();
				self.focus_window(Some(surface.clone()));
			}
			if let Some(r) = &mut self.relay {
				if r.show(&buffer, &damage, plain) {
					self.scenes[i].dirty = false;
					self.scenes[i].frame = None;
					return;
				}
				r.hide();
			}
			if self.standalone {
				self.scenes[i].direct =
					crate::direct::Frame::attach(&buffer, plain, &self.scenes[i].direct);
				if self.scenes[i].direct.is_some() {
					self.scenes[i].frame = None;
					if self.fullscreen.contains(surface) {
						self.configure_windows();
						self.sync_focus();
						self.refresh_pointer();
					}
					return;
				}
			}
			self.scenes[i].frame = copy_shm(&buffer, self.scenes[i].frame.take());
		} else if self.standalone {
			crate::pointer_image::commit(surface, Some(&buffer));
		}
		buffer.release();
	}
	pub fn resize(&mut self, w: u32, h: u32) {
		self.scenes[0].configure(
			Mode {
				size: (w as i32, h as i32).into(),
				refresh: 60000,
			},
			crate::scale::Scale::ONE,
			0,
		);
		self.configure_windows();
	}
	pub(crate) fn configure_windows(&mut self) {
		self.reflow();
		self.popups_dismiss_hidden();
		let parked: std::collections::HashSet<_> = self.parked.iter().map(|p| &p.surface).collect();
		for t in self.xdg_shell_state.toplevel_surfaces() {
			let surface = t.wl_surface();
			let scene = &self.scenes[self.scene_index(surface)];
			if !scene.contains(surface) && parked.contains(surface) {
				continue;
			}
			let size = if scene.is_shrunk(surface) {
				let tile_surfaces: Vec<_> = scene.tiles.iter().map(|(s, _)| s.clone()).collect();
				let id = self.strip.at(self.scene_index(surface));
				let offsets = self
					.strip
					.splits
					.get(&id)
					.map_or(&[] as &[i32], Vec::as_slice);
				let area = if scene.fullscreen {
					scene.full_area()
				} else {
					scene.work_area()
				};
				let unshrunk = crate::tiling::layout((area.w, area.h), &tile_surfaces, offsets);
				let idx = tile_surfaces.iter().position(|s| s == surface).unwrap_or(0);
				unshrunk.get(idx).map_or(scene.size, |r| (r.w, r.h))
			} else {
				scene
					.tiles
					.iter()
					.find(|(s, _)| s == surface)
					.map_or(scene.size, |(_, r)| (r.w, r.h))
			};
			t.with_pending_state(|s| s.size = Some(size.into()));
			t.send_pending_configure();
		}
		let x11_surfaces = self.xwayland.surfaces();
		for surface in x11_surfaces {
			let i = self.scene_index(&surface);
			if !self.scenes[i].contains(&surface) && parked.contains(&surface) {
				continue;
			}
			let Some((_, rect)) = self.scenes[i].tiles.iter().find(|(s, _)| *s == surface) else {
				continue;
			};
			let origin = self.scenes[i].output.current_location();
			let Some(x11) = self.xwayland.find_by_surface(&surface).cloned() else {
				continue;
			};
			if let Err(error) = x11.configure(Some(smithay::utils::Rectangle::new(
				(origin.x + rect.x, origin.y + rect.y).into(),
				(rect.w, rect.h).into(),
			))) {
				eprintln!("failed to configure X11 window: {error}");
			}
		}
	}
	pub fn done(&self, time: u32) {
		self.scenes[0].callbacks().complete(time)
	}
	/// Consume both edges of a stand-alone VT shortcut, even if modifiers
	/// are released before the function key.
	pub fn vt_shortcut(&mut self, code: u32, pressed: bool) -> Option<i32> {
		let vt = match code {
			59..=68 => code - 58,
			87..=88 => code - 76,
			_ => return None,
		};
		let bit = 1u16 << vt;
		if pressed {
			let mods = self.seat.get_keyboard()?.modifier_state();
			if !mods.ctrl || !mods.alt {
				return None;
			}
			self.intercepted_vts |= bit;
		} else if self.intercepted_vts & bit != 0 {
			self.intercepted_vts &= !bit;
		} else {
			return None;
		}
		Some(vt as i32)
	}
	pub fn key(&mut self, code: u32, pressed: bool, time: u32) {
		self.device_key(code, pressed, time, false);
	}
	pub fn select_layout(&mut self, selection: crate::keyboard::Selection) -> bool {
		let Some(keyboard) = self.seat.get_keyboard() else {
			return false;
		};
		let current = keyboard.modifier_state().serialized.layout_effective;
		let target = selection.target(current);
		if target != current {
			keyboard.with_xkb_state(self, |mut state| {
				state.set_layout(smithay::input::keyboard::Layout(target))
			});
			if keyboard.modifier_state().serialized.layout_effective != target {
				return false;
			}
			// Swap both preferences so the active device retains this layout on its next key.
			self.layouts.swap();
		}
		true
	}
	pub fn device_key(&mut self, code: u32, pressed: bool, time: u32, us_first: bool) {
		self.idle.activity(std::time::Instant::now());
		use smithay::backend::input::KeyState;
		if let Some(k) = self.seat.get_keyboard() {
			let mods = k.modifier_state();
			// A shortcut can start the locker before its key is released.
			// Drain held keys across that focus change without starting new actions.
			if !pressed || !self.is_locked() {
				let (handled, action) =
					self.shortcuts
						.intercept(code, pressed, mods, self.standalone);
				if let Some(action) = action {
					self.perform(action);
				}
				if handled {
					return;
				}
			}
			let shortcut = mods.logo
				&& !mods.ctrl
				&& !mods.alt && !mods.shift
				&& !mods.iso_level3_shift
				&& !mods.iso_level5_shift;
			let consumed = self.layouts.intercept(code, pressed, shortcut);
			let group = self.layouts.group(us_first);
			if pressed && mods.serialized.layout_effective != group {
				k.with_xkb_state(self, |mut state| {
					state.set_layout(smithay::input::keyboard::Layout(group));
				});
			}
			if consumed {
				return;
			}
			k.input::<(), _>(
				self,
				(code + 8).into(),
				if pressed {
					KeyState::Pressed
				} else {
					KeyState::Released
				},
				SERIAL_COUNTER.next_serial(),
				time,
				|_, _, _| FilterResult::Forward,
			);
		}
	}
}
fn valid(w: usize, h: usize, stride: usize, start: usize, len: usize) -> bool {
	(1..=8192).contains(&w)
		&& (1..=8192).contains(&h)
		&& stride >= w * 4
		&& stride
			.checked_mul(h - 1)
			.and_then(|v| v.checked_add(start))
			.and_then(|v| v.checked_add(w * 4))
			.is_some_and(|end| end <= len)
}
#[test]
fn validates_padded_buffers() {
	assert!(valid(2, 2, 12, 4, 24));
	assert!(!valid(2, 2, 12, 4, 23));
	assert!(!valid(2, 2, 7, 0, 24));
	assert!(!valid(2, 2, 12, usize::MAX, 24));
	assert!(!valid(2, 0, 12, 0, 24));
}

#[cfg(test)]
#[path = "terminal_test.rs"]
mod terminal_test;

impl App {
	pub fn pointer_motion(&mut self, position: Option<(f64, f64)>, time: u32) {
		self.motion_with_delta(position, time, None);
	}

	pub fn motion_with_delta(
		&mut self,
		position: Option<(f64, f64)>,
		time: u32,
		delta: Option<smithay::input::pointer::RelativeMotionEvent>,
	) {
		self.idle.activity(std::time::Instant::now());
		let dragging = !self.is_locked() && position.is_some_and(|pos| self.float_motion(pos));
		if dragging {
			self.release_constraint();
		}
		let position = if !dragging && let Some(pos) = position {
			let Some(pos) = self.constrain_motion(pos, delta.as_ref()) else {
				return;
			};
			Some(pos)
		} else {
			position
		};
		self.route_pointer(position, time, !dragging, delta);
	}

	// Scene changes can move a window under a stationary pointer. Preserve
	// keyboard focus on other outputs and let Smithay handle active grabs.
	pub fn refresh_pointer(&mut self) {
		if !self.standalone {
			return;
		}
		let (x, y) = self.pointer_position();
		let x = x.min(f64::from(self.output_size().0.saturating_sub(1)));
		let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
		let time = (now.tv_sec * 1000 + now.tv_nsec / 1_000_000) as u32;
		self.route_pointer(Some((x, y)), time, false, None);
	}

	fn route_pointer(
		&mut self,
		position: Option<(f64, f64)>,
		time: u32,
		follow: bool,
		delta: Option<smithay::input::pointer::RelativeMotionEvent>,
	) {
		use smithay::input::pointer::MotionEvent;
		let Some(p) = self.seat.get_pointer() else {
			return;
		};
		let (position, focus) = match position {
			Some((x, y)) => {
				let scene = self.at_x(x);
				let y = y.min(f64::from(scene.size.1 - 1));
				let hit = if self.is_locked() {
					self.lock_hit(x, y)
				} else {
					scene.hit(x, y, &self.window_children)
				};
				(Some((x, y)), hit.map(|(s, origin)| (s, origin.into())))
			}
			None => (None, None),
		};
		if self.standalone
			&& follow && let Some((surface, _)) = &focus
		{
			self.follow_window(&Self::input_root(surface));
		}
		let prev_location = p.current_location();
		let location = position
			.map(Into::into)
			.unwrap_or_else(|| p.current_location());
		// Route through Smithay after motion updates the effective grab focus.
		let relative = delta.filter(|_| !self.is_locked() && follow);
		let relative_focus = relative.as_ref().and_then(|_| focus.clone());
		let focus_origin = focus.as_ref().map(|(s, o)| (s.clone(), *o));
		p.motion(
			self,
			focus,
			&MotionEvent {
				location,
				time,
				serial: SERIAL_COUNTER.next_serial(),
			},
		);
		if let Some(event) = relative {
			p.relative_motion(self, relative_focus, &event);
		}
		p.frame(self);
		// Use the actual pointer focus after grabs. Never expose lock input.
		let recipient = if self.is_locked() || position.is_none() {
			None
		} else {
			p.current_focus()
		};
		if self.standalone
			&& !self.floating.dragging()
			&& let Some(s) = &recipient
		{
			self.activate_constraint(&p, s);
		}
		let local = recipient.as_ref().and_then(|target| {
			focus_origin.as_ref().and_then(|(s, origin)| {
				(s == target).then_some((location.x - origin.x, location.y - origin.y))
			})
		});
		self.light.publish(recipient, location.x, location.y, local);
		if self.standalone
			&& !self.is_locked()
			&& position.is_some()
			&& (location.x != prev_location.x || location.y != prev_location.y)
		{
			let ox = f64::from(self.at_x(location.x).output.current_location().x);
			let idx = self
				.scenes
				.iter()
				.rposition(|s| s.enabled && location.x >= f64::from(s.output.current_location().x))
				.unwrap_or(0);
			let scene = &mut self.scenes[idx];
			if !(scene.fullscreen && scene.tiles.len() == 1) {
				let lx = location.x - ox;
				let ly = location.y;
				let reach = 140.0;
				let hit: Vec<WlSurface> = scene
					.tiles
					.iter()
					.filter(|(_, r)| pointer_near_border(lx, ly, *r, reach))
					.map(|(s, _)| s.clone())
					.collect();
				// Redraw any tile that just exited the border band one final
				// time so its last rim glint is erased cleanly instead of stuck.
				let prev = std::mem::replace(&mut self.rim_active, hit.clone());
				// On an output cross, `prev` holds the previous output's
				// tiles; only tiles of this scene may mark it rim_dirty.
				let scene_tiles: Vec<WlSurface> = self.scenes[idx]
					.tiles
					.iter()
					.map(|(s, _)| s.clone())
					.collect();
				let exiting: Vec<WlSurface> = prev
					.into_iter()
					.filter(|s| !hit.contains(s) && scene_tiles.contains(s))
					.collect();
				if !hit.is_empty() || !exiting.is_empty() {
					let scene = &mut self.scenes[idx];
					// Only mark `rim_dirty` — never `scene.dirty` / `invalidate()` —
					// so moving the cursor near a border never forces a full-output
					// repaint or wakes up rshell with frame callbacks.
					scene.rim_dirty = true;
					for surface in hit.into_iter().chain(exiting) {
						if !scene.rim_tiles.contains(&surface) {
							scene.rim_tiles.push(surface);
						}
					}
				}
			}
		}
		self.sync_cursor_capture_at(Some((location.x, location.y)));
	}
	pub fn pointer_position(&self) -> (f64, f64) {
		self.seat
			.get_pointer()
			.map(|p| {
				let pos = p.current_location();
				(pos.x, pos.y)
			})
			.unwrap_or_default()
	}
	pub fn pointer_button(&mut self, button: u32, pressed: bool, time: u32) {
		self.idle.activity(std::time::Instant::now());
		use smithay::{backend::input::ButtonState, input::pointer::ButtonEvent};
		let Some(p) = self.seat.get_pointer() else {
			return;
		};
		// A commit can move a child or change geometry under a stationary pointer.
		if self.standalone && pressed && !p.is_grabbed() && !self.is_locked() {
			self.refresh_pointer();
		}
		if self.standalone && !self.is_locked() && self.float_button(button, pressed) {
			return;
		}
		if self.standalone && pressed && !p.is_grabbed() {
			self.click_focus();
		}
		let state = if pressed {
			ButtonState::Pressed
		} else {
			ButtonState::Released
		};
		p.button(
			self,
			&ButtonEvent {
				serial: SERIAL_COUNTER.next_serial(),
				time,
				button,
				state,
			},
		);
		p.frame(self);
		// A popup grab can end on this click and hand keyboard focus to its panel.
		if self.standalone {
			self.sync_focus();
		}
	}
	pub fn pointer_axis(&mut self, frame: smithay::input::pointer::AxisFrame) {
		self.idle.activity(std::time::Instant::now());
		if self.standalone
			&& !self.is_locked()
			&& let Some((_, units)) = frame.v120
			&& units != 0
			&& let Some(k) = self.seat.get_keyboard()
		{
			let m = k.modifier_state();
			if m.logo && !m.shift && !m.alt && !m.ctrl {
				let steps = self.strip.wheel_steps(units);
				if steps != 0 {
					self.navigate(crate::workspace::Navigation::Step(steps), false);
				}
				return;
			}
		}
		if let Some(p) = self.seat.get_pointer() {
			p.axis(self, frame);
			p.frame(self);
		}
	}
	pub fn input(&mut self, event: &winit::event::WindowEvent, time: u32) {
		use winit::{
			event::{ElementState, MouseButton, WindowEvent as E},
			platform::scancode::PhysicalKeyExtScancode,
		};
		match event {
			E::KeyboardInput { event, .. } if !event.repeat => {
				if let Some(code) = event.physical_key.to_scancode() {
					self.key(code, event.state == ElementState::Pressed, time)
				}
			}
			E::CursorMoved { position, .. } => {
				self.pointer_motion(Some((position.x, position.y)), time)
			}
			E::CursorLeft { .. } => {
				self.scroll = Default::default();
				self.pointer_motion(None, time);
			}
			E::MouseWheel { delta, phase, .. } => {
				if let Some(frame) = self.scroll.event(*delta, *phase, time) {
					self.pointer_axis(frame);
				}
			}
			E::MouseInput { button, state, .. } => {
				let button = match button {
					MouseButton::Left => 272,
					MouseButton::Right => 273,
					MouseButton::Middle => 274,
					MouseButton::Back => 275,
					MouseButton::Forward => 276,
					_ => return,
				};
				self.pointer_button(button, *state == ElementState::Pressed, time);
			}
			_ => {}
		}
	}
}

pub(crate) fn copy_shm(
	buffer: &wl_buffer::WlBuffer,
	previous: Option<(u32, u32, Vec<u8>)>,
) -> Option<(u32, u32, Vec<u8>)> {
	smithay::wayland::shm::with_buffer_contents(buffer, |ptr, len, d| {
		let (w, h, stride, start) = (
			usize::try_from(d.width).ok()?,
			usize::try_from(d.height).ok()?,
			usize::try_from(d.stride).ok()?,
			usize::try_from(d.offset).ok()?,
		);
		let row = w.checked_mul(4)?;
		if !valid(w, h, stride, start, len) {
			return None;
		}
		let mut data = previous.map(|(_, _, data)| data).unwrap_or_default();
		data.resize(row * h, 0);
		for (i, dst) in data.chunks_exact_mut(row).enumerate() {
			// SAFETY: valid bounds every row inside the pool. Copy within Smithay's
			// guarded mapping callback without creating a slice into client memory.
			unsafe {
				std::ptr::copy_nonoverlapping(ptr.add(start + i * stride), dst.as_mut_ptr(), row)
			}
		}
		Some((w as u32, h as u32, data))
	})
	.ok()
	.flatten()
}

impl App {
	pub(crate) fn is_window_surface(&self, surface: &WlSurface) -> bool {
		smithay::wayland::compositor::get_role(surface)
			== Some(smithay::wayland::shell::xdg::XDG_TOPLEVEL_ROLE)
			|| self.xwayland.is_x11_surface(surface)
	}

	pub(crate) fn window_surfaces(&self) -> Vec<WlSurface> {
		self.xdg_shell_state
			.toplevel_surfaces()
			.iter()
			.map(|t| t.wl_surface().clone())
			.chain(self.xwayland.surfaces())
			.collect()
	}

	pub(crate) fn window_parent(&self, surface: &WlSurface) -> Option<WlSurface> {
		if let Some(top) = self
			.xdg_shell_state
			.toplevel_surfaces()
			.iter()
			.find(|t| t.wl_surface() == surface)
		{
			return top.parent();
		}
		self.xwayland.parent_surface(surface)
	}

	pub(crate) fn send_window_close(&self, surface: &WlSurface) -> bool {
		if let Some(top) = self
			.xdg_shell_state
			.toplevel_surfaces()
			.iter()
			.find(|t| t.wl_surface() == surface)
		{
			top.send_close();
			return true;
		}
		if let Some(x11) = self.xwayland.find_by_surface(surface).cloned() {
			if let Err(error) = x11.close() {
				eprintln!("failed to close X11 window: {error}");
			}
			return true;
		}
		false
	}

	pub(crate) fn set_window_fullscreen(&mut self, surface: &WlSurface, enabled: bool) {
		if let Some(top) = self
			.xdg_shell_state
			.toplevel_surfaces()
			.iter()
			.find(|t| t.wl_surface() == surface)
			.cloned()
		{
			self.set_fullscreen(&top, enabled);
			return;
		}
		let Some(x11) = self.xwayland.find_by_surface(surface).cloned() else {
			return;
		};
		self.popups_dismiss(surface);
		self.fullscreen.retain(|s| s != surface);
		if enabled {
			self.fullscreen.push(surface.clone());
		}
		let focused = self
			.seat
			.get_keyboard()
			.and_then(|k| k.current_focus())
			.map(|s| self.popup_root_of(&s));
		self.windows
			.sync_management(focused.as_ref(), &self.fullscreen);
		let i = self.scene_index(surface);
		if enabled
			&& self.scenes[i].contains(surface)
			&& self.scenes[i].mapped.as_ref() != Some(surface)
			&& let Some(index) = self.parked.iter().position(|p| p.surface == *surface)
		{
			let next = self.parked.remove(index);
			if let Some(old) = self.scenes[i].park(self.strip.at(i)) {
				self.parked.push(old);
			}
			self.scenes[i].show(next);
		}
		if let Err(error) = x11.set_fullscreen(enabled) {
			eprintln!("failed to set X11 fullscreen: {error}");
		}
		self.configure_windows();
		self.sync_focus();
		self.refresh_pointer();
	}

	pub(crate) fn set_window_resizing(&self, surface: &WlSurface, active: bool) {
		if let Some(top) = self
			.xdg_shell_state
			.toplevel_surfaces()
			.iter()
			.find(|t| t.wl_surface() == surface)
		{
			top.with_pending_state(|state| {
				if active {
					state.states.set(xdg_toplevel::State::Resizing);
				} else {
					state.states.unset(xdg_toplevel::State::Resizing);
				}
			});
			top.send_pending_configure();
		}
	}

	pub(crate) fn set_window_activated(&self, surface: &WlSurface, active: bool) {
		if let Some(top) = self
			.xdg_shell_state
			.toplevel_surfaces()
			.iter()
			.find(|t| t.wl_surface() == surface)
		{
			top.with_pending_state(|state| {
				if active {
					state.states.set(xdg_toplevel::State::Activated);
				} else {
					state.states.unset(xdg_toplevel::State::Activated);
				}
			});
			top.send_pending_configure();
			return;
		}
		if let Some(x11) = self.xwayland.find_by_surface(surface).cloned()
			&& let Err(error) = x11.set_activated(active)
		{
			eprintln!("failed to set X11 activation: {error}");
		}
	}

	pub(crate) fn map_x11_surface(&mut self, surface: &WlSurface) {
		if self.scenes.iter().any(|s| s.contains(surface))
			|| self.parked.iter().any(|p| p.surface == *surface)
		{
			return;
		}
		let mut i = self.scene_index(surface);
		i = self.map_output(surface, i);
		if self.scenes.iter().any(|s| s.contains(surface))
			|| self.parked.iter().any(|p| p.surface == *surface)
		{
			return;
		}
		self.scenes[i].output.enter(surface);
		if self.scenes[i].mapped.as_ref() != Some(surface) {
			if let Some(old) = self.scenes[i].park(self.strip.at(i)) {
				self.parked.push(old);
			}
			self.scenes[i].mapped = Some(surface.clone());
			if let Some((title, app_id)) = self.xwayland.title_and_class(surface) {
				self.windows
					.map_x11(surface, &title, &app_id, self.fullscreen.contains(surface));
			}
			self.scenes[i].gamescope = self
				.windows
				.get(surface)
				.is_some_and(|w| crate::gamescope::is_gamescope(&w.app_id));
			self.scenes[i].update_gamescope_coverage(&self.window_children);
			self.scenes[i].scale.notify(surface);
		}
		self.configure_windows();
		self.focus_window(Some(surface.clone()));
	}

	pub(crate) fn unmap_window_surface(&mut self, surface: &WlSurface) {
		self.unmap(surface);
	}

	pub(crate) fn set_fullscreen(&mut self, top: &ToplevelSurface, enabled: bool) {
		let surface = top.wl_surface();
		self.popups_dismiss(surface);
		self.fullscreen.retain(|s| s != surface);
		if enabled {
			self.fullscreen.push(surface.clone());
		}
		let focused = self
			.seat
			.get_keyboard()
			.and_then(|k| k.current_focus())
			.map(|s| self.popup_root_of(&s));
		self.windows
			.sync_management(focused.as_ref(), &self.fullscreen);
		let i = self.scene_index(surface);
		if enabled
			&& self.scenes[i].contains(surface)
			&& self.scenes[i].mapped.as_ref() != Some(surface)
			&& let Some(index) = self.parked.iter().position(|p| p.surface == *surface)
		{
			let next = self.parked.remove(index);
			if let Some(old) = self.scenes[i].park(self.strip.at(i)) {
				self.parked.push(old);
			}
			self.scenes[i].show(next);
		}
		let size = self.scenes[i]
			.tiles
			.iter()
			.find(|(s, _)| s == surface)
			.map_or(self.scenes[i].size, |(_, r)| (r.w, r.h));
		top.with_pending_state(|state| {
			if enabled {
				state.states.set(xdg_toplevel::State::Fullscreen);
			} else {
				state.states.unset(xdg_toplevel::State::Fullscreen);
			}
			state.size = Some(size.into());
		});
		top.send_configure();
		self.configure_windows();
		self.sync_focus();
		self.refresh_pointer();
	}
	pub fn start_rshell(&self) {
		let shell = std::env::var_os("RCOMP_SHELL").unwrap_or_else(|| "rshell".into());
		self.shortcuts.launch_shell(shell);
	}

	fn perform(&mut self, action: crate::shortcuts::Action) {
		use crate::shortcuts::Action;
		match action {
			Action::Terminal => match std::env::var_os("RCOMP_TERMINAL") {
				Some(program) => self.shortcuts.launch(program, &[]),
				None => self.shortcuts.launch("ptyxis".into(), &["--standalone"]),
			},
			Action::Run(program, args) => self.shortcuts.launch(program.into(), args),
			Action::Gaming { move_focused } => self.toggle_gaming(move_focused),
			Action::Workspace(nav) => self.navigate(nav, false),
			Action::Cycle => self.cycle_window(),
			Action::ToggleFloating => self.toggle_floating(),
			Action::Close | Action::Fullscreen => {
				let Some(focus) = self.seat.get_keyboard().and_then(|k| k.current_focus()) else {
					return;
				};
				if action == Action::Close {
					self.send_window_close(&focus);
				} else {
					let is_fs = if let Some(top) = self
						.xdg_shell_state
						.toplevel_surfaces()
						.iter()
						.find(|t| *t.wl_surface() == focus)
					{
						top.with_pending_state(|s| {
							s.states.contains(xdg_toplevel::State::Fullscreen)
						})
					} else {
						self.fullscreen.contains(&focus)
					};
					self.set_window_fullscreen(&focus, !is_fs);
				}
			}
		}
	}
}

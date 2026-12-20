// Protocol delegates adapted from Smithay minimal.rs. See LICENSE.smithay.
use smithay::reexports::{wayland_protocols, wayland_server};
use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::compositor::{BufferAssignment, with_states};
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
		surface.with_pending_state(|state| {
			state.size = Some(self.size.into());
			state.states.set(xdg_toplevel::State::Activated);
		});
		surface.send_configure();
	}

	fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
		self.unmap(surface.wl_surface());
	}
	fn new_popup(&mut self, _surface: PopupSurface, _positioner: PositionerState) {}

	fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}

	fn reposition_request(
		&mut self,
		_surface: PopupSurface,
		_positioner: PositionerState,
		_token: u32,
	) {
	}
}

impl SelectionHandler for App {
	type SelectionUserData = ();
}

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
		reason = "Smithay requires a reference and every socket is registered with ClientState"
	)]
	fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
		&client
			.get_data::<ClientState>()
			.expect("all accepted connections use ClientState")
			.compositor_state
	}

	fn commit(&mut self, surface: &WlSurface) {
		self.attach(surface);
	}
}

impl ShmHandler for App {
	fn shm_state(&self) -> &ShmState {
		&self.shm_state
	}
}

impl SeatHandler for App {
	type KeyboardFocus = WlSurface;
	type PointerFocus = WlSurface;
	type TouchFocus = WlSurface;

	fn seat_state(&mut self) -> &mut SeatState<Self> {
		&mut self.seat_state
	}

	fn focus_changed(&mut self, _seat: &Seat<Self>, _focused: Option<&WlSurface>) {}
	fn cursor_image(
		&mut self,
		_seat: &Seat<Self>,
		_image: smithay::input::pointer::CursorImageStatus,
	) {
	}
}

use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
impl smithay::wayland::output::OutputHandler for App {}
smithay::delegate_output!(App);
pub struct App {
	pub scale: crate::scale::Scale,
	pub direct: Option<std::rc::Rc<crate::direct::Frame>>,
	pub standalone: bool,
	layouts: crate::keyboard::Layouts,
	intercepted_vts: u16,
	scroll: crate::scroll::Scroll,
	pub relay: Option<crate::relay::Relay>,
	pub dmabuf: smithay::wayland::dmabuf::DmabufState,
	pub dh: wayland_server::DisplayHandle,
	output: Output,
	compositor_state: CompositorState,
	xdg_shell_state: XdgShellState,
	shm_state: ShmState,
	seat_state: SeatState<Self>,
	data_device_state: DataDeviceState,

	seat: Seat<Self>,
	size: (i32, i32),
	pub dirty: bool,
	pub(crate) mapped: Option<WlSurface>,
	pub frame: Option<(u32, u32, Vec<u8>)>,
}
pub fn init() -> crate::Result<(Display<App>, App, ListeningSocket)> {
	let display: Display<App> = Display::new()?;
	let dh = display.handle();
	let output = Output::new(
		"nested-0".into(),
		PhysicalProperties {
			size: (0, 0).into(),
			subpixel: Subpixel::Unknown,
			make: "rcomp".into(),
			model: "nested".into(),
		},
	);
	output.create_global::<App>(&dh);

	let compositor_state = CompositorState::new::<App>(&dh);
	let shm_state = ShmState::new::<App>(&dh, vec![]);
	let mut seat_state = SeatState::new();
	let seat = seat_state.new_wl_seat(&dh, "winit");

	let mut state = {
		App {
			compositor_state,
			xdg_shell_state: XdgShellState::new::<App>(&dh),
			shm_state,
			seat_state,
			data_device_state: DataDeviceState::new::<App>(&dh),
			seat,
			dirty: false,
			scroll: Default::default(),
			intercepted_vts: 0,
			layouts: Default::default(),
			direct: None,
			standalone: false,
			scale: crate::scale::Scale::ONE,
			mapped: None,
			relay: None,
			dmabuf: smithay::wayland::dmabuf::DmabufState::new(),
			dh: dh.clone(),
			size: (800, 600),
			output,
			frame: None,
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
	Ok((display, state, ListeningSocket::bind_auto("rcomp", 0..32)?))
}
#[derive(Default)]
pub struct FrameCallbacks(Vec<wayland_server::protocol::wl_callback::WlCallback>);
impl FrameCallbacks {
	pub fn complete(self, time: u32) {
		for callback in self.0 {
			callback.done(time);
		}
	}
	fn collect(&mut self, surface: &wl_surface::WlSurface) {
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
	compositor_state: CompositorClientState,
}
impl ClientData for ClientState {
	fn initialized(&self, _client_id: ClientId) {}

	fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

// Macros used to delegate protocol handling to types in the app state.
delegate_xdg_shell!(App);
delegate_compositor!(App);
delegate_shm!(App);
delegate_seat!(App);
delegate_data_device!(App);

impl App {
	fn unmap(&mut self, surface: &WlSurface) {
		if self.mapped.as_ref() != Some(surface) {
			return;
		}
		self.mapped = None;
		self.direct = None;
		self.frame = None;
		self.dirty = true;
		if let Some(r) = &mut self.relay {
			r.hide()
		}
		if let Some(k) = self.seat.get_keyboard() {
			k.set_focus(self, None, SERIAL_COUNTER.next_serial());
		}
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
				self.unmap(surface);
			} else if self.mapped.as_ref() == Some(surface) {
				self.dirty = true;
			}
			return;
		};
		let top = self
			.xdg_shell_state
			.toplevel_surfaces()
			.iter()
			.any(|t| t.wl_surface() == surface);
		if top {
			self.output.enter(surface);
			self.dirty = true;
			if self.mapped.as_ref() != Some(surface) {
				self.mapped = Some(surface.clone());
				if let Some(k) = self.seat.get_keyboard() {
					k.set_focus(self, Some(surface.clone()), SERIAL_COUNTER.next_serial());
				}
			}
			if let Some(r) = &mut self.relay {
				if r.show(&buffer, &damage, plain) {
					self.dirty = false;
					self.frame = None;
					return;
				}
				r.hide();
			}
			if self.standalone {
				self.direct = crate::direct::Frame::attach(&buffer, plain, &self.direct);
				if self.direct.is_some() {
					self.frame = None;
					return;
				}
			}
			self.frame = smithay::wayland::shm::with_buffer_contents(&buffer, |ptr, len, d| {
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
				let mut data = self
					.frame
					.take()
					.map(|(_, _, data)| data)
					.unwrap_or_default();
				data.resize(row * h, 0);
				for (i, dst) in data.chunks_exact_mut(row).enumerate() {
					// SAFETY: valid bounds every row inside the pool. Copy within Smithay's
					// guarded mapping callback without creating a slice into client memory.
					unsafe {
						std::ptr::copy_nonoverlapping(
							ptr.add(start + i * stride),
							dst.as_mut_ptr(),
							row,
						)
					}
				}
				Some((w as u32, h as u32, data))
			})
			.ok()
			.flatten();
		}
		buffer.release();
	}
	pub fn output_size(&self) -> (u32, u32) {
		(self.size.0 as u32, self.size.1 as u32)
	}
	pub fn resize(&mut self, w: u32, h: u32) {
		self.set_mode(w, h, 60000)
	}
	pub fn set_mode(&mut self, w: u32, h: u32, refresh: i32) {
		self.size = (self.scale.logical(w), self.scale.logical(h));
		let mode = Mode {
			size: (w as i32, h as i32).into(),
			refresh,
		};
		let old = self.output.current_mode();
		self.output.change_current_state(
			Some(mode),
			None,
			Some(smithay::output::Scale::Fractional(self.scale.factor())),
			None,
		);
		self.output.set_preferred(mode);
		if let Some(old) = old
			&& old != mode
		{
			self.output.delete_mode(old);
		}
		for t in self.xdg_shell_state.toplevel_surfaces() {
			if self.standalone {
				self.scale.notify(t.wl_surface());
			}
			t.with_pending_state(|s| s.size = Some(self.size.into()));
			t.send_pending_configure();
		}
	}
	pub fn take_callbacks(&self) -> FrameCallbacks {
		let mut callbacks = FrameCallbacks::default();
		for t in self.xdg_shell_state.toplevel_surfaces() {
			callbacks.collect(t.wl_surface());
		}
		callbacks
	}
	pub fn done(&self, time: u32) {
		self.take_callbacks().complete(time)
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
	pub fn device_key(&mut self, code: u32, pressed: bool, time: u32, us_first: bool) {
		use smithay::backend::input::KeyState;
		if let Some(k) = self.seat.get_keyboard() {
			let mods = k.modifier_state();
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
		use smithay::input::pointer::MotionEvent;
		let Some(p) = self.seat.get_pointer() else {
			return;
		};
		let focus = position
			.and_then(|_| self.mapped.clone())
			.map(|s| (s, (0., 0.).into()));
		let location = position
			.map(Into::into)
			.unwrap_or_else(|| p.current_location());
		p.motion(
			self,
			focus,
			&MotionEvent {
				location,
				time,
				serial: SERIAL_COUNTER.next_serial(),
			},
		);
		p.frame(self);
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
		use smithay::{backend::input::ButtonState, input::pointer::ButtonEvent};
		let Some(p) = self.seat.get_pointer() else {
			return;
		};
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
	}
	pub fn pointer_axis(&mut self, frame: smithay::input::pointer::AxisFrame) {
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

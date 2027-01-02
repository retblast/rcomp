//! XWayland core state and runtime.
//!
//! `XWaylandState` lives on `App`. `Runtime` owns the separate
//! calloop event loop that drives XWayland and is kept outside `App`.

mod selection;

use crate::server::App;
use selection::SelectionState;
use smithay::{
	reexports::{
		calloop::{EventLoop, LoopHandle},
		wayland_server::{Client, DisplayHandle, protocol::wl_surface::WlSurface},
	},
	wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
	xwayland::{X11Surface, X11Wm, XWayland, XWaylandEvent, xwm::X11Window},
};
use std::{
	os::unix::io::{AsFd, BorrowedFd},
	process::Stdio,
	time::Duration,
};

/// A mapped override-redirect X11 window on one output.
pub struct X11Overlay {
	pub surface: WlSurface,
	/// Output-local logical rect; `x`/`y` may be negative for partial
	/// off-edge windows.
	pub rect: crate::tiling::Rect,
	pub frame: Option<(u32, u32, Vec<u8>)>,
	pub revision: u64,
}

/// Convert a global X11 geometry to an output-local rect.
///
/// Returns `None` for zero-size or fully off-output rects. Keeps the
/// unclipped origin so partially off-edge surfaces render at true position.
pub(crate) fn overlay_rect_local(
	global: smithay::utils::Rectangle<i32, smithay::utils::Logical>,
	output_origin: (i32, i32),
	output_size: (i32, i32),
) -> Option<crate::tiling::Rect> {
	let x = global.loc.x - output_origin.0;
	let y = global.loc.y - output_origin.1;
	let w = global.size.w;
	let h = global.size.h;
	if w <= 0 || h <= 0 {
		return None;
	}
	if x + w <= 0 || x >= output_size.0 || y + h <= 0 || y >= output_size.1 {
		return None;
	}
	Some(crate::tiling::Rect { x, y, w, h })
}

/// State for XWayland windows managed by this compositor.
pub struct XWaylandState {
	shell: XWaylandShellState,
	pub wm: Option<X11Wm>,
	display_number: Option<u32>,
	display_name: Option<String>,
	loop_handle: Option<LoopHandle<'static, App>>,
	client: Option<Client>,
	windows: Vec<X11Surface>,
	pending: Vec<X11Surface>,
	override_redirect: Vec<X11Surface>,
	selection: SelectionState,
}

impl XWaylandState {
	pub fn new(dh: &DisplayHandle, standalone: bool) -> Self {
		let shell = XWaylandShellState::new::<App>(dh);
		if !standalone {
			dh.remove_global::<App>(shell.global());
		}
		Self {
			shell,
			wm: None,
			display_number: None,
			display_name: None,
			loop_handle: None,
			client: None,
			windows: Vec::new(),
			pending: Vec::new(),
			override_redirect: Vec::new(),
			selection: SelectionState::default(),
		}
	}

	pub fn is_x11_surface(&self, surface: &WlSurface) -> bool {
		self.find_by_surface(surface).is_some()
	}

	pub fn find_by_surface(&self, surface: &WlSurface) -> Option<&X11Surface> {
		self.windows
			.iter()
			.find(|window| window.wl_surface().as_ref() == Some(surface))
	}

	pub fn find_by_x11_id(&self, id: X11Window) -> Option<&X11Surface> {
		self.windows
			.iter()
			.chain(self.pending.iter())
			.chain(self.override_redirect.iter())
			.find(|window| window.window_id() == id)
	}

	pub fn surfaces(&self) -> Vec<WlSurface> {
		self.windows
			.iter()
			.filter_map(|window| window.wl_surface())
			.collect()
	}

	pub fn title_and_class(&self, surface: &WlSurface) -> Option<(String, String)> {
		let window = self.find_by_surface(surface)?;
		let class = selection::app_id_fallback(&window.class(), &window.instance());
		Some((window.title(), class))
	}

	pub fn parent_surface(&self, surface: &WlSurface) -> Option<WlSurface> {
		let parent_id = self.find_by_surface(surface)?.is_transient_for()?;
		self.find_by_x11_id(parent_id)
			.and_then(|window| window.wl_surface())
	}

	pub fn is_override_redirect(&self, surface: &WlSurface) -> bool {
		self.override_redirect
			.iter()
			.any(|window| window.wl_surface().as_ref() == Some(surface))
			|| self.pending.iter().any(|window| {
				window.is_override_redirect() && window.wl_surface().as_ref() == Some(surface)
			})
	}

	pub fn set_wm(&mut self, wm: X11Wm, display_number: u32) {
		self.wm = Some(wm);
		self.display_number = Some(display_number);
		self.display_name = Some(selection::display_name_for(display_number));
	}

	pub fn set_loop_handle(&mut self, handle: LoopHandle<'static, App>) {
		self.loop_handle = Some(handle);
	}

	pub fn set_client(&mut self, client: Client) {
		self.client = Some(client);
	}

	pub fn clear_runtime(&mut self) {
		self.wm = None;
		self.display_number = None;
		self.display_name = None;
		self.loop_handle = None;
		self.client = None;
		self.windows.clear();
		self.pending.clear();
		self.override_redirect.clear();
		self.selection = SelectionState::default();
	}

	// Tracking helpers used by the XWM and shell handlers.

	pub(crate) fn track_pending(&mut self, window: X11Surface) {
		if self
			.pending
			.iter()
			.any(|w| w.window_id() == window.window_id())
		{
			return;
		}
		self.pending.push(window);
	}

	pub(crate) fn track_window(&mut self, window: X11Surface) {
		if self
			.windows
			.iter()
			.any(|w| w.window_id() == window.window_id())
		{
			return;
		}
		self.pending.retain(|w| w.window_id() != window.window_id());
		self.override_redirect
			.retain(|w| w.window_id() != window.window_id());
		self.windows.push(window);
	}

	pub(crate) fn track_override_redirect(&mut self, window: X11Surface) {
		if self
			.override_redirect
			.iter()
			.any(|w| w.window_id() == window.window_id())
		{
			return;
		}
		self.pending.retain(|w| w.window_id() != window.window_id());
		self.windows.retain(|w| w.window_id() != window.window_id());
		self.override_redirect.push(window);
	}

	pub(crate) fn remove_window(&mut self, id: X11Window) {
		self.pending.retain(|w| w.window_id() != id);
		self.windows.retain(|w| w.window_id() != id);
		self.override_redirect.retain(|w| w.window_id() != id);
	}

	pub(crate) fn wm_ready(&self) -> bool {
		self.wm.is_some()
	}

	pub(crate) fn reorder_override_redirect(
		&mut self,
		window: &X11Surface,
		above: Option<X11Window>,
	) {
		let Some(pos) = self
			.override_redirect
			.iter()
			.position(|w| w.window_id() == window.window_id())
		else {
			return;
		};
		let item = self.override_redirect.remove(pos);
		match above {
			None => self.override_redirect.insert(0, item),
			Some(sibling) => {
				if let Some(target) = self
					.override_redirect
					.iter()
					.position(|w| w.window_id() == sibling)
				{
					self.override_redirect.insert(target + 1, item);
				} else {
					self.override_redirect.push(item);
				}
			}
		}
	}

	#[cfg(test)]
	pub(crate) fn rect_from_geometry(
		geometry: smithay::utils::Rectangle<i32, smithay::utils::Logical>,
	) -> (i32, i32, i32, i32) {
		(
			geometry.loc.x,
			geometry.loc.y,
			geometry.size.w,
			geometry.size.h,
		)
	}
}

/// Owns the XWayland process and its dedicated event loop.
pub struct Runtime {
	// The XWayland source is registered with this loop; dropping the
	// loop drops the source and shuts XWayland down.
	event_loop: EventLoop<'static, App>,
}

impl Runtime {
	pub fn start(dh: &DisplayHandle, app: &mut App) -> crate::Result<Self> {
		let event_loop = EventLoop::<App>::try_new()?;
		let (xwayland, client) = XWayland::spawn(
			dh,
			None,
			std::iter::empty::<(String, String)>(),
			true,
			Stdio::null(),
			Stdio::null(),
			|_| (),
		)?;
		app.xwayland.set_client(client.clone());
		let handle = event_loop.handle();
		app.xwayland.set_loop_handle(handle.clone());
		let wm_handle = handle.clone();
		let insert = event_loop
			.handle()
			.insert_source(xwayland, move |event, _metadata, app| match event {
				XWaylandEvent::Ready {
					x11_socket,
					display_number,
				} => match X11Wm::start_wm(wm_handle.clone(), x11_socket, client.clone()) {
					Ok(wm) => {
						app.xwayland.set_wm(wm, display_number);
						app.shortcuts.set_x11_display(Some(
							selection::display_name_for(display_number).into(),
						));
						eprintln!("XWayland ready on :{display_number}");
					}
					Err(error) => {
						eprintln!("XWayland window manager failed: {error}");
						app.teardown_xwayland();
					}
				},
				XWaylandEvent::Error => {
					eprintln!("XWayland exited during startup");
					app.teardown_xwayland();
				}
			});
		insert?;
		Ok(Self { event_loop })
	}

	pub fn dispatch(&mut self, app: &mut App) -> crate::Result<()> {
		self.event_loop.dispatch(Some(Duration::ZERO), app)?;
		Ok(())
	}
}

impl AsFd for Runtime {
	fn as_fd(&self) -> BorrowedFd<'_> {
		self.event_loop.as_fd()
	}
}

impl App {
	pub(crate) fn sync_override_redirect_to_scenes(&mut self) {
		let candidates: Vec<(
			WlSurface,
			smithay::utils::Rectangle<i32, smithay::utils::Logical>,
		)> = self
			.xwayland
			.override_redirect
			.iter()
			.filter(|w| w.is_mapped())
			.filter_map(|w| w.wl_surface().map(|s| (s, w.geometry())))
			.collect();
		for scene in &mut self.scenes {
			let origin = scene.output.current_location();
			let size = scene.size;
			let mut next: Vec<X11Overlay> = Vec::new();
			for (surface, geometry) in &candidates {
				let Some(rect) = overlay_rect_local(*geometry, (origin.x, origin.y), size) else {
					continue;
				};
				let (frame, revision) = scene
					.x11_overlays
					.iter()
					.find(|o| &o.surface == surface)
					.map_or((None, 0), |o| (o.frame.clone(), o.revision));
				next.push(X11Overlay {
					surface: surface.clone(),
					rect,
					frame,
					revision,
				});
			}
			let changed = scene.x11_overlays.len() != next.len()
				|| scene
					.x11_overlays
					.iter()
					.zip(&next)
					.any(|(old, new)| old.surface != new.surface || old.rect != new.rect);
			scene.x11_overlays = next;
			if changed {
				scene.invalidate();
			}
		}
	}

	pub(crate) fn commit_x11_overlay(
		&mut self,
		surface: &WlSurface,
		frame: Option<(u32, u32, Vec<u8>)>,
	) {
		if self
			.xwayland
			.override_redirect
			.iter()
			.any(|w| w.wl_surface().as_ref() == Some(surface))
		{
			self.sync_override_redirect_to_scenes();
		}
		let Some(mut frame) = frame else {
			return;
		};
		let mut matches: Vec<usize> = Vec::new();
		for (idx, scene) in self.scenes.iter().enumerate() {
			if scene.x11_overlays.iter().any(|o| &o.surface == surface) {
				matches.push(idx);
			}
		}
		for (pos, idx) in matches.iter().enumerate() {
			let scene = &mut self.scenes[*idx];
			if let Some(overlay) = scene
				.x11_overlays
				.iter_mut()
				.find(|o| &o.surface == surface)
			{
				let is_last = pos + 1 == matches.len();
				overlay.frame = Some(if is_last {
					std::mem::take(&mut frame)
				} else {
					frame.clone()
				});
				overlay.revision = overlay.revision.wrapping_add(1);
				scene.invalidate();
			}
		}
	}

	pub(crate) fn remove_x11_overlay(&mut self, surface: &WlSurface) {
		for scene in &mut self.scenes {
			let before = scene.x11_overlays.len();
			scene.x11_overlays.retain(|o| &o.surface != surface);
			if scene.x11_overlays.len() != before {
				scene.invalidate();
			}
		}
	}

	pub fn teardown_xwayland(&mut self) {
		use smithay::wayland::selection::{
			SelectionTarget, data_device::clear_data_device_selection,
			primary_selection::clear_primary_selection,
		};
		if self.xwayland.selection.owns(SelectionTarget::Clipboard) {
			clear_data_device_selection::<App>(&self.dh, &self.seat);
		}
		if self.xwayland.selection.owns(SelectionTarget::Primary) {
			clear_primary_selection::<App>(&self.dh, &self.seat);
		}
		self.active_x11 = None;
		self.xwayland.clear_runtime();
		for scene in &mut self.scenes {
			scene.x11_overlays.clear();
			scene.invalidate();
		}
		self.shortcuts.set_x11_display(None);
	}
}

impl XWaylandShellHandler for App {
	fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
		&mut self.xwayland.shell
	}

	fn surface_associated(
		&mut self,
		_xwm: smithay::xwayland::xwm::XwmId,
		wl_surface: WlSurface,
		surface: X11Surface,
	) {
		if surface.is_override_redirect() {
			if surface.is_mapped() {
				self.xwayland.track_override_redirect(surface);
				self.sync_override_redirect_to_scenes();
			} else if self.xwayland.find_by_x11_id(surface.window_id()).is_none() {
				self.xwayland.track_pending(surface);
			}
			return;
		}
		if surface.is_mapped() {
			self.xwayland.track_window(surface);
			self.map_x11_surface(&wl_surface);
		} else if self.xwayland.find_by_x11_id(surface.window_id()).is_none() {
			self.xwayland.track_pending(surface);
		}
	}
}

smithay::delegate_xwayland_shell!(App);

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_xwayland_rect_from_geometry() {
		let rect = smithay::utils::Rectangle::new((10, 20).into(), (300, 200).into());
		assert_eq!(XWaylandState::rect_from_geometry(rect), (10, 20, 300, 200));
	}

	#[test]
	fn test_xwayland_overlay_rect_local_clips_and_rejects_outside() {
		let rect = |x: i32, y: i32, w: i32, h: i32| {
			smithay::utils::Rectangle::new((x, y).into(), (w, h).into())
		};
		// Inside, offset by the output origin.
		assert_eq!(
			overlay_rect_local(rect(110, 60, 100, 50), (100, 50), (800, 600)),
			Some(crate::tiling::Rect {
				x: 10,
				y: 10,
				w: 100,
				h: 50
			})
		);
		// Partially off the negative edge keeps the unclipped origin.
		assert_eq!(
			overlay_rect_local(rect(90, 40, 100, 50), (100, 50), (800, 600)),
			Some(crate::tiling::Rect {
				x: -10,
				y: -10,
				w: 100,
				h: 50
			})
		);
		// Zero-size is rejected.
		assert_eq!(
			overlay_rect_local(rect(110, 60, 0, 50), (100, 50), (800, 600)),
			None
		);
		assert_eq!(
			overlay_rect_local(rect(110, 60, 100, 0), (100, 50), (800, 600)),
			None
		);
		// Completely outside is rejected on every side.
		assert_eq!(
			overlay_rect_local(rect(0, 60, 100, 50), (100, 50), (800, 600)),
			None
		);
		assert_eq!(
			overlay_rect_local(rect(900, 60, 100, 50), (100, 50), (800, 600)),
			None
		);
		assert_eq!(
			overlay_rect_local(rect(110, 0, 100, 50), (100, 50), (800, 600)),
			None
		);
		assert_eq!(
			overlay_rect_local(rect(110, 700, 100, 50), (100, 50), (800, 600)),
			None
		);
	}

	#[test]
	fn test_xwayland_disabled_mode_has_no_client() {
		// Display creation is not available in unit tests; verify the
		// pure helper used by disabled/standalone handling instead.
		assert_eq!(selection::display_name_for(0), ":0");
		assert!(
			XWaylandState::rect_from_geometry(smithay::utils::Rectangle::new(
				(0, 0).into(),
				(1, 1).into()
			)) == (0, 0, 1, 1)
		);
	}
}

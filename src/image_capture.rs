//! Server-side `ext_image_copy_capture_manager_v1` and
//! `ext_image_capture_source_v1` managers for output and foreign-toplevel capture.
use crate::{pointer_image::Pointer, scale::Scale, server::App};
use smithay::{
	input::pointer::CursorImageStatus,
	reexports::{
		wayland_protocols::ext::{
			image_capture_source::v1::server::{
				ext_foreign_toplevel_image_capture_source_manager_v1::{
					ExtForeignToplevelImageCaptureSourceManagerV1,
					Request as ToplevelSourceManagerRequest,
				},
				ext_image_capture_source_v1::{ExtImageCaptureSourceV1, Request as SourceRequest},
				ext_output_image_capture_source_manager_v1::{
					ExtOutputImageCaptureSourceManagerV1, Request as OutputSourceManagerRequest,
				},
			},
			image_copy_capture::v1::server::{
				ext_image_copy_capture_cursor_session_v1::{
					Error as CursorSessionError, ExtImageCopyCaptureCursorSessionV1,
					Request as CursorSessionRequest,
				},
				ext_image_copy_capture_frame_v1::{
					Error as FrameError, ExtImageCopyCaptureFrameV1, FailureReason,
					Request as FrameRequest,
				},
				ext_image_copy_capture_manager_v1::{
					Error as ManagerError, ExtImageCopyCaptureManagerV1, Options,
					Request as ManagerRequest,
				},
				ext_image_copy_capture_session_v1::{
					Error as SessionError, ExtImageCopyCaptureSessionV1, Request as SessionRequest,
				},
			},
		},
		wayland_server::{
			Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak,
			protocol::{
				wl_buffer::WlBuffer, wl_output::Transform as WlTransform, wl_shm,
				wl_surface::WlSurface,
			},
		},
	},
};
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, Ordering},
};

pub struct ImageCaptureState {
	dmabuf_device: Option<u64>,
	cursor_sessions: Vec<CursorEntry>,
}

impl ImageCaptureState {
	pub fn new(dh: &DisplayHandle, standalone: bool) -> Self {
		if standalone {
			dh.create_global::<App, ExtOutputImageCaptureSourceManagerV1, ()>(1, ());
			dh.create_global::<App, ExtForeignToplevelImageCaptureSourceManagerV1, ()>(1, ());
			dh.create_global::<App, ExtImageCopyCaptureManagerV1, ()>(1, ());
		}
		Self {
			dmabuf_device: None,
			cursor_sessions: Vec::new(),
		}
	}

	pub fn set_dmabuf_device(&mut self, device: u64) {
		self.dmabuf_device = Some(device);
	}

	fn advertise(&self, obj: &ExtImageCopyCaptureSessionV1, kind: SessionKind, size: (u32, u32)) {
		obj.buffer_size(size.0, size.1);
		match kind {
			SessionKind::Image { .. } => {
				obj.shm_format(wl_shm::Format::Xrgb8888);
				if let Some(device) = self.dmabuf_device {
					obj.dmabuf_device(device.to_ne_bytes().to_vec());
					obj.dmabuf_format(
						crate::direct::FORMAT.code as u32,
						u64::from(crate::direct::FORMAT.modifier)
							.to_ne_bytes()
							.to_vec(),
					);
				}
			}
			SessionKind::Cursor => {
				obj.shm_format(wl_shm::Format::Argb8888);
			}
		}
		obj.done();
	}

	fn sync_cursors(
		&mut self,
		locked: bool,
		status: &CursorImageStatus,
		pointer: Option<(f64, f64)>,
		areas: &[CursorArea],
	) {
		self.cursor_sessions
			.retain(|entry| entry.resource.upgrade().is_ok());
		for entry in &self.cursor_sessions {
			let Ok(resource) = entry.resource.upgrade() else {
				continue;
			};
			let Ok(mut info) = entry.info.lock() else {
				continue;
			};
			let state = if locked {
				None
			} else {
				areas
					.iter()
					.find(|area| area.source == info.source)
					.and_then(|area| area_cursor_state(status, pointer, area))
			};
			match state {
				Some(state) => {
					if !info.entered {
						resource.enter();
						info.entered = true;
					}
					if info.position != Some(state.position) {
						resource.position(state.position.0, state.position.1);
						info.position = Some(state.position);
					}
					if info.hotspot != Some(state.hotspot) {
						resource.hotspot(state.hotspot.0, state.hotspot.1);
						info.hotspot = Some(state.hotspot);
					}
				}
				None => {
					if info.entered {
						resource.leave();
						info.entered = false;
						info.position = None;
						info.hotspot = None;
					}
				}
			}
		}
	}
}

impl App {
	pub(crate) fn sync_cursor_capture(&mut self) {
		if !self.standalone {
			return;
		}
		let pointer = (!self.is_locked()).then(|| self.pointer_position());
		self.sync_cursor_capture_at(pointer);
	}

	pub(crate) fn sync_cursor_capture_at(&mut self, pointer: Option<(f64, f64)>) {
		if !self.standalone {
			return;
		}
		let locked = self.is_locked();
		let status = self.cursor.clone();
		let areas = cursor_areas(self);
		self.image_capture.sync_cursors(
			locked,
			&status,
			(!locked).then_some(pointer).flatten(),
			&areas,
		);
	}
}

#[derive(Clone)]
struct CursorArea {
	source: SourceKind,
	origin: (f64, f64),
	scale: Scale,
	size: (u32, u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SourceKind {
	Output(String),
	Toplevel(Option<WlSurface>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionKind {
	Image { paint_cursors: bool },
	Cursor,
}

struct FrameSlot(AtomicBool);

impl FrameSlot {
	fn acquire(&self) -> bool {
		!self.0.swap(true, Ordering::AcqRel)
	}
}

struct FrameGuard(Arc<FrameSlot>);

impl Drop for FrameGuard {
	fn drop(&mut self) {
		self.0.0.store(false, Ordering::Release);
	}
}

#[derive(Clone)]
pub struct SessionData {
	source: SourceKind,
	kind: SessionKind,
	size: (u32, u32),
	frames: Arc<FrameSlot>,
}

#[derive(Default)]
struct FrameInner {
	buffer: Option<WlBuffer>,
	captured: bool,
}

pub struct FrameData {
	session: SessionData,
	inner: Arc<Mutex<FrameInner>>,
	_guard: FrameGuard,
}

#[derive(Clone)]
struct CursorEntry {
	resource: Weak<ExtImageCopyCaptureCursorSessionV1>,
	info: Arc<Mutex<CursorInfo>>,
}

struct CursorInfo {
	source: SourceKind,
	capture_sent: bool,
	entered: bool,
	position: Option<(i32, i32)>,
	hotspot: Option<(i32, i32)>,
}

struct CursorSessionData {
	info: Arc<Mutex<CursorInfo>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CursorEventState {
	position: (i32, i32),
	hotspot: (i32, i32),
}

fn parse_paint_cursors(options: WEnum<Options>) -> Option<bool> {
	match options {
		WEnum::Value(options) => Some(options.bits() & Options::PaintCursors.bits() != 0),
		WEnum::Unknown(_) => None,
	}
}

fn cursor_within_output(
	position: (i32, i32),
	hotspot: (i32, i32),
	image: (i32, i32),
	output: (u32, u32),
) -> bool {
	let left = position.0.saturating_sub(hotspot.0);
	let top = position.1.saturating_sub(hotspot.1);
	let right = left.saturating_add(image.0);
	let bottom = top.saturating_add(image.1);
	left < output.0 as i32 && right > 0 && top < output.1 as i32 && bottom > 0
}

fn cursor_areas(state: &App) -> Vec<CursorArea> {
	let mut areas = Vec::new();
	for scene in state.scenes.iter().filter(|scene| scene.enabled) {
		let Some(mode) = scene.output.current_mode() else {
			continue;
		};
		let location = scene.output.current_location();
		let origin = (f64::from(location.x), f64::from(location.y));
		let output_size = (mode.size.w.max(1) as u32, mode.size.h.max(1) as u32);
		areas.push(CursorArea {
			source: SourceKind::Output(scene.output.name()),
			origin,
			scale: scene.scale,
			size: output_size,
		});
		let tiles = if scene.tiles.is_empty() {
			scene
				.mapped
				.as_ref()
				.map(|surface| (surface.clone(), scene.full_area()))
				.into_iter()
				.collect::<Vec<_>>()
		} else {
			scene.tiles.clone()
		};
		for (surface, rect) in tiles {
			let source = SourceKind::Toplevel(Some(surface.clone()));
			let Some(size) = source_size(state, &source) else {
				continue;
			};
			let (gx, gy) = crate::scale::window_geometry_origin(&surface);
			areas.push(CursorArea {
				source,
				origin: (
					origin.0 + f64::from(rect.x - gx),
					origin.1 + f64::from(rect.y - gy),
				),
				scale: scene.scale,
				size,
			});
		}
	}
	areas
}

fn area_cursor_state(
	status: &CursorImageStatus,
	pointer: Option<(f64, f64)>,
	area: &CursorArea,
) -> Option<CursorEventState> {
	let (gx, gy) = pointer?;
	let factor = area.scale.factor();
	let cursor = Pointer::new(status, (gx, gy), area.scale);
	cursor.position?;
	let position = (
		((gx - area.origin.0) * factor).round() as i32,
		((gy - area.origin.1) * factor).round() as i32,
	);
	let hotspot = crate::kms::cursor::effective_hotspot(cursor.image.as_ref(), factor);
	let image = crate::kms::cursor::physical_size(cursor.image.as_ref(), factor);
	cursor_within_output(position, hotspot, image, area.size)
		.then_some(CursorEventState { position, hotspot })
}

fn source_size(state: &App, source: &SourceKind) -> Option<(u32, u32)> {
	use smithay::backend::allocator::Buffer as _;
	match source {
		SourceKind::Output(name) => state
			.scenes
			.iter()
			.find(|s| s.enabled && s.output.name() == *name)
			.and_then(|s| s.output.current_mode())
			.map(|m| (m.size.w.max(1) as u32, m.size.h.max(1) as u32)),
		SourceKind::Toplevel(Some(surface)) => {
			if let Some(scene) = state.scenes.iter().find(|s| s.contains(surface))
				&& scene.mapped.as_ref() == Some(surface)
			{
				if let Some(direct) = scene.direct.as_ref() {
					return Some((direct.dma.width(), direct.dma.height()));
				}
				if let Some((w, h, _)) = scene.frame.as_ref() {
					return Some((*w, *h));
				}
			}
			if let Some(parked) = state.parked.iter().find(|p| p.surface == *surface) {
				if let Some(direct) = parked.direct.as_ref() {
					return Some((direct.dma.width(), direct.dma.height()));
				}
				if let Some((w, h, _)) = parked.frame.as_ref() {
					return Some((*w, *h));
				}
			}
			None
		}
		SourceKind::Toplevel(None) => None,
	}
}

fn source_pixels(state: &App, source: &SourceKind) -> Option<(u32, u32, Vec<u8>)> {
	if state.is_locked() {
		return None;
	}
	match source {
		SourceKind::Output(name) => {
			let scene = state
				.scenes
				.iter()
				.find(|s| s.enabled && s.output.name() == *name)?;
			if let Some(frame) = scene.frame.as_ref() {
				return Some(frame.clone());
			}
			if let Some(direct) = scene.direct.as_ref() {
				return direct.copy().ok();
			}
			None
		}
		SourceKind::Toplevel(Some(surface)) => {
			if let Some(scene) = state
				.scenes
				.iter()
				.find(|s| s.mapped.as_ref() == Some(surface))
			{
				if let Some(direct) = scene.direct.as_ref() {
					return direct.copy().ok();
				}
				if let Some(frame) = scene.frame.as_ref() {
					return Some(frame.clone());
				}
			}
			if let Some(parked) = state.parked.iter().find(|p| p.surface == *surface) {
				if let Some(direct) = parked.direct.as_ref() {
					return direct.copy().ok();
				}
				if let Some(frame) = parked.frame.as_ref() {
					return Some(frame.clone());
				}
			}
			None
		}
		SourceKind::Toplevel(None) => None,
	}
}

fn source_cursor_area(state: &App, source: &SourceKind) -> Option<CursorArea> {
	cursor_areas(state)
		.into_iter()
		.find(|area| area.source == *source)
}

fn cursor_frame_size(state: &App, source: &SourceKind) -> Option<(u32, u32)> {
	let area = source_cursor_area(state, source)?;
	let cursor = Pointer::new(&state.cursor, state.pointer_position(), area.scale);
	let (w, h) = crate::kms::cursor::physical_size(cursor.image.as_ref(), area.scale.factor());
	Some((w.max(1) as u32, h.max(1) as u32))
}

fn cursor_frame_pixels(state: &App, source: &SourceKind) -> Option<(u32, u32, Vec<u8>)> {
	if state.is_locked() {
		return None;
	}
	let area = source_cursor_area(state, source)?;
	let pointer = state.pointer_position();
	area_cursor_state(&state.cursor, Some(pointer), &area)?;
	let factor = area.scale.factor();
	let cursor = Pointer::new(&state.cursor, pointer, area.scale);
	let (w, h) = crate::kms::cursor::physical_size(cursor.image.as_ref(), factor);
	let w = w.max(1) as usize;
	let h = h.max(1) as usize;
	let full = crate::kms::cursor::render_pixels(cursor.image.as_ref(), factor);
	let pitch = crate::kms::cursor::SIDE * 4;
	let mut pixels = Vec::with_capacity(w * h * 4);
	for row in 0..h {
		let start = row * pitch;
		pixels.extend_from_slice(&full[start..start + w * 4]);
	}
	Some((w as u32, h as u32, pixels))
}

fn source_cursor_overlay(state: &App, source: &SourceKind) -> Option<crate::scanout::Overlay> {
	if state.is_locked() {
		return None;
	}
	let area = source_cursor_area(state, source)?;
	let pointer = state.pointer_position();
	let cursor_state = area_cursor_state(&state.cursor, Some(pointer), &area)?;
	let cursor = Pointer::new(&state.cursor, pointer, area.scale);
	Some(crate::scanout::Overlay {
		frame: (
			crate::kms::cursor::SIDE as u32,
			crate::kms::cursor::SIDE as u32,
			crate::kms::cursor::render_pixels(cursor.image.as_ref(), area.scale.factor()),
		),
		origin: (
			cursor_state
				.position
				.0
				.saturating_sub(cursor_state.hotspot.0),
			cursor_state
				.position
				.1
				.saturating_sub(cursor_state.hotspot.1),
		),
	})
}

fn copy_failure_reason(err: &crate::screencopy::CopyError) -> FailureReason {
	if err.is_buffer_constraint() {
		FailureReason::BufferConstraints
	} else {
		FailureReason::Unknown
	}
}

fn copy_to_buffer(
	dst: &WlBuffer,
	w: u32,
	h: u32,
	pixels: &[u8],
	cursor: Option<&crate::scanout::Overlay>,
) -> Result<(), crate::screencopy::CopyError> {
	let region = crate::screencopy::Region { x: 0, y: 0, w, h };
	crate::screencopy::copy_region(pixels, w as usize * 4, region, dst, cursor)
}

impl GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, ()> for App {
	fn bind(
		_state: &mut Self,
		_dh: &DisplayHandle,
		_client: &Client,
		resource: New<ExtOutputImageCaptureSourceManagerV1>,
		_global_data: &(),
		data_init: &mut DataInit<'_, Self>,
	) {
		data_init.init(resource, ());
	}
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ()> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &ExtOutputImageCaptureSourceManagerV1,
		request: OutputSourceManagerRequest,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		if let OutputSourceManagerRequest::CreateSource { source, output } = request {
			let name = state
				.scenes
				.iter()
				.find(|s| s.output.owns(&output))
				.map(|s| s.output.name())
				.unwrap_or_default();
			data_init.init(source, SourceKind::Output(name));
		}
	}
}

impl GlobalDispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()> for App {
	fn bind(
		_state: &mut Self,
		_dh: &DisplayHandle,
		_client: &Client,
		resource: New<ExtForeignToplevelImageCaptureSourceManagerV1>,
		_global_data: &(),
		data_init: &mut DataInit<'_, Self>,
	) {
		data_init.init(resource, ());
	}
}

impl Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &ExtForeignToplevelImageCaptureSourceManagerV1,
		request: ToplevelSourceManagerRequest,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		if let ToplevelSourceManagerRequest::CreateSource {
			source,
			toplevel_handle,
		} = request
		{
			let surface = state.windows.surface_for_ext_handle(&toplevel_handle);
			data_init.init(source, SourceKind::Toplevel(surface));
		}
	}
}

impl Dispatch<ExtImageCaptureSourceV1, SourceKind> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &ExtImageCaptureSourceV1,
		request: SourceRequest,
		_data: &SourceKind,
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		let _ = request;
	}
}

impl GlobalDispatch<ExtImageCopyCaptureManagerV1, ()> for App {
	fn bind(
		_state: &mut Self,
		_dh: &DisplayHandle,
		_client: &Client,
		resource: New<ExtImageCopyCaptureManagerV1>,
		_global_data: &(),
		data_init: &mut DataInit<'_, Self>,
	) {
		data_init.init(resource, ());
	}
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ()> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		resource: &ExtImageCopyCaptureManagerV1,
		request: ManagerRequest,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			ManagerRequest::CreateSession {
				session,
				source,
				options,
			} => {
				let Some(paint_cursors) = parse_paint_cursors(options) else {
					resource.post_error(ManagerError::InvalidOption, "invalid capture options");
					return;
				};
				let kind = source
					.data::<SourceKind>()
					.cloned()
					.unwrap_or(SourceKind::Toplevel(None));
				let size = source_size(state, &kind).unwrap_or((1, 1));
				let data = SessionData {
					source: kind.clone(),
					kind: SessionKind::Image { paint_cursors },
					size,
					frames: Arc::new(FrameSlot(AtomicBool::new(false))),
				};
				let obj = data_init.init(session, data);
				if source_size(state, &kind).is_some() {
					state
						.image_capture
						.advertise(&obj, SessionKind::Image { paint_cursors }, size);
				} else {
					obj.stopped();
				}
			}
			ManagerRequest::CreatePointerCursorSession {
				session, source, ..
			} => {
				let kind = source
					.data::<SourceKind>()
					.cloned()
					.unwrap_or(SourceKind::Toplevel(None));
				let info = Arc::new(Mutex::new(CursorInfo {
					source: kind,
					capture_sent: false,
					entered: false,
					position: None,
					hotspot: None,
				}));
				let obj = data_init.init(session, CursorSessionData { info: info.clone() });
				state.image_capture.cursor_sessions.push(CursorEntry {
					resource: obj.downgrade(),
					info,
				});
				state.sync_cursor_capture();
			}
			ManagerRequest::Destroy => {}
			_ => {}
		}
	}
}

impl Dispatch<ExtImageCopyCaptureSessionV1, SessionData> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		resource: &ExtImageCopyCaptureSessionV1,
		request: SessionRequest,
		data: &SessionData,
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		if let SessionRequest::CreateFrame { frame } = request {
			if !data.frames.acquire() {
				resource.post_error(
					SessionError::DuplicateFrame,
					"create_frame sent before destroying the previous frame",
				);
				return;
			}
			data_init.init(
				frame,
				FrameData {
					session: data.clone(),
					inner: Arc::new(Mutex::new(FrameInner::default())),
					_guard: FrameGuard(data.frames.clone()),
				},
			);
		}
	}
}

impl Dispatch<ExtImageCopyCaptureFrameV1, FrameData> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		resource: &ExtImageCopyCaptureFrameV1,
		request: FrameRequest,
		data: &FrameData,
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		let Ok(mut inner) = data.inner.lock() else {
			return;
		};
		match request {
			FrameRequest::AttachBuffer { buffer } => {
				if inner.captured {
					resource.post_error(
						FrameError::AlreadyCaptured,
						"capture already requested for this frame",
					);
					return;
				}
				inner.buffer = Some(buffer);
			}
			FrameRequest::DamageBuffer {
				x,
				y,
				width,
				height,
			} => {
				if inner.captured {
					resource.post_error(
						FrameError::AlreadyCaptured,
						"capture already requested for this frame",
					);
					return;
				}
				if x < 0 || y < 0 || width <= 0 || height <= 0 {
					resource.post_error(FrameError::InvalidBufferDamage, "invalid buffer damage");
				}
			}
			FrameRequest::Capture => {
				if inner.captured {
					resource.post_error(
						FrameError::AlreadyCaptured,
						"capture already requested for this frame",
					);
					return;
				}
				let Some(buffer) = inner.buffer.take() else {
					resource.post_error(FrameError::NoBuffer, "no buffer attached to frame");
					return;
				};
				inner.captured = true;
				let captured = match data.session.kind {
					SessionKind::Image { .. } => source_pixels(state, &data.session.source),
					SessionKind::Cursor => cursor_frame_pixels(state, &data.session.source),
				};
				let Some((w, h, pixels)) = captured else {
					let reason = if source_size(state, &data.session.source).is_some() {
						FailureReason::Unknown
					} else {
						FailureReason::Stopped
					};
					resource.failed(reason);
					return;
				};
				if (w, h) != data.session.size {
					resource.failed(FailureReason::BufferConstraints);
					return;
				}
				let cursor = match data.session.kind {
					SessionKind::Image {
						paint_cursors: true,
					} => source_cursor_overlay(state, &data.session.source),
					_ => None,
				};
				if let Err(err) = copy_to_buffer(&buffer, w, h, &pixels, cursor.as_ref()) {
					eprintln!("image capture copy failed: {err}");
					resource.failed(copy_failure_reason(&err));
					return;
				}
				resource.transform(WlTransform::Normal);
				resource.damage(0, 0, w as i32, h as i32);
				let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
				let secs = now.tv_sec.max(0) as u64;
				resource.presentation_time(
					(secs >> 32) as u32,
					secs as u32,
					now.tv_nsec.max(0) as u32,
				);
				resource.ready();
			}
			FrameRequest::Destroy => {}
			_ => {}
		}
	}
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, CursorSessionData> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		resource: &ExtImageCopyCaptureCursorSessionV1,
		request: CursorSessionRequest,
		data: &CursorSessionData,
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		if let CursorSessionRequest::GetCaptureSession { session } = request {
			let source = {
				let Ok(mut info) = data.info.lock() else {
					return;
				};
				if info.capture_sent {
					resource.post_error(
						CursorSessionError::DuplicateSession,
						"get_capture_session already sent",
					);
					return;
				}
				info.capture_sent = true;
				info.source.clone()
			};
			let size = cursor_frame_size(state, &source);
			let session_data = SessionData {
				source: source.clone(),
				kind: SessionKind::Cursor,
				size: size.unwrap_or((1, 1)),
				frames: Arc::new(FrameSlot(AtomicBool::new(false))),
			};
			let obj = data_init.init(session, session_data);
			match size {
				Some(size) => state
					.image_capture
					.advertise(&obj, SessionKind::Cursor, size),
				None => obj.stopped(),
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_image_capture_parse_options() {
		assert_eq!(
			parse_paint_cursors(WEnum::Value(Options::empty())),
			Some(false)
		);
		assert_eq!(
			parse_paint_cursors(WEnum::Value(Options::PaintCursors)),
			Some(true)
		);
		assert_eq!(parse_paint_cursors(WEnum::Unknown(2)), None);
	}

	#[test]
	fn test_image_capture_cursor_output_intersection() {
		assert!(cursor_within_output((10, 10), (0, 0), (24, 24), (100, 100)));
		assert!(cursor_within_output((0, 0), (10, 10), (24, 24), (100, 100)));
		assert!(cursor_within_output(
			(100, 50),
			(10, 0),
			(24, 24),
			(100, 100)
		));
		assert!(!cursor_within_output(
			(110, 50),
			(10, 0),
			(24, 24),
			(100, 100)
		));
		assert!(cursor_within_output(
			(-20, 50),
			(0, 0),
			(24, 24),
			(100, 100)
		));
		assert!(!cursor_within_output(
			(-30, 50),
			(0, 0),
			(24, 24),
			(100, 100)
		));
		assert!(!cursor_within_output(
			(50, 100),
			(0, 0),
			(24, 24),
			(100, 100)
		));
	}

	#[test]
	fn test_image_capture_copy_failure_reason_matches_typed_error() {
		use crate::screencopy::CopyError;
		assert_eq!(
			copy_failure_reason(&CopyError::MissingDmabufStride),
			FailureReason::BufferConstraints
		);
		assert_eq!(
			copy_failure_reason(&CopyError::SizeMismatch {
				expected_w: 100,
				expected_h: 100,
				got_w: 80,
				got_h: 60,
			}),
			FailureReason::BufferConstraints
		);
		assert_eq!(
			copy_failure_reason(&CopyError::DmabufMapFailed),
			FailureReason::Unknown
		);
		assert_eq!(
			copy_failure_reason(&CopyError::DmabufSyncStartFailed),
			FailureReason::Unknown
		);
		assert_eq!(
			copy_failure_reason(&CopyError::DmabufSyncEndFailed),
			FailureReason::Unknown
		);
		assert_eq!(
			copy_failure_reason(&CopyError::BufferAccessFailed),
			FailureReason::Unknown
		);
	}
}

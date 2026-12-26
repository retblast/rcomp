//! Server-side `ext_image_copy_capture_manager_v1` and
//! `ext_image_capture_source_v1` managers for output and foreign-toplevel capture.
use crate::server::App;
use smithay::reexports::{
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
				ExtImageCopyCaptureCursorSessionV1, Request as CursorSessionRequest,
			},
			ext_image_copy_capture_frame_v1::{
				ExtImageCopyCaptureFrameV1, FailureReason, Request as FrameRequest,
			},
			ext_image_copy_capture_manager_v1::{
				ExtImageCopyCaptureManagerV1, Request as ManagerRequest,
			},
			ext_image_copy_capture_session_v1::{
				ExtImageCopyCaptureSessionV1, Request as SessionRequest,
			},
		},
	},
	wayland_server::{
		Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
		protocol::{
			wl_buffer::WlBuffer, wl_output::Transform as WlTransform, wl_shm, wl_surface::WlSurface,
		},
	},
};
use std::sync::{Arc, Mutex};

pub struct ImageCaptureState;

impl ImageCaptureState {
	pub fn new(dh: &DisplayHandle, standalone: bool) -> Self {
		if standalone {
			dh.create_global::<App, ExtOutputImageCaptureSourceManagerV1, ()>(1, ());
			dh.create_global::<App, ExtForeignToplevelImageCaptureSourceManagerV1, ()>(1, ());
			dh.create_global::<App, ExtImageCopyCaptureManagerV1, ()>(1, ());
		}
		Self
	}
}

#[derive(Clone)]
pub enum SourceKind {
	Output(String),
	Toplevel(Option<WlSurface>),
}

#[derive(Clone)]
pub struct SessionData {
	source: SourceKind,
	size: (u32, u32),
}

#[derive(Default)]
struct FrameInner {
	buffer: Option<WlBuffer>,
	captured: bool,
}

#[derive(Clone)]
pub struct FrameData {
	session: SessionData,
	inner: Arc<Mutex<FrameInner>>,
}

fn source_size(state: &App, source: &SourceKind) -> Option<(u32, u32)> {
	match source {
		SourceKind::Output(name) => state
			.scenes
			.iter()
			.find(|s| s.output.name() == *name)
			.and_then(|s| s.output.current_mode())
			.map(|m| (m.size.w.max(1) as u32, m.size.h.max(1) as u32)),
		SourceKind::Toplevel(Some(surface)) => {
			if let Some(scene) = state.scenes.iter().find(|s| s.contains(surface))
				&& scene.mapped.as_ref() == Some(surface)
			{
				if let Some(direct) = scene.direct.as_ref() {
					use smithay::backend::allocator::Buffer as _;
					return Some((direct.dma.width(), direct.dma.height()));
				}
				if let Some((w, h, _)) = scene.frame.as_ref() {
					return Some((*w, *h));
				}
			}
			if let Some(parked) = state.parked.iter().find(|p| p.surface == *surface) {
				if let Some(direct) = parked.direct.as_ref() {
					use smithay::backend::allocator::Buffer as _;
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
			let scene = state.scenes.iter().find(|s| s.output.name() == *name)?;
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

fn copy_to_shm(dst: &WlBuffer, w: u32, h: u32, pixels: &[u8]) -> bool {
	let region = crate::screencopy::Region { x: 0, y: 0, w, h };
	crate::screencopy::copy_region(pixels, w as usize * 4, region, dst, None).is_ok()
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
		_resource: &ExtImageCopyCaptureManagerV1,
		request: ManagerRequest,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			ManagerRequest::CreateSession {
				session, source, ..
			} => {
				let kind = source
					.data::<SourceKind>()
					.cloned()
					.unwrap_or(SourceKind::Toplevel(None));
				let size = source_size(state, &kind).unwrap_or((1, 1));
				let obj = data_init.init(
					session,
					SessionData {
						source: kind.clone(),
						size,
					},
				);
				if source_size(state, &kind).is_some() {
					obj.buffer_size(size.0, size.1);
					obj.shm_format(wl_shm::Format::Xrgb8888);
					obj.done();
				} else {
					obj.stopped();
				}
			}
			ManagerRequest::CreatePointerCursorSession { session, .. } => {
				data_init.init(session, ());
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
		_resource: &ExtImageCopyCaptureSessionV1,
		request: SessionRequest,
		data: &SessionData,
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		if let SessionRequest::CreateFrame { frame } = request {
			data_init.init(
				frame,
				FrameData {
					session: data.clone(),
					inner: Arc::new(Mutex::new(FrameInner::default())),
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
				inner.buffer = Some(buffer);
			}
			FrameRequest::DamageBuffer { .. } => {}
			FrameRequest::Capture => {
				if inner.captured {
					resource.post_error(
						smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
						"capture already requested for this frame",
					);
					return;
				}
				inner.captured = true;
				let Some(buffer) = inner.buffer.take() else {
					resource.failed(FailureReason::BufferConstraints);
					return;
				};
				let Some((w, h, pixels)) = source_pixels(state, &data.session.source) else {
					buffer.release();
					resource.failed(FailureReason::Stopped);
					return;
				};
				if (w, h) != data.session.size {
					buffer.release();
					resource.failed(FailureReason::BufferConstraints);
					return;
				}
				let ok = copy_to_shm(&buffer, w, h, &pixels);
				buffer.release();
				if !ok {
					resource.failed(FailureReason::BufferConstraints);
					return;
				}
				resource.transform(WlTransform::Normal);
				resource.damage(0, 0, w as i32, h as i32);
				resource.presentation_time(0, 0, 0);
				resource.ready();
			}
			FrameRequest::Destroy => {}
			_ => {}
		}
	}
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, ()> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &ExtImageCopyCaptureCursorSessionV1,
		request: CursorSessionRequest,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		if let CursorSessionRequest::GetCaptureSession { session } = request {
			let obj = data_init.init(
				session,
				SessionData {
					source: SourceKind::Toplevel(None),
					size: (1, 1),
				},
			);
			obj.stopped();
		}
	}
}

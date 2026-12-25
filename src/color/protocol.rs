//! `wp_color_management_v1` server-side integration and legacy sRGB fallback.
//!
//! Surfaces without an explicit image description default to full-range sRGB
//! ([`SourceColorState::srgb_default`]). Clients that bind
//! `wp_color_manager_v1` can attach parametric image descriptions (primaries,
//! transfer function, luminance, mastering metadata) and query preferred output
//! feedback without double-applying profiles.

use super::state::{
	Chromaticities, ColorPrimaries, Luminance, MasteringDisplay, OrderedF32, SourceColorState,
	TransferFunction,
};
use crate::server::App;
use smithay::{
	reexports::{
		wayland_protocols::wp::color_management::v1::server::{
			wp_color_management_output_v1::{self, WpColorManagementOutputV1},
			wp_color_management_surface_feedback_v1::{self, WpColorManagementSurfaceFeedbackV1},
			wp_color_management_surface_v1::{self, WpColorManagementSurfaceV1},
			wp_color_manager_v1::{
				self, Feature, Primaries, RenderIntent, TransferFunction as WpTf, WpColorManagerV1,
			},
			wp_image_description_creator_icc_v1::{self, WpImageDescriptionCreatorIccV1},
			wp_image_description_creator_params_v1::{self, WpImageDescriptionCreatorParamsV1},
			wp_image_description_info_v1::WpImageDescriptionInfoV1,
			wp_image_description_v1::{self, WpImageDescriptionV1},
		},
		wayland_server::{
			Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
			protocol::wl_surface::WlSurface,
		},
	},
	wayland::compositor::{Cacheable, with_states},
};
use std::sync::{
	Mutex,
	atomic::{AtomicU64, Ordering},
};

static NEXT_IDENTITY: AtomicU64 = AtomicU64::new(1);

/// Double-buffered surface color state stored in Smithay's surface `data_map`.
#[derive(Clone, Copy, Default)]
struct SurfaceColorHint(Option<SourceColorState>);

impl Cacheable for SurfaceColorHint {
	fn commit(&mut self, _: &DisplayHandle) -> Self {
		*self
	}

	fn merge_into(self, into: &mut Self, _: &DisplayHandle) {
		*into = self;
	}
}

/// Returns the committed [`SourceColorState`] for `surface`, defaulting to
/// full-range sRGB for legacy clients.
pub fn surface_color_state(surface: &WlSurface) -> SourceColorState {
	with_states(surface, |states| {
		states
			.cached_state
			.get::<SurfaceColorHint>()
			.current()
			.0
			.unwrap_or_else(SourceColorState::srgb_default)
	})
}

/// Registers the `wp_color_manager_v1` global.
pub fn init(dh: &DisplayHandle) {
	dh.create_global::<App, WpColorManagerV1, ()>(1, ());
}

/// Data carried by an immutable `wp_image_description_v1`.
#[derive(Clone, Copy, Debug)]
pub struct ImageDescriptionData {
	pub state: SourceColorState,
}

/// Mutable builder state for `wp_image_description_creator_params_v1`.
pub struct ParamsBuilder(Mutex<SourceColorState>);

impl Default for ParamsBuilder {
	fn default() -> Self {
		Self(Mutex::new(SourceColorState::srgb_default()))
	}
}

impl GlobalDispatch<WpColorManagerV1, ()> for App {
	fn bind(
		_state: &mut Self,
		_dh: &DisplayHandle,
		_client: &Client,
		resource: New<WpColorManagerV1>,
		_data: &(),
		data_init: &mut DataInit<'_, Self>,
	) {
		let manager = data_init.init(resource, ());
		manager.supported_intent(RenderIntent::Perceptual);
		manager.supported_intent(RenderIntent::Relative);
		manager.supported_feature(Feature::IccV2V4);
		manager.supported_feature(Feature::Parametric);
		manager.supported_feature(Feature::SetPrimaries);
		manager.supported_feature(Feature::SetTfPower);
		manager.supported_feature(Feature::SetLuminances);
		manager.supported_feature(Feature::SetMasteringDisplayPrimaries);
		manager.supported_feature(Feature::ExtendedTargetVolume);

		manager.supported_tf_named(WpTf::Gamma22);
		manager.supported_tf_named(WpTf::Srgb);
		manager.supported_tf_named(WpTf::ExtLinear);
		manager.supported_tf_named(WpTf::St2084Pq);
		manager.supported_tf_named(WpTf::Hlg);

		manager.supported_primaries_named(Primaries::Srgb);
		manager.supported_primaries_named(Primaries::Bt2020);
		manager.supported_primaries_named(Primaries::DisplayP3);
		manager.supported_primaries_named(Primaries::Pal);
		manager.supported_primaries_named(Primaries::Ntsc);
		manager.supported_primaries_named(Primaries::AdobeRgb);
		manager.done();
	}
}

impl Dispatch<WpColorManagerV1, ()> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_manager: &WpColorManagerV1,
		request: wp_color_manager_v1::Request,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			wp_color_manager_v1::Request::Destroy => {}
			wp_color_manager_v1::Request::GetOutput { id, output: _ } => {
				data_init.init(id, ());
			}
			wp_color_manager_v1::Request::GetSurface { id, surface } => {
				data_init.init(id, surface);
			}
			wp_color_manager_v1::Request::GetSurfaceFeedback { id, surface: _ } => {
				data_init.init(id, ());
			}
			wp_color_manager_v1::Request::CreateParametricCreator { obj } => {
				data_init.init(obj, ParamsBuilder::default());
			}
			wp_color_manager_v1::Request::CreateIccCreator { obj } => {
				data_init.init(obj, IccBuilder::default());
			}
			_ => {}
		}
	}
}

impl Dispatch<WpColorManagementOutputV1, ()> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &WpColorManagementOutputV1,
		request: wp_color_management_output_v1::Request,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		if let wp_color_management_output_v1::Request::GetImageDescription { image_description } =
			request
		{
			let output_state = state
				.scenes
				.first()
				.map(|s| s.color.output)
				.unwrap_or_default();
			let identity = NEXT_IDENTITY.fetch_add(1, Ordering::Relaxed);
			let desc_state = SourceColorState {
				primaries: output_state.primaries,
				transfer: output_state.transfer,
				luminance: output_state.luminance(),
				..SourceColorState::srgb_opaque()
			};
			let desc = data_init.init(
				image_description,
				ImageDescriptionData { state: desc_state },
			);
			desc.ready(identity as u32);
		}
	}
}

impl Dispatch<WpColorManagementSurfaceV1, WlSurface> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &WpColorManagementSurfaceV1,
		request: wp_color_management_surface_v1::Request,
		surface: &WlSurface,
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			wp_color_management_surface_v1::Request::SetImageDescription {
				image_description,
				render_intent: _,
			} => {
				let desc = image_description.data::<ImageDescriptionData>().copied();
				if let Some(info) = desc {
					with_states(surface, |s| {
						s.cached_state.get::<SurfaceColorHint>().pending().0 = Some(info.state);
					});
				}
			}
			wp_color_management_surface_v1::Request::UnsetImageDescription => {
				with_states(surface, |s| {
					s.cached_state.get::<SurfaceColorHint>().pending().0 = None;
				});
			}
			wp_color_management_surface_v1::Request::Destroy => {}
			_ => {}
		}
	}
}

impl Dispatch<WpColorManagementSurfaceFeedbackV1, ()> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &WpColorManagementSurfaceFeedbackV1,
		request: wp_color_management_surface_feedback_v1::Request,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			wp_color_management_surface_feedback_v1::Request::GetPreferred {
				image_description,
			}
			| wp_color_management_surface_feedback_v1::Request::GetPreferredParametric {
				image_description,
			} => {
				let output_state = state
					.scenes
					.first()
					.map(|s| s.color.output)
					.unwrap_or_default();
				let identity = NEXT_IDENTITY.fetch_add(1, Ordering::Relaxed);
				let desc_state = SourceColorState {
					primaries: output_state.primaries,
					transfer: output_state.transfer,
					luminance: output_state.luminance(),
					..SourceColorState::srgb_default()
				};
				let desc = data_init.init(
					image_description,
					ImageDescriptionData { state: desc_state },
				);
				desc.ready(identity as u32);
			}
			wp_color_management_surface_feedback_v1::Request::Destroy => {}
			_ => {}
		}
	}
}

impl Dispatch<WpImageDescriptionCreatorParamsV1, ParamsBuilder> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		creator: &WpImageDescriptionCreatorParamsV1,
		request: wp_image_description_creator_params_v1::Request,
		builder: &ParamsBuilder,
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			wp_image_description_creator_params_v1::Request::Create { image_description } => {
				let built = builder
					.0
					.lock()
					.map(|g| *g)
					.unwrap_or_else(|_| SourceColorState::srgb_default());
				let identity = NEXT_IDENTITY.fetch_add(1, Ordering::Relaxed);
				let desc = data_init.init(image_description, ImageDescriptionData { state: built });
				desc.ready(identity as u32);
			}
			wp_image_description_creator_params_v1::Request::SetTfNamed { tf } => {
				if let Ok(mut state) = builder.0.lock() {
					state.transfer = match tf {
						smithay::reexports::wayland_server::WEnum::Value(WpTf::Gamma22) => {
							TransferFunction::Gamma22
						}
						smithay::reexports::wayland_server::WEnum::Value(WpTf::Srgb) => {
							TransferFunction::Srgb
						}
						smithay::reexports::wayland_server::WEnum::Value(WpTf::ExtLinear) => {
							TransferFunction::Linear
						}
						smithay::reexports::wayland_server::WEnum::Value(WpTf::St2084Pq) => {
							state.luminance = Luminance::pq_default();
							TransferFunction::Pq
						}
						smithay::reexports::wayland_server::WEnum::Value(WpTf::Hlg) => {
							state.luminance = Luminance::hlg_default();
							TransferFunction::Hlg
						}
						_ => {
							creator.post_error(
								wp_image_description_creator_params_v1::Error::InvalidTf,
								"unsupported transfer function",
							);
							return;
						}
					};
				}
			}
			wp_image_description_creator_params_v1::Request::SetTfPower { eexp } => {
				if let Ok(mut state) = builder.0.lock() {
					let exp = eexp as f32 / 10000.0;
					state.transfer = TransferFunction::Gamma(OrderedF32::new(exp.clamp(1.0, 10.0)));
				}
			}
			wp_image_description_creator_params_v1::Request::SetPrimariesNamed { primaries } => {
				if let Ok(mut state) = builder.0.lock() {
					state.primaries = match primaries {
						smithay::reexports::wayland_server::WEnum::Value(Primaries::Srgb) => {
							ColorPrimaries::Srgb
						}
						smithay::reexports::wayland_server::WEnum::Value(Primaries::Bt2020) => {
							ColorPrimaries::Bt2020
						}
						smithay::reexports::wayland_server::WEnum::Value(Primaries::DisplayP3) => {
							ColorPrimaries::DisplayP3
						}
						smithay::reexports::wayland_server::WEnum::Value(Primaries::Pal) => {
							ColorPrimaries::Bt601Pal
						}
						smithay::reexports::wayland_server::WEnum::Value(Primaries::Ntsc) => {
							ColorPrimaries::Bt601Ntsc
						}
						smithay::reexports::wayland_server::WEnum::Value(Primaries::AdobeRgb) => {
							ColorPrimaries::AdobeRgb
						}
						_ => {
							creator.post_error(
								wp_image_description_creator_params_v1::Error::InvalidPrimariesNamed,
								"unsupported primaries",
							);
							return;
						}
					};
				}
			}
			wp_image_description_creator_params_v1::Request::SetPrimaries {
				r_x,
				r_y,
				g_x,
				g_y,
				b_x,
				b_y,
				w_x,
				w_y,
			} => {
				if let Ok(mut state) = builder.0.lock() {
					let s = |v: i32| v as f32 / 1_000_000.0;
					state.primaries = ColorPrimaries::Custom(Chromaticities::new(
						[s(r_x), s(r_y)],
						[s(g_x), s(g_y)],
						[s(b_x), s(b_y)],
						[s(w_x), s(w_y)],
					));
				}
			}
			wp_image_description_creator_params_v1::Request::SetLuminances {
				min_lum,
				max_lum,
				reference_lum,
			} => {
				if let Ok(mut state) = builder.0.lock() {
					state.luminance.min_nits = OrderedF32::new(min_lum as f32 / 10000.0);
					state.luminance.max_nits = OrderedF32::new(max_lum as f32);
					state.luminance.reference_nits = OrderedF32::new(reference_lum as f32);
				}
			}
			wp_image_description_creator_params_v1::Request::SetMasteringDisplayPrimaries {
				r_x,
				r_y,
				g_x,
				g_y,
				b_x,
				b_y,
				w_x,
				w_y,
			} => {
				if let Ok(mut state) = builder.0.lock() {
					let s = |v: i32| v as f32 / 1_000_000.0;
					state.mastering = Some(MasteringDisplay {
						primaries: Chromaticities::new(
							[s(r_x), s(r_y)],
							[s(g_x), s(g_y)],
							[s(b_x), s(b_y)],
							[s(w_x), s(w_y)],
						),
						min_nits: state.luminance.min_nits,
						max_nits: state.luminance.max_nits,
					});
				}
			}
			wp_image_description_creator_params_v1::Request::SetMasteringLuminance {
				min_lum,
				max_lum,
			} => {
				if let Ok(mut state) = builder.0.lock() {
					let min_nits = OrderedF32::new(min_lum as f32 / 10000.0);
					let max_nits = OrderedF32::new(max_lum as f32);
					state.luminance.mastering_max_nits = max_nits;
					if let Some(m) = &mut state.mastering {
						m.min_nits = min_nits;
						m.max_nits = max_nits;
					}
				}
			}
			wp_image_description_creator_params_v1::Request::SetMaxCll { max_cll } => {
				if let Ok(mut state) = builder.0.lock() {
					state.luminance.max_cll = Some(max_cll);
				}
			}
			wp_image_description_creator_params_v1::Request::SetMaxFall { max_fall } => {
				if let Ok(mut state) = builder.0.lock() {
					state.luminance.max_fall = Some(max_fall);
				}
			}
			_ => {}
		}
	}
}

/// Queued `wp_image_description_info_v1` emission deferred until after client dispatch.
pub struct PendingImageInfo {
	info: WpImageDescriptionInfoV1,
	state: SourceColorState,
}

/// Emit queued image description info events outside `dispatch_clients`.
/// `wp_image_description_info_v1::done` is a destructor event, so sending it inside
/// `get_information` removes the child ID before wayland-backend finishes attaching user data.
pub fn flush_pending_info(pending: &mut Vec<PendingImageInfo>) {
	for item in pending.drain(..) {
		if !item.info.is_alive() {
			continue;
		}
		let c = item.state.primaries.chromaticities();
		let (r, g, b, w) = c.as_f32();
		let s = |v: f32| (v * 1_000_000.0).round() as i32;
		item.info.primaries(
			s(r[0]),
			s(r[1]),
			s(g[0]),
			s(g[1]),
			s(b[0]),
			s(b[1]),
			s(w[0]),
			s(w[1]),
		);
		item.info.luminances(
			(item.state.luminance.min_nits.get() * 10000.0).round() as u32,
			item.state.luminance.max_nits.get().round() as u32,
			item.state.luminance.reference_nits.get().round() as u32,
		);
		item.info.done();
	}
}

impl Dispatch<WpImageDescriptionV1, ImageDescriptionData> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &WpImageDescriptionV1,
		request: wp_image_description_v1::Request,
		data: &ImageDescriptionData,
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		if let wp_image_description_v1::Request::GetInformation { information } = request {
			let info = data_init.init(information, ());
			state.pending_color_info.push(PendingImageInfo {
				info,
				state: data.state,
			});
		}
	}
}

/// Mutable builder state for `wp_image_description_creator_icc_v1`.
#[derive(Default)]
pub struct IccBuilder(Mutex<Option<u64>>);

impl Dispatch<WpImageDescriptionCreatorIccV1, IccBuilder> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		creator: &WpImageDescriptionCreatorIccV1,
		request: wp_image_description_creator_icc_v1::Request,
		builder: &IccBuilder,
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		const MAX_ICC_BYTES: u32 = 4 * 1024 * 1024;
		match request {
			wp_image_description_creator_icc_v1::Request::SetIccFile {
				icc_profile,
				offset,
				length,
			} => {
				let mut slot = match builder.0.lock() {
					Ok(g) => g,
					Err(_) => return,
				};
				if slot.is_some() {
					creator.post_error(
						wp_image_description_creator_icc_v1::Error::AlreadySet,
						"ICC file already set",
					);
					return;
				}
				if length == 0 || length > MAX_ICC_BYTES {
					creator.post_error(
						wp_image_description_creator_icc_v1::Error::BadSize,
						"ICC profile length must be between 1 and 4 MiB",
					);
					return;
				}
				use std::io::{Read, Seek, SeekFrom};
				let mut file = std::fs::File::from(icc_profile);
				if file.seek(SeekFrom::Start(u64::from(offset))).is_err() {
					creator.post_error(
						wp_image_description_creator_icc_v1::Error::BadFd,
						"ICC fd is not seekable",
					);
					return;
				}
				let mut buf = vec![0u8; length as usize];
				if file.read_exact(&mut buf).is_err() {
					creator.post_error(
						wp_image_description_creator_icc_v1::Error::OutOfFile,
						"ICC profile range exceeds file size",
					);
					return;
				}
				let mut hash = 0xcbf2_9ce4_8422_2325_u64;
				for &b in &buf {
					hash ^= u64::from(b);
					hash = hash.wrapping_mul(0x0100_0000_01b3);
				}
				let _shaper = super::icc::parse_icc_shaper(&buf);
				*slot = Some(hash);
			}
			wp_image_description_creator_icc_v1::Request::Create { image_description } => {
				let hash = builder.0.lock().ok().and_then(|g| *g);
				let Some(icc_hash) = hash else {
					creator.post_error(
						wp_image_description_creator_icc_v1::Error::IncompleteSet,
						"set_icc_file must be called before create",
					);
					return;
				};
				let identity = NEXT_IDENTITY.fetch_add(1, Ordering::Relaxed);
				let state = SourceColorState {
					icc_profile_hash: Some(icc_hash),
					..SourceColorState::srgb_default()
				};
				let desc = data_init.init(image_description, ImageDescriptionData { state });
				desc.ready(identity as u32);
			}
			_ => {}
		}
	}
}

impl Dispatch<WpImageDescriptionInfoV1, ()> for App {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &WpImageDescriptionInfoV1,
		_request: smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_image_description_info_v1::Request,
		_data: &(),
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
	}
}

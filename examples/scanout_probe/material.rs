//! Exercise the same wire protocol as an external toolkit.
use wayland_client::{self, protocol::*};
pub mod __interfaces {
	use wayland_client::protocol::__interfaces::*;
	wayland_scanner::generate_interfaces!("src/meniscus-v1.xml");
}
use self::__interfaces::*;
wayland_scanner::generate_client_code!("src/meniscus-v1.xml");
pub(super) use meniscus_material_manager_v1::MeniscusMaterialManagerV1 as Manager;
wayland_client::delegate_noop!(super::State: ignore Manager);

pub(super) use wayland_protocols::ext::background_effect::v1::client::{
	ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1 as Background,
	ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1 as Effect,
};
wayland_client::delegate_noop!(super::State: ignore Background);
wayland_client::delegate_noop!(super::State: ignore Effect);
wayland_client::delegate_noop!(super::State: ignore wl_region::WlRegion);

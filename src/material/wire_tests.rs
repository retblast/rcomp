//! In-process Wayland wire tests for `meniscus_material_manager_v1`.

use super::{ToneSample, wire};
use crate::server::App;
use smithay::reexports::wayland_server::{Display, Resource, protocol::wl_surface::WlSurface};
use std::os::unix::net::UnixStream;
use std::time::Instant;
use wayland_client::{
	Connection, Dispatch, EventQueue, Proxy, QueueHandle,
	backend::ObjectId as ClientObjectId,
	protocol::{
		wl_compositor::WlCompositor, wl_registry::WlRegistry,
		wl_surface::WlSurface as ClientSurface,
	},
};

mod client_wire {
	use wayland_client::{self, protocol::*};
	pub mod __interfaces {
		use wayland_client::protocol::__interfaces::*;
		wayland_scanner::generate_interfaces!("src/meniscus-v1.xml");
	}
	use self::__interfaces::*;
	wayland_scanner::generate_client_code!("src/meniscus-v1.xml");
}

use client_wire::meniscus_material_manager_v1::{self, MeniscusMaterialManagerV1 as ClientManager};

struct TestClient {
	bind_version: u32,
	compositor: Option<WlCompositor>,
	manager: Option<ClientManager>,
	cursor_lights: Vec<(f64, f64)>,
	local_lights: Vec<(ClientObjectId, f64, f64)>,
	leaves: Vec<ClientObjectId>,
	tones: Vec<(ClientObjectId, u32, u32, u32, u32, u32)>,
}

impl TestClient {
	fn new(bind_version: u32) -> Self {
		Self {
			bind_version,
			compositor: None,
			manager: None,
			cursor_lights: Vec::new(),
			local_lights: Vec::new(),
			leaves: Vec::new(),
			tones: Vec::new(),
		}
	}
}

impl Dispatch<WlRegistry, ()> for TestClient {
	fn event(
		state: &mut Self,
		registry: &WlRegistry,
		event: wayland_client::protocol::wl_registry::Event,
		_: &(),
		_: &Connection,
		qh: &QueueHandle<Self>,
	) {
		if let wayland_client::protocol::wl_registry::Event::Global {
			name,
			interface,
			version,
		} = event
		{
			if interface == "wl_compositor" {
				state.compositor =
					Some(registry.bind::<WlCompositor, _, _>(name, version.min(6), qh, ()));
			} else if interface == "meniscus_material_manager_v1" {
				let target = state.bind_version.min(version);
				state.manager = Some(registry.bind::<ClientManager, _, _>(name, target, qh, ()));
			}
		}
	}
}

impl Dispatch<WlCompositor, ()> for TestClient {
	fn event(
		_: &mut Self,
		_: &WlCompositor,
		_: wayland_client::protocol::wl_compositor::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}

impl Dispatch<ClientSurface, ()> for TestClient {
	fn event(
		_: &mut Self,
		_: &ClientSurface,
		_: wayland_client::protocol::wl_surface::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}

impl Dispatch<ClientManager, ()> for TestClient {
	fn event(
		state: &mut Self,
		_: &ClientManager,
		event: meniscus_material_manager_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			meniscus_material_manager_v1::Event::CursorLight { x, y } => {
				state.cursor_lights.push((x, y));
			}
			meniscus_material_manager_v1::Event::SurfaceLocalCursorLight { surface, x, y } => {
				state.local_lights.push((surface.id(), x, y));
			}
			meniscus_material_manager_v1::Event::CursorLightLeave { surface } => {
				state.leaves.push(surface.id());
			}
			meniscus_material_manager_v1::Event::RegionBackdropTone {
				surface,
				region_id,
				luma,
				spread,
				hue,
				chroma,
			} => {
				state
					.tones
					.push((surface.id(), region_id, luma, spread, hue, chroma));
			}
			meniscus_material_manager_v1::Event::ElementInkHint { .. }
			| meniscus_material_manager_v1::Event::ElementInkCoverage { .. } => {}
		}
	}
}

fn pump(
	display: &mut Display<App>,
	app: &mut App,
	conn: &Connection,
	queue: &mut EventQueue<TestClient>,
	client: &mut TestClient,
) -> crate::Result<()> {
	conn.flush()?;
	display.dispatch_clients(app)?;
	display.flush_clients()?;
	queue.dispatch_pending(client)?;
	if let Some(guard) = conn.prepare_read() {
		let _ = guard.read();
	}
	queue.dispatch_pending(client)?;
	Ok(())
}

fn resolve_server_surface(
	display: &Display<App>,
	app: &App,
	client_surface: &ClientSurface,
) -> crate::Result<WlSurface> {
	let manager = app
		.light
		.managers
		.values()
		.next()
		.ok_or("meniscus_material_manager_v1 not bound on server")?;
	let server_client = manager
		.client()
		.ok_or("bound manager has no associated client")?;
	let protocol_id = client_surface.id().protocol_id();
	let surface = server_client
		.object_from_protocol_id::<WlSurface>(&display.handle(), protocol_id)
		.map_err(|_| "server could not resolve client wl_surface")?;
	Ok(surface)
}

#[test]
fn test_material_wire_v7_emits_region_backdrop_tone_opcode_3() -> crate::Result<()> {
	let events = wire::__interfaces::MENISCUS_MATERIAL_MANAGER_V1_INTERFACE.events;
	assert_eq!(events.len(), 6);
	assert_eq!(events[0].name, "cursor_light");
	assert_eq!(events[1].name, "surface_local_cursor_light");
	assert_eq!(events[2].name, "cursor_light_leave");
	assert_eq!(events[3].name, "region_backdrop_tone");
	assert_eq!(events[4].name, "element_ink_hint");
	assert_eq!(events[5].name, "element_ink_coverage");

	let (mut display, mut app) =
		crate::server::init_without_socket(true, "material-v7-wire-test".into())?;
	super::init(&app.dh);
	let (client_sock, server_sock) = UnixStream::pair()?;
	app.connect_client(server_sock)?;

	let conn = Connection::from_socket(client_sock)?;
	let mut queue = conn.new_event_queue();
	let qh = queue.handle();
	let mut client = TestClient::new(7);

	let _registry = conn.display().get_registry(&qh, ());
	pump(&mut display, &mut app, &conn, &mut queue, &mut client)?;

	let compositor = client
		.compositor
		.as_ref()
		.ok_or("wl_compositor global not bound")?;
	let client_surface = compositor.create_surface(&qh, ());
	pump(&mut display, &mut app, &conn, &mut queue, &mut client)?;

	let manager = client
		.manager
		.as_ref()
		.ok_or("meniscus_material_manager_v1 global not bound")?;
	assert_eq!(manager.version(), 7);

	let server_surface = resolve_server_surface(&display, &app, &client_surface)?;
	let sample = ToneSample {
		luma: 612,
		spread: 140,
		hue: 215,
		chroma: 320,
	};
	app.light
		.publish_tones(vec![(server_surface, 42, sample)], Instant::now());
	pump(&mut display, &mut app, &conn, &mut queue, &mut client)?;

	assert_eq!(
		client.tones,
		vec![(client_surface.id(), 42, 612, 140, 215, 320)]
	);
	Ok(())
}

#[test]
fn test_material_wire_v6_excludes_v7_and_keeps_opcodes() -> crate::Result<()> {
	let (mut display, mut app) =
		crate::server::init_without_socket(true, "material-v6-wire-test".into())?;
	super::init(&app.dh);
	let (client_sock, server_sock) = UnixStream::pair()?;
	app.connect_client(server_sock)?;

	let conn = Connection::from_socket(client_sock)?;
	let mut queue = conn.new_event_queue();
	let qh = queue.handle();
	let mut client = TestClient::new(6);

	let _registry = conn.display().get_registry(&qh, ());
	pump(&mut display, &mut app, &conn, &mut queue, &mut client)?;

	let compositor = client
		.compositor
		.as_ref()
		.ok_or("wl_compositor global not bound")?;
	let client_surface = compositor.create_surface(&qh, ());
	pump(&mut display, &mut app, &conn, &mut queue, &mut client)?;

	let manager = client
		.manager
		.as_ref()
		.ok_or("meniscus_material_manager_v1 global not bound")?;
	assert_eq!(manager.version(), 6);

	let server_surface = resolve_server_surface(&display, &app, &client_surface)?;
	let sample = ToneSample {
		luma: 612,
		spread: 140,
		hue: 215,
		chroma: 320,
	};
	app.light
		.publish_tones(vec![(server_surface.clone(), 42, sample)], Instant::now());
	pump(&mut display, &mut app, &conn, &mut queue, &mut client)?;
	assert!(client.tones.is_empty());

	app.light
		.publish(Some(server_surface), 10.0, 20.0, Some((10.0, 20.0)));
	pump(&mut display, &mut app, &conn, &mut queue, &mut client)?;
	assert_eq!(client.local_lights, vec![(client_surface.id(), 10.0, 20.0)]);
	assert!(client.cursor_lights.is_empty());

	app.light.publish(None, 0.0, 0.0, None);
	pump(&mut display, &mut app, &conn, &mut queue, &mut client)?;
	assert_eq!(client.leaves, vec![client_surface.id()]);
	assert!(client.tones.is_empty());
	Ok(())
}

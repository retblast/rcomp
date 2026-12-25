//! Forward single-window buffers to the parent compositor. Only advertise
//! formats reported by the parent. The parent owns the release fence.
use crate::{Result, server::App};
use smithay::{
	backend::allocator::{Buffer, Format, Fourcc, dmabuf::Dmabuf},
	reexports::wayland_server::{Resource, protocol::wl_buffer::WlBuffer as Guest},
	wayland::dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
};
use std::{collections::HashMap, sync::Arc};
use wayland_client::{
	Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
	globals::{GlobalListContents, registry_queue_init},
	protocol::{
		wl_buffer, wl_callback, wl_compositor, wl_region, wl_registry, wl_subcompositor,
		wl_subsurface, wl_surface,
	},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
	zwp_linux_buffer_params_v1 as params, zwp_linux_dmabuf_v1 as linux,
};
use winit::{
	raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle},
	window::Window,
};
type Host = wl_buffer::WlBuffer;
#[derive(Default)]
struct State {
	formats: Vec<Format>,
	pending: HashMap<wayland_backend::client::ObjectId, ImportNotifier>,
	buffers: HashMap<wayland_backend::client::ObjectId, (Guest, Host)>,
	guest_index: HashMap<wayland_backend::server::ObjectId, wayland_backend::client::ObjectId>,
	done: bool,
}
pub struct Relay {
	queue: EventQueue<State>,
	state: State,
	linux: linux::ZwpLinuxDmabufV1,
	child: wl_surface::WlSurface,
	sub: wl_subsurface::WlSubsurface,
	active: Option<(i32, i32)>,
	stats: bool,
	_window: Arc<Window>,
}
impl Relay {
	pub fn new(window: Arc<Window>) -> Result<Self> {
		let RawDisplayHandle::Wayland(display) = window.display_handle()?.as_raw() else {
			return Err("expected Wayland display".into());
		};
		let RawWindowHandle::Wayland(handle) = window.window_handle()?.as_raw() else {
			return Err("expected Wayland window".into());
		};
		// SAFETY: winit owns both Wayland objects. The Arc outlives all guest
		// proxies and the queue. Never disconnect or destroy the borrowed parent.
		let backend = unsafe {
			wayland_backend::client::Backend::from_foreign_display(display.display.as_ptr().cast())
		};
		let conn = Connection::from_backend(backend);
		let id = unsafe {
			wayland_backend::client::ObjectId::from_ptr(
				wl_surface::WlSurface::interface(),
				handle.surface.as_ptr().cast(),
			)?
		};
		let parent = wl_surface::WlSurface::from_id(&conn, id)?;
		let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
		let q = &queue.handle();
		let linux = globals.bind(q, 3..=3, ())?;
		let compositor: wl_compositor::WlCompositor = globals.bind(q, 4..=4, ())?;
		let subs: wl_subcompositor::WlSubcompositor = globals.bind(q, 1..=1, ())?;
		let child = compositor.create_surface(q, ());
		let region = compositor.create_region(q, ());
		child.set_input_region(Some(&region));
		region.destroy();
		let sub = subs.get_subsurface(&child, &parent, q, ());
		sub.set_desync();
		let mut state = State::default();
		queue.roundtrip(&mut state)?;
		if state.formats.is_empty() {
			return Err("no host DMA-BUF modifiers".into());
		}
		Ok(Self {
			queue,
			state,
			child,
			sub,
			linux,
			active: None,
			stats: std::env::var_os("RCOMP_FRAME_STATS").is_some(),
			_window: window,
		})
	}
	pub fn formats(&self) -> &[Format] {
		&self.state.formats
	}
	pub fn pump(&mut self) -> Result<bool> {
		self.queue.dispatch_pending(&mut self.state)?;
		self.queue.flush()?;
		Ok(std::mem::take(&mut self.state.done))
	}
	pub fn prepare_read(&self) -> Option<wayland_client::backend::ReadEventsGuard> {
		self.queue.prepare_read()
	}
	pub fn hide(&mut self) {
		if self.active.is_some() {
			self.child.attach(None, 0, 0);
			self.child.commit();
			self.active = None;
		}
	}
	pub fn show(
		&mut self,
		guest: &Guest,
		damage: &[smithay::wayland::compositor::Damage],
		plain: bool,
	) -> bool {
		let Some(host_id) = self.state.guest_index.get(&guest.id()) else {
			return false;
		};
		let Some((_, host)) = self.state.buffers.get(host_id) else {
			return false;
		};
		self.child.attach(Some(host), 0, 0);
		let Ok(d) = smithay::wayland::dmabuf::get_dmabuf(guest) else {
			return false;
		};
		let size = (d.size().w, d.size().h);
		for crate::damage::Rect(x, y, w, h) in
			crate::damage::regions(damage, size, !plain || self.active != Some(size))
		{
			self.child.damage_buffer(x, y, w, h);
		}
		self.child.frame(&self.queue.handle(), ());
		self.child.commit();
		self.active = Some(size);
		if self.stats {
			eprintln!("relay upload_bytes=0")
		}
		true
	}
	pub fn forget(&mut self, guest: &Guest) {
		if let Some(host_id) = self.state.guest_index.remove(&guest.id())
			&& let Some((_, host)) = self.state.buffers.remove(&host_id)
		{
			host.destroy();
		}
	}
}
impl Drop for Relay {
	fn drop(&mut self) {
		self.sub.destroy();
		self.child.destroy();
		self.linux.destroy();
	}
}
impl DmabufHandler for App {
	fn dmabuf_state(&mut self) -> &mut DmabufState {
		&mut self.dmabuf
	}
	fn dmabuf_imported(&mut self, _: &DmabufGlobal, d: Dmabuf, n: ImportNotifier) {
		if self.standalone {
			if crate::direct::supported(&d) || crate::scanout::dmabuf::can_import(&d) {
				let _ = n.successful::<App>();
			} else {
				n.failed();
			}
			return;
		}
		let Some(r) = &mut self.relay else {
			n.failed();
			return;
		};
		if !r.formats().contains(&d.format()) || d.y_inverted() {
			n.failed();
			return;
		}
		let p = r.linux.create_params(&r.queue.handle(), ());
		let m = u64::from(d.format().modifier);
		for (i, ((fd, offset), stride)) in d.handles().zip(d.offsets()).zip(d.strides()).enumerate()
		{
			p.add(fd, i as u32, offset, stride, (m >> 32) as u32, m as u32);
		}
		r.state.pending.insert(p.id(), n);
		p.create(
			d.width() as i32,
			d.height() as i32,
			d.format().code as u32,
			params::Flags::empty(),
		);
	}
}
smithay::delegate_dmabuf!(App);
impl Dispatch<params::ZwpLinuxBufferParamsV1, ()> for State {
	wayland_client::event_created_child!(State,params::ZwpLinuxBufferParamsV1,[0=>(Host,())]);
	fn event(
		s: &mut Self,
		p: &params::ZwpLinuxBufferParamsV1,
		e: params::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let Some(n) = s.pending.remove(&p.id()) else {
			return;
		};
		match e {
			params::Event::Created { buffer } => match n.successful::<App>() {
				Ok(g) => {
					let host_id = buffer.id();
					s.guest_index.insert(g.id(), host_id.clone());
					s.buffers.insert(host_id, (g, buffer));
				}
				Err(_) => buffer.destroy(),
			},
			_ => n.failed(),
		}
		p.destroy();
	}
}
impl Dispatch<Host, ()> for State {
	fn event(
		s: &mut Self,
		b: &Host,
		_: wl_buffer::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let Some((g, _)) = s.buffers.get(&b.id())
			&& g.is_alive()
		{
			g.release();
		}
	}
}
impl Dispatch<linux::ZwpLinuxDmabufV1, ()> for State {
	fn event(
		s: &mut Self,
		_: &linux::ZwpLinuxDmabufV1,
		e: linux::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let linux::Event::Modifier {
			format,
			modifier_hi,
			modifier_lo,
		} = e && let Ok(code) = Fourcc::try_from(format)
			&& matches!(
				code,
				Fourcc::Argb8888 | Fourcc::Xrgb8888 | Fourcc::Abgr8888 | Fourcc::Xbgr8888
			) {
			s.formats.push(Format {
				code,
				modifier: ((u64::from(modifier_hi) << 32) | u64::from(modifier_lo)).into(),
			});
		}
	}
}
impl Dispatch<wl_callback::WlCallback, ()> for State {
	fn event(
		s: &mut Self,
		_: &wl_callback::WlCallback,
		_: wl_callback::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		s.done = true;
	}
}
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
	fn event(
		_: &mut Self,
		_: &wl_registry::WlRegistry,
		_: wl_registry::Event,
		_: &GlobalListContents,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}
delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_subsurface::WlSubsurface);
delegate_noop!(State: ignore wl_region::WlRegion);

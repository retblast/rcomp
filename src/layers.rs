//! Output-local layer surfaces. A panel reserves space only while mapped.
mod focus;
pub(crate) mod popups;
pub(crate) mod protocol;
use crate::{
	outputs::Scene,
	server::{App, copy_shm},
	tiling::Rect,
};
pub use focus::Focus;
use smithay::{
	backend::allocator::Buffer as _,
	output::Output,
	reexports::wayland_server::protocol::{wl_output::WlOutput, wl_surface::WlSurface},
	wayland::{
		compositor::{
			BufferAssignment, SUBSURFACE_ROLE, SubsurfaceCachedState, SurfaceAttributes,
			get_parent, get_role, with_states,
		},
		shell::{
			wlr_layer::{
				Anchor, ExclusiveZone, Layer, LayerSurface, LayerSurfaceCachedState as State,
				WlrLayerShellHandler, WlrLayerShellState,
			},
			xdg::{PopupSurface, XDG_TOPLEVEL_ROLE},
		},
	},
};

// Synchronized children can commit before their toplevel maps or while it is parked.
pub type WindowChildren = std::collections::HashMap<WlSurface, Vec<Subsurface>>;

pub struct Subsurface {
	pub surface: WlSurface,
	pub location: (i32, i32),
	pub frame: Option<(u32, u32, Vec<u8>)>,
	pub direct: Option<std::rc::Rc<crate::direct::Frame>>,
	pub revision: u64,
}

pub struct Panel {
	pub role: LayerSurface,
	pub namespace: std::rc::Rc<str>,
	pub frame: Option<(u32, u32, Vec<u8>)>,
	pub direct: Option<std::rc::Rc<crate::direct::Frame>>,
	pub revision: u64,
	pub rect: Rect,
	pub popups: Vec<popups::Frame>,
	pub subsurfaces: Vec<Subsurface>,
	pub state: State,
	committed: bool,
	edge: Option<Anchor>,
	pending_edge: Option<Anchor>,
	last_input_region: Option<Vec<(u8, smithay::utils::Rectangle<i32, smithay::utils::Logical>)>>,
}
impl Panel {
	pub fn has_content(&self) -> bool {
		self.frame.is_some()
			|| self.direct.is_some()
			|| self
				.subsurfaces
				.iter()
				.any(|s| s.frame.is_some() || s.direct.is_some())
	}
	fn reservation(&self) -> State {
		State {
			anchor: self.edge.unwrap_or(self.state.anchor),
			..self.state
		}
	}
	pub fn above(&self) -> bool {
		matches!(self.state.layer, Layer::Top | Layer::Overlay)
	}
	pub fn surface(&self) -> &WlSurface {
		self.role.wl_surface()
	}
}

fn axis(
	start: i32,
	len: i32,
	requested: i32,
	first: bool,
	last: bool,
	margins: (i32, i32),
) -> (i32, i32) {
	let a = if first { margins.0.clamp(-len, len) } else { 0 };
	let b = if last { margins.1.clamp(-len, len) } else { 0 };
	let available = (len - a - b).max(1);
	let size = if requested == 0 {
		available
	} else {
		requested.clamp(1, available)
	};
	let offset = match (first, last) {
		(true, false) => a,
		(false, true) => len - b - size,
		_ => a + (available - size) / 2,
	};
	(start + offset, size)
}
fn panel_visible(fullscreen: bool, covers_lower: bool, layer: Layer, has_content: bool) -> bool {
	has_content && (!fullscreen || layer == Layer::Overlay || !covers_lower)
}

fn place(s: State, area: Rect) -> Rect {
	let has = |edge| s.anchor.contains(edge);
	let m = s.margin;
	let (x, w) = axis(
		area.x,
		area.w,
		s.size.w,
		has(Anchor::LEFT),
		has(Anchor::RIGHT),
		(m.left, m.right),
	);
	let (y, h) = axis(
		area.y,
		area.h,
		s.size.h,
		has(Anchor::TOP),
		has(Anchor::BOTTOM),
		(m.top, m.bottom),
	);
	Rect { x, y, w, h }
}
fn reserve(s: State, area: &mut Rect) {
	let ExclusiveZone::Exclusive(zone) = s.exclusive_zone else {
		return;
	};
	let amount = |margin: i32, len: i32| (zone as i32).saturating_add(margin).clamp(0, len - 1);
	let has = |edge| s.anchor.contains(edge);
	let (t, b, l, r) = (
		has(Anchor::TOP),
		has(Anchor::BOTTOM),
		has(Anchor::LEFT),
		has(Anchor::RIGHT),
	);
	if t != b && l == r {
		let n = amount(if t { s.margin.top } else { s.margin.bottom }, area.h);
		if t {
			area.y += n;
		}
		area.h -= n;
	} else if l != r && t == b {
		let n = amount(if l { s.margin.left } else { s.margin.right }, area.w);
		if l {
			area.x += n;
		}
		area.w -= n;
	}
}

impl Scene {
	pub fn lone_overlay(&self, children: &WindowChildren) -> Option<&WlSurface> {
		self.mapped
			.as_ref()
			.filter(|root| self.tiles.is_empty() && children.contains_key(*root))
	}
	pub fn full_area(&self) -> Rect {
		Rect {
			x: 0,
			y: 0,
			w: self.size.0,
			h: self.size.1,
		}
	}
	pub fn has_panels(&self) -> bool {
		self.panels.iter().any(|p| self.visible_panel(p))
	}
	pub fn visible_panel(&self, p: &Panel) -> bool {
		panel_visible(
			self.fullscreen,
			self.fullscreen_covers_lower(),
			p.state.layer,
			p.has_content(),
		)
	}
	/// True only when the single fullscreen surface provably covers the
	/// whole output opaquely and has no backdrop/glass regions.
	/// Translucent or blurred fullscreen surfaces keep lower panels.
	pub fn fullscreen_covers_lower(&self) -> bool {
		if self.fullscreen && self.gamescope && self.gamescope_covers_output {
			return true;
		}
		let Some(surface) = &self.mapped else {
			return false;
		};
		let dims = self.frame.as_ref().map(|(w, h, _)| (*w, *h)).or_else(|| {
			self.direct
				.as_ref()
				.map(|d| (d.dma.width(), d.dma.height()))
		});
		let Some((w, h)) = dims else {
			return false;
		};
		let Some(blit) = self.surface_blit(surface, w, h) else {
			return false;
		};
		let full = (self.size.0 as f64 * self.scale.factor()) as f32;
		let full_h = (self.size.1 as f64 * self.scale.factor()) as f32;
		let covers = blit.origin[0] <= 0
			&& blit.origin[0] as f32 + blit.dst[0] as f32 >= full
			&& blit.origin[1] <= 0
			&& blit.origin[1] as f32 + blit.dst[1] as f32 >= full_h;
		blit.opaque && covers && !crate::material::has_hint_tree(surface)
	}
	pub fn update_gamescope_coverage(&mut self, children: &WindowChildren) {
		self.gamescope_covers_output = if self.fullscreen && self.gamescope {
			let full = (
				(self.size.0 as f64 * self.scale.factor()).round() as u32,
				(self.size.1 as f64 * self.scale.factor()).round() as u32,
			);
			crate::gamescope::has_opaque_covering_child(self, children, full)
		} else {
			false
		};
	}
	pub fn work_area(&self) -> Rect {
		let mut area = self.full_area();
		for panel in &self.panels {
			if panel.has_content() {
				reserve(panel.reservation(), &mut area);
			}
		}
		area
	}
	pub fn arrange_panels(&mut self) -> bool {
		let before: Vec<(WlSurface, Rect, bool, u8)> = self
			.panels
			.iter()
			.map(|p| {
				(
					p.surface().clone(),
					p.rect,
					p.has_content(),
					p.state.layer as u8,
				)
			})
			.collect();
		let full = self.full_area();
		let mut area = full;
		self.panels.sort_by_key(|p| p.state.layer as u8);
		for exclusive in [true, false] {
			for p in &mut self.panels {
				if !p.committed
					|| matches!(p.state.exclusive_zone, ExclusiveZone::Exclusive(_)) != exclusive
				{
					continue;
				}
				p.rect = place(
					p.state,
					if p.state.exclusive_zone == ExclusiveZone::DontCare {
						full
					} else {
						area
					},
				);
				p.role
					.with_pending_state(|s| s.size = Some((p.rect.w, p.rect.h).into()));
				p.role.send_pending_configure();
				self.scale.notify(p.surface());
				if p.has_content() {
					reserve(p.reservation(), &mut area);
				}
			}
		}
		let changed = before.len() != self.panels.len()
			|| before.iter().zip(self.panels.iter()).any(|(old, new)| {
				old.0 != *new.surface()
					|| old.1 != new.rect
					|| old.2 != new.has_content()
					|| old.3 != new.state.layer as u8
			});
		if changed {
			self.invalidate();
		}
		changed
	}
	pub fn panel_hit(&self, x: f64, y: f64, above: bool) -> Option<(WlSurface, (f64, f64))> {
		for p in self
			.panels
			.iter()
			.rev()
			.filter(|p| p.above() == above && self.visible_panel(p))
		{
			let origin = (
				f64::from(self.output.current_location().x + p.rect.x),
				f64::from(p.rect.y),
			);
			// Popups cover their panel and may extend outside it.
			for popup in popups::placed(p.surface(), &p.popups, (0, 0)) {
				let at = (
					origin.0 + f64::from(popup.origin.0),
					origin.1 + f64::from(popup.origin.1),
				);
				if popups::local_point(at, popup.frame.size, x, y)
					.is_some_and(|point| popups::accepts(&popup.frame.surface, point))
				{
					return Some((popup.frame.surface.clone(), at));
				}
			}
			let point = ((x - origin.0).floor() as i32, (y - origin.1).floor() as i32);
			if (0..p.rect.w).contains(&point.0)
				&& (0..p.rect.h).contains(&point.1)
				&& with_states(p.surface(), |s| {
					s.cached_state
						.get::<SurfaceAttributes>()
						.current()
						.input_region
						.as_ref()
						.is_none_or(|r| r.contains(point))
				}) {
				return Some((p.surface().clone(), origin));
			}
		}
		None
	}
}
impl App {
	pub fn panel_commit(&mut self, surface: &WlSurface) -> bool {
		let Some((scene, panel_index)) = self.scenes.iter_mut().find_map(|s| {
			s.panels
				.iter()
				.position(|p| p.surface() == surface)
				.map(|i| (s, i))
		}) else {
			return false;
		};
		let panel = &mut scene.panels[panel_index];
		let prev_interactivity = panel.state.keyboard_interactivity;
		panel.committed = true;
		let prev_size = panel
			.frame
			.as_ref()
			.map(|(w, h, _)| (*w as i32, *h as i32))
			.or_else(|| {
				panel
					.direct
					.as_ref()
					.map(|d| (d.dma.width() as i32, d.dma.height() as i32))
			});
		let input_region_key = |region: &smithay::wayland::compositor::RegionAttributes| {
			region
				.rects
				.iter()
				.map(|(kind, rect)| {
					(
						matches!(kind, smithay::wayland::compositor::RectangleKind::Add) as u8,
						*rect,
					)
				})
				.collect::<Vec<_>>()
		};
		let next_input_region = with_states(surface, |s| {
			s.cached_state
				.get::<SurfaceAttributes>()
				.current()
				.input_region
				.as_ref()
				.map(input_region_key)
		});
		let input_region_changed = next_input_region != panel.last_input_region;
		panel.last_input_region = next_input_region;
		let (raw_damage, buffer) = with_states(surface, |s| {
			panel.state = *s.cached_state.get::<State>().current();
			panel.edge = panel.pending_edge;
			let mut attrs = s.cached_state.get::<SurfaceAttributes>();
			let current = attrs.current();
			let dmg = prev_size.map(|sz| crate::damage::committed_damage(current, sz, false));
			current.damage.clear();
			(dmg, current.buffer.take())
		});
		if panel
			.edge
			.is_some_and(|edge| !panel.state.anchor.contains(edge))
		{
			use smithay::reexports::{
				wayland_protocols_wlr::layer_shell::v1::server::zwlr_layer_surface_v1::Error,
				wayland_server::Resource,
			};
			panel
				.role
				.shell_surface()
				.post_error(Error::InvalidExclusiveEdge, "edge must be anchored");
			return true;
		}
		let removed = matches!(buffer, Some(BufferAssignment::Removed));
		let new_buffer = matches!(buffer, Some(BufferAssignment::NewBuffer(_)));
		match buffer {
			Some(BufferAssignment::NewBuffer(b)) => {
				panel.revision = panel.revision.wrapping_add(1);
				crate::scale::record_format(surface, &b);
				if !panel.role.ensure_configured() {
					b.release();
					return true;
				}
				if let Some(direct) = crate::direct::Frame::attach(&b, false, &panel.direct) {
					// Keep the DMA-BUF for zero-copy Vulkan import on supported adapters.
					panel.direct = Some(direct);
					panel.frame = None;
				} else {
					panel.direct = None;
					panel.frame = copy_shm(&b, panel.frame.take());
					b.release();
				}
			}
			Some(BufferAssignment::Removed) => {
				panel.frame = None;
				panel.direct = None;
				panel.committed = false;
				panel.edge = None;
				panel.pending_edge = None;
			}
			None => {}
		}
		let interactivity_changed = panel.state.keyboard_interactivity != prev_interactivity;
		let arrange_changed = scene.arrange_panels() || removed;
		if arrange_changed {
			if removed {
				scene.invalidate();
			}
			self.configure_windows();
			self.sync_focus();
			self.refresh_pointer();
		} else if new_buffer {
			let panel = &scene.panels[panel_index];
			let new_size = panel
				.frame
				.as_ref()
				.map(|(w, h, _)| (*w as i32, *h as i32))
				.or_else(|| {
					panel
						.direct
						.as_ref()
						.map(|d| (d.dma.width() as i32, d.dma.height() as i32))
				});
			if let (Some(dmg), Some(size)) = (raw_damage, new_size)
				&& prev_size == Some(size)
			{
				scene.record_panel_damage(surface, dmg);
			}
			scene.damage_panel(surface);
		}
		if !arrange_changed {
			if interactivity_changed {
				self.sync_focus();
			}
			if input_region_changed {
				self.refresh_pointer();
			}
		}
		true
	}
	pub(crate) fn input_root(surface: &WlSurface) -> WlSurface {
		if get_role(surface) == Some(SUBSURFACE_ROLE)
			&& let Some((root, _)) = Self::subsurface_root(surface)
		{
			return root;
		}
		surface.clone()
	}
	fn subsurface_root(surface: &WlSurface) -> Option<(WlSurface, (i32, i32))> {
		let mut root = surface.clone();
		let mut offset = (0i32, 0i32);
		for _ in 0..16 {
			let loc = with_states(&root, |s| {
				s.cached_state
					.get::<SubsurfaceCachedState>()
					.current()
					.location
			});
			offset.0 = offset.0.saturating_add(loc.x);
			offset.1 = offset.1.saturating_add(loc.y);
			root = get_parent(&root)?;
			if get_role(&root) != Some(SUBSURFACE_ROLE) {
				return Some((root, offset));
			}
		}
		None
	}
	pub fn subsurface_commit(&mut self, surface: &WlSurface) -> bool {
		if get_role(surface) != Some(SUBSURFACE_ROLE) {
			return false;
		}
		let Some((root, offset)) = Self::subsurface_root(surface) else {
			return false;
		};
		let mut panel = self.scenes.iter_mut().find_map(|s| {
			s.panels
				.iter()
				.position(|p| p.surface() == &root)
				.map(|i| (s, i))
		});
		let children = if let Some((scene, index)) = &mut panel {
			&mut scene.panels[*index].subsurfaces
		} else if self.standalone && get_role(&root) == Some(XDG_TOPLEVEL_ROLE) {
			self.window_children.entry(root.clone()).or_default()
		} else {
			return false;
		};
		let buffer = with_states(surface, |s| {
			let mut attrs = s.cached_state.get::<SurfaceAttributes>();
			let current = attrs.current();
			current.damage.clear();
			current.buffer.take()
		});
		let (sub, mut needs_full) =
			if let Some(pos) = children.iter().position(|s| s.surface == *surface) {
				let sub = &mut children[pos];
				let moved = sub.location != offset;
				(sub, moved)
			} else {
				children.push(Subsurface {
					surface: surface.clone(),
					location: offset,
					frame: None,
					direct: None,
					revision: 0,
				});
				match children.last_mut() {
					Some(sub) => (sub, true),
					None => return true,
				}
			};
		sub.location = offset;
		let mut new_buffer = false;
		match buffer {
			Some(BufferAssignment::NewBuffer(b)) => {
				new_buffer = true;
				// The child record can be recreated before the next cache prune.
				sub.revision = crate::scanout::slide::new_buffer(surface);
				crate::scale::record_format(surface, &b);
				if let Some(direct) = crate::direct::Frame::attach(&b, false, &sub.direct) {
					sub.direct = Some(direct);
					sub.frame = None;
				} else {
					sub.direct = None;
					sub.frame = copy_shm(&b, sub.frame.take());
					b.release();
				}
			}
			Some(BufferAssignment::Removed) => {
				needs_full = true;
				sub.direct = None;
				sub.frame = None;
			}
			None => {}
		}
		if let Some((scene, _)) = panel {
			if needs_full {
				scene.invalidate();
			} else if new_buffer {
				scene.damage_panel(&root);
			}
		} else if let Some(scene) = self.scenes.iter_mut().find(|s| s.contains(&root)) {
			scene.damage_surface(&root);
			scene.update_gamescope_coverage(&self.window_children);
		}
		true
	}
	// Destroying wl_subsurface detaches the child without destroying wl_surface.
	pub fn prune_window_children(&mut self, removed: Option<&WlSurface>) {
		self.window_children.retain(|root, children| {
			let before = children.len();
			let mut moved = false;
			children.retain_mut(|sub| {
				if removed == Some(&sub.surface) || (sub.frame.is_none() && sub.direct.is_none()) {
					return false;
				}
				let Some((owner, offset)) = Self::subsurface_root(&sub.surface) else {
					return false;
				};
				moved |= sub.location != offset;
				sub.location = offset;
				owner == *root
			});
			if (moved || children.len() != before)
				&& let Some(scene) = self.scenes.iter_mut().find(|s| s.contains(root))
			{
				scene.damage_surface(root);
			}
			!children.is_empty()
		});
	}
	pub fn remove_subsurface(&mut self, surface: &WlSurface) {
		self.window_children.remove(surface);
		self.prune_window_children(Some(surface));
		for scene in &mut self.scenes {
			let mut changed = false;
			for panel in &mut scene.panels {
				let before = panel.subsurfaces.len();
				panel.subsurfaces.retain(|s| s.surface != *surface);
				if panel.subsurfaces.len() != before {
					changed = true;
				}
			}
			if changed {
				scene.invalidate();
			}
		}
	}
	pub fn remove_panel(&mut self, surface: &WlSurface) {
		self.popups_dismiss(surface);
		for scene in &mut self.scenes {
			if let Some(i) = scene.panels.iter().position(|p| p.surface() == surface) {
				scene.panels.remove(i);
				scene.panel_removed();
				scene.output.leave(surface);
				scene.arrange_panels();
				self.configure_windows();
				self.sync_focus();
				self.refresh_pointer();
				break;
			}
		}
	}
}
impl WlrLayerShellHandler for App {
	fn shell_state(&mut self) -> &mut WlrLayerShellState {
		&mut self.layer_shell
	}
	fn new_layer_surface(
		&mut self,
		role: LayerSurface,
		output: Option<WlOutput>,
		layer: Layer,
		namespace: String,
	) {
		let scene = if let Some(resource) = output {
			let target = Output::from_resource(&resource);
			self.scenes
				.iter_mut()
				.find(|s| Some(&s.output) == target.as_ref())
		} else {
			let x = self.pointer_position().0;
			self.scenes
				.iter_mut()
				.rev()
				.find(|s| f64::from(s.output.current_location().x) <= x)
		};
		let Some(scene) = scene else {
			role.send_close();
			return;
		};
		scene.output.enter(role.wl_surface());
		scene.scale.notify(role.wl_surface());
		scene.panels.push(Panel {
			role,
			namespace: namespace.into(),
			frame: None,
			direct: None,
			revision: 0,
			rect: scene.full_area(),
			popups: Vec::new(),
			subsurfaces: Vec::new(),
			state: State {
				layer,
				..Default::default()
			},
			committed: false,
			edge: None,
			pending_edge: None,
			last_input_region: None,
		});
	}
	fn new_popup(&mut self, _parent: LayerSurface, popup: PopupSurface) {
		self.popup_attach(popup);
	}
	fn layer_destroyed(&mut self, role: LayerSurface) {
		self.remove_panel(role.wl_surface());
	}
}

#[test]
fn test_layer_reservations_and_margins() {
	let mut area = Rect {
		x: 0,
		y: 0,
		w: 768,
		h: 480,
	};
	let mut state = State {
		anchor: Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
		size: (0, 36).into(),
		exclusive_zone: ExclusiveZone::Exclusive(36),
		..Default::default()
	};
	assert_eq!(
		place(state, area),
		Rect {
			x: 0,
			y: 0,
			w: 768,
			h: 36
		}
	);
	reserve(state, &mut area);
	assert_eq!(
		area,
		Rect {
			x: 0,
			y: 36,
			w: 768,
			h: 444
		}
	);
	state.anchor = Anchor::LEFT | Anchor::TOP;
	reserve(state, &mut area);
	assert_eq!(area.w, 768);
	state.anchor = Anchor::RIGHT;
	state.margin.right = 4;
	state.size = (36, 100).into();
	assert_eq!(
		place(state, area),
		Rect {
			x: 728,
			y: 208,
			w: 36,
			h: 100
		}
	);
	reserve(state, &mut area);
	assert_eq!(area.w, 728);
	state.exclusive_zone = ExclusiveZone::Exclusive(9999);
	reserve(state, &mut area);
	assert_eq!(area.w, 1);
}

#[test]
fn test_layers_panel_visible_fullscreen_covers_lower() {
	for layer in [Layer::Background, Layer::Bottom, Layer::Top, Layer::Overlay] {
		assert!(panel_visible(false, false, layer, true));
		assert!(panel_visible(false, true, layer, true));
		assert!(!panel_visible(true, false, layer, false));
	}
	// Covering fullscreen hides everything except Overlay.
	assert!(!panel_visible(true, true, Layer::Background, true));
	assert!(!panel_visible(true, true, Layer::Bottom, true));
	assert!(!panel_visible(true, true, Layer::Top, true));
	assert!(panel_visible(true, true, Layer::Overlay, true));
	// Non-covering fullscreen keeps all layers visible.
	for layer in [Layer::Background, Layer::Bottom, Layer::Top, Layer::Overlay] {
		assert!(panel_visible(true, false, layer, true));
	}
}

#[test]
fn test_layers_panel_visible_gamescope_covers_output() -> crate::Result<()> {
	use smithay::reexports::wayland_server::Display;
	let display = Display::<App>::new()?;
	let mut scene = Scene::new(&display.handle(), "test");
	scene.fullscreen = true;
	scene.gamescope = true;
	scene.gamescope_covers_output = true;
	assert!(scene.fullscreen_covers_lower());
	// Turning off coverage falls back to the mapped anchor surface check (none here).
	scene.gamescope_covers_output = false;
	assert!(!scene.fullscreen_covers_lower());
	// Non-gamescope ignores the cached gamescope flag.
	scene.gamescope = false;
	scene.gamescope_covers_output = true;
	assert!(!scene.fullscreen_covers_lower());
	Ok(())
}

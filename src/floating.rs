//! Floating geometry is in output-local logical coordinates, in paint order.
use crate::{server::App, tiling::Rect};
use smithay::{
	reexports::wayland_server::protocol::wl_surface::WlSurface,
	wayland::{
		compositor::{SurfaceAttributes, with_states},
		shell::xdg::SurfaceCachedState,
		viewporter::ViewportCachedState,
	},
};
use smithay::{
	reexports::{
		wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge as Edge,
		wayland_server::protocol::wl_seat::WlSeat,
	},
	utils::Serial,
};
use std::rc::Rc;

// A terminal snapshot lets a watcher match a release to the move it saw.
// A cancellation removes the record without publishing pointer coordinates.
#[derive(Clone, PartialEq, serde::Serialize)]
pub struct WorkspaceDrag {
	serial: u64,
	window: String,
	#[serde(flatten)]
	phase: Phase,
	#[serde(skip_serializing_if = "Option::is_none")]
	preview: Option<Preview>,
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	shrunk: bool,
}

#[derive(Clone, PartialEq, serde::Serialize)]
struct Preview {
	workspace: crate::workspace::Id,
	x: f64,
	y: f64,
}

#[derive(Clone, PartialEq, serde::Serialize)]
#[serde(tag = "phase", rename_all = "lowercase")]
enum Phase {
	Begin,
	End {
		position: (f64, f64),
		source: crate::workspace::Id,
	},
}

impl WorkspaceDrag {
	fn end(&mut self, position: (f64, f64), source: crate::workspace::Id) {
		self.phase = Phase::End { position, source };
		self.preview = None;
		self.shrunk = false;
	}
}

#[derive(Default)]
pub struct Floating {
	serial: u64,
	pub workspace_drag: Option<Rc<WorkspaceDrag>>,
	windows: Vec<(WlSurface, Rect)>,
	drag: Option<Drag>,
}
struct Drag {
	split: Option<(crate::workspace::Id, crate::tiling::Divider)>,
	surface: WlSurface,
	button: u32,
	edge: Edge,
	client: bool,
	start: (f64, f64),
	rect: Rect,
}

fn limit(n: i32, min: i32, max: i32) -> i32 {
	let low = min.max(1);
	n.clamp(low, if max > 0 { max.max(low) } else { i32::MAX })
}
impl Rect {
	fn constrained(mut self, surface: &WlSurface) -> Self {
		with_states(surface, |s| {
			let hints = *s.cached_state.get::<SurfaceCachedState>().current();
			self.w = limit(self.w, hints.min_size.w, hints.max_size.w);
			self.h = limit(self.h, hints.min_size.h, hints.max_size.h);
		});
		self
	}
	fn fit(mut self, (w, h): (i32, i32)) -> Self {
		self.w = self.w.clamp(1, w.max(1));
		self.h = self.h.clamp(1, h.max(1));
		self.x = self.x.clamp(0, (w - self.w).max(0));
		self.y = self.y.clamp(0, (h - self.h).max(0));
		self
	}
	fn dragged(mut self, edge: Edge, delta: (i32, i32), size: (i32, i32)) -> Self {
		if edge == Edge::None {
			self.x += delta.0;
			self.y += delta.1;
		} else {
			if matches!(edge, Edge::Left | Edge::TopLeft | Edge::BottomLeft) {
				self.w = (self.w - delta.0).max(64);
			}
			if matches!(edge, Edge::Right | Edge::TopRight | Edge::BottomRight) {
				self.w = (self.w + delta.0).max(64);
			}
			if matches!(edge, Edge::Top | Edge::TopLeft | Edge::TopRight) {
				self.h = (self.h - delta.1).max(48);
			}
			if matches!(edge, Edge::Bottom | Edge::BottomLeft | Edge::BottomRight) {
				self.h = (self.h + delta.1).max(48);
			}
		}
		self.fit(size)
	}
	fn anchored(mut self, start: Self, edge: Edge, size: (i32, i32)) -> Self {
		if matches!(edge, Edge::Left | Edge::TopLeft | Edge::BottomLeft) {
			self.w = self.w.min(start.x + start.w);
			self.x = start.x + start.w - self.w;
		} else {
			self.x = start.x;
			self.w = self.w.min(size.0 - self.x);
		}
		if matches!(edge, Edge::Top | Edge::TopLeft | Edge::TopRight) {
			self.h = self.h.min(start.y + start.h);
			self.y = start.y + start.h - self.h;
		} else {
			self.y = start.y;
			self.h = self.h.min(size.1 - self.y);
		}
		self.fit(size)
	}
}

impl Floating {
	pub fn dragging(&self) -> bool {
		self.drag.is_some()
	}
	pub fn forget(&mut self, surface: &WlSurface, window: Option<&str>) {
		if self.drag.as_ref().is_some_and(|d| d.surface == *surface) {
			self.drag = None;
		}
		if self
			.workspace_drag
			.as_ref()
			.is_some_and(|d| Some(d.window.as_str()) == window)
		{
			self.workspace_drag = None;
		}
		self.windows.retain(|(s, _)| s != surface);
	}
	pub fn remember(
		&mut self,
		surface: &WlSurface,
		index: usize,
		size: (i32, i32),
		buffer: Option<(i32, i32)>,
	) {
		self.remember_at_cursor(surface, index, size, buffer, None);
	}

	/// Remember a new floating window, centered on `cursor` (work-area
	/// local) when given, otherwise on the cascaded offset.
	pub fn remember_at_cursor(
		&mut self,
		surface: &WlSurface,
		index: usize,
		size: (i32, i32),
		buffer: Option<(i32, i32)>,
		cursor: Option<(i32, i32)>,
	) {
		if self.windows.iter().any(|(s, _)| s == surface) {
			return;
		}
		let (w, h) = with_states(surface, |states| {
			let scale = states
				.cached_state
				.get::<SurfaceAttributes>()
				.current()
				.buffer_scale
				.max(1);
			let viewport = *states.cached_state.get::<ViewportCachedState>().current();
			viewport
				.size()
				.map(|v| (v.w, v.h))
				.or_else(|| buffer.map(|(w, h)| (w / scale, h / scale)))
		})
		.unwrap_or((size.0 * 2 / 3, size.1 * 2 / 3));
		let w = w.min(size.0 * 2 / 3);
		let h = h.min(size.1 * 2 / 3);
		let rect = match cursor {
			Some((cx, cy)) => Self::initial_rect(size, w, h, (cx, cy)),
			None => Rect {
				x: 16 + 32 * (index % 6) as i32,
				y: 16 + 32 * (index % 6) as i32,
				w,
				h,
			},
		};
		self.windows
			.push((surface.clone(), rect.constrained(surface).fit(size)));
	}

	/// Center a window of `w` x `h` on `cursor` in work-area-local
	/// coordinates, clamped inside the work area of `size`.
	pub fn initial_rect(size: (i32, i32), w: i32, h: i32, cursor: (i32, i32)) -> Rect {
		Rect {
			x: cursor.0 - w / 2,
			y: cursor.1 - h / 2,
			w,
			h,
		}
		.fit(size)
	}
	pub fn ordered(&self, surfaces: &[WlSurface], size: (i32, i32)) -> Vec<(WlSurface, Rect)> {
		self.windows
			.iter()
			.filter(|(s, _)| surfaces.contains(s))
			.map(|(s, r)| (s.clone(), r.fit(size)))
			.collect()
	}
	fn raise(&mut self, surface: &WlSurface) {
		if let Some(i) = self.windows.iter().position(|(s, _)| s == surface) {
			let window = self.windows.remove(i);
			self.windows.push(window);
		}
	}
	pub fn preview_drag(
		&mut self,
		window: &str,
		workspace: crate::workspace::Id,
		x: f64,
		y: f64,
	) -> bool {
		if !x.is_finite() || !y.is_finite() {
			return false;
		}
		let Some(drag) = self.workspace_drag.as_mut() else {
			return false;
		};
		if drag.window != window || !matches!(drag.phase, Phase::Begin) {
			return false;
		}
		Rc::make_mut(drag).preview = Some(Preview { workspace, x, y });
		true
	}
	pub fn shrink_drag(&mut self, window: &str) -> bool {
		let Some(drag) = self.workspace_drag.as_mut() else {
			return false;
		};
		if drag.window != window || !matches!(drag.phase, Phase::Begin) {
			return false;
		}
		Rc::make_mut(drag).shrunk = true;
		true
	}
	pub fn restore_drag(&mut self, window: &str) -> bool {
		let Some(drag) = self.workspace_drag.as_mut() else {
			return false;
		};
		if drag.window != window {
			return false;
		}
		let drag = Rc::make_mut(drag);
		drag.preview = None;
		drag.shrunk = false;
		true
	}
}

impl App {
	pub fn toggle_floating(&mut self) {
		if self.stacked {
			return;
		}
		let focus = self.seat.get_keyboard().and_then(|k| k.current_focus());
		let index = focus
			.as_ref()
			.map(|s| self.scene_index(s))
			.unwrap_or_else(|| {
				let x = self.pointer_position().0;
				self.scenes
					.iter()
					.rposition(|s| x >= f64::from(s.output.current_location().x))
					.unwrap_or_default()
			});
		let id = self.strip.at(index);
		if !self.strip.floating.remove(&id) {
			self.strip.floating.insert(id);
		}
		self.configure_windows();
		if self.scenes[index].floating
			&& let Some(s) = focus
		{
			self.floating.raise(&s);
			self.reflow();
		}
		self.refresh_pointer();
	}
	pub fn raise_float(&mut self, surface: &WlSurface) {
		self.floating.raise(surface);
		self.reflow();
		self.focus_window(Some(surface.clone()));
		self.refresh_pointer();
	}
	// The serial binds the shell's choice to a released window. Never use
	// the current keyboard target, which may have changed in the meantime.
	pub fn drop_window(&mut self, serial: u64, target: crate::workspace::Id) -> bool {
		let Some(event) = &self.floating.workspace_drag else {
			return false;
		};
		let Phase::End { source, .. } = event.phase else {
			return false;
		};
		if serial != event.serial || self.floating.dragging() {
			return false;
		}
		let Some(surface) = self.windows.find(&event.window) else {
			return false;
		};
		let Some(index) = self
			.scenes
			.iter()
			.position(|scene| scene.contains(&surface))
		else {
			return false;
		};
		if self.strip.at(index) != source {
			return false;
		}
		if source == target {
			self.floating.workspace_drag = None;
			return true;
		}
		if let Some(window) = self.parked.iter_mut().find(|w| w.surface == surface) {
			window.workspace = target;
		} else if let Some(window) = self.scenes[index].park(target) {
			self.parked.push(window);
			self.scenes[index].invalidate();
		} else {
			return false;
		}
		self.floating.workspace_drag = None;
		self.swipe.cancel();
		self.restore_windows();
		self.compact_strip();
		self.configure_windows();
		self.refresh_pointer();
		if self.window_focus().as_ref() == Some(&surface) {
			self.focus_window(self.scenes[index].front_surface());
		}
		true
	}
	pub fn move_surface_to_workspace(
		&mut self,
		surface: WlSurface,
		target: crate::workspace::Id,
	) -> bool {
		if let Some(window) = self.parked.iter_mut().find(|w| w.surface == surface) {
			if window.workspace == target {
				return true;
			}
			window.workspace = target;
			self.swipe.cancel();
			self.restore_windows();
			self.compact_strip();
			self.configure_windows();
			self.refresh_pointer();
			return true;
		}
		let Some(index) = self
			.scenes
			.iter()
			.position(|scene| scene.contains(&surface))
		else {
			return false;
		};
		if self.strip.at(index) == target {
			return true;
		}
		if let Some(window) = self.scenes[index].park(target) {
			self.parked.push(window);
			self.scenes[index].invalidate();
		} else {
			return false;
		}
		self.swipe.cancel();
		self.restore_windows();
		self.compact_strip();
		self.configure_windows();
		self.refresh_pointer();
		if self.window_focus().as_ref() == Some(&surface) {
			self.focus_window(self.scenes[index].front_surface());
		}
		true
	}
	pub fn cancel_drag(&mut self) {
		self.floating.workspace_drag = None;
		if let Some(drag) = self.floating.drag.take()
			&& drag.edge != Edge::None
		{
			self.resizing(&drag.surface, false);
		}
	}
	pub fn client_drag(&mut self, surface: &WlSurface, seat: WlSeat, serial: Serial, edge: Edge) {
		if !self.standalone || !self.seat.owns(&seat) || self.floating.drag.is_some() {
			return;
		}
		let Some(pointer) = self.seat.get_pointer().filter(|p| p.has_grab(serial)) else {
			return;
		};
		let Some(grab) = pointer.grab_start_data() else {
			return;
		};
		if grab
			.focus
			.as_ref()
			.map(|(s, _)| Self::input_root(s))
			.as_ref() != Some(surface)
		{
			return;
		}
		let scene = &self.scenes[self.scene_index(surface)];
		if !scene.floating {
			return;
		}
		let Some((_, rect)) = scene.tiles.iter().find(|(s, _)| s == surface) else {
			return;
		};
		self.begin_drag(Drag {
			split: None,
			surface: surface.clone(),
			rect: *rect,
			button: grab.button,
			start: (grab.location.x, grab.location.y),
			client: true,
			edge,
		});
	}
	pub(crate) fn begin_x11_drag(&mut self, surface: &WlSurface, button: u32, edge: Edge) {
		let button = match button {
			1 => 272,
			2 => 274,
			3 => 273,
			n if n >= 4 => 271 + n,
			_ => button,
		};
		if !self.standalone || self.floating.drag.is_some() {
			return;
		}
		let rect = {
			let scene = &self.scenes[self.scene_index(surface)];
			if !scene.floating {
				return;
			}
			let Some((_, rect)) = scene.tiles.iter().find(|(s, _)| s == surface) else {
				return;
			};
			*rect
		};
		let start = self.pointer_position();
		self.begin_drag(Drag {
			split: None,
			surface: surface.clone(),
			rect,
			button,
			start,
			client: true,
			edge,
		});
	}
	fn resizing(&self, surface: &WlSurface, active: bool) {
		self.set_window_resizing(surface, active);
	}
	fn begin_drag(&mut self, mut drag: Drag) {
		let work = self.scenes[self.scene_index(&drag.surface)].work_area();
		drag.rect.x -= work.x;
		drag.rect.y -= work.y;
		if drag.edge != Edge::None {
			self.resizing(&drag.surface, true);
		} else if let Some(window) = self.windows.get(&drag.surface) {
			self.floating.serial = self.floating.serial.wrapping_add(1);
			self.floating.workspace_drag = Some(Rc::new(WorkspaceDrag {
				serial: self.floating.serial,
				window: window.id.clone(),
				phase: Phase::Begin,
				preview: None,
				shrunk: false,
			}));
		}
		self.floating.drag = Some(drag);
	}
	pub fn float_button(&mut self, button: u32, pressed: bool) -> bool {
		if !pressed {
			if let Some(drag) = self.floating.drag.take_if(|d| d.button == button) {
				if drag.edge != Edge::None {
					self.resizing(&drag.surface, false);
				} else {
					let position = self.pointer_position();
					self.cross_output(
						&drag.surface,
						self.scene_index(&drag.surface),
						position.0,
						true,
					);
					let source = self.strip.at(self.scene_index(&drag.surface));
					if let Some(event) = &mut self.floating.workspace_drag {
						Rc::make_mut(event).end(position, source);
					}
				}
				self.refresh_pointer();
				return !drag.client;
			}
			return false;
		}
		if self.floating.drag.is_some() || !matches!(button, 272 | 273) {
			return false;
		}
		let start = self.pointer_position();
		let scene = self.at_x(start.0);
		let Some((surface, _)) = scene.hit(start.0, start.1, &self.window_children) else {
			return false;
		};
		let surface = Self::input_root(&surface);
		let Some((_, rect)) = scene.tiles.iter().find(|(s, _)| *s == surface) else {
			return false;
		};
		let rect = *rect;
		let grab = self.seat.get_keyboard().is_some_and(|k| {
			let m = k.modifier_state();
			m.logo && !m.ctrl && !m.alt && !m.shift
		}) && self.seat.get_pointer().is_some_and(|p| !p.is_grabbed());
		if !scene.floating {
			if !grab || button != 273 || scene.tiles.len() < 2 {
				return false;
			}
			let id = self.strip.at(self.scene_index(&surface));
			let offsets = self.strip.splits.get(&id).map_or(&[][..], Vec::as_slice);
			let Some(split) = crate::tiling::nearest(scene, rect, start, offsets) else {
				return false;
			};
			self.begin_drag(Drag {
				split: Some((id, split)),
				surface,
				button,
				client: false,
				edge: if split.axis == 0 {
					Edge::Right
				} else {
					Edge::Bottom
				},
				start,
				rect,
			});
			return true;
		}
		self.raise_float(&surface);
		if grab {
			self.begin_drag(Drag {
				split: None,
				client: false,
				edge: if button == 273 {
					Edge::BottomRight
				} else {
					Edge::None
				},
				surface,
				button,
				start,
				rect,
			});
		}
		grab
	}
	// Keep the press offset in destination-local coordinates. A tiled workspace
	// only takes ownership on release so crossing it does not reflow its clients.
	fn cross_output(&mut self, surface: &WlSurface, from: usize, x: f64, release: bool) {
		let source = &self.scenes[from];
		if !source.floating || !source.contains(surface) {
			return;
		}
		let destination = self.at_x(x);
		let origin = source.output.current_location().x;
		let target = destination.output.current_location().x;
		if target == origin
			|| (!release && !destination.floating)
			|| destination
				.mapped
				.as_ref()
				.is_some_and(|s| self.fullscreen.contains(s))
			|| self
				.seat
				.get_keyboard()
				.and_then(|k| k.current_focus())
				.as_ref() != Some(surface)
		{
			return;
		}
		let Some(to) = self
			.scenes
			.iter()
			.position(|s| s.output == destination.output)
		else {
			return;
		};
		let a = source.work_area();
		let b = destination.work_area();
		if let Some(drag) = self.floating.drag.as_mut() {
			drag.start.0 += f64::from(target - origin + b.x - a.x);
			drag.start.1 += f64::from(b.y - a.y);
		}
		self.navigate(
			crate::workspace::Navigation::Move(to as i32 - from as i32),
			true,
		);
	}
	pub fn float_motion(&mut self, position: (f64, f64)) -> bool {
		let Some(drag) = &self.floating.drag else {
			return false;
		};
		let mut i = self.scene_index(&drag.surface);
		let source = &self.scenes[i];
		if let Some((id, split)) = drag.split {
			if self.strip.at(i) != id
				|| source.floating
				|| !source.tiles.iter().any(|(s, _)| *s == drag.surface)
			{
				return true;
			}
			let delta =
				[position.0 - drag.start.0, position.1 - drag.start.1][split.axis].round() as i32;
			let next = split
				.offset
				.saturating_add(delta)
				.clamp(split.range[0], split.range[1]);
			let offsets = self.strip.splits.entry(id).or_default();
			if offsets.len() <= split.index {
				offsets.resize(split.index + 1, 0);
			}
			if offsets[split.index] != next {
				offsets[split.index] = next;
				self.configure_windows();
			}
			return true;
		}
		let local_x = position.0 - f64::from(source.output.current_location().x);
		if drag.edge == Edge::None
			&& (local_x < 0. || local_x >= f64::from(source.size.0))
			&& self.at_x(position.0).floating
		{
			let surface = drag.surface.clone();
			self.cross_output(&surface, i, position.0, false);
			i = self.scene_index(&surface);
		}
		let Some(drag) = &self.floating.drag else {
			return false;
		};
		let scene = &self.scenes[i];
		if !scene.floating || !scene.contains(&drag.surface) {
			return true;
		}
		let delta = (
			(position.0 - drag.start.0).round() as i32,
			(position.1 - drag.start.1).round() as i32,
		);
		let resize = drag.edge != Edge::None;
		let area = scene.work_area();
		let size = (area.w, area.h);
		let mut next = drag.rect.dragged(drag.edge, delta, size);
		if resize {
			next = next
				.constrained(&drag.surface)
				.anchored(drag.rect, drag.edge, size);
		}
		if let Some((_, rect)) = self
			.floating
			.windows
			.iter_mut()
			.find(|(s, _)| *s == drag.surface)
			&& *rect != next
		{
			*rect = next;
			if resize {
				self.configure_windows();
			} else {
				let placed = Rect {
					x: next.x + area.x,
					y: next.y + area.y,
					..next
				};
				if let Some((_, tile)) = self.scenes[i]
					.tiles
					.iter_mut()
					.find(|(s, _)| *s == drag.surface)
				{
					*tile = placed;
					self.scenes[i].invalidate();
				}
			}
		}
		true
	}
}

#[test]
fn test_floating_drag_preview_shrink_restore() {
	use crate::workspace::Id;
	fn active_drag(floating: &Floating) -> &WorkspaceDrag {
		match floating.workspace_drag.as_deref() {
			Some(drag) => drag,
			None => panic!("missing workspace drag record"),
		}
	}
	fn active_drag_mut(floating: &mut Floating) -> &mut WorkspaceDrag {
		match floating.workspace_drag.as_mut() {
			Some(drag) => Rc::make_mut(drag),
			None => panic!("missing workspace drag record"),
		}
	}
	let workspace = Id::from_raw(2);
	let mut floating = Floating::default();
	assert!(!floating.preview_drag("win", workspace, 10., 20.));
	assert!(!floating.shrink_drag("win"));
	assert!(!floating.restore_drag("win"));
	let mut floating = Floating {
		workspace_drag: Some(Rc::new(WorkspaceDrag {
			serial: 7,
			window: "win".into(),
			phase: Phase::Begin,
			preview: None,
			shrunk: false,
		})),
		..floating
	};
	assert!(!floating.preview_drag("other", workspace, 10., 20.));
	assert!(!floating.preview_drag("win", workspace, f64::NAN, 20.));
	assert!(!floating.shrink_drag("other"));
	assert!(!floating.restore_drag("other"));
	let drag = active_drag(&floating);
	assert!(drag.preview.is_none());
	assert!(!drag.shrunk);

	assert!(floating.preview_drag("win", workspace, 10., 20.));
	let drag = active_drag(&floating);
	let Some(preview) = drag.preview.as_ref() else {
		panic!("missing preview state");
	};
	assert_eq!(preview.workspace, workspace);
	assert_eq!((preview.x, preview.y), (10., 20.));

	assert!(floating.shrink_drag("win"));
	let drag = active_drag(&floating);
	assert!(drag.shrunk);
	assert!(drag.preview.is_some());

	assert!(floating.restore_drag("win"));
	let drag = active_drag(&floating);
	assert!(drag.preview.is_none());
	assert!(!drag.shrunk);

	assert!(floating.preview_drag("win", workspace, 1., 2.));
	assert!(floating.shrink_drag("win"));
	let drag = active_drag_mut(&mut floating);
	drag.end((5., 6.), Id::from_raw(1));
	assert!(matches!(
		drag.phase,
		Phase::End {
			position: (5., 6.),
			source
		} if source == Id::from_raw(1)
	));
	assert!(drag.preview.is_none());
	assert!(!drag.shrunk);
	assert!(!floating.preview_drag("win", workspace, 1., 2.));
	assert!(!floating.shrink_drag("win"));
	assert!(floating.restore_drag("win"));
}

#[test]
fn test_floating_drag_preview_serializes_extension() -> crate::Result<()> {
	use crate::workspace::Id;
	let mut floating = Floating {
		workspace_drag: Some(Rc::new(WorkspaceDrag {
			serial: 7,
			window: "win".into(),
			phase: Phase::Begin,
			preview: None,
			shrunk: false,
		})),
		..Default::default()
	};
	let Some(drag) = floating.workspace_drag.as_deref() else {
		panic!("missing workspace drag record");
	};
	let plain = serde_json::to_value(drag)?;
	assert_eq!(plain["serial"], 7);
	assert_eq!(plain["window"], "win");
	assert_eq!(plain["phase"], "begin");
	assert!(plain.get("preview").is_none());
	assert!(plain.get("shrunk").is_none());

	assert!(floating.preview_drag("win", Id::from_raw(2), 10., 20.));
	assert!(floating.shrink_drag("win"));
	let Some(drag) = floating.workspace_drag.as_deref() else {
		panic!("missing workspace drag record");
	};
	let extended = serde_json::to_value(drag)?;
	assert_eq!(
		extended["preview"],
		serde_json::json!({"workspace": 2, "x": 10.0, "y": 20.0})
	);
	assert_eq!(extended["shrunk"], true);
	Ok(())
}

#[test]
fn test_floating_move_resize_clamps_to_output() {
	let r = Rect {
		x: 16,
		y: 16,
		w: 200,
		h: 200,
	};
	let moved = r.dragged(Edge::None, (900, 600), (768, 480));
	assert_eq!((moved.x, moved.y), (568, 280));
	let small = moved.dragged(Edge::BottomRight, (-900, -600), (768, 480));
	assert_eq!((small.w, small.h), (64, 48));
	let size = (768, 480);
	assert_eq!(
		moved
			.dragged(Edge::BottomRight, (200, 200), size)
			.anchored(moved, Edge::BottomRight, size),
		moved
	);
	for (edge, expected) in [
		(Edge::TopLeft, (0, 0, 216, 216)),
		(Edge::Left, (0, 16, 216, 200)),
		(Edge::Top, (16, 0, 200, 216)),
		(Edge::Right, (16, 16, 64, 200)),
		(Edge::Bottom, (16, 16, 200, 48)),
		(Edge::TopRight, (16, 0, 64, 216)),
		(Edge::BottomLeft, (0, 16, 216, 48)),
	] {
		let n = r.dragged(edge, (-500, -500), size).anchored(r, edge, size);
		assert_eq!((n.x, n.y, n.w, n.h), expected);
	}
	assert_eq!(
		moved.fit((80, 60)),
		Rect {
			x: 0,
			y: 0,
			w: 80,
			h: 60
		}
	);
}

#[test]
fn test_floating_initial_rect_centers_and_clamps() {
	let size = (768, 480);
	assert_eq!(
		Floating::initial_rect(size, 200, 200, (384, 240)),
		Rect {
			x: 284,
			y: 140,
			w: 200,
			h: 200
		}
	);
	// Cursor at the work-area edge clamps cleanly inside.
	assert_eq!(
		Floating::initial_rect(size, 200, 200, (0, 0)),
		Rect {
			x: 0,
			y: 0,
			w: 200,
			h: 200
		}
	);
	assert_eq!(
		Floating::initial_rect(size, 200, 200, (768, 480)),
		Rect {
			x: 568,
			y: 280,
			w: 200,
			h: 200
		}
	);
	// Oversized windows shrink to the work area.
	assert_eq!(
		Floating::initial_rect(size, 900, 600, (10, 10)),
		Rect {
			x: 0,
			y: 0,
			w: 768,
			h: 480
		}
	);
}

#[test]
fn test_floating_size_hints() {
	assert_eq!(limit(100, 160, 0), 160);
	assert_eq!(limit(300, 0, 250), 250);
	assert_eq!(limit(300, 0, 0), 300);
	assert_eq!(limit(120, 125, 125), 125);
}

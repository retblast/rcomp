//! gamescope-specific direct-scanout handling.
//!
//! gamescope runs as a nested compositor. Its Wayland backend decorates one
//! libdecor toplevel (plane 0, `app_id` "gamescope") and presents content on
//! child `wl_subsurface` planes. Two presentation shapes matter here:
//!
//! - Composite mode: plane 0 carries a full-output composite buffer and the
//!   child planes are detached. The ordinary lone-fullscreen path handles it.
//! - Passthrough mode: plane 0 carries a 1x1 opaque backing and the base game
//!   layer is a child plane with a viewport that scales the game buffer to the
//!   output. This module selects that base layer for direct scanout.
//!
//! Detection keys on the toplevel `app_id`, which gamescope sets unconditionally
//! in its own backend (independent of Steam/Proton). The title is not stable:
//! gamescope rewrites it to the guest application name.

use crate::{
	direct::Frame,
	layers::{Subsurface, WindowChildren},
	outputs::Scene,
};
use smithay::{
	backend::allocator::Buffer as _,
	reexports::wayland_server::protocol::{wl_output::Transform, wl_surface::WlSurface},
	wayland::compositor::{SurfaceAttributes, with_states},
};
use std::rc::Rc;

/// gamescope sets this `app_id` on its toplevel in its own Wayland backend,
/// regardless of whether Steam, Proton, or a manual `gamescope -- <cmd>` launch
/// started it. The title changes to the guest app name, so it is not a signal.
pub fn is_gamescope(app_id: &str) -> bool {
	app_id == "gamescope"
}

/// True when a child surface is a plain buffer: buffer scale 1 and no rotation.
/// A plain buffer can map onto a KMS plane without extra scaling or transform.
pub fn surface_plain(surface: &WlSurface) -> bool {
	with_states(surface, |s| {
		let mut attrs = s.cached_state.get::<SurfaceAttributes>();
		let current = attrs.current();
		current.buffer_scale == 1 && current.buffer_transform == Transform::Normal
	})
}

/// Read the surface buffer transform.
pub fn surface_transform(surface: &WlSurface) -> Transform {
	with_states(surface, |s| {
		s.cached_state
			.get::<SurfaceAttributes>()
			.current()
			.buffer_transform
	})
}

/// One gamescope content layer reduced to the facts the direct-scanout decision
/// needs. Layers are listed bottom-to-top in paint order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContentLayer {
	/// Physical origin of the layer destination on the output.
	pub origin: (i32, i32),
	/// Physical destination size.
	pub size: (u32, u32),
	/// Whether the layer is marked opaque.
	pub opaque: bool,
	/// Whether the layer carries a buffer that would be visible.
	pub has_content: bool,
	/// Buffer size in pixels.
	pub buffer: (u32, u32),
	/// True when the viewport source covers the whole buffer (no crop).
	pub full_source: bool,
	/// True when the buffer is plain (scale 1, no transform).
	pub plain: bool,
	/// Surface buffer transform.
	pub transform: Transform,
}

/// What to do with a gamescope fullscreen scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
	/// The base layer maps 1:1 onto the output; scan it out directly. Carries
	/// the index of the base layer.
	Scanout(usize),
	/// The base layer needs KMS plane scaling; not supported yet. Carries the
	/// index of the base layer.
	Scaled(usize),
	/// Not eligible; keep composing. Carries a stable reason for logging.
	Compose(&'static str),
}

/// True when the layer covers the whole output from a non-positive origin.
fn covers(layer: &ContentLayer, output: (u32, u32)) -> bool {
	let (ow, oh) = (i64::from(output.0), i64::from(output.1));
	let ox = i64::from(layer.origin.0);
	let oy = i64::from(layer.origin.1);
	ox <= 0 && oy <= 0 && ox + i64::from(layer.size.0) >= ow && oy + i64::from(layer.size.1) >= oh
}

/// Pick the gamescope content layer to scan out, or explain why not.
///
/// The base layer is the bottom-most opaque layer that covers the whole output.
/// Any visible layer above it is an overlay (Steam UI, notification, cursor) and
/// forces composition. The base is only a 1:1 scanout when it is plain, has no
/// crop, starts at the origin, and its buffer already matches the output size.
pub fn decide(layers: &[ContentLayer], output: (u32, u32)) -> Decision {
	let Some(base) = layers
		.iter()
		.position(|l| l.has_content && l.opaque && covers(l, output))
	else {
		return Decision::Compose("no_opaque_fullscreen_layer");
	};
	if layers[base + 1..].iter().any(|l| l.has_content) {
		return Decision::Compose("overlay_above_base");
	}
	let layer = &layers[base];
	let identity = layer.full_source
		&& layer.plain
		&& layer.origin == (0, 0)
		&& layer.size == output
		&& layer.buffer == output;
	if identity {
		Decision::Scanout(base)
	} else {
		Decision::Scaled(base)
	}
}

/// Scaled direct-scanout geometry for a gamescope content layer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScaledLayer {
	pub transform: Transform,
	pub src: [f64; 4],
	pub buffer: (u32, u32),
	pub origin: (i32, i32),
	pub size: (u32, u32),
}

/// Outcome of a gamescope content-layer selection.
pub struct Outcome {
	pub decision: Decision,
	/// Present only when [`Decision`] is [`Decision::Scanout`] or [`Decision::Scaled`].
	pub frame: Option<Rc<Frame>>,
	pub scaled: Option<ScaledLayer>,
}

/// True when the mapped gamescope toplevel has a child subsurface that
/// opaquely covers the whole output and has no backdrop/glass regions.
pub fn has_opaque_covering_child(
	scene: &Scene,
	children: &WindowChildren,
	output: (u32, u32),
) -> bool {
	let Some(mapped) = scene.mapped.as_ref() else {
		return false;
	};
	let Some(subs) = children.get(mapped) else {
		return false;
	};
	if crate::material::has_hint_tree(mapped) {
		return false;
	}
	let px = |n: i32| (f64::from(n) * scene.scale.factor()).round() as i32;
	subs.iter().any(|sub| {
		content_layer(scene, sub, px).is_some_and(|(layer, _, _)| {
			layer.has_content && layer.opaque && covers(&layer, output)
		})
	})
}

/// Build the content-layer list from the mapped gamescope toplevel's children
/// and decide whether the base layer can be scanned out 1:1.
pub fn select(scene: &Scene, children: &WindowChildren, output: (u32, u32)) -> Outcome {
	let Some(mapped) = scene.mapped.as_ref() else {
		return Outcome {
			decision: Decision::Compose("no_mapped_surface"),
			frame: None,
			scaled: None,
		};
	};
	let Some(subs) = children.get(mapped) else {
		return Outcome {
			decision: Decision::Compose("no_children"),
			frame: None,
			scaled: None,
		};
	};
	let px = |n: i32| (f64::from(n) * scene.scale.factor()).round() as i32;
	let mut layers: Vec<ContentLayer> = Vec::with_capacity(subs.len());
	// `decide` indexes the filtered layer list; keep the original child index so
	// the selected base can be resolved back to its DMA-BUF frame.
	let mut indices: Vec<usize> = Vec::with_capacity(subs.len());
	let mut srcs: Vec<[f64; 4]> = Vec::with_capacity(subs.len());
	let mut transforms: Vec<Transform> = Vec::with_capacity(subs.len());
	for (index, sub) in subs.iter().enumerate() {
		let has_buffer = sub.direct.is_some() || sub.frame.is_some();
		match content_layer(scene, sub, px) {
			Some((layer, src, transform)) => {
				layers.push(layer);
				indices.push(index);
				srcs.push(src);
				transforms.push(transform);
			}
			None if has_buffer => {
				// A visible layer whose geometry cannot be computed. Dropping it
				// from the list could hide an overlay, so refuse direct scanout.
				return Outcome {
					decision: Decision::Compose("layer_geometry_unavailable"),
					frame: None,
					scaled: None,
				};
			}
			None => {}
		}
	}
	let decision = decide(&layers, output);
	let scaled = match decision {
		Decision::Scaled(index) => srcs.get(index).and_then(|src| {
			let layer = layers.get(index)?;
			let transform = *transforms.get(index)?;
			Some(ScaledLayer {
				transform,
				src: *src,
				buffer: layer.buffer,
				origin: layer.origin,
				size: layer.size,
			})
		}),
		_ => None,
	};
	let frame = match decision {
		Decision::Scanout(index) => indices
			.get(index)
			.and_then(|child| subs.get(*child))
			.and_then(|sub| sub.direct.clone()),
		Decision::Scaled(index) if scaled.is_some() => indices
			.get(index)
			.and_then(|child| subs.get(*child))
			.and_then(|sub| sub.direct.clone()),
		_ => None,
	};
	let decision = match (&decision, &frame) {
		(Decision::Scanout(_) | Decision::Scaled(_), None) => Decision::Compose("no_dmabuf"),
		_ => decision,
	};
	let scaled = if matches!(decision, Decision::Scaled(_)) {
		scaled
	} else {
		None
	};
	Outcome {
		decision,
		frame,
		scaled,
	}
}

/// Reduce one subsurface to a [`ContentLayer`], or `None` when it has no buffer.
fn content_layer(
	scene: &Scene,
	sub: &Subsurface,
	px: impl Fn(i32) -> i32,
) -> Option<(ContentLayer, [f64; 4], Transform)> {
	let (w, h) = if let Some(direct) = &sub.direct {
		(direct.dma.width(), direct.dma.height())
	} else if let Some(frame) = &sub.frame {
		(frame.0, frame.1)
	} else {
		return None;
	};
	let blit = scene.surface_blit(&sub.surface, w, h)?;
	let transform = surface_transform(&sub.surface);
	Some((
		ContentLayer {
			origin: (px(sub.location.0), px(sub.location.1)),
			size: (blit.dst[0], blit.dst[1]),
			opaque: blit.opaque,
			has_content: true,
			buffer: (w, h),
			full_source: blit.src == [0., 0., w as f32, h as f32],
			plain: surface_plain(&sub.surface),
			transform,
		},
		[
			f64::from(blit.src[0]),
			f64::from(blit.src[1]),
			f64::from(blit.src[2]),
			f64::from(blit.src[3]),
		],
		transform,
	))
}

#[test]
fn test_gamescope_is_gamescope_app_id() {
	assert!(is_gamescope("gamescope"));
	assert!(!is_gamescope("steam"));
	assert!(!is_gamescope(""));
	// The guest app title is not a detection signal.
	assert!(!is_gamescope("xeyes"));
}

#[cfg(test)]
fn layer(origin: (i32, i32), size: (u32, u32), buffer: (u32, u32)) -> ContentLayer {
	ContentLayer {
		origin,
		size,
		opaque: true,
		has_content: true,
		buffer,
		full_source: buffer == size,
		plain: true,
		transform: Transform::Normal,
	}
}

#[test]
fn test_gamescope_decide_identity_scanout() {
	// A single plain opaque layer that already matches the output scans out.
	let layers = [layer((0, 0), (2560, 1600), (2560, 1600))];
	assert_eq!(decide(&layers, (2560, 1600)), Decision::Scanout(0));
}

#[test]
fn test_gamescope_decide_scaled_not_scanout() {
	// A game buffer smaller than the output needs KMS plane scaling.
	let layers = [layer((0, 0), (2560, 1600), (1200, 800))];
	assert_eq!(decide(&layers, (2560, 1600)), Decision::Scaled(0));
}

#[test]
fn test_gamescope_decide_requires_opaque_full_coverage() {
	// Translucent base never scans out.
	let mut translucent = layer((0, 0), (2560, 1600), (2560, 1600));
	translucent.opaque = false;
	assert_eq!(
		decide(&[translucent], (2560, 1600)),
		Decision::Compose("no_opaque_fullscreen_layer")
	);
	// A layer that does not reach the output edge never scans out.
	let small = layer((0, 0), (1280, 720), (1280, 720));
	assert_eq!(
		decide(&[small], (2560, 1600)),
		Decision::Compose("no_opaque_fullscreen_layer")
	);
	// A positive origin leaves a gap at the output edge.
	let offset = layer((10, 0), (2560, 1600), (2560, 1600));
	assert_eq!(
		decide(&[offset], (2560, 1600)),
		Decision::Compose("no_opaque_fullscreen_layer")
	);
}

#[test]
fn test_gamescope_decide_overlay_above_base_forces_compose() {
	// Base plus a visible overlay above it must compose.
	let base = layer((0, 0), (2560, 1600), (2560, 1600));
	let mut overlay = layer((0, 0), (400, 300), (400, 300));
	overlay.opaque = false;
	assert_eq!(
		decide(&[base, overlay], (2560, 1600)),
		Decision::Compose("overlay_above_base")
	);
}

#[test]
fn test_gamescope_decide_selects_bottom_most_base() {
	// A no-content or translucent layer below the base is hidden by it.
	let mut hidden = layer((0, 0), (2560, 1600), (2560, 1600));
	hidden.opaque = false;
	let base = layer((0, 0), (2560, 1600), (2560, 1600));
	assert_eq!(decide(&[hidden, base], (2560, 1600)), Decision::Scanout(1));
}

#[test]
fn test_gamescope_decide_no_layers_composes() {
	assert_eq!(
		decide(&[], (2560, 1600)),
		Decision::Compose("no_opaque_fullscreen_layer")
	);
}

#[test]
fn test_gamescope_decide_offset_base_is_scaled_not_identity() {
	// A base that covers the output but starts off-origin is not a 1:1 scanout.
	let base = layer((-20, 0), (2600, 1600), (2600, 1600));
	assert_eq!(decide(&[base], (2560, 1600)), Decision::Scaled(0));
}

#[test]
fn test_gamescope_decide_crop_is_scaled() {
	// A cropped viewport source is not a full-buffer scanout.
	let mut cropped = layer((0, 0), (2560, 1600), (2560, 1600));
	cropped.full_source = false;
	assert_eq!(decide(&[cropped], (2560, 1600)), Decision::Scaled(0));
}

#[test]
fn test_gamescope_decide_non_plain_is_scaled() {
	// A transformed or buffer-scaled layer is not a 1:1 scanout.
	let mut transformed = layer((0, 0), (2560, 1600), (2560, 1600));
	transformed.plain = false;
	assert_eq!(decide(&[transformed], (2560, 1600)), Decision::Scaled(0));
}

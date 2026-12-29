//! Compositor-side cursor-light SDF edge glint for non-fullscreen windows.
//!
//! All geometry and color values are sourced from `meniscus_core::theme::Meniscus`.
use meniscus_core::theme::{Meniscus, Preferences};
use wgpu::*;

const DEFAULT_REACH_LOGICAL_PX: f32 = 140.0;

// One 256-byte slot per region, matching the Kawase optics ring, so many
// regions can carry distinct uniforms through one bound layout.
const RIM_SLOT_BYTES: usize = 256;
const RIM_SLOTS: usize = 64;

pub(super) struct RimPass {
	pipeline: RenderPipeline,
	uniform: Buffer,
	group: BindGroup,
	/// Next ring slot consumed by `draw`. Wraps at RIM_SLOTS. Writes and
	/// passes are recorded in order on a single in-order queue, so a slot
	/// is read by its pass before any later draw reuses it.
	slot: u32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Params {
	pub rect: [f32; 4],
	pub radius_px: f32,
	pub width_px: f32,
	pub opacity: f32,
	pub light_xy: [f32; 2],
	pub reach_px: f32,
	pub color_rgb: [f32; 3],
	pub dark_rgba: [f32; 4],
}

impl Params {
	/// Build rim parameters from `Meniscus` tokens. Returns `None` when the
	/// rim is disabled by accessibility/power preferences, missing cursor light,
	/// or when the cursor is farther than `reach_px` from `rect`.
	pub(super) fn from_tokens(
		tokens: &Meniscus,
		rect: [i32; 4],
		scale: f64,
		cursor_light: Option<(f64, f64)>,
		prefs: Preferences,
	) -> Option<Self> {
		if prefs.reduced_transparency || prefs.power_saver || prefs.high_contrast {
			return None;
		}
		let (lx, ly) = cursor_light?;
		let s = scale as f32;
		let lx_px = (lx * scale) as f32;
		let ly_px = (ly * scale) as f32;
		let reach_px = DEFAULT_REACH_LOGICAL_PX * s;
		let rect_f = rect.map(|v| v as f32);
		let dx = if lx_px < rect_f[0] {
			rect_f[0] - lx_px
		} else if lx_px > rect_f[2] {
			lx_px - rect_f[2]
		} else {
			0.0
		};
		let dy = if ly_px < rect_f[1] {
			rect_f[1] - ly_px
		} else if ly_px > rect_f[3] {
			ly_px - rect_f[3]
		} else {
			0.0
		};
		if dx * dx + dy * dy > reach_px * reach_px {
			return None;
		}
		let rim = tokens.glass.rim.light;
		// The compositor-side rim is a specular accent, not a fill: cap the
		// peak opacity so it reads clearly on dark and light windows without
		// washing out the edge.
		let opacity = (f32::from(rim.alpha) / 255.0).min(0.55);
		if opacity <= 0.001 {
			return None;
		}
		let dark = tokens.glass.rim.dark;
		Some(Self {
			rect: rect_f,
			radius_px: tokens.radii.container * s,
			width_px: tokens.droplet.rim_light.width * s,
			opacity,
			light_xy: [lx_px, ly_px],
			reach_px,
			color_rgb: [
				f32::from(rim.red) / 255.0,
				f32::from(rim.green) / 255.0,
				f32::from(rim.blue) / 255.0,
			],
			dark_rgba: [
				f32::from(dark.red) / 255.0,
				f32::from(dark.green) / 255.0,
				f32::from(dark.blue) / 255.0,
				f32::from(dark.alpha) / 255.0,
			],
		})
	}

	fn pack(self) -> [u8; 80] {
		let values = [
			self.rect[0],
			self.rect[1],
			self.rect[2],
			self.rect[3],
			self.radius_px,
			self.width_px,
			self.opacity,
			0.0,
			self.light_xy[0],
			self.light_xy[1],
			self.reach_px,
			1.0,
			self.color_rgb[0],
			self.color_rgb[1],
			self.color_rgb[2],
			0.0,
			self.dark_rgba[0],
			self.dark_rgba[1],
			self.dark_rgba[2],
			self.dark_rgba[3],
		];
		let mut out = [0u8; 80];
		for (chunk, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(values) {
			chunk.copy_from_slice(&v.to_le_bytes());
		}
		out
	}

	fn scissor(self, target_size: (u32, u32)) -> Option<[u32; 4]> {
		let pad = 2.0;
		// Intersect the window rect with the cursor light reach box so the
		// fragment shader skips pixels that `rim.wgsl` would immediately discard.
		let x0 = (self.rect[0] - pad)
			.max(self.light_xy[0] - self.reach_px)
			.floor()
			.max(0.0) as u32;
		let y0 = (self.rect[1] - pad)
			.max(self.light_xy[1] - self.reach_px)
			.floor()
			.max(0.0) as u32;
		let x1 = (self.rect[2] + pad)
			.min(self.light_xy[0] + self.reach_px)
			.ceil()
			.min(target_size.0 as f32) as u32;
		let y1 = (self.rect[3] + pad)
			.min(self.light_xy[1] + self.reach_px)
			.ceil()
			.min(target_size.1 as f32) as u32;
		(x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
	}

	/// Bounds that must be restored before a rim repaint: the union of the
	/// previous and current scissor regions. Restoring only the current
	/// region leaves pixels from a previous rim (which moved with the
	/// cursor, resized, or disappeared) on screen; restoring only the
	/// previous region clips the new rim. `None` when neither rim drew.
	pub(super) fn dirty_box(
		prev: Option<super::region::Region>,
		curr: Option<super::region::Region>,
	) -> Option<super::region::Region> {
		match (prev, curr) {
			(Some(a), Some(b)) => Some(a.union(b)),
			(Some(a), None) | (None, Some(a)) => Some(a),
			(None, None) => None,
		}
	}

	pub(super) fn scissor_region(self, target_size: (u32, u32)) -> Option<super::region::Region> {
		let [x, y, w, h] = self.scissor(target_size)?;
		Some(super::region::Region {
			x,
			y,
			right: x + w,
			bottom: y + h,
		})
	}
}

impl RimPass {
	pub(super) fn new(device: &Device, format: TextureFormat) -> Self {
		let shader = device.create_shader_module(include_wgsl!("rim.wgsl"));
		let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
			label: Some("Window rim uniform layout"),
			entries: &[BindGroupLayoutEntry {
				binding: 0,
				visibility: ShaderStages::FRAGMENT,
				ty: BindingType::Buffer {
					ty: BufferBindingType::Uniform,
					has_dynamic_offset: true,
					min_binding_size: std::num::NonZeroU64::new(80),
				},
				count: None,
			}],
		});
		let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
			label: Some("Window rim pipeline layout"),
			bind_group_layouts: &[Some(&layout)],
			immediate_size: 0,
		});
		let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
			label: Some("Meniscus window rim glint"),
			layout: Some(&pipeline_layout),
			vertex: VertexState {
				module: &shader,
				entry_point: Some("vertex"),
				compilation_options: Default::default(),
				buffers: &[],
			},
			fragment: Some(FragmentState {
				module: &shader,
				entry_point: Some("fragment"),
				compilation_options: Default::default(),
				targets: &[Some(ColorTargetState {
					format,
					blend: Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING),
					write_mask: ColorWrites::ALL,
				})],
			}),
			primitive: Default::default(),
			multisample: Default::default(),
			depth_stencil: None,
			multiview_mask: None,
			cache: None,
		});
		let uniform = device.create_buffer(&BufferDescriptor {
			label: Some("Window rim uniform ring"),
			size: (RIM_SLOT_BYTES * RIM_SLOTS) as u64,
			usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		let group = device.create_bind_group(&BindGroupDescriptor {
			label: Some("Window rim group"),
			layout: &layout,
			entries: &[BindGroupEntry {
				binding: 0,
				resource: BindingResource::Buffer(BufferBinding {
					buffer: &uniform,
					offset: 0,
					size: std::num::NonZeroU64::new(80),
				}),
			}],
		});
		Self {
			pipeline,
			uniform,
			group,
			slot: 0,
		}
	}

	pub(super) fn draw(
		&mut self,
		encoder: &mut CommandEncoder,
		queue: &Queue,
		target_view: &TextureView,
		target_size: (u32, u32),
		params: Params,
	) {
		let Some([x, y, w, h]) = params.scissor(target_size) else {
			return;
		};
		let offset = (self.slot * RIM_SLOT_BYTES as u32) as u64;
		queue.write_buffer(&self.uniform, offset, &params.pack());
		self.slot = (self.slot + 1) % RIM_SLOTS as u32;
		let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
			color_attachments: &[Some(RenderPassColorAttachment {
				view: target_view,
				depth_slice: None,
				resolve_target: None,
				ops: Operations {
					load: LoadOp::Load,
					store: StoreOp::Store,
				},
			})],
			..Default::default()
		});
		pass.set_pipeline(&self.pipeline);
		pass.set_bind_group(0, &self.group, &[offset as u32]);
		pass.set_scissor_rect(x, y, w, h);
		pass.draw(0..3, 0..1);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_rim_wgsl_parses_and_packs_params() {
		let tokens = Meniscus::default();
		let params = Params::from_tokens(
			&tokens,
			[100, 100, 500, 400],
			2.0,
			Some((100.0, 100.0)),
			Preferences::default(),
		);
		let Some(params) = params else {
			panic!("expected rim params when cursor is inside rect");
		};
		assert_eq!(params.radius_px, tokens.radii.container * 2.0);
		assert_eq!(params.width_px, tokens.droplet.rim_light.width * 2.0);
		assert!(params.scissor((1920, 1080)).is_some());
		assert_eq!(params.pack().len(), 80);
	}

	#[test]
	fn test_rim_skips_when_far_or_disabled() {
		let tokens = Meniscus::default();
		let normal = Preferences::default();
		assert!(Params::from_tokens(&tokens, [100, 100, 500, 400], 1.0, None, normal).is_none());
		assert!(
			Params::from_tokens(
				&tokens,
				[100, 100, 500, 400],
				1.0,
				Some((1500.0, 1500.0)),
				normal,
			)
			.is_none()
		);
		let reduced = Preferences {
			reduced_transparency: true,
			..normal
		};
		assert!(
			Params::from_tokens(
				&tokens,
				[100, 100, 500, 400],
				1.0,
				Some((100.0, 100.0)),
				reduced,
			)
			.is_none()
		);
		let power = Preferences {
			power_saver: true,
			..normal
		};
		assert!(
			Params::from_tokens(
				&tokens,
				[100, 100, 500, 400],
				1.0,
				Some((100.0, 100.0)),
				power,
			)
			.is_none()
		);
		let contrast = Preferences {
			high_contrast: true,
			..normal
		};
		assert!(
			Params::from_tokens(
				&tokens,
				[100, 100, 500, 400],
				1.0,
				Some((100.0, 100.0)),
				contrast,
			)
			.is_none()
		);
	}

	#[test]
	fn test_rim_shader_keeps_glow_on_border() {
		let shader = include_str!("rim.wgsl");
		// The glint must not depend solely on the directional specular term,
		// which is zero when the cursor is on or just inside the border.
		assert!(
			shader.contains("proximity"),
			"rim shader needs proximity glow"
		);
		assert!(
			shader.contains("abs(dot("),
			"rim specular must be symmetric inside and outside the border"
		);
		assert!(
			shader.contains("intensity"),
			"rim shader needs blended intensity"
		);
		assert!(
			!shader.contains("ring * falloff * spec"),
			"alpha must not be spec-only"
		);
	}

	#[test]
	fn test_rim_peak_opacity_is_subtle() {
		let tokens = Meniscus::default();
		let params = Params::from_tokens(
			&tokens,
			[100, 100, 500, 400],
			2.0,
			Some((100.0, 100.0)),
			Preferences::default(),
		);
		let Some(params) = params else {
			panic!("expected rim params when cursor is inside rect");
		};
		assert!(
			params.opacity <= 0.55,
			"rim peak opacity must stay subtle: {}",
			params.opacity
		);
		// Color and width still come from Meniscus tokens.
		let rim = tokens.glass.rim.light;
		assert_eq!(
			params.color_rgb,
			[
				f32::from(rim.red) / 255.0,
				f32::from(rim.green) / 255.0,
				f32::from(rim.blue) / 255.0,
			]
		);
		assert_eq!(params.width_px, tokens.droplet.rim_light.width * 2.0);
	}

	#[test]
	fn test_rim_dirty_box_unions_prev_and_curr() {
		let a = super::super::region::Region {
			x: 10,
			y: 10,
			right: 50,
			bottom: 40,
		};
		let b = super::super::region::Region {
			x: 40,
			y: 30,
			right: 90,
			bottom: 80,
		};
		assert_eq!(
			Params::dirty_box(Some(a), Some(b)),
			Some(super::super::region::Region {
				x: 10,
				y: 10,
				right: 90,
				bottom: 80,
			})
		);
		assert_eq!(Params::dirty_box(Some(a), None), Some(a));
		assert_eq!(Params::dirty_box(None, Some(b)), Some(b));
		assert_eq!(Params::dirty_box(None, None), None);
	}

	#[test]
	fn test_rim_scissor_intersects_light_box() {
		let tokens = Meniscus::default();
		let params = Params::from_tokens(
			&tokens,
			[0, 0, 1920, 1080],
			1.0,
			Some((500.0, 500.0)),
			Preferences::default(),
		)
		.unwrap_or_else(|| panic!("expected rim params"));
		assert_eq!(params.scissor((1920, 1080)), Some([360, 360, 280, 280]));
	}
}

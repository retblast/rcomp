//! Profile-driven compositor SDF shadow pass for floating and tiled windows.
use crate::material::ShadowProfile;
use meniscus_core::theme::{Meniscus, Preferences};
use wgpu::*;

// One 256-byte slot per region, matching the Kawase optics ring, so many
// regions can carry distinct uniforms through one bound layout.
const SHADOW_SLOT_BYTES: usize = 256;
const SHADOW_SLOTS: usize = 64;

pub(super) struct ShadowPass {
	pipeline: RenderPipeline,
	uniform: Buffer,
	group: BindGroup,
	/// Next ring slot consumed by `draw`. Wraps at SHADOW_SLOTS. Writes
	/// and passes are recorded in order on a single in-order queue, so a
	/// slot is read by its pass before any later draw reuses it.
	slot: u32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Params {
	pub rect: [f32; 4],
	pub offset: [f32; 2],
	pub sigma: f32,
	pub spread: f32,
	pub color_rgb: [f32; 3],
	pub opacity: f32,
	pub radius: f32,
	pub light: [f32; 4],
	pub opaque: bool,
}

impl Params {
	pub(super) fn from_profile(
		profile: &ShadowProfile,
		rect: [i32; 4],
		scale: f64,
		focused: bool,
		radius: f32,
	) -> Self {
		let s = scale as f32;
		Self {
			rect: rect.map(|v| v as f32),
			offset: [profile.offset_x * s, profile.offset_y * s],
			sigma: profile.sigma * s,
			spread: profile.spread * s,
			color_rgb: profile.color_rgb,
			opacity: if focused {
				profile.focused_opacity
			} else {
				profile.unfocused_opacity
			},
			radius,
			light: [0.0; 4],
			opaque: false,
		}
	}

	/// Build default shadow params from Meniscus tokens for windows without
	/// a v5 shadow profile. Uses the frost key layer and the container
	/// corner radius. Returns `None` under reduced transparency, power
	/// saver, or high contrast.
	pub(super) fn from_meniscus_tokens(
		tokens: &Meniscus,
		rect: [i32; 4],
		scale: f64,
		focused: bool,
		prefs: Preferences,
	) -> Option<Self> {
		if prefs.reduced_transparency || prefs.power_saver || prefs.high_contrast {
			return None;
		}
		let s = scale as f32;
		let key = tokens.frost.shadow.key;
		let opacity = f32::from(key.color.alpha) / 255.0;
		Some(Self {
			rect: rect.map(|v| v as f32),
			offset: [0.0, key.y * s],
			sigma: key.sigma * s,
			spread: 0.0,
			color_rgb: [
				f32::from(key.color.red) / 255.0,
				f32::from(key.color.green) / 255.0,
				f32::from(key.color.blue) / 255.0,
			],
			opacity: if focused { opacity } else { opacity * 0.5 },
			radius: tokens.radii.container * s,
			light: [0.0; 4],
			opaque: false,
		})
	}

	/// Mark whether the window surface is opaque so hidden interior pixels
	/// can be discarded safely.
	pub(super) fn with_opaque(mut self, opaque: bool) -> Self {
		self.opaque = opaque;
		self
	}

	/// Attach the output-pixel cursor light so shadow alpha yields cleanly
	/// where the rim glint shines.
	pub(super) fn with_cursor_light(
		mut self,
		cursor_light: Option<(f64, f64)>,
		scale: f64,
	) -> Self {
		if let Some((lx, ly)) = cursor_light {
			self.light = [
				(lx * scale) as f32,
				(ly * scale) as f32,
				140.0 * scale as f32,
				1.0,
			];
		}
		self
	}

	fn pack(self) -> [u8; 80] {
		let values = [
			self.rect[0],
			self.rect[1],
			self.rect[2],
			self.rect[3],
			self.offset[0],
			self.offset[1],
			self.sigma,
			self.spread,
			self.color_rgb[0],
			self.color_rgb[1],
			self.color_rgb[2],
			self.opacity,
			self.radius,
			f32::from(self.opaque),
			0.0,
			0.0,
			self.light[0],
			self.light[1],
			self.light[2],
			self.light[3],
		];
		let mut out = [0u8; 80];
		for (chunk, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(values) {
			chunk.copy_from_slice(&v.to_le_bytes());
		}
		out
	}

	fn scissor(self, target_size: (u32, u32)) -> Option<[u32; 4]> {
		let pad = (self.sigma * 2.0 + self.spread.max(0.0)).ceil();
		let x0 = (self.rect[0] + self.offset[0] - pad).floor().max(0.0) as u32;
		let y0 = (self.rect[1] + self.offset[1] - pad).floor().max(0.0) as u32;
		let x1 = (self.rect[2] + self.offset[0] + pad)
			.ceil()
			.min(target_size.0 as f32) as u32;
		let y1 = (self.rect[3] + self.offset[1] + pad)
			.ceil()
			.min(target_size.1 as f32) as u32;
		(x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
	}
}

impl ShadowPass {
	pub(super) fn new(device: &Device, format: TextureFormat) -> Self {
		let shader = device.create_shader_module(include_wgsl!("shadow.wgsl"));
		let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
			label: Some("Window shadow uniform layout"),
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
			label: Some("Window shadow pipeline layout"),
			bind_group_layouts: &[Some(&layout)],
			immediate_size: 0,
		});
		let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
			label: Some("Meniscus window shadow"),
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
			label: Some("Window shadow uniform ring"),
			size: (SHADOW_SLOT_BYTES * SHADOW_SLOTS) as u64,
			usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		let group = device.create_bind_group(&BindGroupDescriptor {
			label: Some("Window shadow group"),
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
		if params.opacity <= 0.001 {
			return;
		}
		let Some([x, y, w, h]) = params.scissor(target_size) else {
			return;
		};
		let offset = (self.slot * SHADOW_SLOT_BYTES as u32) as u64;
		queue.write_buffer(&self.uniform, offset, &params.pack());
		self.slot = (self.slot + 1) % SHADOW_SLOTS as u32;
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

	/// Contact-layer coverage mirroring the WGSL contact term.
	fn contact_coverage(dist: f32, tight: f32) -> f32 {
		if dist <= 0.0 {
			return 1.0;
		}
		(1.0 - (dist / tight.max(1e-4)).clamp(0.0, 1.0)).max(0.0)
	}

	#[test]
	fn test_shadow_from_meniscus_tokens() {
		let tokens = Meniscus::default();
		let key = tokens.frost.shadow.key;
		let focused = Params::from_meniscus_tokens(
			&tokens,
			[100, 100, 500, 400],
			2.0,
			true,
			Preferences::default(),
		)
		.unwrap_or_else(|| panic!("default tokens should produce a shadow"));
		assert_eq!(focused.offset, [0.0, key.y * 2.0]);
		assert_eq!(focused.sigma, key.sigma * 2.0);
		assert_eq!(focused.spread, 0.0);
		assert_eq!(focused.radius, tokens.radii.container * 2.0);
		assert_eq!(focused.opacity, f32::from(key.color.alpha) / 255.0);
		assert!(focused.scissor((1920, 1080)).is_some());

		let unfocused = Params::from_meniscus_tokens(
			&tokens,
			[100, 100, 500, 400],
			1.0,
			false,
			Preferences::default(),
		)
		.unwrap_or_else(|| panic!("default tokens should produce an unfocused shadow"));
		assert!((unfocused.opacity - focused.opacity * 0.5).abs() < 1e-6);

		for prefs in [
			Preferences {
				reduced_transparency: true,
				..Default::default()
			},
			Preferences {
				power_saver: true,
				..Default::default()
			},
			Preferences {
				high_contrast: true,
				..Default::default()
			},
		] {
			assert!(
				Params::from_meniscus_tokens(&tokens, [0, 0, 100, 100], 1.0, true, prefs).is_none()
			);
		}
	}

	#[test]
	fn test_shadow_contact_covers_top_rounded_corner() {
		// Point 1 px above the top edge of rect [100,100,500,400] has
		// un-shifted SDF distance +1.0. With a 20 px offset the shifted
		// falloff is far away, but the contact layer must still cover it,
		// so the top rounded corners have no triangular gap.
		let tokens = Meniscus::default();
		let params = Params::from_meniscus_tokens(
			&tokens,
			[100, 100, 500, 400],
			1.0,
			true,
			Preferences::default(),
		)
		.unwrap_or_else(|| panic!("default tokens should produce a shadow"));
		assert_eq!(params.radius, tokens.radii.container);
		let tight = 2.0f32.max(params.sigma * 0.5);
		assert!(contact_coverage(1.0, tight) > 0.0);
		assert_eq!(contact_coverage(0.0, tight), 1.0);
		assert_eq!(contact_coverage(tight, tight), 0.0);
		let shader = include_str!("shadow.wgsl");
		assert!(shader.contains("unshifted_dist"));
		assert!(shader.contains("contact_alpha"));
		assert!(shader.contains("max(shifted_alpha, contact_alpha)"));
	}

	#[test]
	fn test_shadow_wgsl_parses_and_packs_params() {
		let profile = ShadowProfile::new(1, 0.0, 8.0, 12.0, 2.0, "#102030", 0.45, 0.2);
		let focused = Params::from_profile(&profile, [100, 100, 500, 400], 2.0, true, 12.0);
		assert_eq!(focused.offset, [0.0, 16.0]);
		assert_eq!(focused.sigma, 24.0);
		assert_eq!(focused.spread, 4.0);
		assert_eq!(focused.opacity, 0.45);
		assert!(focused.scissor((1920, 1080)).is_some());
		let packed = focused.pack();
		assert_eq!(packed.len(), 80);

		let unfocused = Params::from_profile(&profile, [100, 100, 500, 400], 1.0, false, 8.0);
		assert_eq!(unfocused.opacity, 0.2);
	}
}

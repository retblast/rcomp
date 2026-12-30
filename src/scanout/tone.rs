//! GPU B+C hybrid backdrop tone sampler.
//!
//! Renders one 1x2 column per region into a 64x2 Rgba8Unorm target with a
//! tiny fragment shader, then reads it back through a 2-slot async MAP_READ
//! ring buffer so sampling never stalls the compositor thread.

use crate::material::ToneSample;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use wgpu::*;

/// Maximum number of region columns a single ring slot can hold.
pub const MAX_SAMPLES: usize = 64;

/// One uniform block per region slot.
const UNIFORM_SLOT_BYTES: usize = 256;
/// One row of the readback buffer: 64 pixels of 4 bytes each.
const ROW_BYTES: usize = MAX_SAMPLES * 4;
/// Whole readback buffer for one ring slot: two rows of 256 bytes.
const BUF_BYTES: u64 = (ROW_BYTES * 2) as u64;
const RING_SLOTS: usize = 2;

/// One decoded tone sample ready for the tone tracker.
pub struct PendingTone {
	pub surface: WlSurface,
	pub region_id: u32,
	pub sample: ToneSample,
}

enum SlotState {
	Idle,
	Recording,
	/// Map in flight; `0 = pending, 1 = ok, 2 = err`.
	Pending(Arc<AtomicU8>),
}

struct RingSlot {
	buffer: wgpu::Buffer,
	state: SlotState,
	keys: Vec<(WlSurface, u32)>,
}

pub struct ToneSampler {
	pipeline: RenderPipeline,
	layout: BindGroupLayout,
	sampler: Sampler,
	uniforms: Buffer,
	target: Texture,
	target_view: TextureView,
	ring: [RingSlot; RING_SLOTS],
	next_write: usize,
	active_slot: Option<usize>,
	ready_to_map: Option<usize>,
}

impl ToneSampler {
	pub fn new(device: &wgpu::Device) -> Self {
		let shader = device.create_shader_module(include_wgsl!("tone.wgsl"));
		let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
			label: Some("Tone sampler bind group layout"),
			entries: &[
				BindGroupLayoutEntry {
					binding: 0,
					visibility: ShaderStages::FRAGMENT,
					ty: BindingType::Texture {
						sample_type: TextureSampleType::Float { filterable: true },
						view_dimension: TextureViewDimension::D2,
						multisampled: false,
					},
					count: None,
				},
				BindGroupLayoutEntry {
					binding: 1,
					visibility: ShaderStages::FRAGMENT,
					ty: BindingType::Sampler(SamplerBindingType::Filtering),
					count: None,
				},
				BindGroupLayoutEntry {
					binding: 2,
					visibility: ShaderStages::FRAGMENT,
					ty: BindingType::Buffer {
						ty: BufferBindingType::Uniform,
						has_dynamic_offset: true,
						min_binding_size: std::num::NonZeroU64::new(16),
					},
					count: None,
				},
			],
		});
		let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
			label: Some("Tone sampler pipeline layout"),
			bind_group_layouts: &[Some(&layout)],
			immediate_size: 0,
		});
		let sampler = device.create_sampler(&SamplerDescriptor {
			mag_filter: FilterMode::Linear,
			min_filter: FilterMode::Linear,
			..Default::default()
		});
		let uniforms = device.create_buffer(&BufferDescriptor {
			label: Some("Tone sampler uniforms"),
			size: (UNIFORM_SLOT_BYTES * MAX_SAMPLES) as u64,
			usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		let target = device.create_texture(&TextureDescriptor {
			label: Some("Tone sampler target"),
			size: Extent3d {
				width: 64,
				height: 2,
				depth_or_array_layers: 1,
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: TextureDimension::D2,
			format: TextureFormat::Rgba8Unorm,
			usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
			texture_binding_view_dimension: None,
			view_formats: &[],
		});
		let target_view = target.create_view(&Default::default());
		let ring = std::array::from_fn(|_| RingSlot {
			buffer: device.create_buffer(&BufferDescriptor {
				label: Some("Tone sampler ring slot"),
				size: BUF_BYTES,
				usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
				mapped_at_creation: false,
			}),
			state: SlotState::Idle,
			keys: Vec::new(),
		});
		let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
			label: Some("Tone sampler"),
			layout: Some(&pipeline_layout),
			vertex: VertexState {
				module: &shader,
				entry_point: Some("vertex"),
				compilation_options: Default::default(),
				buffers: &[],
			},
			fragment: Some(FragmentState {
				module: &shader,
				entry_point: Some("sample_tone"),
				compilation_options: Default::default(),
				targets: &[Some(ColorTargetState {
					format: TextureFormat::Rgba8Unorm,
					blend: None,
					write_mask: ColorWrites::ALL,
				})],
			}),
			primitive: Default::default(),
			multisample: Default::default(),
			depth_stencil: None,
			multiview_mask: None,
			cache: None,
		});
		Self {
			pipeline,
			layout,
			sampler,
			uniforms,
			target,
			target_view,
			ring,
			next_write: 0,
			active_slot: None,
			ready_to_map: None,
		}
	}

	/// Non-blocking drain of ring slots whose map completed. Never stalls.
	pub fn drain(&mut self, device: &wgpu::Device) -> Vec<PendingTone> {
		let _ = device.poll(wgpu::PollType::Poll);
		let mut tones = Vec::new();
		for slot in &mut self.ring {
			let SlotState::Pending(flag) = &slot.state else {
				continue;
			};
			match flag.load(Ordering::Acquire) {
				1 => {
					let keys = std::mem::take(&mut slot.keys);
					let Ok(view) = slot.buffer.get_mapped_range(..) else {
						slot.state = SlotState::Idle;
						continue;
					};
					let samples = decode_bytes(&view, keys.len());
					for ((surface, region_id), sample) in keys.into_iter().zip(samples) {
						tones.push(PendingTone {
							surface,
							region_id,
							sample,
						});
					}
					drop(view);
					slot.buffer.unmap();
					slot.state = SlotState::Idle;
				}
				2 => {
					slot.state = SlotState::Idle;
					slot.keys.clear();
				}
				_ => {}
			}
		}
		tones
	}

	/// Picks an idle slot starting from `next_write` and begins recording.
	/// Returns `false` when both slots are still pending: skip this frame.
	pub fn begin_frame(&mut self) -> bool {
		if self.active_slot.is_some() || self.ready_to_map.is_some() {
			return false;
		}
		let mut index = self.next_write;
		for _ in 0..RING_SLOTS {
			if matches!(self.ring[index].state, SlotState::Idle) {
				self.ring[index].keys.clear();
				self.ring[index].state = SlotState::Recording;
				self.active_slot = Some(index);
				return true;
			}
			index = (index + 1) % RING_SLOTS;
		}
		false
	}

	/// Record one scissored tone sample into the active slot.
	pub fn encode_region(
		&mut self,
		(device, queue): (&wgpu::Device, &wgpu::Queue),
		encoder: &mut wgpu::CommandEncoder,
		src_view: &wgpu::TextureView,
		uv_rect: [f32; 4],
		key: (WlSurface, u32),
	) {
		let Some(slot) = self.active_slot else {
			return;
		};
		let col = self.ring[slot].keys.len();
		if col >= MAX_SAMPLES {
			return;
		}
		let offset = col * UNIFORM_SLOT_BYTES;
		let mut packed = [0u8; 16];
		for (index, value) in uv_rect.iter().enumerate() {
			packed[index * 4..][..4].copy_from_slice(&value.to_le_bytes());
		}
		queue.write_buffer(&self.uniforms, offset as u64, &packed);
		let group = device.create_bind_group(&BindGroupDescriptor {
			label: Some("Tone sampler bind group"),
			layout: &self.layout,
			entries: &[
				BindGroupEntry {
					binding: 0,
					resource: BindingResource::TextureView(src_view),
				},
				BindGroupEntry {
					binding: 1,
					resource: BindingResource::Sampler(&self.sampler),
				},
				BindGroupEntry {
					binding: 2,
					resource: BindingResource::Buffer(BufferBinding {
						buffer: &self.uniforms,
						offset: 0,
						size: std::num::NonZeroU64::new(16),
					}),
				},
			],
		});
		let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
			label: Some("Tone sampler pass"),
			color_attachments: &[Some(RenderPassColorAttachment {
				view: &self.target_view,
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
		pass.set_bind_group(0, &group, &[offset as u32]);
		pass.set_scissor_rect(col as u32, 0, 1, 2);
		pass.draw(0..3, 0..1);
		self.ring[slot].keys.push(key);
	}

	/// Copy the 64x2 target into the finished slot's readback buffer.
	/// State stays `Recording` until `after_submit` maps the buffer.
	pub fn finish_encode(&mut self, encoder: &mut wgpu::CommandEncoder) {
		let Some(slot) = self.active_slot.take() else {
			return;
		};
		if self.ring[slot].keys.is_empty() {
			self.ring[slot].state = SlotState::Idle;
			return;
		}
		encoder.copy_texture_to_buffer(
			TexelCopyTextureInfo {
				texture: &self.target,
				mip_level: 0,
				origin: Origin3d::ZERO,
				aspect: TextureAspect::All,
			},
			TexelCopyBufferInfo {
				buffer: &self.ring[slot].buffer,
				layout: TexelCopyBufferLayout {
					offset: 0,
					bytes_per_row: Some(ROW_BYTES as u32),
					rows_per_image: Some(2),
				},
			},
			Extent3d {
				width: 64,
				height: 2,
				depth_or_array_layers: 1,
			},
		);
		self.ready_to_map = Some(slot);
	}

	/// Map the finished slot for async readback after queue submission.
	pub fn after_submit(&mut self) {
		let Some(slot_idx) = self.ready_to_map.take() else {
			return;
		};
		self.start_map(slot_idx);
	}

	/// Map `slot_idx` for async readback. The callback stores the result
	/// in the slot flag so `drain` can observe it without blocking.
	fn start_map(&mut self, slot_idx: usize) {
		let flag = Arc::new(AtomicU8::new(0));
		let handle = Arc::clone(&flag);
		self.ring[slot_idx]
			.buffer
			.slice(..)
			.map_async(wgpu::MapMode::Read, move |res| {
				handle.store(if res.is_ok() { 1u8 } else { 2u8 }, Ordering::Release);
			});
		self.next_write = (slot_idx + 1) % RING_SLOTS;
		self.ring[slot_idx].state = SlotState::Pending(flag);
	}
}

fn decode_bytes(bytes: &[u8], count: usize) -> Vec<ToneSample> {
	let mut out = Vec::new();
	let count = count.min(MAX_SAMPLES);
	for index in 0..count {
		let base = index * 4;
		let row0 = &bytes[base..base + 3];
		let row1 = &bytes[ROW_BYTES + base..ROW_BYTES + base + 3];
		let mean_luma = row0[0] as f32 / 255.0;
		let min_luma = row0[1] as f32 / 255.0;
		let max_luma = row0[2] as f32 / 255.0;
		let mean_cx = row1[0] as f32 / 255.0 * 2.0 - 1.0;
		let mean_cy = row1[1] as f32 / 255.0 * 2.0 - 1.0;
		out.push(crate::material::quantize_summary(
			mean_luma, min_luma, max_luma, mean_cx, mean_cy,
		));
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_tone_sampler_wgsl_parses() {
		let source = include_str!("tone.wgsl");
		let parsed = naga::front::wgsl::parse_str(source);
		assert!(parsed.is_ok(), "{:?}", parsed.err());
	}

	#[test]
	fn test_tone_sampler_decode_bytes_neutral_and_chroma() {
		let mut bytes = [0u8; BUF_BYTES as usize];
		// Sample 0: neutral white, no chroma.
		bytes[0] = 255;
		bytes[1] = 255;
		bytes[2] = 255;
		bytes[ROW_BYTES] = 128;
		bytes[ROW_BYTES + 1] = 128;
		// Sample 1: pure red, hue 0 degrees, full spread (min 0, max 255).
		bytes[4] = 255;
		bytes[5] = 0;
		bytes[6] = 255;
		bytes[ROW_BYTES + 4] = 255;
		bytes[ROW_BYTES + 5] = 128;
		// Sample 2: pure green, hue 120 degrees.
		bytes[ROW_BYTES + 8] = 64;
		bytes[ROW_BYTES + 9] = 238;

		let samples = decode_bytes(&bytes, 3);
		assert_eq!(samples.len(), 3);

		let neutral = &samples[0];
		assert_eq!(neutral.luma, 1000);
		assert_eq!(neutral.spread, 0);
		assert!(neutral.chroma <= 10);

		let red = &samples[1];
		assert_eq!(red.luma, 1000);
		assert_eq!(red.spread, 1000);
		assert_eq!(red.chroma, 1000);
		assert_eq!(red.hue, 0);

		let green = &samples[2];
		assert_eq!(green.luma, 0);
		assert_eq!(green.spread, 0);
		assert!((115..=125).contains(&green.hue));
	}
}

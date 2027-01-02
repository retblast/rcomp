//! GPU on-demand v8 per-element ink hint sampler.
//!
//! Renders one 1x2 column per requested element into a 64x2 Rgba8Unorm target:
//! row 0 = darkest opaque sRGB, row 1 = lightest opaque sRGB (by Rec.709 luma
//! across a 4x4 bilinear tap grid). Uses a 2-slot async MAP_READ ring buffer so
//! sampling never blocks the compositor thread.

use crate::material::{InkHintSample, encode_backdrop_range, encode_insufficient, pack_rgb};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use wgpu::*;

/// Maximum number of element columns a single ring slot can hold.
pub const MAX_SAMPLES: usize = 64;

const UNIFORM_SLOT_BYTES: usize = 256;
const ROW_BYTES: usize = MAX_SAMPLES * 4;
const BUF_BYTES: u64 = (ROW_BYTES * 2) as u64;
const RING_SLOTS: usize = 2;

/// One decoded v8 element ink hint sample ready for publication.
pub struct PendingInkHint {
	pub surface: WlSurface,
	pub region_id: u32,
	pub sample: InkHintSample,
}

/// One partial-coverage summary ready for publication.
pub struct PendingInkCoverage {
	pub surface: WlSurface,
	pub revision: u32,
	pub sampled_count: u32,
	pub requested_count: u32,
}

pub struct SlotKey {
	pub surface: WlSurface,
	pub region_id: u32,
	pub revision: u32,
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
	keys: Vec<SlotKey>,
	coverage: Vec<PendingInkCoverage>,
}

pub struct InkHintSampler {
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
	/// Coverage summaries for frames where all requests clipped empty (no GPU copy needed).
	immediate_coverage: Vec<PendingInkCoverage>,
}

impl InkHintSampler {
	pub fn new(device: &wgpu::Device) -> Self {
		let shader = device.create_shader_module(include_wgsl!("ink_hint.wgsl"));
		let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
			label: Some("Ink hint sampler bind group layout"),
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
			label: Some("Ink hint sampler pipeline layout"),
			bind_group_layouts: &[Some(&layout)],
			immediate_size: 0,
		});
		let sampler = device.create_sampler(&SamplerDescriptor {
			mag_filter: FilterMode::Linear,
			min_filter: FilterMode::Linear,
			..Default::default()
		});
		let uniforms = device.create_buffer(&BufferDescriptor {
			label: Some("Ink hint sampler uniforms"),
			size: (UNIFORM_SLOT_BYTES * MAX_SAMPLES) as u64,
			usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		let target = device.create_texture(&TextureDescriptor {
			label: Some("Ink hint sampler target"),
			size: Extent3d {
				width: MAX_SAMPLES as u32,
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
				label: Some("Ink hint sampler ring slot"),
				size: BUF_BYTES,
				usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
				mapped_at_creation: false,
			}),
			state: SlotState::Idle,
			keys: Vec::new(),
			coverage: Vec::new(),
		});
		let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
			label: Some("Ink hint sampler"),
			layout: Some(&pipeline_layout),
			vertex: VertexState {
				module: &shader,
				entry_point: Some("vertex"),
				compilation_options: Default::default(),
				buffers: &[],
			},
			fragment: Some(FragmentState {
				module: &shader,
				entry_point: Some("sample_ink_hint"),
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
			immediate_coverage: Vec::new(),
		}
	}

	/// Non-blocking drain of completed ring slots. Never stalls.
	pub fn drain(
		&mut self,
		device: &wgpu::Device,
	) -> (Vec<PendingInkHint>, Vec<PendingInkCoverage>) {
		let _ = device.poll(wgpu::PollType::Poll);
		let mut hints = Vec::new();
		let mut coverage = std::mem::take(&mut self.immediate_coverage);
		for slot in &mut self.ring {
			let SlotState::Pending(flag) = &slot.state else {
				continue;
			};
			match flag.load(Ordering::Acquire) {
				1 => {
					let keys = std::mem::take(&mut slot.keys);
					let slot_cov = std::mem::take(&mut slot.coverage);
					let Ok(view) = slot.buffer.get_mapped_range(..) else {
						slot.state = SlotState::Idle;
						continue;
					};
					let revisions: Vec<u32> = keys.iter().map(|k| k.revision).collect();
					let samples = decode_bytes(&view, &revisions);
					for (key, sample) in keys.into_iter().zip(samples) {
						hints.push(PendingInkHint {
							surface: key.surface,
							region_id: key.region_id,
							sample,
						});
					}
					coverage.extend(slot_cov);
					drop(view);
					slot.buffer.unmap();
					slot.state = SlotState::Idle;
				}
				2 => {
					let keys = std::mem::take(&mut slot.keys);
					slot.coverage.clear();
					slot.state = SlotState::Idle;
					for key in keys {
						hints.push(PendingInkHint {
							surface: key.surface,
							region_id: key.region_id,
							sample: encode_insufficient(key.revision),
						});
					}
				}
				_ => {}
			}
		}
		(hints, coverage)
	}

	/// Pick an idle slot and begin recording. Returns `false` if both slots are busy.
	pub fn begin_frame(&mut self) -> bool {
		if self.active_slot.is_some() || self.ready_to_map.is_some() {
			return false;
		}
		let mut index = self.next_write;
		for _ in 0..RING_SLOTS {
			if matches!(self.ring[index].state, SlotState::Idle) {
				self.ring[index].keys.clear();
				self.ring[index].coverage.clear();
				self.ring[index].state = SlotState::Recording;
				self.active_slot = Some(index);
				return true;
			}
			index = (index + 1) % RING_SLOTS;
		}
		false
	}

	/// Record one scissored element sample into the active slot.
	/// Returns `true` if encoded, `false` if the slot is unavailable or full.
	pub fn encode_region(
		&mut self,
		(device, queue): (&wgpu::Device, &wgpu::Queue),
		encoder: &mut wgpu::CommandEncoder,
		src_view: &wgpu::TextureView,
		uv_rect: [f32; 4],
		key: SlotKey,
	) -> bool {
		let Some(slot) = self.active_slot else {
			return false;
		};
		let col = self.ring[slot].keys.len();
		if col >= MAX_SAMPLES {
			return false;
		}
		let offset = col * UNIFORM_SLOT_BYTES;
		let mut packed = [0u8; 16];
		for (index, value) in uv_rect.iter().enumerate() {
			packed[index * 4..][..4].copy_from_slice(&value.to_le_bytes());
		}
		queue.write_buffer(&self.uniforms, offset as u64, &packed);
		let group = device.create_bind_group(&BindGroupDescriptor {
			label: Some("Ink hint sampler bind group"),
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
			label: Some("Ink hint sampler pass"),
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
		true
	}

	/// Record a per-surface partial-coverage summary for the active slot.
	pub fn record_coverage(
		&mut self,
		surface: WlSurface,
		revision: u32,
		sampled_count: u32,
		requested_count: u32,
	) {
		if let Some(slot) = self.active_slot {
			self.ring[slot].coverage.push(PendingInkCoverage {
				surface,
				revision,
				sampled_count,
				requested_count,
			});
		}
	}

	/// Copy the 64x2 target into the finished slot's readback buffer.
	/// Returns `true` when the caller should submit `encoder` and call `after_submit`.
	pub fn finish_encode(&mut self, encoder: &mut wgpu::CommandEncoder) -> bool {
		let Some(slot) = self.active_slot.take() else {
			return false;
		};
		if self.ring[slot].keys.is_empty() {
			// Preserve coverage events even when every request clipped off-screen
			// (e.g. sampled_count = 0, requested_count > 0) without a GPU readback.
			let empty_cov = std::mem::take(&mut self.ring[slot].coverage);
			self.immediate_coverage.extend(empty_cov);
			self.ring[slot].state = SlotState::Idle;
			return false;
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
				width: MAX_SAMPLES as u32,
				height: 2,
				depth_or_array_layers: 1,
			},
		);
		self.ready_to_map = Some(slot);
		true
	}

	/// Map the finished slot for async readback after queue submission.
	pub fn after_submit(&mut self) {
		let Some(slot_idx) = self.ready_to_map.take() else {
			return;
		};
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

fn decode_bytes(bytes: &[u8], revisions: &[u32]) -> Vec<InkHintSample> {
	let count = revisions.len().min(MAX_SAMPLES);
	let mut out = Vec::with_capacity(count);
	for (index, &revision) in revisions.iter().take(count).enumerate() {
		let base = index * 4;
		let row0 = &bytes[base..base + 3];
		let row1 = &bytes[ROW_BYTES + base..ROW_BYTES + base + 3];
		let darkest = pack_rgb(row0[0], row0[1], row0[2]);
		let lightest = pack_rgb(row1[0], row1[1], row1[2]);
		out.push(encode_backdrop_range(revision, darkest, lightest));
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_ink_hint_sampler_wgsl_parses() {
		let source = include_str!("ink_hint.wgsl");
		let parsed = naga::front::wgsl::parse_str(source);
		assert!(parsed.is_ok(), "{:?}", parsed.err());
	}

	#[test]
	fn test_ink_hint_sampler_decode_bytes_packs_range() {
		let mut bytes = [0u8; BUF_BYTES as usize];
		// Slot 0: darkest (10, 20, 30), lightest (200, 210, 220).
		bytes[0] = 10;
		bytes[1] = 20;
		bytes[2] = 30;
		bytes[ROW_BYTES] = 200;
		bytes[ROW_BYTES + 1] = 210;
		bytes[ROW_BYTES + 2] = 220;
		// Slot 1: black to white.
		bytes[4] = 0;
		bytes[5] = 0;
		bytes[6] = 0;
		bytes[ROW_BYTES + 4] = 255;
		bytes[ROW_BYTES + 5] = 255;
		bytes[ROW_BYTES + 6] = 255;

		let samples = decode_bytes(&bytes, &[7, 8]);
		assert_eq!(samples.len(), 2);
		assert_eq!(samples[0].revision, 7);
		assert_eq!(samples[0].darkest_rgb, pack_rgb(10, 20, 30));
		assert_eq!(samples[0].lightest_rgb, pack_rgb(200, 210, 220));
		assert_eq!(samples[1].revision, 8);
		assert_eq!(samples[1].darkest_rgb, 0);
		assert_eq!(samples[1].lightest_rgb, 0x00FF_FFFF);
	}

	#[test]
	fn test_ink_hint_sampler_keeps_zero_sampled_coverage_on_empty_keys() -> crate::Result<()> {
		use std::os::unix::net::UnixStream;
		use wayland_client::{
			Connection, Dispatch, QueueHandle,
			protocol::{
				wl_compositor::WlCompositor, wl_registry::WlRegistry,
				wl_surface::WlSurface as ClientSurface,
			},
		};
		use wayland_protocols::xdg::shell::client::{
			xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel, xdg_wm_base::XdgWmBase,
		};
		struct Harness {
			comp: Option<WlCompositor>,
			wm: Option<XdgWmBase>,
		}
		impl Dispatch<WlRegistry, ()> for Harness {
			fn event(
				s: &mut Self,
				r: &WlRegistry,
				e: wayland_client::protocol::wl_registry::Event,
				_: &(),
				_: &Connection,
				qh: &QueueHandle<Self>,
			) {
				if let wayland_client::protocol::wl_registry::Event::Global {
					name,
					interface,
					version,
				} = e
				{
					if interface == "wl_compositor" {
						s.comp = Some(r.bind::<WlCompositor, _, _>(name, version.min(6), qh, ()));
					} else if interface == "xdg_wm_base" {
						s.wm = Some(r.bind::<XdgWmBase, _, _>(name, version.min(6), qh, ()));
					}
				}
			}
		}
		impl Dispatch<WlCompositor, ()> for Harness {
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
		impl Dispatch<ClientSurface, ()> for Harness {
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
		impl Dispatch<XdgWmBase, ()> for Harness {
			fn event(
				_: &mut Self,
				_: &XdgWmBase,
				_: wayland_protocols::xdg::shell::client::xdg_wm_base::Event,
				_: &(),
				_: &Connection,
				_: &QueueHandle<Self>,
			) {
			}
		}
		impl Dispatch<XdgSurface, ()> for Harness {
			fn event(
				_: &mut Self,
				_: &XdgSurface,
				_: wayland_protocols::xdg::shell::client::xdg_surface::Event,
				_: &(),
				_: &Connection,
				_: &QueueHandle<Self>,
			) {
			}
		}
		impl Dispatch<XdgToplevel, ()> for Harness {
			fn event(
				_: &mut Self,
				_: &XdgToplevel,
				_: wayland_protocols::xdg::shell::client::xdg_toplevel::Event,
				_: &(),
				_: &Connection,
				_: &QueueHandle<Self>,
			) {
			}
		}
		let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
		let Ok(adapter) = pollster::block_on(instance.request_adapter(&Default::default())) else {
			return Ok(());
		};
		let Ok((device, _queue)) = pollster::block_on(adapter.request_device(&Default::default()))
		else {
			return Ok(());
		};
		let (mut display, mut app) =
			crate::server::init_without_socket(true, "ink-cov-test".into())?;
		let (csock, ssock) = UnixStream::pair()?;
		app.connect_client(ssock)?;
		let conn = Connection::from_socket(csock)?;
		let mut queue = conn.new_event_queue();
		let qh = queue.handle();
		let mut h = Harness {
			comp: None,
			wm: None,
		};
		let _reg = conn.display().get_registry(&qh, ());
		let mut pump =
			|display: &mut smithay::reexports::wayland_server::Display<crate::server::App>,
			 app: &mut crate::server::App,
			 h: &mut Harness|
			 -> crate::Result<()> {
				conn.flush()?;
				display.dispatch_clients(app)?;
				display.flush_clients()?;
				if let Some(g) = conn.prepare_read() {
					let _ = g.read();
				}
				queue.dispatch_pending(h)?;
				Ok(())
			};
		pump(&mut display, &mut app, &mut h)?;
		let comp = h.comp.as_ref().ok_or("wl_compositor not bound")?;
		let wm = h.wm.as_ref().ok_or("xdg_wm_base not bound")?;
		let csurf = comp.create_surface(&qh, ());
		let xsurf = wm.get_xdg_surface(&csurf, &qh, ());
		let _top = xsurf.get_toplevel(&qh, ());
		pump(&mut display, &mut app, &mut h)?;
		let surf = app
			.xdg_shell_state
			.toplevel_surfaces()
			.first()
			.map(|t| t.wl_surface().clone())
			.ok_or("server toplevel wl_surface missing")?;

		let mut sampler = InkHintSampler::new(&device);
		assert!(sampler.begin_frame());
		sampler.record_coverage(surf, 5, 0, 3);
		let mut encoder = device.create_command_encoder(&Default::default());
		assert!(!sampler.finish_encode(&mut encoder));
		let (hints, cov) = sampler.drain(&device);
		assert!(hints.is_empty());
		assert_eq!(cov.len(), 1);
		assert_eq!(cov[0].revision, 5);
		assert_eq!(cov[0].sampled_count, 0);
		assert_eq!(cov[0].requested_count, 3);
		Ok(())
	}
}

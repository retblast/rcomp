//! FP16 (`Rgba16Float`) Vulkan output color-encode pass with optional 1D shaper,
//! 3D LUT calibration, linear-light night light, tone mapping, and final dither.

#[cfg(test)]
use crate::color::state::ColorPrimaries;
use crate::color::{
	DitherMode,
	lut::{Lut3D, Shaper1D},
	math::{IDENTITY_MAT3, Mat3, luminance_scale_factor, night_light_matrix, primaries_matrix},
	state::{OutputColorState, SourceColorState, ToneMapMode, TransferFunction},
};
use wgpu::*;

/// Cached GPU resources for the final FP16 -> output encode pass.
pub(super) struct ColorPass {
	pipeline: RenderPipeline,
	uniform: Buffer,
	sampler: Sampler,
	shaper_view: TextureView,
	lut_view: TextureView,
	#[cfg(test)]
	bind_group: BindGroup,
	src_bind_group: Option<BindGroup>,
	frame_index: u32,
	last_hash: Option<u64>,
	target_format: TextureFormat,
	pub intermediate: Texture,
	output: Option<Texture>,
	output_view: Option<TextureView>,
}

/// Inputs for a single FP16 -> output encode dispatch.
pub(super) struct EncodeRequest<'a> {
	pub source_state: &'a SourceColorState,
	pub output_state: &'a OutputColorState,
	pub target_bpc: u8,
	pub dither: DitherMode,
}

impl ColorPass {
	pub(super) fn new(
		device: &Device,
		queue: &Queue,
		width: u32,
		height: u32,
		target_format: TextureFormat,
	) -> Self {
		let shader = device.create_shader_module(include_wgsl!("color_pass.wgsl"));
		let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
			label: Some("Color encode pass"),
			layout: None,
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
				targets: &[Some(target_format.into())],
			}),
			primitive: Default::default(),
			multisample: Default::default(),
			depth_stencil: None,
			multiview_mask: None,
			cache: None,
		});
		let sampler = device.create_sampler(&SamplerDescriptor {
			mag_filter: FilterMode::Linear,
			min_filter: FilterMode::Linear,
			..Default::default()
		});
		let uniform = device.create_buffer(&BufferDescriptor {
			label: Some("Color params"),
			size: std::mem::size_of::<[f32; 36]>() as u64,
			usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
			mapped_at_creation: false,
		});
		let intermediate = device.create_texture(&TextureDescriptor {
			label: Some("FP16 blend target"),
			size: Extent3d {
				width,
				height,
				depth_or_array_layers: 1,
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: TextureDimension::D2,
			format: TextureFormat::Rgba16Float,
			usage: TextureUsages::COPY_SRC
				| TextureUsages::COPY_DST
				| TextureUsages::RENDER_ATTACHMENT
				| TextureUsages::TEXTURE_BINDING,
			texture_binding_view_dimension: None,
			view_formats: &[],
		});
		let shaper = create_shaper_texture(device, queue, &Shaper1D::identity(2));
		let lut3d = create_lut3d_texture(device, queue, &Lut3D::identity(2));
		let src_view = intermediate.create_view(&Default::default());
		let shaper_view = shaper.create_view(&Default::default());
		let lut_view = lut3d.create_view(&Default::default());
		#[cfg(test)]
		let src_view = src_view;
		#[cfg(not(test))]
		let _ = src_view;
		#[cfg(test)]
		let bind_group = create_bind_group(
			device,
			&pipeline,
			&src_view,
			&sampler,
			&shaper_view,
			&lut_view,
			&uniform,
		);
		Self {
			pipeline,
			uniform,
			sampler,
			shaper_view,
			lut_view,
			#[cfg(test)]
			bind_group,
			src_bind_group: None,
			frame_index: 0,
			last_hash: None,
			target_format,
			intermediate,
			output: None,
			output_view: None,
		}
	}

	#[cfg(test)]
	pub(super) fn upload_calibration(
		&mut self,
		device: &Device,
		queue: &Queue,
		shaper: &Shaper1D,
		lut: &Lut3D,
	) {
		let sampler = device.create_sampler(&SamplerDescriptor {
			mag_filter: FilterMode::Linear,
			min_filter: FilterMode::Linear,
			..Default::default()
		});
		let shaper = create_shaper_texture(device, queue, shaper);
		let shaper_view = shaper.create_view(&Default::default());
		let lut3d = create_lut3d_texture(device, queue, lut);
		let lut_view = lut3d.create_view(&Default::default());
		let src_view = self.intermediate.create_view(&Default::default());
		self.bind_group = create_bind_group(
			device,
			&self.pipeline,
			&src_view,
			&sampler,
			&shaper_view,
			&lut_view,
			&self.uniform,
		);
		self.sampler = sampler;
		self.shaper_view = shaper_view;
		self.lut_view = lut_view;
		self.src_bind_group = None;
		self.last_hash = None;
	}

	fn prepare_uniform(&mut self, queue: &Queue, req: EncodeRequest<'_>) {
		let primaries = primaries_matrix(req.source_state.primaries, req.output_state.primaries);
		let brightness = req.output_state.brightness.get().clamp(0.05, 1.0);
		let mut night = night_light_matrix(
			req.output_state.night_light_kelvin,
			req.output_state.primaries,
		);
		if (brightness - 1.0).abs() > 1e-4 {
			for cell in &mut night {
				*cell *= brightness;
			}
		}
		let lum = luminance_scale_factor(req.source_state.luminance, req.output_state.luminance());
		let src_peak = (req.source_state.luminance.max_nits.get() * lum).max(1.0);
		let dst_peak = req.output_state.luminance().max_nits.get().max(1.0);
		let src_peak_ratio = src_peak / dst_peak;
		let frame_index = if req.dither == DitherMode::ShaderTemporal {
			let idx = self.frame_index;
			self.frame_index = self.frame_index.wrapping_add(1);
			idx
		} else {
			0
		};
		let bytes = ColorUniform {
			primaries,
			night,
			src_tf: transfer_id(req.source_state.transfer),
			dst_tf: transfer_id(req.output_state.transfer),
			tone_map: tone_map_id(req.output_state.tone_map),
			dither: dither_id(req.dither),
			lum,
			src_peak_ratio,
			dst_peak_ratio: 1.0,
			target_bpc: f32::from(req.target_bpc),
			frame_index,
			apply_calibration: req.output_state.calibration.enabled,
		}
		.pack();
		let hash = fnv1a(&bytes);
		if self.last_hash != Some(hash) {
			queue.write_buffer(&self.uniform, 0, &bytes);
			self.last_hash = Some(hash);
		}
	}

	fn draw_pass(
		pipeline: &RenderPipeline,
		bind_group: &BindGroup,
		encoder: &mut CommandEncoder,
		dst_view: &TextureView,
		scissor: Option<super::region::Region>,
	) {
		let load = if scissor.is_some() {
			LoadOp::Load
		} else {
			LoadOp::Clear(Color::BLACK)
		};
		let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
			color_attachments: &[Some(RenderPassColorAttachment {
				view: dst_view,
				depth_slice: None,
				resolve_target: None,
				ops: Operations {
					load,
					store: StoreOp::Store,
				},
			})],
			..Default::default()
		});
		pass.set_pipeline(pipeline);
		pass.set_bind_group(0, bind_group, &[]);
		if let Some(r) = scissor {
			let extent = r.size();
			pass.set_scissor_rect(r.x, r.y, extent.width, extent.height);
		}
		pass.draw(0..3, 0..1);
	}

	pub(super) fn encode_to_output(
		&mut self,
		encoder: &mut CommandEncoder,
		device: &Device,
		queue: &Queue,
		src_view: &TextureView,
		scissor: Option<super::region::Region>,
		req: EncodeRequest<'_>,
	) -> &Texture {
		self.prepare_uniform(queue, req);
		let size = self.intermediate.size();
		let format = self.target_format;
		let created = self.output.is_none();
		let output = self.output.get_or_insert_with(|| {
			device.create_texture(&TextureDescriptor {
				label: Some("Color pass output"),
				size,
				mip_level_count: 1,
				sample_count: 1,
				dimension: TextureDimension::D2,
				format,
				usage: TextureUsages::COPY_SRC | TextureUsages::RENDER_ATTACHMENT,
				texture_binding_view_dimension: None,
				view_formats: &[],
			})
		});
		let dst_view = self
			.output_view
			.get_or_insert_with(|| output.create_view(&Default::default()));
		// Sample the Bgra8Unorm scene directly; copying it into the Rgba16Float
		// intermediate fails format compatibility validation.
		let bind_group = self.src_bind_group.get_or_insert_with(|| {
			create_bind_group(
				device,
				&self.pipeline,
				src_view,
				&self.sampler,
				&self.shaper_view,
				&self.lut_view,
				&self.uniform,
			)
		});
		Self::draw_pass(
			&self.pipeline,
			bind_group,
			encoder,
			dst_view,
			scissor.filter(|_| !created),
		);
		output
	}

	#[cfg(test)]
	pub(super) fn encode(
		&mut self,
		encoder: &mut CommandEncoder,
		queue: &Queue,
		dst_view: &TextureView,
		scissor: Option<super::region::Region>,
		req: EncodeRequest<'_>,
	) {
		self.prepare_uniform(queue, req);
		Self::draw_pass(&self.pipeline, &self.bind_group, encoder, dst_view, scissor);
	}
}

fn create_bind_group(
	device: &Device,
	pipeline: &RenderPipeline,
	src_view: &TextureView,
	sampler: &Sampler,
	shaper_view: &TextureView,
	lut_view: &TextureView,
	uniform: &Buffer,
) -> BindGroup {
	device.create_bind_group(&BindGroupDescriptor {
		label: Some("Color pass bind group"),
		layout: &pipeline.get_bind_group_layout(0),
		entries: &[
			BindGroupEntry {
				binding: 0,
				resource: BindingResource::TextureView(src_view),
			},
			BindGroupEntry {
				binding: 1,
				resource: BindingResource::Sampler(sampler),
			},
			BindGroupEntry {
				binding: 2,
				resource: BindingResource::TextureView(shaper_view),
			},
			BindGroupEntry {
				binding: 3,
				resource: BindingResource::TextureView(lut_view),
			},
			BindGroupEntry {
				binding: 4,
				resource: uniform.as_entire_binding(),
			},
		],
	})
}

fn transfer_id(tf: TransferFunction) -> u32 {
	match tf {
		TransferFunction::Linear => 0,
		TransferFunction::Srgb => 1,
		TransferFunction::Gamma22 | TransferFunction::Gamma(_) => 2,
		TransferFunction::Pq => 3,
		TransferFunction::Hlg => 4,
	}
}

fn tone_map_id(mode: ToneMapMode) -> u32 {
	match mode {
		ToneMapMode::Clip => 0,
		ToneMapMode::Reinhard => 1,
		ToneMapMode::Bt2390 => 2,
	}
}

fn dither_id(mode: DitherMode) -> u32 {
	match mode {
		DitherMode::None | DitherMode::HardwarePipe => 0,
		DitherMode::ShaderBlueNoise => 1,
		DitherMode::ShaderTemporal => 2,
	}
}

struct ColorUniform {
	primaries: Mat3,
	night: Mat3,
	src_tf: u32,
	dst_tf: u32,
	tone_map: u32,
	dither: u32,
	lum: f32,
	src_peak_ratio: f32,
	dst_peak_ratio: f32,
	target_bpc: f32,
	frame_index: u32,
	apply_calibration: bool,
}

impl ColorUniform {
	fn pack(&self) -> [u8; 144] {
		let mut out = [0u8; 144];
		let write_bytes = |dst: &mut [u8; 144], idx: usize, bytes: [u8; 4]| {
			dst[idx * 4..idx * 4 + 4].copy_from_slice(&bytes);
		};
		let p = if self.primaries == IDENTITY_MAT3 {
			IDENTITY_MAT3
		} else {
			self.primaries
		};
		for row in 0..3 {
			write_bytes(&mut out, row * 4, p[row * 3].to_le_bytes());
			write_bytes(&mut out, row * 4 + 1, p[row * 3 + 1].to_le_bytes());
			write_bytes(&mut out, row * 4 + 2, p[row * 3 + 2].to_le_bytes());
			write_bytes(&mut out, row * 4 + 3, 0.0_f32.to_le_bytes());
		}
		for row in 0..3 {
			write_bytes(&mut out, 12 + row * 4, self.night[row * 3].to_le_bytes());
			write_bytes(
				&mut out,
				12 + row * 4 + 1,
				self.night[row * 3 + 1].to_le_bytes(),
			);
			write_bytes(
				&mut out,
				12 + row * 4 + 2,
				self.night[row * 3 + 2].to_le_bytes(),
			);
			write_bytes(&mut out, 12 + row * 4 + 3, 0.0_f32.to_le_bytes());
		}
		write_bytes(&mut out, 24, self.src_tf.to_le_bytes());
		write_bytes(&mut out, 25, self.dst_tf.to_le_bytes());
		write_bytes(&mut out, 26, self.tone_map.to_le_bytes());
		write_bytes(&mut out, 27, self.dither.to_le_bytes());
		write_bytes(&mut out, 28, self.lum.to_le_bytes());
		write_bytes(&mut out, 29, self.src_peak_ratio.to_le_bytes());
		write_bytes(&mut out, 30, self.dst_peak_ratio.to_le_bytes());
		write_bytes(&mut out, 31, self.target_bpc.to_le_bytes());
		write_bytes(&mut out, 32, self.frame_index.to_le_bytes());
		write_bytes(
			&mut out,
			33,
			u32::from(self.apply_calibration).to_le_bytes(),
		);
		write_bytes(&mut out, 34, 0u32.to_le_bytes());
		write_bytes(&mut out, 35, 0u32.to_le_bytes());
		out
	}
}

/// Converts a finite `f32` into IEEE-754 binary16 bits for filterable `Rgba16Float` LUTs.
fn f32_to_f16(value: f32) -> u16 {
	let bits = value.to_bits();
	let sign = ((bits >> 16) & 0x8000) as u16;
	let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
	let mant = bits & 0x007f_ffff;
	if exp <= 0 {
		if exp < -10 {
			return sign;
		}
		let sub = (mant | 0x0080_0000) >> (1 - exp);
		return sign | ((sub + 0x1000) >> 13) as u16;
	}
	if exp >= 31 {
		return sign | 0x7c00;
	}
	sign | ((exp as u16) << 10) | ((mant + 0x1000) >> 13) as u16
}

fn fnv1a(bytes: &[u8]) -> u64 {
	let mut hash = 0xcbf2_9ce4_8422_2325_u64;
	for &b in bytes {
		hash ^= u64::from(b);
		hash = hash.wrapping_mul(0x0100_0000_01b3);
	}
	hash
}

fn create_shaper_texture(device: &Device, queue: &Queue, shaper: &Shaper1D) -> Texture {
	let width = shaper.table.len().max(2) as u32;
	let tex = device.create_texture(&TextureDescriptor {
		label: Some("1D shaper LUT"),
		size: Extent3d {
			width,
			height: 1,
			depth_or_array_layers: 1,
		},
		mip_level_count: 1,
		sample_count: 1,
		dimension: TextureDimension::D2,
		format: TextureFormat::Rgba16Float,
		usage: TextureUsages::COPY_DST | TextureUsages::TEXTURE_BINDING,
		texture_binding_view_dimension: None,
		view_formats: &[],
	});
	let mut data = Vec::with_capacity(width as usize * 8);
	for &[r, g, b] in &shaper.table {
		for ch in [r, g, b, 1.0_f32] {
			data.extend_from_slice(&f32_to_f16(ch).to_le_bytes());
		}
	}
	queue.write_texture(
		tex.as_image_copy(),
		&data,
		TexelCopyBufferLayout {
			offset: 0,
			bytes_per_row: Some(width * 8),
			rows_per_image: None,
		},
		Extent3d {
			width,
			height: 1,
			depth_or_array_layers: 1,
		},
	);
	tex
}

fn create_lut3d_texture(device: &Device, queue: &Queue, lut: &Lut3D) -> Texture {
	let size = lut.size.max(2) as u32;
	let tex = device.create_texture(&TextureDescriptor {
		label: Some("3D calibration LUT"),
		size: Extent3d {
			width: size,
			height: size,
			depth_or_array_layers: size,
		},
		mip_level_count: 1,
		sample_count: 1,
		dimension: TextureDimension::D3,
		format: TextureFormat::Rgba16Float,
		usage: TextureUsages::COPY_DST | TextureUsages::TEXTURE_BINDING,
		texture_binding_view_dimension: None,
		view_formats: &[],
	});
	let mut data = Vec::with_capacity(lut.table.len() * 8);
	for &[r, g, b] in &lut.table {
		for ch in [r, g, b, 1.0_f32] {
			data.extend_from_slice(&f32_to_f16(ch).to_le_bytes());
		}
	}
	queue.write_texture(
		tex.as_image_copy(),
		&data,
		TexelCopyBufferLayout {
			offset: 0,
			bytes_per_row: Some(size * 8),
			rows_per_image: Some(size),
		},
		Extent3d {
			width: size,
			height: size,
			depth_or_array_layers: size,
		},
	);
	tex
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_color_pass_wgsl_parses_and_packs_params() {
		let bytes = ColorUniform {
			primaries: primaries_matrix(ColorPrimaries::Srgb, ColorPrimaries::Bt2020),
			night: night_light_matrix(4500, ColorPrimaries::Bt2020),
			src_tf: 1,
			dst_tf: 3,
			tone_map: 2,
			dither: 1,
			lum: 0.0203,
			src_peak_ratio: 1.0,
			dst_peak_ratio: 1.0,
			target_bpc: 8.0,
			frame_index: 0,
			apply_calibration: false,
		}
		.pack();
		assert_eq!(bytes.len(), 144);
		assert_eq!(
			u32::from_le_bytes([bytes[96], bytes[97], bytes[98], bytes[99]]),
			1
		);
		assert_eq!(
			u32::from_le_bytes([bytes[100], bytes[101], bytes[102], bytes[103]]),
			3
		);

		// Validate shader module compilation if a Vulkan adapter is available.
		let mut desc = InstanceDescriptor::new_without_display_handle();
		desc.backends = Backends::VULKAN;
		let instance = Instance::new(desc);
		if let Ok(adapter) = pollster::block_on(instance.request_adapter(&Default::default()))
			&& let Ok((device, queue)) =
				pollster::block_on(adapter.request_device(&Default::default()))
		{
			let mut pass = ColorPass::new(&device, &queue, 16, 16, TextureFormat::Bgra8Unorm);
			let target = device.create_texture(&TextureDescriptor {
				label: Some("Color pass test target"),
				size: Extent3d {
					width: 16,
					height: 16,
					depth_or_array_layers: 1,
				},
				mip_level_count: 1,
				sample_count: 1,
				dimension: TextureDimension::D2,
				format: TextureFormat::Bgra8Unorm,
				usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
				texture_binding_view_dimension: None,
				view_formats: &[],
			});
			pass.upload_calibration(&device, &queue, &Shaper1D::identity(4), &Lut3D::identity(2));
			let target_view = target.create_view(&Default::default());
			let mut enc = device.create_command_encoder(&Default::default());
			pass.encode(
				&mut enc,
				&queue,
				&target_view,
				None,
				EncodeRequest {
					source_state: &SourceColorState::srgb_default(),
					output_state: &OutputColorState::sdr_default(),
					target_bpc: 8,
					dither: DitherMode::ShaderBlueNoise,
				},
			);
			queue.submit([enc.finish()]);
		}
	}

	struct ReadbackCase<'a> {
		width: u32,
		height: u32,
		input_rgba16f: [u16; 4],
		source_state: &'a SourceColorState,
		output_state: &'a OutputColorState,
		target_bpc: u8,
		dither: DitherMode,
	}

	fn run_color_pass_readback(
		device: &Device,
		queue: &Queue,
		case: ReadbackCase<'_>,
	) -> Vec<[u8; 4]> {
		let ReadbackCase {
			width,
			height,
			input_rgba16f,
			source_state,
			output_state,
			target_bpc,
			dither,
		} = case;
		let mut pass = ColorPass::new(device, queue, width, height, TextureFormat::Rgba8Unorm);
		let mut src_bytes = Vec::with_capacity((width * height * 8) as usize);
		for _ in 0..(width * height) {
			for ch in input_rgba16f {
				src_bytes.extend_from_slice(&ch.to_le_bytes());
			}
		}
		queue.write_texture(
			pass.intermediate.as_image_copy(),
			&src_bytes,
			TexelCopyBufferLayout {
				offset: 0,
				bytes_per_row: Some(width * 8),
				rows_per_image: None,
			},
			Extent3d {
				width,
				height,
				depth_or_array_layers: 1,
			},
		);
		let target = device.create_texture(&TextureDescriptor {
			label: Some("Color pass readback target"),
			size: Extent3d {
				width,
				height,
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
		let mut enc = device.create_command_encoder(&Default::default());
		pass.encode(
			&mut enc,
			queue,
			&target_view,
			None,
			EncodeRequest {
				source_state,
				output_state,
				target_bpc,
				dither,
			},
		);
		let stride = (width * 4).next_multiple_of(COPY_BYTES_PER_ROW_ALIGNMENT);
		let staging = device.create_buffer(&BufferDescriptor {
			label: Some("Color pass staging"),
			size: u64::from(stride) * u64::from(height),
			usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
			mapped_at_creation: false,
		});
		enc.copy_texture_to_buffer(
			target.as_image_copy(),
			TexelCopyBufferInfo {
				buffer: &staging,
				layout: TexelCopyBufferLayout {
					offset: 0,
					bytes_per_row: Some(stride),
					rows_per_image: None,
				},
			},
			Extent3d {
				width,
				height,
				depth_or_array_layers: 1,
			},
		);
		queue.submit([enc.finish()]);
		let slice = staging.slice(..);
		let (tx, rx) = std::sync::mpsc::sync_channel(1);
		slice.map_async(MapMode::Read, move |res| {
			let _ = tx.send(res);
		});
		let _ = device.poll(PollType::wait_indefinitely());
		assert!(rx.recv().is_ok_and(|r| r.is_ok()));
		let mapped = slice.get_mapped_range();
		assert!(mapped.is_ok());
		let mut out = Vec::with_capacity((width * height) as usize);
		if let Ok(view) = mapped {
			for row in view.chunks_exact(stride as usize).take(height as usize) {
				for px in row[..(width * 4) as usize].as_chunks::<4>().0 {
					out.push(*px);
				}
			}
		}
		staging.unmap();
		out
	}

	#[test]
	fn test_color_pass_gpu_night_light_pq_and_dither() {
		let mut desc = InstanceDescriptor::new_without_display_handle();
		desc.backends = Backends::VULKAN;
		let instance = Instance::new(desc);
		let Ok(adapter) = pollster::block_on(instance.request_adapter(&Default::default())) else {
			return;
		};
		let Ok((device, queue)) = pollster::block_on(adapter.request_device(&Default::default()))
		else {
			return;
		};

		let gray = [
			f32_to_f16(0.5),
			f32_to_f16(0.5),
			f32_to_f16(0.5),
			f32_to_f16(1.0),
		];
		let white = [
			f32_to_f16(1.0),
			f32_to_f16(1.0),
			f32_to_f16(1.0),
			f32_to_f16(1.0),
		];
		let sdr_src = SourceColorState::srgb_default();

		// 1. Neutral 6500K stays neutral (R == G == B).
		let neutral = run_color_pass_readback(
			&device,
			&queue,
			ReadbackCase {
				width: 4,
				height: 4,
				input_rgba16f: gray,
				source_state: &sdr_src,
				output_state: &OutputColorState::sdr_default(),
				target_bpc: 8,
				dither: DitherMode::None,
			},
		);
		let n0 = neutral[0];
		assert!(
			n0[0].abs_diff(n0[2]) <= 1,
			"6500K should be neutral: {n0:?}"
		);

		// 2. Warm 3000K night light shifts R > B strictly in linear light.
		let mut warm_out = OutputColorState::sdr_default();
		warm_out.night_light_kelvin = 3000;
		let warm = run_color_pass_readback(
			&device,
			&queue,
			ReadbackCase {
				width: 4,
				height: 4,
				input_rgba16f: gray,
				source_state: &sdr_src,
				output_state: &warm_out,
				target_bpc: 8,
				dither: DitherMode::None,
			},
		);
		let w0 = warm[0];
		assert!(
			w0[0] > w0[2].saturating_add(10),
			"3000K must be warmer (R>B): {w0:?}"
		);

		// 3. SDR white (80/80) into PQ (203/10000) maps to 203 nits (~0.5807 -> ~148/255).
		let pq_out = OutputColorState::bt2100_pq(203.0, 10000.0);
		let pq_px = run_color_pass_readback(
			&device,
			&queue,
			ReadbackCase {
				width: 4,
				height: 4,
				input_rgba16f: white,
				source_state: &sdr_src,
				output_state: &pq_out,
				target_bpc: 8,
				dither: DitherMode::None,
			},
		);
		let p0 = pq_px[0];
		let expected_pq = crate::color::math::pq_oetf(0.0203) * 255.0;
		assert!(
			(f32::from(p0[0]) - expected_pq).abs() <= 3.0,
			"SDR white in PQ should be ~{expected_pq:.1}, got {p0:?}"
		);

		// 4. Deterministic blue-noise dither breaks banding on fractional code value.
		let frac = [
			f32_to_f16(0.501_96),
			f32_to_f16(0.501_96),
			f32_to_f16(0.501_96),
			f32_to_f16(1.0),
		];
		let lin_src = SourceColorState {
			primaries: ColorPrimaries::Bt2020,
			transfer: TransferFunction::Linear,
			..SourceColorState::srgb_opaque()
		};
		let lin_out = OutputColorState {
			primaries: ColorPrimaries::Bt2020,
			transfer: TransferFunction::Linear,
			..OutputColorState::sdr_default()
		};
		let dithered = run_color_pass_readback(
			&device,
			&queue,
			ReadbackCase {
				width: 16,
				height: 16,
				input_rgba16f: frac,
				source_state: &lin_src,
				output_state: &lin_out,
				target_bpc: 8,
				dither: DitherMode::ShaderBlueNoise,
			},
		);
		let unique: std::collections::HashSet<u8> = dithered.iter().map(|p| p[0]).collect();
		assert!(
			unique.len() >= 2,
			"GPU dither should break banding: {unique:?}"
		);
	}
}

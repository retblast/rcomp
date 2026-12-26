//! Zero-copy Vulkan DMA-BUF import via `wgpu-hal` when the adapter exposes
//! `VULKAN_EXTERNAL_MEMORY_DMA_BUF`.
use crate::Result;
use smithay::backend::allocator::{Buffer, Fourcc, dmabuf::Dmabuf};
use wgpu::{self as gpu, TextureFormat, TextureUsages, hal};

pub struct Imported {
	pub texture: gpu::Texture,
	pub view: gpu::TextureView,
	pub opaque: bool,
}

struct CachedEntry {
	frame: std::rc::Weak<crate::direct::Frame>,
	imported: Imported,
	bind_group: gpu::BindGroup,
}

/// Caches imported Vulkan DMA-BUF textures and bind groups keyed by the live
/// `Rc<direct::Frame>` allocation so steady-state frames avoid repeated
/// `dup()`, `vkCreateImage`, `vkAllocateMemory`, and `create_bind_group` calls.
#[derive(Default)]
pub struct Cache {
	entries: Vec<CachedEntry>,
}

impl Cache {
	pub fn prune(&mut self) {
		self.entries.retain(|entry| entry.frame.strong_count() > 0);
	}

	pub fn get_or_import(
		&mut self,
		device: &gpu::Device,
		frame: &std::rc::Rc<crate::direct::Frame>,
		make_group: impl FnOnce(&gpu::TextureView) -> gpu::BindGroup,
	) -> Result<(&Imported, &gpu::BindGroup)> {
		let weak = std::rc::Rc::downgrade(frame);
		if let Some(pos) = self.entries.iter().position(|e| e.frame.ptr_eq(&weak)) {
			let entry = &self.entries[pos];
			return Ok((&entry.imported, &entry.bind_group));
		}
		let imported = import(device, &frame.dma)?;
		let bind_group = make_group(&imported.view);
		self.entries.push(CachedEntry {
			frame: weak,
			imported,
			bind_group,
		});
		let entry = self.entries.last().ok_or("missing cached DMA-BUF entry")?;
		Ok((&entry.imported, &entry.bind_group))
	}
}

pub fn wgpu_format(code: Fourcc) -> Option<(TextureFormat, bool)> {
	match code {
		Fourcc::Argb8888 => Some((TextureFormat::Bgra8Unorm, false)),
		Fourcc::Xrgb8888 => Some((TextureFormat::Bgra8Unorm, true)),
		Fourcc::Abgr8888 => Some((TextureFormat::Rgba8Unorm, false)),
		Fourcc::Xbgr8888 => Some((TextureFormat::Rgba8Unorm, true)),
		_ => None,
	}
}

pub fn device_supports(device: &gpu::Device) -> bool {
	device
		.features()
		.contains(gpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
}

pub fn can_import(dmabuf: &Dmabuf) -> bool {
	!dmabuf.y_inverted()
		&& dmabuf.num_planes() == 1
		&& crate::direct::valid_size(dmabuf.width(), dmabuf.height())
		&& wgpu_format(dmabuf.format().code).is_some()
}

pub fn import(device: &gpu::Device, dmabuf: &Dmabuf) -> Result<Imported> {
	if !device
		.features()
		.contains(gpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
	{
		return Err("Vulkan DMA-BUF import unavailable on this adapter".into());
	}
	if dmabuf.y_inverted() {
		return Err("y-inverted DMA-BUF not supported".into());
	}
	if dmabuf.num_planes() != 1 {
		return Err("multi-plane DMA-BUF import not yet supported".into());
	}
	let (w, h) = (dmabuf.width(), dmabuf.height());
	if !crate::direct::valid_size(w, h) {
		return Err("invalid DMA-BUF dimensions".into());
	}
	let (format, opaque) = wgpu_format(dmabuf.format().code)
		.ok_or_else(|| format!("unsupported DMA-BUF format {:?}", dmabuf.format().code))?;
	let modifier = u64::from(dmabuf.format().modifier);
	let offset = u64::from(dmabuf.offsets().next().ok_or("missing DMA-BUF offset")?);
	let stride = u64::from(dmabuf.strides().next().ok_or("missing DMA-BUF stride")?);
	let borrowed = dmabuf.handles().next().ok_or("missing DMA-BUF fd")?;
	let owned_fd = rustix::io::dup(borrowed)?;

	let size = gpu::Extent3d {
		width: w,
		height: h,
		depth_or_array_layers: 1,
	};
	let hal_usage = gpu::TextureUses::RESOURCE | gpu::TextureUses::COPY_SRC;
	let hal_desc = hal::TextureDescriptor {
		label: Some("DMA-BUF import"),
		size,
		mip_level_count: 1,
		sample_count: 1,
		dimension: gpu::TextureDimension::D2,
		format,
		usage: hal_usage,
		memory_flags: hal::MemoryFlags::empty(),
		view_formats: vec![],
	};

	// SAFETY: `owned_fd` is a duplicated DMA-BUF descriptor whose lifetime is
	// transferred into Vulkan on success (and closed on failure by `wgpu-hal`).
	// `hal_desc` matches the validated single-plane DMA-BUF dimensions, format,
	// modifier, stride, and offset.
	let hal_tex = unsafe {
		device.as_hal::<hal::api::Vulkan>().and_then(|hal_device| {
			hal_device
				.texture_from_dmabuf_fd(owned_fd, &hal_desc, modifier, stride, offset)
				.ok()
		})
	}
	.ok_or("failed to import DMA-BUF into Vulkan")?;

	let desc = gpu::TextureDescriptor {
		label: Some("DMA-BUF import"),
		size,
		mip_level_count: 1,
		sample_count: 1,
		dimension: gpu::TextureDimension::D2,
		format,
		usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_SRC,
		view_formats: &[],
	};
	// SAFETY: `hal_tex` was just created from this same Vulkan device with
	// matching descriptor parameters and is uniquely owned here.
	let texture =
		unsafe { device.create_texture_from_hal::<hal::api::Vulkan>(hal_tex, &desc, hal_usage) };
	let view = texture.create_view(&Default::default());
	Ok(Imported {
		texture,
		view,
		opaque,
	})
}

fn valid_target_layout(width: u32, height: u32, stride: u64) -> bool {
	crate::direct::valid_size(width, height)
		&& u64::from(width)
			.checked_mul(4)
			.is_some_and(|row| stride >= row && stride.is_multiple_of(4))
}

/// Imports a linear `Xrgb8888`/`Bgra8Unorm` DRM dumb buffer DMA-BUF as a
/// GPU-side copy destination so composed frames can skip CPU readback.
pub fn import_target(
	device: &gpu::Device,
	fd: std::os::unix::io::OwnedFd,
	width: u32,
	height: u32,
	stride: u64,
) -> Result<gpu::Texture> {
	if !device_supports(device) {
		return Err("Vulkan DMA-BUF import unavailable on this adapter".into());
	}
	if !valid_target_layout(width, height, stride) {
		return Err("invalid scanout target dimensions or stride".into());
	}
	let size = gpu::Extent3d {
		width,
		height,
		depth_or_array_layers: 1,
	};
	let hal_usage = gpu::TextureUses::COPY_DST | gpu::TextureUses::COPY_SRC;
	let hal_desc = hal::TextureDescriptor {
		label: Some("KMS scanout target"),
		size,
		mip_level_count: 1,
		sample_count: 1,
		dimension: gpu::TextureDimension::D2,
		format: TextureFormat::Bgra8Unorm,
		usage: hal_usage,
		memory_flags: hal::MemoryFlags::empty(),
		view_formats: vec![],
	};
	// SAFETY: `fd` is an owned PRIME DMA-BUF descriptor for a linear XRGB8888
	// dumb buffer matching `width`, `height`, and `stride`. Vulkan takes
	// ownership on success and closes it on failure.
	let hal_tex = unsafe {
		device.as_hal::<hal::api::Vulkan>().and_then(|hal_device| {
			hal_device
				.texture_from_dmabuf_fd(fd, &hal_desc, 0, stride, 0)
				.ok()
		})
	}
	.ok_or("failed to import scanout target DMA-BUF into Vulkan")?;
	let desc = gpu::TextureDescriptor {
		label: Some("KMS scanout target"),
		size,
		mip_level_count: 1,
		sample_count: 1,
		dimension: gpu::TextureDimension::D2,
		format: TextureFormat::Bgra8Unorm,
		usage: TextureUsages::COPY_DST | TextureUsages::COPY_SRC,
		view_formats: &[],
	};
	// SAFETY: `hal_tex` belongs to `device` and matches `desc`.
	Ok(unsafe { device.create_texture_from_hal::<hal::api::Vulkan>(hal_tex, &desc, hal_usage) })
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_dmabuf_format_mapping() {
		assert_eq!(
			wgpu_format(Fourcc::Argb8888),
			Some((TextureFormat::Bgra8Unorm, false))
		);
		assert_eq!(
			wgpu_format(Fourcc::Xrgb8888),
			Some((TextureFormat::Bgra8Unorm, true))
		);
		assert_eq!(
			wgpu_format(Fourcc::Abgr8888),
			Some((TextureFormat::Rgba8Unorm, false))
		);
		assert_eq!(
			wgpu_format(Fourcc::Xbgr8888),
			Some((TextureFormat::Rgba8Unorm, true))
		);
		assert_eq!(wgpu_format(Fourcc::Nv12), None);
	}

	#[test]
	fn test_dmabuf_valid_target_layout() {
		assert!(valid_target_layout(2560, 1600, 2560 * 4));
		assert!(valid_target_layout(1920, 1200, 1920 * 4 + 256));
		assert!(!valid_target_layout(0, 1200, 4));
		assert!(!valid_target_layout(1920, 1200, 1920 * 4 - 4));
		assert!(!valid_target_layout(1920, 1200, 1920 * 4 + 2));
	}
}

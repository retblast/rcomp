//! Linear XRGB buffers can bypass Vulkan while the client covers the output.
use crate::Result;
use smithay::{
	backend::allocator::{
		Buffer, Format, Fourcc, Modifier,
		dmabuf::{Dmabuf, DmabufMappingMode, DmabufSyncFlags as Sync},
	},
	reexports::wayland_server::{Resource, protocol::wl_buffer::WlBuffer},
	wayland::dmabuf::get_dmabuf,
};
use std::rc::Rc;

pub const FORMAT: Format = Format {
	code: Fourcc::Xrgb8888,
	modifier: Modifier::Linear,
};

pub const ALPHA_FORMAT: Format = Format {
	code: Fourcc::Argb8888,
	modifier: Modifier::Linear,
};

pub const XBGR_FORMAT: Format = Format {
	code: Fourcc::Xbgr8888,
	modifier: Modifier::Linear,
};

pub const ABGR_FORMAT: Format = Format {
	code: Fourcc::Abgr8888,
	modifier: Modifier::Linear,
};

pub const LINEAR_FORMATS: [Format; 4] = [FORMAT, ALPHA_FORMAT, XBGR_FORMAT, ABGR_FORMAT];

pub fn supported(d: &Dmabuf) -> bool {
	LINEAR_FORMATS.contains(&d.format())
		&& packed_plane(d)
		&& d.map_plane(0, DmabufMappingMode::READ).is_ok()
}

pub fn linear_layout(d: &Dmabuf) -> bool {
	d.format() == FORMAT && packed_plane(d)
}

fn swizzle_rgba_to_bgra(pixels: &mut [u8]) {
	for pixel in pixels.as_chunks_mut::<4>().0 {
		pixel.swap(0, 2);
	}
}

fn packed_plane(d: &Dmabuf) -> bool {
	!d.y_inverted()
		&& d.num_planes() == 1
		&& d.offsets().next() == Some(0)
		&& valid_size(d.width(), d.height())
		&& d.strides().next().is_some_and(|s| s >= d.width() * 4)
}

pub fn valid_size(w: u32, h: u32) -> bool {
	(1..=8192).contains(&w) && (1..=8192).contains(&h)
}

pub struct Frame {
	buffer: WlBuffer,
	pub dma: Dmabuf,
	pub plain: bool,
}

impl Frame {
	pub fn attach(buffer: &WlBuffer, plain: bool, current: &Option<Rc<Self>>) -> Option<Rc<Self>> {
		let dma = get_dmabuf(buffer).ok()?;
		if let Some(old) = current
			&& old.buffer == *buffer
			&& old.plain == plain
		{
			return Some(old.clone());
		}
		Some(Rc::new(Self {
			buffer: buffer.clone(),
			dma: dma.clone(),
			plain,
		}))
	}

	pub fn copy(&self) -> Result<(u32, u32, Vec<u8>)> {
		copy_pixels(&self.dma)
	}
}

// The surface owner releases the buffer after this synchronized read.
pub fn copy_pixels(d: &Dmabuf) -> Result<(u32, u32, Vec<u8>)> {
	let (w, h) = (d.width(), d.height());
	let row = w as usize * 4;
	let pitch = d.strides().next().ok_or("missing DMA-BUF stride")? as usize;
	let map = d.map_plane(0, DmabufMappingMode::READ)?;
	if pitch
		.checked_mul(h as usize - 1)
		.and_then(|n| n.checked_add(row))
		.is_none_or(|n| n > map.length())
	{
		return Err("short DMA-BUF".into());
	}
	let mut pixels = vec![0; row * h as usize];
	d.sync_plane(0, Sync::START | Sync::READ)?;
	for (i, dst) in pixels.chunks_exact_mut(row).enumerate() {
		// SAFETY: The checked span covers every row. The mapping stays
		// alive during the copy and the destination is a separate allocation.
		unsafe {
			std::ptr::copy_nonoverlapping(
				map.ptr().cast::<u8>().add(i * pitch),
				dst.as_mut_ptr(),
				row,
			);
		}
	}
	d.sync_plane(0, Sync::END | Sync::READ)?;
	if d.format() == XBGR_FORMAT || d.format() == ABGR_FORMAT {
		swizzle_rgba_to_bgra(&mut pixels);
	}
	Ok((w, h, pixels))
}

impl Drop for Frame {
	fn drop(&mut self) {
		if self.buffer.is_alive() {
			self.buffer.release();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_direct_swizzle_rgba_to_bgra() {
		let mut pixels = vec![10, 20, 30, 255, 1, 2, 3, 128];
		swizzle_rgba_to_bgra(&mut pixels);
		assert_eq!(pixels, vec![30, 20, 10, 255, 3, 2, 1, 128]);
	}
}

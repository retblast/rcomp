//! Copy only visible bytes. Client-owned row padding must stay untouched.
use super::{Region, composite};
use crate::{direct, scanout::Overlay};
use smithay::{
	backend::allocator::{
		Buffer,
		dmabuf::{DmabufMappingMode, DmabufSyncFlags as Sync},
	},
	reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm::Format},
	wayland::{dmabuf::get_dmabuf, shm::with_buffer_contents_mut},
};

type CopyResult = Result<(), &'static str>;

pub fn copy_region(
	src: &[u8],
	src_pitch: usize,
	region: Region,
	buffer: &WlBuffer,
	cursor: Option<&Overlay>,
) -> CopyResult {
	let copy = Copy {
		src,
		src_pitch,
		region,
		cursor,
	};
	if let Ok(dma) = get_dmabuf(buffer) {
		if !direct::linear_layout(dma) || (dma.width(), dma.height()) != (region.w, region.h) {
			return Err("invalid screencopy DMA-BUF layout");
		}
		let pitch = dma.strides().next().ok_or("missing DMA-BUF stride")? as usize;
		let map = dma
			.map_plane(0, DmabufMappingMode::WRITE)
			.map_err(|_| "cannot map capture DMA-BUF")?;
		dma.sync_plane(0, Sync::START | Sync::WRITE)
			.map_err(|_| "cannot start DMA-BUF write")?;
		// SAFETY: The writable mapping is live and synchronized throughout the copy.
		let result = unsafe { copy.write(map.ptr().cast(), map.length(), 0, pitch, false) };
		dma.sync_plane(0, Sync::END | Sync::WRITE)
			.map_err(|_| "cannot end DMA-BUF write")?;
		return result;
	}
	with_buffer_contents_mut(buffer, |ptr, len, spec| {
		let pack_10bit = match spec.format {
			Format::Xrgb8888 | Format::Argb8888 => false,
			Format::Xrgb2101010 | Format::Argb2101010 => true,
			_ => return Err("unsupported screencopy format"),
		};
		if spec.width != region.w as i32 || spec.height != region.h as i32 {
			return Err("screencopy buffer size mismatch");
		}
		// SAFETY: Smithay keeps the writable SHM mapping live for this callback.
		unsafe {
			copy.write(
				ptr,
				len,
				spec.offset as usize,
				spec.stride as usize,
				pack_10bit,
			)
		}
	})
	.map_err(|_| "screencopy buffer access failed")?
}

struct Copy<'a> {
	src: &'a [u8],
	src_pitch: usize,
	region: Region,
	cursor: Option<&'a Overlay>,
}

/// Packs a row of 8-bit BGRx pixels into little-endian `XRGB2101010` words.
fn pack_bgrx8_to_xrgb2101010(line: &[u8], out: &mut Vec<u8>) {
	out.clear();
	out.reserve(line.len());
	for px in line.as_chunks::<4>().0 {
		let expand = |c: u8| -> u32 { (u32::from(c) * 1023 + 127) / 255 };
		let b = expand(px[0]);
		let g = expand(px[1]);
		let r = expand(px[2]);
		let word = (3u32 << 30) | (r << 20) | (g << 10) | b;
		out.extend_from_slice(&word.to_le_bytes());
	}
}

impl Copy<'_> {
	/// The caller must keep a writable mapping of at least len bytes at dst.
	unsafe fn write(
		&self,
		dst: *mut u8,
		len: usize,
		offset: usize,
		pitch: usize,
		pack_10bit: bool,
	) -> CopyResult {
		let Region { x, y, w, h } = self.region;
		let width = w as usize * 4;
		if w == 0 || h == 0 || pitch < width || (x as usize * 4 + width) > self.src_pitch {
			return Err("invalid screencopy extent or stride");
		}
		let fits = |start: usize, stride: usize, length: usize| {
			stride
				.checked_mul(h as usize - 1)
				.and_then(|n| n.checked_add(width))
				.and_then(|n| start.checked_add(n))
				.is_some_and(|n| n <= length)
		};
		let first = (y as usize)
			.checked_mul(self.src_pitch)
			.and_then(|n| n.checked_add(x as usize * 4))
			.ok_or("screencopy source overflow")?;
		if !fits(first, self.src_pitch, self.src.len()) || !fits(offset, pitch, len) {
			return Err("screencopy buffer out of bounds");
		}
		let mut scratch = Vec::new();
		let mut packed = Vec::new();
		for i in 0..h as usize {
			let start = first + i * self.src_pitch;
			let mut line = &self.src[start..start + width];
			let row = y + i as u32;
			if let Some(layer) = self.cursor
				&& (0..i64::from(layer.frame.1))
					.contains(&(i64::from(row) - i64::from(layer.origin.1)))
			{
				scratch.clear();
				scratch.extend_from_slice(line);
				composite(&mut scratch, x, row, layer);
				line = &scratch;
			}
			let out = if pack_10bit {
				pack_bgrx8_to_xrgb2101010(line, &mut packed);
				&packed
			} else {
				line
			};
			// SAFETY: Both row spans were checked above. The source is compositor
			// storage. Never form an exclusive reference to client memory.
			unsafe {
				std::ptr::copy_nonoverlapping(out.as_ptr(), dst.add(offset + i * pitch), width);
			}
		}
		Ok(())
	}
}

#[test]
fn test_screencopy_target_padding_and_short_mapping() {
	let src = [42; 32];
	let copy = Copy {
		src: &src,
		src_pitch: 16,
		region: Region {
			x: 1,
			y: 0,
			w: 2,
			h: 2,
		},
		cursor: None,
	};
	let mut dst = [9; 24];
	// SAFETY: dst owns 24 writable bytes. Both test lengths fit.
	unsafe {
		assert!(copy.write(dst.as_mut_ptr(), 21, 2, 12, false).is_err());
		assert_eq!(dst, [9; 24]);
		assert!(copy.write(dst.as_mut_ptr(), 24, 2, 12, false).is_ok());
	}
	assert_eq!(
		dst,
		[9, 9, 42, 42, 42, 42, 42, 42, 42, 42, 9, 9]
			.repeat(2)
			.as_slice()
	);
}

#[test]
fn test_screencopy_target_packs_xrgb2101010() {
	// BGRx: black, white, pure red, pure green, pure blue
	let src = [
		0, 0, 0, 255, // black
		255, 255, 255, 255, // white
		0, 0, 255, 255, // red
		0, 255, 0, 255, // green
		255, 0, 0, 255, // blue
	];
	let mut out = Vec::new();
	pack_bgrx8_to_xrgb2101010(&src, &mut out);
	let word =
		|i: usize| u32::from_le_bytes([out[i * 4], out[i * 4 + 1], out[i * 4 + 2], out[i * 4 + 3]]);
	assert_eq!(word(0), 3u32 << 30);
	assert_eq!(word(1), (3u32 << 30) | (1023 << 20) | (1023 << 10) | 1023);
	assert_eq!(word(2), (3u32 << 30) | (1023 << 20));
	assert_eq!(word(3), (3u32 << 30) | (1023 << 10));
	assert_eq!(word(4), (3u32 << 30) | 1023);
}

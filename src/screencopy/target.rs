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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyError {
	InvalidDmabufLayout {
		expected_w: u32,
		expected_h: u32,
		got_w: u32,
		got_h: u32,
		linear: bool,
		fourcc: u32,
		modifier: u64,
	},
	MissingDmabufStride,
	UnsupportedFormat {
		format: Format,
	},
	SizeMismatch {
		expected_w: u32,
		expected_h: u32,
		got_w: i32,
		got_h: i32,
	},
	InvalidExtentOrStride {
		w: u32,
		h: u32,
		pitch: usize,
		min_pitch: usize,
		src_pitch: usize,
	},
	SourceOverflow {
		x: u32,
		y: u32,
		src_pitch: usize,
	},
	BufferOutOfBounds {
		offset: usize,
		pitch: usize,
		rows: u32,
		row_bytes: usize,
		len: usize,
		is_src: bool,
	},
	DmabufMapFailed,
	DmabufSyncStartFailed,
	DmabufSyncEndFailed,
	BufferAccessFailed,
}

impl CopyError {
	pub fn is_buffer_constraint(&self) -> bool {
		matches!(
			self,
			Self::InvalidDmabufLayout { .. }
				| Self::MissingDmabufStride
				| Self::UnsupportedFormat { .. }
				| Self::SizeMismatch { .. }
				| Self::InvalidExtentOrStride { .. }
				| Self::SourceOverflow { .. }
				| Self::BufferOutOfBounds { .. }
		)
	}
}

impl std::fmt::Display for CopyError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::InvalidDmabufLayout {
				expected_w,
				expected_h,
				got_w,
				got_h,
				linear,
				fourcc,
				modifier,
			} => write!(
				f,
				"invalid DMA-BUF layout: expected {expected_w}x{expected_h} linear, got {got_w}x{got_h} (linear={linear}, fourcc=0x{fourcc:08x}, modifier=0x{modifier:016x})"
			),
			Self::MissingDmabufStride => f.write_str("missing DMA-BUF stride"),
			Self::UnsupportedFormat { format } => {
				write!(f, "unsupported screencopy format: {format:?}")
			}
			Self::SizeMismatch {
				expected_w,
				expected_h,
				got_w,
				got_h,
			} => write!(
				f,
				"screencopy buffer size mismatch: expected {expected_w}x{expected_h}, got {got_w}x{got_h}"
			),
			Self::InvalidExtentOrStride {
				w,
				h,
				pitch,
				min_pitch,
				src_pitch,
			} => write!(
				f,
				"invalid screencopy extent or stride: {w}x{h}, pitch={pitch}, min_pitch={min_pitch}, src_pitch={src_pitch}"
			),
			Self::SourceOverflow { x, y, src_pitch } => write!(
				f,
				"screencopy source offset overflow at ({x}, {y}) with src_pitch={src_pitch}"
			),
			Self::BufferOutOfBounds {
				offset,
				pitch,
				rows,
				row_bytes,
				len,
				is_src,
			} => {
				let side = if *is_src { "source" } else { "destination" };
				write!(
					f,
					"screencopy {side} buffer out of bounds: offset={offset}, pitch={pitch}, rows={rows}, row_bytes={row_bytes}, len={len}"
				)
			}
			Self::DmabufMapFailed => f.write_str("cannot map capture DMA-BUF"),
			Self::DmabufSyncStartFailed => f.write_str("cannot start DMA-BUF write"),
			Self::DmabufSyncEndFailed => f.write_str("cannot end DMA-BUF write"),
			Self::BufferAccessFailed => f.write_str("screencopy buffer access failed"),
		}
	}
}

impl std::error::Error for CopyError {}

type CopyResult = Result<(), CopyError>;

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
		let linear = direct::linear_layout(dma);
		let (got_w, got_h) = (dma.width(), dma.height());
		if !linear || (got_w, got_h) != (region.w, region.h) {
			let format = dma.format();
			return Err(CopyError::InvalidDmabufLayout {
				expected_w: region.w,
				expected_h: region.h,
				got_w,
				got_h,
				linear,
				fourcc: format.code as u32,
				modifier: u64::from(format.modifier),
			});
		}
		let pitch = dma.strides().next().ok_or(CopyError::MissingDmabufStride)? as usize;
		let map = dma
			.map_plane(0, DmabufMappingMode::WRITE)
			.map_err(|_| CopyError::DmabufMapFailed)?;
		dma.sync_plane(0, Sync::START | Sync::WRITE)
			.map_err(|_| CopyError::DmabufSyncStartFailed)?;
		// SAFETY: The writable mapping is live and synchronized throughout the copy.
		let result = unsafe { copy.write(map.ptr().cast(), map.length(), 0, pitch, false) };
		dma.sync_plane(0, Sync::END | Sync::WRITE)
			.map_err(|_| CopyError::DmabufSyncEndFailed)?;
		return result;
	}
	with_buffer_contents_mut(buffer, |ptr, len, spec| {
		let pack_10bit = match spec.format {
			Format::Xrgb8888 | Format::Argb8888 => false,
			Format::Xrgb2101010 | Format::Argb2101010 => true,
			format => return Err(CopyError::UnsupportedFormat { format }),
		};
		if spec.width != region.w as i32 || spec.height != region.h as i32 {
			return Err(CopyError::SizeMismatch {
				expected_w: region.w,
				expected_h: region.h,
				got_w: spec.width,
				got_h: spec.height,
			});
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
	.map_err(|_| CopyError::BufferAccessFailed)?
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
			return Err(CopyError::InvalidExtentOrStride {
				w,
				h,
				pitch,
				min_pitch: width,
				src_pitch: self.src_pitch,
			});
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
			.ok_or(CopyError::SourceOverflow {
				x,
				y,
				src_pitch: self.src_pitch,
			})?;
		if !fits(first, self.src_pitch, self.src.len()) {
			return Err(CopyError::BufferOutOfBounds {
				offset: first,
				pitch: self.src_pitch,
				rows: h,
				row_bytes: width,
				len: self.src.len(),
				is_src: true,
			});
		}
		if !fits(offset, pitch, len) {
			return Err(CopyError::BufferOutOfBounds {
				offset,
				pitch,
				rows: h,
				row_bytes: width,
				len,
				is_src: false,
			});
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

#[test]
fn test_screencopy_target_copy_error_display_and_classification() {
	let layout = CopyError::InvalidDmabufLayout {
		expected_w: 1920,
		expected_h: 1080,
		got_w: 1280,
		got_h: 720,
		linear: false,
		fourcc: 0x3432_5258,
		modifier: 0x0100_0000_0000_0001,
	};
	assert!(layout.is_buffer_constraint());
	let msg = layout.to_string();
	assert!(msg.contains("1920x1080"));
	assert!(msg.contains("1280x720"));
	assert!(msg.contains("linear=false"));

	let size = CopyError::SizeMismatch {
		expected_w: 800,
		expected_h: 600,
		got_w: 640,
		got_h: 480,
	};
	assert!(size.is_buffer_constraint());
	assert!(size.to_string().contains("800x600"));
	assert!(size.to_string().contains("640x480"));

	let oob = CopyError::BufferOutOfBounds {
		offset: 4,
		pitch: 12,
		rows: 2,
		row_bytes: 8,
		len: 20,
		is_src: false,
	};
	assert!(oob.is_buffer_constraint());
	assert!(oob.to_string().contains("destination"));
	assert!(oob.to_string().contains("len=20"));

	assert!(CopyError::MissingDmabufStride.is_buffer_constraint());
	assert!(
		CopyError::UnsupportedFormat {
			format: Format::Rgb565
		}
		.is_buffer_constraint()
	);
	assert!(
		CopyError::InvalidExtentOrStride {
			w: 2,
			h: 2,
			pitch: 4,
			min_pitch: 8,
			src_pitch: 16,
		}
		.is_buffer_constraint()
	);
	assert!(
		CopyError::SourceOverflow {
			x: 1,
			y: 2,
			src_pitch: usize::MAX,
		}
		.is_buffer_constraint()
	);

	assert!(!CopyError::DmabufMapFailed.is_buffer_constraint());
	assert!(!CopyError::DmabufSyncStartFailed.is_buffer_constraint());
	assert!(!CopyError::DmabufSyncEndFailed.is_buffer_constraint());
	assert!(!CopyError::BufferAccessFailed.is_buffer_constraint());
}

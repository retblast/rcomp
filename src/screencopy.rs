//! wlr-screencopy-unstable-v1 support for standalone outputs (XRGB8888 SHM).
use crate::server::App;
use smithay::{
	reexports::{
		wayland_protocols_wlr::screencopy::v1::server::{
			zwlr_screencopy_frame_v1::{self, Flags, ZwlrScreencopyFrameV1},
			zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
		},
		wayland_server::{
			Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
			protocol::{wl_buffer::WlBuffer, wl_output::WlOutput, wl_shm::Format},
		},
	},
	wayland::shm::with_buffer_contents_mut,
};
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region {
	pub x: u32,
	pub y: u32,
	pub w: u32,
	pub h: u32,
}

impl Region {
	/// Clamp a logical capture rectangle scaled to physical pixels against an
	/// output mode. Returns `None` if the result is empty.
	pub fn clamp_logical(
		x: i32,
		y: i32,
		w: i32,
		h: i32,
		scale: f64,
		out_w: u32,
		out_h: u32,
	) -> Option<Self> {
		if w <= 0 || h <= 0 {
			return None;
		}
		let px = (f64::from(x) * scale).round() as i64;
		let py = (f64::from(y) * scale).round() as i64;
		let right = (f64::from(x.saturating_add(w)) * scale).round() as i64;
		let bottom = (f64::from(y.saturating_add(h)) * scale).round() as i64;
		let left = px.clamp(0, i64::from(out_w)) as u32;
		let top = py.clamp(0, i64::from(out_h)) as u32;
		let r = right.clamp(0, i64::from(out_w)) as u32;
		let b = bottom.clamp(0, i64::from(out_h)) as u32;
		let cw = r.saturating_sub(left);
		let ch = b.saturating_sub(top);
		(cw > 0 && ch > 0).then_some(Self {
			x: left,
			y: top,
			w: cw,
			h: ch,
		})
	}
}

// A manager owns the last successful copy, including plain copy requests.
// Frames can outlive the manager resource.
#[derive(Clone, Copy, PartialEq)]
struct Stamp {
	scene: u64,
	cursor: Option<u64>,
	region: Region,
}

#[derive(Clone, Default)]
pub struct History(Arc<Mutex<Option<Stamp>>>);

pub struct FrameData {
	used: AtomicBool,
	history: History,
	pub overlay_cursor: bool,
	pub output: WlOutput,
	pub region: Region,
}

pub struct Pending {
	history: History,
	pub overlay_cursor: bool,
	pub frame: ZwlrScreencopyFrameV1,
	pub output: WlOutput,
	pub region: Region,
	pub buffer: WlBuffer,
	pub with_damage: bool,
}

impl Pending {
	// Return true only while the request must wait for future damage.
	pub fn wait_or_copy(
		&self,
		scene: u64,
		cursor: u64,
		copy: impl FnOnce() -> crate::Result<()>,
	) -> bool {
		let current = Stamp {
			scene,
			cursor: self.overlay_cursor.then_some(cursor),
			region: self.region,
		};
		if self.with_damage
			&& self
				.history
				.0
				.lock()
				.is_ok_and(|last| *last == Some(current))
		{
			return true;
		}
		if copy().is_err() {
			self.frame.failed();
		} else {
			if let Ok(mut last) = self.history.0.lock() {
				*last = Some(current);
			}
			finish_frame(&self.frame, self.region, self.with_damage);
		}
		false
	}

	pub fn live(&self) -> bool {
		if !self.frame.is_alive() {
			return false;
		}
		if !self.buffer.is_alive() || !self.output.is_alive() {
			self.frame.failed();
			return false;
		}
		true
	}
}

#[derive(Default)]
pub struct Screencopy {
	pub pending: Vec<Pending>,
}

impl Screencopy {
	pub fn init(dh: &DisplayHandle, standalone: bool) {
		dh.create_global::<App, ZwlrScreencopyManagerV1, bool>(3, standalone);
	}
}

/// Copy `region` from an XRGB8888 source buffer into a client SHM buffer.
pub fn copy_region(
	src: &[u8],
	src_pitch: usize,
	region: Region,
	dst_buffer: &WlBuffer,
	cursor: Option<&crate::scanout::Overlay>,
) -> Result<(), &'static str> {
	let row_bytes = region.w as usize * 4;
	let result = with_buffer_contents_mut(dst_buffer, |ptr, pool_len, spec| {
		if spec.format != Format::Xrgb8888 && spec.format != Format::Argb8888 {
			return Err("unsupported screencopy format");
		}
		if spec.width != region.w as i32 || spec.height != region.h as i32 {
			return Err("screencopy buffer size mismatch");
		}
		let dst_stride = spec.stride as usize;
		if dst_stride < row_bytes {
			return Err("screencopy buffer stride too small");
		}
		let offset = spec.offset as usize;
		let needed = dst_stride
			.checked_mul(region.h as usize - 1)
			.and_then(|v| v.checked_add(row_bytes))
			.and_then(|v| v.checked_add(offset))
			.ok_or("screencopy buffer overflow")?;
		if needed > pool_len {
			return Err("screencopy buffer out of bounds");
		}
		// Safety: `pool_len` bounds checked above for every row written.
		let dst = unsafe { std::slice::from_raw_parts_mut(ptr, pool_len) };
		for row in 0..region.h as usize {
			let s_off = (region.y as usize + row) * src_pitch + region.x as usize * 4;
			let d_off = offset + row * dst_stride;
			if s_off + row_bytes > src.len() {
				return Err("source buffer too small");
			}
			let line = &mut dst[d_off..d_off + row_bytes];
			line.copy_from_slice(&src[s_off..s_off + row_bytes]);
			if let Some(layer) = cursor {
				composite(line, region.x, region.y + row as u32, layer);
			}
		}
		Ok(())
	});
	match result {
		Ok(inner) => inner,
		Err(_) => Err("screencopy buffer access failed"),
	}
}

// Cursor images use premultiplied BGRA. A restored underlay is fully opaque.
fn composite(line: &mut [u8], x: u32, y: u32, layer: &crate::scanout::Overlay) {
	let (w, h, pixels) = &layer.frame;
	let row = i64::from(y) - i64::from(layer.origin.1);
	if !(0..i64::from(*h)).contains(&row) {
		return;
	}
	let dx = i64::from(layer.origin.0) - i64::from(x);
	let start = dx.max(0) as usize;
	let skip = (-dx).max(0) as usize;
	if start >= line.len() / 4 || skip >= *w as usize {
		return;
	}
	let width = *w as usize;
	let src = &pixels[4 * (row as usize * width + skip)..4 * (row as usize + 1) * width];
	for (dst, fg) in line[4 * start..]
		.as_chunks_mut::<4>()
		.0
		.iter_mut()
		.zip(src.as_chunks::<4>().0)
	{
		let inv = 255 - u16::from(fg[3]);
		for i in 0..3 {
			dst[i] = fg[i].saturating_add(((u16::from(dst[i]) * inv + 127) / 255) as u8);
		}
		dst[3] = 255;
	}
}

#[test]
fn test_screencopy_cursor_clips_and_blends_premultiplied_pixels() {
	let layer = crate::scanout::Overlay {
		origin: (-1, 4),
		frame: (3, 1, vec![1, 2, 3, 255, 0, 0, 0, 0, 32, 64, 128, 128]),
	};
	let mut line = [200, 100, 0, 255, 200, 100, 0, 255];
	composite(&mut line, 0, 3, &layer);
	assert_eq!(line, [200, 100, 0, 255, 200, 100, 0, 255]);
	composite(&mut line, 0, 4, &layer);
	assert_eq!(line, [200, 100, 0, 255, 132, 114, 128, 255]);
	composite(&mut line, 10, 4, &layer);
	assert_eq!(line, [200, 100, 0, 255, 132, 114, 128, 255]);
}

fn finish_frame(frame: &ZwlrScreencopyFrameV1, region: Region, with_damage: bool) {
	let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
	let secs = now.tv_sec.max(0) as u64;
	frame.flags(Flags::empty());
	if with_damage {
		frame.damage(0, 0, region.w, region.h);
	}
	frame.ready((secs >> 32) as u32, secs as u32, now.tv_nsec.max(0) as u32);
}

impl GlobalDispatch<ZwlrScreencopyManagerV1, bool> for App {
	fn bind(
		_state: &mut Self,
		_dh: &DisplayHandle,
		_client: &Client,
		resource: New<ZwlrScreencopyManagerV1>,
		_data: &bool,
		data_init: &mut DataInit<'_, Self>,
	) {
		data_init.init(resource, History::default());
	}
	fn can_view(_client: Client, standalone: &bool) -> bool {
		*standalone
	}
}

impl Dispatch<ZwlrScreencopyManagerV1, History> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &ZwlrScreencopyManagerV1,
		request: zwlr_screencopy_manager_v1::Request,
		history: &History,
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		let (frame_new, output, region_req, overlay_cursor) = match request {
			zwlr_screencopy_manager_v1::Request::CaptureOutput {
				frame,
				output,
				overlay_cursor,
			} => (frame, output, None, overlay_cursor != 0),
			zwlr_screencopy_manager_v1::Request::CaptureOutputRegion {
				frame,
				output,
				x,
				y,
				width,
				height,
				overlay_cursor,
			} => (
				frame,
				output,
				Some((x, y, width, height)),
				overlay_cursor != 0,
			),
			zwlr_screencopy_manager_v1::Request::Destroy => return,
			_ => return,
		};
		let region = if state.is_locked() {
			None
		} else {
			state
				.scenes
				.iter()
				.find(|s| s.output.owns(&output))
				.and_then(|scene| {
					let mode = scene.output.current_mode()?;
					let out_w = mode.size.w.max(0) as u32;
					let out_h = mode.size.h.max(0) as u32;
					match region_req {
						None => (out_w > 0 && out_h > 0).then_some(Region {
							x: 0,
							y: 0,
							w: out_w,
							h: out_h,
						}),
						Some((x, y, w, h)) => {
							Region::clamp_logical(x, y, w, h, scene.scale.factor(), out_w, out_h)
						}
					}
				})
		};
		let Some(region) = region else {
			let frame = data_init.init(
				frame_new,
				FrameData {
					history: history.clone(),
					used: AtomicBool::new(false),
					overlay_cursor,
					output,
					region: Region {
						x: 0,
						y: 0,
						w: 0,
						h: 0,
					},
				},
			);
			frame.failed();
			return;
		};
		let frame = data_init.init(
			frame_new,
			FrameData {
				history: history.clone(),
				used: AtomicBool::new(false),
				output,
				region,
				overlay_cursor,
			},
		);
		frame.buffer(Format::Xrgb8888, region.w, region.h, region.w * 4);
		if frame.version() >= 3 {
			frame.buffer_done();
		}
	}
}

impl Dispatch<ZwlrScreencopyFrameV1, FrameData> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		frame: &ZwlrScreencopyFrameV1,
		request: zwlr_screencopy_frame_v1::Request,
		data: &FrameData,
		_dh: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		let (buffer, with_damage) = match request {
			zwlr_screencopy_frame_v1::Request::Copy { buffer } => (buffer, false),
			zwlr_screencopy_frame_v1::Request::CopyWithDamage { buffer } => (buffer, true),
			zwlr_screencopy_frame_v1::Request::Destroy => {
				state.screencopy.pending.retain(|p| p.frame != *frame);
				return;
			}
			_ => return,
		};
		if data.used.swap(true, Ordering::Relaxed) {
			frame.post_error(
				zwlr_screencopy_frame_v1::Error::AlreadyUsed,
				"frame already used",
			);
			return;
		}
		if state.is_locked()
			|| data.region.w == 0
			|| data.region.h == 0
			|| state.screencopy.pending.len() >= 64
		{
			frame.failed();
			return;
		}
		state.screencopy.pending.push(Pending {
			history: data.history.clone(),
			overlay_cursor: data.overlay_cursor,
			frame: frame.clone(),
			output: data.output.clone(),
			region: data.region,
			buffer,
			with_damage,
		});
	}
}

#[cfg(test)]
mod tests {
	use super::Region;

	#[test]
	fn test_screencopy_clamps_logical_region_to_output() {
		assert_eq!(
			Region::clamp_logical(0, 0, 768, 480, 5.0 / 3.0, 1280, 800),
			Some(Region {
				x: 0,
				y: 0,
				w: 1280,
				h: 800,
			})
		);
		assert_eq!(
			Region::clamp_logical(-10, 12, 100, 50, 1.0, 200, 100),
			Some(Region {
				x: 0,
				y: 12,
				w: 90,
				h: 50,
			})
		);
		assert_eq!(
			Region::clamp_logical(i32::MAX, 0, 1, 50, 1.0, 200, 100),
			None
		);
		assert_eq!(Region::clamp_logical(250, 0, 50, 50, 1.0, 200, 100), None);
		assert_eq!(Region::clamp_logical(0, 0, 0, 50, 1.0, 200, 100), None);
	}
}

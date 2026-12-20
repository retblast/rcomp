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
		let right = (f64::from(x + w) * scale).round() as i64;
		let bottom = (f64::from(y + h) * scale).round() as i64;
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

pub struct FrameData {
	pub output: WlOutput,
	pub region: Region,
}

pub struct Pending {
	pub frame: ZwlrScreencopyFrameV1,
	pub output: WlOutput,
	pub region: Region,
	pub buffer: WlBuffer,
	pub with_damage: bool,
}

#[derive(Default)]
pub struct Screencopy {
	pub pending: Vec<Pending>,
}

impl Screencopy {
	pub fn init(dh: &DisplayHandle, standalone: bool) {
		dh.create_global::<App, ZwlrScreencopyManagerV1, bool>(3, standalone);
	}
	pub fn take_pending(&mut self) -> Vec<Pending> {
		std::mem::take(&mut self.pending)
	}
}

/// Copy `region` from an XRGB8888 source buffer into a client SHM buffer.
pub fn copy_region(
	src: &[u8],
	src_pitch: usize,
	region: Region,
	dst_buffer: &WlBuffer,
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
			dst[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
		}
		Ok(())
	});
	match result {
		Ok(inner) => inner,
		Err(_) => Err("screencopy buffer access failed"),
	}
}

pub fn finish_frame(frame: &ZwlrScreencopyFrameV1, region: Region, with_damage: bool) {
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
		data_init.init(resource, ());
	}
	fn can_view(_client: Client, standalone: &bool) -> bool {
		*standalone
	}
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for App {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &ZwlrScreencopyManagerV1,
		request: zwlr_screencopy_manager_v1::Request,
		_data: &(),
		_dh: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		let (frame_new, output, region_req) = match request {
			zwlr_screencopy_manager_v1::Request::CaptureOutput { frame, output, .. } => {
				(frame, output, None)
			}
			zwlr_screencopy_manager_v1::Request::CaptureOutputRegion {
				frame,
				output,
				x,
				y,
				width,
				height,
				..
			} => (frame, output, Some((x, y, width, height))),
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
		let frame = data_init.init(frame_new, FrameData { output, region });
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
		if state.is_locked() || data.region.w == 0 || data.region.h == 0 {
			frame.failed();
			return;
		}
		state.screencopy.pending.push(Pending {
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
		assert_eq!(Region::clamp_logical(250, 0, 50, 50, 1.0, 200, 100), None);
		assert_eq!(Region::clamp_logical(0, 0, 0, 50, 1.0, 200, 100), None);
	}
}

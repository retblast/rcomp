//! Probe client for `wlr-screencopy-unstable-v1` inside the disposable KMS VM.
use super::{Card, linux, params};
use drm::{
	buffer::{Buffer, DrmFourcc},
	control::Device,
};
use std::os::fd::AsFd;
use wayland_client::{
	Connection, Dispatch, QueueHandle, delegate_noop,
	globals::{GlobalListContents, registry_queue_init},
	protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols_wlr::screencopy::v1::client::{
	zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
	zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

#[derive(Default)]
struct State {
	dma_spec: Option<(u32, u32, u32)>,
	buffer_spec: Option<(wl_shm::Format, u32, u32, u32)>,
	buffer_done: bool,
	damage: Option<(u32, u32, u32, u32)>,
	ready: bool,
	failed: bool,
}

delegate_noop!(State: ignore ZwlrScreencopyManagerV1);
delegate_noop!(State: ignore linux::ZwpLinuxDmabufV1);
delegate_noop!(State: ignore params::ZwpLinuxBufferParamsV1);
delegate_noop!(State: ignore wl_output::WlOutput);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
	fn event(
		_: &mut Self,
		_: &wl_registry::WlRegistry,
		_: wl_registry::Event,
		_: &GlobalListContents,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}
impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
	fn event(
		state: &mut Self,
		_: &ZwlrScreencopyFrameV1,
		event: zwlr_screencopy_frame_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			zwlr_screencopy_frame_v1::Event::LinuxDmabuf {
				format,
				width,
				height,
			} => state.dma_spec = Some((format, width, height)),
			zwlr_screencopy_frame_v1::Event::Buffer {
				format: wayland_client::WEnum::Value(format),
				width,
				height,
				stride,
			} => {
				state.buffer_spec = Some((format, width, height, stride));
			}
			zwlr_screencopy_frame_v1::Event::BufferDone => state.buffer_done = true,
			zwlr_screencopy_frame_v1::Event::Damage {
				x,
				y,
				width,
				height,
			} => state.damage = Some((x, y, width, height)),
			zwlr_screencopy_frame_v1::Event::Ready { .. } => state.ready = true,
			zwlr_screencopy_frame_v1::Event::Failed => state.failed = true,
			_ => {}
		}
	}
}

pub fn run(mode: &str, card: &Card) -> Result<(), Box<dyn std::error::Error>> {
	let conn = Connection::connect_to_env()?;
	let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
	let qh = queue.handle();
	let manager = globals.bind::<ZwlrScreencopyManagerV1, _, _>(&qh, 3..=3, ())?;
	let shm = globals.bind::<wl_shm::WlShm, _, _>(&qh, 1..=1, ())?;
	let output = globals.bind::<wl_output::WlOutput, _, _>(&qh, 1..=4, ())?;
	let mut state = State::default();

	let dma_target = mode.starts_with("dma-");
	let mode = mode.strip_prefix("dma-").unwrap_or(mode);
	let overlay = i32::from(mode.starts_with("cursor") || mode == "damage-pointer");
	let frame = if mode.ends_with("-crop") {
		manager.capture_output_region(overlay, &output, 1, 0, 60, 60, &qh, ())
	} else if mode == "region" {
		manager.capture_output_region(0, &output, 0, 0, 60, 60, &qh, ())
	} else {
		manager.capture_output(overlay, &output, &qh, ())
	};
	while !state.buffer_done && !state.failed {
		queue.blocking_dispatch(&mut state)?;
	}
	if mode == "locked" {
		if state.failed && state.dma_spec.is_none() && state.buffer_spec.is_none() {
			eprintln!("SCREENCOPY_LOCKED_FAILED");
			return Ok(());
		}
		return Err("screencopy unexpectedly allowed while locked".into());
	}
	if state.failed {
		return Err("screencopy frame failed".into());
	}
	let (format, w, h, stride) = state.buffer_spec.ok_or("missing buffer event")?;
	let wait_damage = |queue: &mut wayland_client::EventQueue<State>,
	                   buffer: &wl_buffer::WlBuffer|
	 -> Result<State, Box<dyn std::error::Error>> {
		let mut state = State::default();
		let next = manager.capture_output(overlay, &output, &qh, ());
		while !state.buffer_done && !state.failed {
			queue.blocking_dispatch(&mut state)?;
		}
		if state.buffer_spec != Some((format, w, h, stride)) {
			return Err("damage buffer changed".into());
		}
		next.copy_with_damage(buffer);
		queue.roundtrip(&mut state)?;
		eprintln!("DAMAGE_WAIT");
		while !state.ready && !state.failed {
			queue.blocking_dispatch(&mut state)?;
		}
		Ok(state)
	};
	if dma_target {
		let code = DrmFourcc::Xrgb8888;
		if state.dma_spec != Some((code as u32, w, h)) {
			return Err("missing DMA-BUF offer".into());
		}
		let dma = globals.bind::<linux::ZwpLinuxDmabufV1, _, _>(&qh, 3..=3, ())?;
		// Make padding observable even on drivers that do not align the pitch.
		let mut dumb = card.create_dumb_buffer((w + 16, h), code, 32)?;
		let pitch = dumb.pitch();
		card.map_dumb_buffer(&mut dumb)?.as_mut().fill(0xa5);
		let fd = card.buffer_to_prime_fd(dumb.handle(), rustix::fs::OFlags::RDWR.bits())?;
		let params = dma.create_params(&qh, ());
		params.add(fd.as_fd(), 0, 0, pitch, 0, 0);
		let width = if mode == "invalid" { w - 1 } else { w };
		let buffer = params.create_immed(
			width as i32,
			h as i32,
			code as u32,
			params::Flags::empty(),
			&qh,
			(),
		);
		params.destroy();
		frame.copy(&buffer);
		while !state.ready && !state.failed {
			queue.blocking_dispatch(&mut state)?;
		}
		if mode == "damage-lock" {
			if !state.ready || state.failed {
				return Err("initial DMA-BUF capture failed".into());
			}
			frame.destroy();
			card.map_dumb_buffer(&mut dumb)?.as_mut().fill(0xa5);
			state = wait_damage(&mut queue, &buffer)?;
		}
		let map = card.map_dumb_buffer(&mut dumb)?;
		let bytes = map.as_ref();
		if matches!(mode, "invalid" | "damage-lock") {
			if !state.failed
				|| state.ready
				|| state.damage.is_some()
				|| bytes.iter().any(|b| *b != 0xa5)
			{
				return Err("invalid capture target was written".into());
			}
		} else {
			if !state.ready || state.failed {
				return Err("DMA-BUF capture failed".into());
			}
			let (image, tail) = bytes.split_at(pitch as usize * h as usize);
			if tail.iter().any(|b| *b != 0xa5)
				|| image
					.chunks_exact(pitch as usize)
					.any(|row| row[w as usize * 4..].iter().any(|b| *b != 0xa5))
			{
				return Err("capture overwrote DMA-BUF padding".into());
			}
			check_pixels(mode, w, h, pitch, image)?;
		}
		eprintln!("DMA_CAPTURE_OK {mode}");
		return Ok(());
	}
	let len = (stride * h) as usize;
	let path = format!("/run/rcomp-sc-{}", std::process::id());
	let file = std::fs::OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(true)
		.open(&path)?;
	file.set_len(len as u64)?;
	let pool = shm.create_pool(file.as_fd(), len as i32, &qh, ());
	let buffer = pool.create_buffer(0, w as i32, h as i32, stride as i32, format, &qh, ());
	frame.copy(&buffer);
	while !state.ready && !state.failed {
		queue.blocking_dispatch(&mut state)?;
	}
	if !state.ready {
		return Err("screencopy copy failed".into());
	}
	if mode.starts_with("damage-") {
		frame.destroy();
		let state = wait_damage(&mut queue, &buffer)?;
		if mode == "damage-lock" {
			if !state.failed || state.ready || state.damage.is_some() {
				return Err("locked damage request succeeded".into());
			}
		} else {
			if !state.ready || state.failed || state.damage != Some((0, 0, w, h)) {
				return Err("missing frame damage".into());
			}
			let changed = std::fs::read(&path)?;
			if mode == "damage-pointer" {
				if changed[..3] != [0x56, 0x34, 0x12] {
					return Err("old cursor still visible".into());
				}
			} else if changed
				.as_chunks::<4>()
				.0
				.iter()
				.any(|p| p[..3] != [0, 0, 0])
			{
				return Err("removed window still visible".into());
			}
		}
		std::fs::remove_file(path)?;
		eprintln!("DAMAGE_OK {mode}");
		return Ok(());
	}
	let bytes = std::fs::read(&path)?;
	let _ = std::fs::remove_file(&path);
	check_pixels(mode, w, h, stride, &bytes)
}

fn check_pixels(
	mode: &str,
	w: u32,
	h: u32,
	stride: u32,
	bytes: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
	if mode.starts_with("cursor") || mode.starts_with("plain") {
		let crop = mode.ends_with("-crop");
		let offset = if crop { 2 } else { 0 };
		if (w, h) != if crop { (100, 100) } else { (1280, 800) } {
			return Err("incorrect cursor capture size".into());
		}
		for (y, row) in bytes.chunks_exact(stride as usize).enumerate() {
			for (x, pixel) in row.as_chunks::<4>().0.iter().take(w as usize).enumerate() {
				let (x, y) = (x + offset, y);
				let cross = if mode.ends_with("-end") {
					x >= 1268 && y >= 788 && (x >= 1276 || y >= 796)
				} else {
					x < 10 && y < 10 && (x < 2 || y < 2)
				};
				let expected = if mode.starts_with("cursor") && cross {
					[0xef, 0xcd, 0x34]
				} else if x < 333 && y < 333 {
					[0x56, 0x34, 0x12]
				} else {
					[0; 3]
				};
				if pixel[..3] != expected {
					return Err(format!(
						"{mode} mismatch at {x},{y}: {pixel:?} expected {expected:?}"
					)
					.into());
				}
			}
		}
		eprintln!("SCREENCOPY_OK {mode} {w}x{h}");
		return Ok(());
	}
	// Check top-left pixel is XRGB8888 (BGRA little-endian) = #123456.
	if bytes.len() < 4 || bytes[0] != 0x56 || bytes[1] != 0x34 || bytes[2] != 0x12 {
		return Err(format!(
			"unexpected top-left pixel: {:?}",
			&bytes[..bytes.len().min(4)]
		)
		.into());
	}
	eprintln!("SCREENCOPY_OK {mode} {w}x{h}");
	Ok(())
}

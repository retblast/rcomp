//! Hardware cursor for the atomic KMS backend. Stage cursor buffers and plane
//! updates here while the KMS thread owns all atomic commits.
use super::{
	Card, Output,
	plane::{CursorPlaneUpdate, PlaneRect},
};
use crate::pointer_image::{Image, Pointer};
use crate::{Result, outputs::Scene};
use drm::{
	buffer::{Buffer, DrmFourcc},
	control::{Device, dumbbuffer::DumbBuffer, framebuffer},
};

pub(crate) const SIDE: usize = 64;
const ARROW: [&[u8]; 23] = [
	b"#",
	b"##",
	b"#.#",
	b"#..#",
	b"#...#",
	b"#....#",
	b"#.....#",
	b"#......#",
	b"#.......#",
	b"#........#",
	b"#.........#",
	b"#..........#",
	b"#...........#",
	b"#............#",
	b"#.............#",
	b"#........######",
	b"#.....#..#",
	b"#....##..#",
	b"#...#__#..#",
	b"#..#___#..#",
	b"#.#_____#..#",
	b"##______#..#",
	b"_________##",
];

// Coordinates are measured from pixel edges. Interpolate premultiplied BGRA
// at pixel centers so transparent edges keep their original coverage.
fn sample(x: f64, y: f64, pixel: impl Fn(usize, usize) -> [u8; 4]) -> [u8; 4] {
	let (x, y) = ((x - 0.5).max(0.), (y - 0.5).max(0.));
	let (i, j) = (x as usize, y as usize);
	let a = pixel(i, j);
	let b = pixel(i + 1, j);
	let c = pixel(i, j + 1);
	let d = pixel(i + 1, j + 1);
	let mix = |a: u8, b: u8| f64::from(a) + (f64::from(b) - f64::from(a)) * x.fract();
	std::array::from_fn(|k| {
		let top = mix(a[k], b[k]);
		(top + (mix(c[k], d[k]) - top) * y.fract()).round() as u8
	})
}

fn draw(data: &mut [u8], pitch: usize, size: usize) {
	data.fill(0);
	let coord = |n: usize| (n as f64 + 0.5) * 24. / size as f64;
	for y in 0..size {
		for x in 0..size {
			let pixel = sample(coord(x), coord(y), |x, y| {
				match ARROW.get(y).and_then(|row| row.get(x)) {
					Some(b'#') => 0xff202020u32.to_ne_bytes(),
					Some(b'.') => [255; 4],
					_ => [0; 4],
				}
			});
			let offset = y * pitch + x * 4;
			data[offset..offset + 4].copy_from_slice(&pixel);
		}
	}
}

const MAX_CURSOR_SLOTS: usize = 4;

struct CursorBuffer {
	buffer: DumbBuffer,
	fb: framebuffer::Handle,
	/// Sequence of the commit using this buffer, if still in flight or pending.
	in_use_seq: Option<u64>,
	/// True if this buffer is the most recently committed on-screen cursor FB.
	on_screen: bool,
}

#[derive(Default)]
pub(super) struct Cursor {
	slots: Vec<CursorBuffer>,
	active_slot: Option<usize>,
	image: Option<Image>,
	position: Option<(i32, i32)>,
	initialized: bool,
	failed: bool,
	forced: bool,
	next_seq: u64,
	pending_seq: Option<u64>,
	pub(super) dirty: bool,
	pub(super) overlay: Option<crate::scanout::Overlay>,
}

impl Cursor {
	pub fn new() -> Self {
		Self {
			forced: std::env::var_os("RCOMP_SOFTWARE_CURSOR").is_some_and(|v| v == "1"),
			..Self::default()
		}
	}
	pub(super) fn capture(&self, scale: f64) -> Option<crate::scanout::Overlay> {
		if self.failed || self.forced || !self.initialized {
			return None;
		}
		let (x, y) = self.position?;
		let hotspot = effective_hotspot(self.image.as_ref(), scale);
		Some(crate::scanout::Overlay {
			frame: (
				SIDE as u32,
				SIDE as u32,
				render_pixels(self.image.as_ref(), scale),
			),
			origin: (x.saturating_sub(hotspot.0), y.saturating_sub(hotspot.1)),
		})
	}
	pub fn invalidate(&mut self) {
		self.initialized = false;
		self.failed = false;
		self.pending_seq = None;
	}
	pub fn disable(&mut self, card: &Card) -> Result<()> {
		self.pending_seq = None;
		self.active_slot = None;
		for slot in self.slots.drain(..) {
			card.destroy_framebuffer(slot.fb)?;
			card.destroy_dumb_buffer(slot.buffer)?;
		}
		Ok(())
	}
	pub fn mark_committed(&mut self, cursor_seq: u64) -> bool {
		if self.pending_seq != Some(cursor_seq) {
			return false;
		}
		self.pending_seq = None;
		if let Some(committed_idx) = self
			.slots
			.iter()
			.position(|slot| slot.in_use_seq == Some(cursor_seq))
		{
			for (idx, slot) in self.slots.iter_mut().enumerate() {
				slot.on_screen = idx == committed_idx;
				if slot.in_use_seq.is_some() {
					slot.in_use_seq = None;
				}
			}
			self.active_slot = Some(committed_idx);
		}
		!self.failed && !self.forced
	}
	pub fn mark_failed(&mut self, _card: &Card, output_name: &str, cursor_seq: u64, error: &str) {
		if self.pending_seq != Some(cursor_seq) {
			return;
		}
		eprintln!("{output_name} hardware cursor unavailable: {error}");
		self.failed = true;
		self.pending_seq = None;
		self.initialized = false;
		if self.position.is_some() {
			self.dirty = true;
		}
	}
	pub fn stage(
		&mut self,
		card: &Card,
		output: &Output,
		has_hw_plane: bool,
		scene: &Scene,
		pointer: &Pointer,
		stats: bool,
	) -> Option<(u64, CursorPlaneUpdate)> {
		let scale = output.scale.factor();
		let image = pointer.image.as_ref();
		let pos = pointer.position.and_then(|(x, y)| {
			let x = x - f64::from(scene.output.current_location().x);
			if !(0.0..f64::from(scene.size.0)).contains(&x) {
				return None;
			}
			let (w, h) = output.mode.size();
			Some((
				(x * scale)
					.round()
					.clamp(0., f64::from(w.saturating_sub(1))) as i32,
				(y * scale)
					.round()
					.clamp(0., f64::from(h.saturating_sub(1))) as i32,
			))
		});
		if self.initialized
			&& self.position == pos
			&& (pos.is_none() || self.image.as_ref() == image)
		{
			return None;
		}
		let changed = self.image.as_ref() != image;
		let hotspot = image.map_or((0, 0), |i| {
			(
				(i.hotspot.0 * scale).round() as i32,
				(i.hotspot.1 * scale).round() as i32,
			)
		});
		if !has_hw_plane && !self.failed && !self.forced {
			eprintln!(
				"{} hardware cursor unavailable: no hardware cursor plane available",
				output.name
			);
			self.failed = true;
			self.initialized = false;
		}
		let mut staged = None;
		let mut retry_needed = false;
		if !self.failed && !self.forced {
			match self.prepare_plane_update(card, output, pos, image, hotspot) {
				Ok(Some((slot_idx, update))) => {
					self.next_seq = self.next_seq.wrapping_add(1);
					if self.next_seq == 0 {
						self.next_seq = 1;
					}
					let seq = self.next_seq;
					self.pending_seq = Some(seq);
					self.slots[slot_idx].in_use_seq = Some(seq);
					staged = Some((seq, update));
				}
				Ok(None) => {
					if pos.is_some() && (self.active_slot.is_none() || changed) {
						retry_needed = true;
					}
				}
				Err(err) => {
					eprintln!("{} hardware cursor unavailable: {err}", output.name);
					self.failed = true;
					self.initialized = false;
				}
			}
		}
		if self.failed || self.forced {
			if let Some((x, y)) = pos {
				let layer = self.overlay.get_or_insert_with(|| crate::scanout::Overlay {
					frame: (SIDE as u32, SIDE as u32, vec![]),
					origin: (0, 0),
				});
				if layer.frame.2.is_empty() || self.image.as_ref() != image {
					layer.frame.2.resize(SIDE * SIDE * 4, 0);
					if let Some(image) = image {
						draw_client(&mut layer.frame.2, SIDE * 4, image, scale);
					} else {
						draw(
							&mut layer.frame.2,
							SIDE * 4,
							(24. * scale).round().clamp(1., SIDE as f64) as usize,
						);
					}
					self.image = image.cloned();
				}
				layer.origin = (x.saturating_sub(hotspot.0), y.saturating_sub(hotspot.1));
				self.dirty = true;
			} else if self.overlay.take().is_some() {
				self.dirty = true;
			}
		} else if self.overlay.take().is_some() {
			self.dirty = true;
		}
		if stats
			&& image.is_some()
			&& pos.is_some()
			&& (!self.initialized || self.position.is_none() || changed)
		{
			eprintln!("client cursor {} hotspot={hotspot:?}", output.name);
		}
		if stats && (!self.initialized || self.position.is_some() != pos.is_some()) {
			eprintln!("cursor {} visible={}", output.name, pos.is_some());
		}
		if !retry_needed {
			self.position = pos;
		}
		self.initialized = !retry_needed;
		staged
	}
	fn prepare_plane_update(
		&mut self,
		card: &Card,
		output: &Output,
		pos: Option<(i32, i32)>,
		image: Option<&Image>,
		hotspot: (i32, i32),
	) -> Result<Option<(usize, CursorPlaneUpdate)>> {
		let side = SIDE as u32;
		let Some(pos) = pos else {
			if let Some(slot_idx) = self.active_slot
				&& self.position.is_some()
			{
				let fb = self.slots[slot_idx].fb;
				// Park the cursor plane off-screen to avoid plane-toggle flicker.
				let rect = PlaneRect::from_pixels(
					fb,
					(0, 0, side, side),
					(-(SIDE as i32), -(SIDE as i32), side, side),
				);
				return Ok(Some((
					slot_idx,
					CursorPlaneUpdate {
						rect: Some(rect),
						hotspot: (0, 0),
					},
				)));
			}
			return Ok(None);
		};
		let scale = output.scale.factor();
		let changed = self.active_slot.is_none() || self.image.as_ref() != image;
		let slot_idx = if changed {
			let free = self
				.slots
				.iter()
				.position(|slot| !slot.on_screen && slot.in_use_seq.is_none());
			let idx = match free {
				Some(idx) => idx,
				None if self.slots.len() < MAX_CURSOR_SLOTS => {
					let buffer = card.create_dumb_buffer((side, side), DrmFourcc::Argb8888, 32)?;
					let fb = match card.add_framebuffer(&buffer, 32, 32) {
						Ok(fb) => fb,
						Err(err) => {
							if let Err(destroy_err) = card.destroy_dumb_buffer(buffer) {
								eprintln!(
									"{} failed to destroy cursor dumb buffer: {destroy_err}",
									output.name
								);
							}
							return Err(err.into());
						}
					};
					let idx = self.slots.len();
					self.slots.push(CursorBuffer {
						buffer,
						fb,
						in_use_seq: None,
						on_screen: false,
					});
					idx
				}
				None => return Ok(None),
			};
			let pitch = self.slots[idx].buffer.pitch() as usize;
			{
				let mut mapping = card.map_dumb_buffer(&mut self.slots[idx].buffer)?;
				if let Some(image) = image {
					draw_client(mapping.as_mut(), pitch, image, scale);
				} else {
					draw(
						mapping.as_mut(),
						pitch,
						(24. * scale).round().clamp(1., SIDE as f64) as usize,
					);
				}
			}
			self.active_slot = Some(idx);
			self.image = image.cloned();
			idx
		} else {
			self.active_slot.ok_or("missing cursor buffer")?
		};
		let fb = self.slots[slot_idx].fb;
		let rect = PlaneRect::from_pixels(
			fb,
			(0, 0, side, side),
			(
				pos.0.saturating_sub(hotspot.0),
				pos.1.saturating_sub(hotspot.1),
				side,
				side,
			),
		);
		Ok(Some((
			slot_idx,
			CursorPlaneUpdate {
				rect: Some(rect),
				hotspot,
			},
		)))
	}
}

#[test]
fn test_cursor_fractional_arrow_and_padding() {
	let mut data = vec![1; SIDE * 260];
	draw(&mut data, 260, 40);
	assert_eq!(&data[..4], &0xff202020u32.to_ne_bytes());
	assert_eq!(&data[7 * 260 + 12..7 * 260 + 16], &[255; 4]);
	assert!((1..255).contains(&data[7]));
	assert!(
		data.as_chunks::<260>()
			.0
			.iter()
			.all(|row| row[104..].iter().all(|b| *b == 0))
	);
	assert!(data[39 * 260..].iter().all(|b| *b == 0));
}

pub(crate) fn physical_size(image: Option<&Image>, scale: f64) -> (i32, i32) {
	if let Some(image) = image {
		let physical = |logical: f64| (logical * scale).round().max(1.);
		(
			(physical(image.destination.w) as usize).min(SIDE) as i32,
			(physical(image.destination.h) as usize).min(SIDE) as i32,
		)
	} else {
		let size = (24. * scale).round().clamp(1., SIDE as f64) as i32;
		(size, size)
	}
}

pub(crate) fn effective_hotspot(image: Option<&Image>, scale: f64) -> (i32, i32) {
	image.map_or((0, 0), |image| {
		let offset = |n: f64| (n * scale).round() as i32;
		(offset(image.hotspot.0), offset(image.hotspot.1))
	})
}

pub(crate) fn render_pixels(image: Option<&Image>, scale: f64) -> Vec<u8> {
	let mut pixels = vec![0; SIDE * SIDE * 4];
	if let Some(image) = image {
		draw_client(&mut pixels, SIDE * 4, image, scale);
	} else {
		draw(
			&mut pixels,
			SIDE * 4,
			(24. * scale).round().clamp(1., SIDE as f64) as usize,
		);
	}
	pixels
}

pub(crate) fn draw_client(data: &mut [u8], pitch: usize, image: &Image, scale: f64) {
	data.fill(0);
	let src = &image.bitmap;
	let physical = |logical: f64| (logical * scale).round().max(1.);
	let width = physical(image.destination.w);
	let height = physical(image.destination.h);
	let area = smithay::utils::Size::<f64, smithay::utils::Buffer>::from((
		src.width as f64,
		src.height as f64,
	))
	.to_logical(f64::from(image.scale), image.transform);
	// Clamp both filter taps to the transformed viewport, including atlas crops.
	let buffer = |point: smithay::utils::Point<f64, smithay::utils::Logical>| {
		point.to_buffer(f64::from(image.scale), image.transform, &area)
	};
	let a = buffer(image.source.loc);
	let b = buffer(image.source.loc + image.source.size.to_point());
	let bounds = |a: f64, b: f64, limit: usize| {
		let first = (a.min(b) as usize).min(limit - 1);
		let end = (a.max(b).ceil() as usize).clamp(first + 1, limit);
		(first, end - 1)
	};
	let (left, right) = bounds(a.x, b.x, src.width);
	let (top, bottom) = bounds(a.y, b.y, src.height);
	let pixels = src.pixels.as_chunks::<4>().0;
	let pixel =
		|x: usize, y: usize| pixels[y.clamp(top, bottom) * src.width + x.clamp(left, right)];
	// Sample the full destination before clipping it to the KMS plane.
	let step_x = image.source.size.w / width;
	let step_y = image.source.size.h / height;
	for y in 0..(height as usize).min(SIDE) {
		let sy = image.source.loc.y + (y as f64 + 0.5) * step_y;
		for x in 0..(width as usize).min(SIDE) {
			let sx = image.source.loc.x + (x as f64 + 0.5) * step_x;
			let point = buffer((sx, sy).into());
			let dst = y * pitch + x * 4;
			data[dst..dst + 4].copy_from_slice(&sample(point.x, point.y, pixel));
		}
	}
}

#[test]
fn test_cursor_client_scale_alpha_and_stride() {
	let image = Image {
		bitmap: std::rc::Rc::new(crate::pointer_image::Bitmap {
			width: 4,
			height: 2,
			pixels: [0x80304050u32, 0, 0, 0xff010203]
				.repeat(2)
				.into_iter()
				.flat_map(u32::to_ne_bytes)
				.collect(),
		}),
		scale: 2,
		transform: smithay::utils::Transform::Normal,
		source: smithay::utils::Rectangle::from_size((2., 1.).into()),
		destination: (2., 1.).into(),
		hotspot: (1., 0.),
	};
	let mut data = vec![255; 260 * SIDE];
	draw_client(&mut data, 260, &image, 2.);
	assert_eq!(&data[260..264], &0x80304050u32.to_ne_bytes());
	assert_eq!(&data[272..276], &0xff010203u32.to_ne_bytes());
	assert!(data[276..].iter().all(|v| *v == 0));
	draw_client(&mut data, 260, &image, 1.);
	assert_eq!(&data[..4], &0x40182028u32.to_ne_bytes());
	assert_eq!(&data[4..8], &0x80010102u32.to_ne_bytes());
	assert!(data[8..].iter().all(|v| *v == 0));
	draw_client(&mut data, 260, &image, 1.5);
	assert_eq!(&data[..4], &0x6b283543u32.to_ne_bytes());
	assert_eq!(&data[4..8], &[0; 4]);
}

#[test]
fn test_cursor_rotated_viewport_crop_and_plane_clip() {
	use smithay::utils::{Rectangle, Transform};
	let mut image = Image {
		bitmap: std::rc::Rc::new(crate::pointer_image::Bitmap {
			width: 3,
			height: 2,
			pixels: (1u8..=6).flat_map(|p| [p; 4]).collect(),
		}),
		scale: 1,
		transform: Transform::_90,
		source: Rectangle::new((0., 1.).into(), (2., 2.).into()),
		destination: (2., 2.).into(),
		hotspot: (0., 0.),
	};
	let mut data = vec![0; SIDE * SIDE * 4];
	draw_client(&mut data, SIDE * 4, &image, 1.);
	assert_eq!(
		[data[0], data[4], data[SIDE * 4], data[SIDE * 4 + 4]],
		[2, 5, 1, 4]
	);
	image.destination = (128., 2.).into();
	draw_client(&mut data, SIDE * 4, &image, 1.);
	// The last visible pixel is just short of halfway between 2 and 5.
	assert_eq!(data[(SIDE - 1) * 4], 3);
}

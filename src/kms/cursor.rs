//! Hardware cursor for the legacy KMS backend. Keep moves off the primary plane.
use super::{Card, Output};
use crate::pointer_image::{Image, Pointer};
use crate::{Result, outputs::Scene};
use drm::{
	buffer::{Buffer, DrmFourcc},
	control::{Device, crtc, dumbbuffer::DumbBuffer},
};

const SIDE: usize = 64;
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

fn draw(data: &mut [u8], pitch: usize, size: usize) {
	data.fill(0);
	for y in 0..size {
		let Some(row) = ARROW.get(y * 24 / size) else {
			break;
		};
		for x in 0..size {
			let pixel: u32 = match row.get(x * 24 / size) {
				Some(b'#') => 0xff202020,
				Some(b'.') => 0xffffffff,
				_ => continue,
			};
			let offset = y * pitch + x * 4;
			data[offset..offset + 4].copy_from_slice(&pixel.to_ne_bytes());
		}
	}
}

#[derive(Default)]
pub(super) struct Cursor {
	buffer: Option<DumbBuffer>,
	spare: Option<DumbBuffer>,
	image: Option<Image>,
	position: Option<(i32, i32)>,
	initialized: bool,
	failed: bool,
	forced: bool,
	pub(super) dirty: bool,
	pub(super) overlay: Option<crate::scanout::Overlay>,
}

// The rest of this backend uses legacy modesets and page flips. Mixing atomic
// plane ownership with those ioctls is not supported by all drivers.
#[expect(
	deprecated,
	reason = "Use the cursor ioctls paired with legacy KMS modesetting"
)]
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
		let mut pixels = vec![0; SIDE * SIDE * 4];
		let origin = if let Some(image) = &self.image {
			draw_client(&mut pixels, SIDE * 4, image, scale);
			let offset = |n: i32| (f64::from(n) * scale).round() as i32;
			(
				x.saturating_sub(offset(image.hotspot.0)),
				y.saturating_sub(offset(image.hotspot.1)),
			)
		} else {
			draw(
				&mut pixels,
				SIDE * 4,
				(24. * scale).round().clamp(1., SIDE as f64) as usize,
			);
			(x, y)
		};
		Some(crate::scanout::Overlay {
			frame: (SIDE as u32, SIDE as u32, pixels),
			origin,
		})
	}
	pub fn invalidate(&mut self) {
		self.initialized = false;
		self.failed = false;
	}
	pub fn disable(&mut self, card: &Card, crtc: crtc::Handle) -> Result<()> {
		if let Some(spare) = self.spare.take() {
			card.destroy_dumb_buffer(spare)?;
		}
		if let Some(buffer) = self.buffer.take() {
			let _ = card.set_cursor::<DumbBuffer>(crtc, None);
			card.destroy_dumb_buffer(buffer)?;
		}
		Ok(())
	}
	pub fn update(
		&mut self,
		card: &Card,
		output: &Output,
		scene: &Scene,
		pointer: &Pointer,
		stats: bool,
	) -> bool {
		let scale = output.scale.factor();
		let image = pointer.image.as_ref();
		let pos = pointer.position.and_then(|(x, y)| {
			let x = x - f64::from(scene.output.current_location().x);
			if !(0.0..f64::from(scene.size.0)).contains(&x) {
				return None;
			}
			let (w, h) = output.mode.size();
			Some((
				(x * scale).round().clamp(0., f64::from(w - 1)) as i32,
				(y * scale).round().clamp(0., f64::from(h - 1)) as i32,
			))
		});
		if self.initialized
			&& self.position == pos
			&& (pos.is_none() || self.image.as_ref() == image)
		{
			return false;
		}
		let changed = self.image.as_ref() != image;
		let hotspot = image.map_or((0, 0), |i| {
			(
				(f64::from(i.hotspot.0) * scale).round() as i32,
				(f64::from(i.hotspot.1) * scale).round() as i32,
			)
		});
		if !self.failed
			&& !self.forced
			&& let Err(err) = self.apply(card, output, pos, image, hotspot)
		{
			eprintln!("{} hardware cursor unavailable: {err}", output.name);
			self.failed = true;
			let _ = self.disable(card, output.crtc);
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
		self.position = pos;
		self.initialized = true;
		// A software cursor becomes visible only on its next page flip.
		!self.failed && !self.forced
	}
	fn apply(
		&mut self,
		card: &Card,
		output: &Output,
		pos: Option<(i32, i32)>,
		image: Option<&Image>,
		hotspot: (i32, i32),
	) -> Result<()> {
		let Some(pos) = pos else {
			card.set_cursor::<DumbBuffer>(output.crtc, None)?;
			return Ok(());
		};
		let scale = output.scale.factor();
		let changed = self.buffer.is_none() || self.image.as_ref() != image;
		if changed {
			if self.spare.is_none() {
				self.spare = Some(card.create_dumb_buffer(
					(SIDE as u32, SIDE as u32),
					DrmFourcc::Argb8888,
					32,
				)?);
			}
			let buffer = self.spare.as_mut().ok_or("missing cursor buffer")?;
			let pitch = buffer.pitch() as usize;
			{
				let mut mapping = card.map_dumb_buffer(buffer)?;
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
			std::mem::swap(&mut self.spare, &mut self.buffer);
			self.image = image.cloned();
		}
		if changed || !self.initialized || self.position.is_none() {
			card.set_cursor(output.crtc, self.buffer.as_ref())?;
		}
		let pos = (
			pos.0.saturating_sub(hotspot.0),
			pos.1.saturating_sub(hotspot.1),
		);
		card.move_cursor(output.crtc, pos)?;
		Ok(())
	}
}

#[test]
fn test_cursor_fractional_arrow_and_padding() {
	let mut data = vec![1; SIDE * 260];
	draw(&mut data, 260, 40);
	assert_eq!(&data[..4], &0xff202020u32.to_ne_bytes());
	assert_eq!(&data[5 * 260 + 8..5 * 260 + 12], &[255; 4]);
	assert!(
		data.as_chunks::<260>()
			.0
			.iter()
			.all(|row| row[100..].iter().all(|b| *b == 0))
	);
	assert!(data[39 * 260..].iter().all(|b| *b == 0));
}

fn draw_client(data: &mut [u8], pitch: usize, image: &Image, scale: f64) {
	data.fill(0);
	let src = &image.bitmap;
	let physical = |logical: i32| (f64::from(logical) * scale).round().max(1.);
	let width = physical(image.destination.w);
	let height = physical(image.destination.h);
	let area = smithay::utils::Size::<f64, smithay::utils::Buffer>::from((
		src.width as f64,
		src.height as f64,
	))
	.to_logical(f64::from(image.scale), image.transform);
	// Sample the full destination before clipping it to the KMS plane.
	let step_x = image.source.size.w / width;
	let step_y = image.source.size.h / height;
	for y in 0..(height as usize).min(SIDE) {
		let sy = image.source.loc.y + (y as f64 + 0.5) * step_y;
		for x in 0..(width as usize).min(SIDE) {
			let sx = image.source.loc.x + (x as f64 + 0.5) * step_x;
			let point = smithay::utils::Point::from((sx, sy)).to_buffer(
				f64::from(image.scale),
				image.transform,
				&area,
			);
			let row = (point.y as usize).min(src.height - 1);
			let column = (point.x as usize).min(src.width - 1);
			let start = (row * src.width + column) * 4;
			let dst = y * pitch + x * 4;
			data[dst..dst + 4].copy_from_slice(&src.pixels[start..start + 4]);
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
		destination: (2, 1).into(),
		hotspot: (1, 0),
	};
	let mut data = vec![255; 260 * SIDE];
	draw_client(&mut data, 260, &image, 2.);
	assert_eq!(&data[260..264], &0x80304050u32.to_ne_bytes());
	assert_eq!(&data[272..276], &0xff010203u32.to_ne_bytes());
	assert!(data[276..].iter().all(|v| *v == 0));
	draw_client(&mut data, 260, &image, 1.);
	assert_eq!(&data[4..8], &0xff010203u32.to_ne_bytes());
	assert!(data[8..].iter().all(|v| *v == 0));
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
		destination: (2, 2).into(),
		hotspot: (0, 0),
	};
	let mut data = vec![0; SIDE * SIDE * 4];
	draw_client(&mut data, SIDE * 4, &image, 1.);
	assert_eq!(
		[data[0], data[4], data[SIDE * 4], data[SIDE * 4 + 4]],
		[2, 5, 1, 4]
	);
	image.destination = (128, 2).into();
	draw_client(&mut data, SIDE * 4, &image, 1.);
	assert_eq!(data[(SIDE - 1) * 4], 2);
}

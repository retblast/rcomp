//! Hardware cursor for the legacy KMS backend. Keep moves off the primary plane.
use super::{Card, Output};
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
	position: Option<(i32, i32)>,
	initialized: bool,
	failed: bool,
}

// The rest of this backend uses legacy modesets and page flips. Mixing atomic
// plane ownership with those ioctls is not supported by all drivers.
#[expect(
	deprecated,
	reason = "Use the cursor ioctls paired with legacy KMS modesetting"
)]
impl Cursor {
	pub fn invalidate(&mut self) {
		self.initialized = false;
		self.failed = false;
	}
	pub fn disable(&mut self, card: &Card, crtc: crtc::Handle) -> Result<()> {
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
		pointer: Option<(f64, f64)>,
		stats: bool,
	) {
		if self.failed {
			return;
		}
		let scale = output.scale.factor();
		let pos = pointer.and_then(|(x, y)| {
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
		if self.initialized && self.position == pos {
			return;
		}
		if let Err(err) = self.apply(card, output, pos) {
			eprintln!("{} hardware cursor unavailable: {err}", output.name);
			self.failed = true;
			let _ = self.disable(card, output.crtc);
			return;
		}
		if stats && (!self.initialized || self.position.is_some() != pos.is_some()) {
			eprintln!("cursor {} visible={}", output.name, pos.is_some());
		}
		self.position = pos;
		self.initialized = true;
	}
	fn apply(&mut self, card: &Card, output: &Output, pos: Option<(i32, i32)>) -> Result<()> {
		let Some(pos) = pos else {
			card.set_cursor::<DumbBuffer>(output.crtc, None)?;
			return Ok(());
		};
		if self.buffer.is_none() {
			let buffer =
				card.create_dumb_buffer((SIDE as u32, SIDE as u32), DrmFourcc::Argb8888, 32)?;
			let pitch = buffer.pitch() as usize;
			let buffer = self.buffer.insert(buffer);
			let mut mapping = card.map_dumb_buffer(buffer)?;
			draw(
				mapping.as_mut(),
				pitch,
				(24. * output.scale.factor()).round().clamp(1., SIDE as f64) as usize,
			);
		}
		if !self.initialized || self.position.is_none() {
			card.set_cursor(output.crtc, self.buffer.as_ref())?;
		}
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

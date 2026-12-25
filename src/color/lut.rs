//! Calibration LUT primitives: 1D shaper and 3D LUT with trilinear lookup.

/// Monotonic 1D shaper curve applied per RGB channel before a 3D LUT.
#[derive(Clone, Debug, PartialEq)]
pub struct Shaper1D {
	pub table: Vec<[f32; 3]>,
}

impl Shaper1D {
	pub fn identity(size: usize) -> Self {
		let size = size.max(2);
		let denom = (size - 1) as f32;
		let table = (0..size)
			.map(|i| {
				let v = i as f32 / denom;
				[v, v, v]
			})
			.collect();
		Self { table }
	}

	#[cfg(test)]
	pub fn sample(&self, rgb: [f32; 3]) -> [f32; 3] {
		if self.table.len() < 2 {
			return rgb;
		}
		let max_idx = (self.table.len() - 1) as f32;
		let mut out = [0.0; 3];
		for ch in 0..3 {
			let pos = rgb[ch].clamp(0.0, 1.0) * max_idx;
			let lo = pos.floor() as usize;
			let hi = (lo + 1).min(self.table.len() - 1);
			let frac = pos - lo as f32;
			out[ch] = self.table[lo][ch] + (self.table[hi][ch] - self.table[lo][ch]) * frac;
		}
		out
	}
}

/// Regular cubic 3D LUT with trilinear interpolation.
#[derive(Clone, Debug, PartialEq)]
pub struct Lut3D {
	pub size: usize,
	/// Packed in R-fastest order (`index = r + g * size + b * size * size`).
	pub table: Vec<[f32; 3]>,
}

impl Lut3D {
	pub fn identity(size: usize) -> Self {
		let size = size.max(2);
		let denom = (size - 1) as f32;
		let mut table = Vec::with_capacity(size * size * size);
		for b in 0..size {
			for g in 0..size {
				for r in 0..size {
					table.push([r as f32 / denom, g as f32 / denom, b as f32 / denom]);
				}
			}
		}
		Self { size, table }
	}

	#[cfg(test)]
	pub fn is_valid(&self) -> bool {
		self.size >= 2 && self.table.len() == self.size * self.size * self.size
	}

	#[cfg(test)]
	fn at(&self, r: usize, g: usize, b: usize) -> [f32; 3] {
		let idx = r + g * self.size + b * self.size * self.size;
		self.table[idx]
	}

	#[cfg(test)]
	pub fn sample(&self, rgb: [f32; 3]) -> [f32; 3] {
		if !self.is_valid() {
			return rgb;
		}
		let max_idx = (self.size - 1) as f32;
		let rf = rgb[0].clamp(0.0, 1.0) * max_idx;
		let gf = rgb[1].clamp(0.0, 1.0) * max_idx;
		let bf = rgb[2].clamp(0.0, 1.0) * max_idx;

		let r0 = rf.floor() as usize;
		let g0 = gf.floor() as usize;
		let b0 = bf.floor() as usize;
		let r1 = (r0 + 1).min(self.size - 1);
		let g1 = (g0 + 1).min(self.size - 1);
		let b1 = (b0 + 1).min(self.size - 1);

		let dr = rf - r0 as f32;
		let dg = gf - g0 as f32;
		let db = bf - b0 as f32;

		let lerp = |a: [f32; 3], b: [f32; 3], t: f32| {
			[
				a[0] + (b[0] - a[0]) * t,
				a[1] + (b[1] - a[1]) * t,
				a[2] + (b[2] - a[2]) * t,
			]
		};
		let c00 = lerp(self.at(r0, g0, b0), self.at(r1, g0, b0), dr);
		let c10 = lerp(self.at(r0, g1, b0), self.at(r1, g1, b0), dr);
		let c01 = lerp(self.at(r0, g0, b1), self.at(r1, g0, b1), dr);
		let c11 = lerp(self.at(r0, g1, b1), self.at(r1, g1, b1), dr);
		let c0 = lerp(c00, c10, dg);
		let c1 = lerp(c01, c11, dg);
		lerp(c0, c1, db)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_lut_identity_round_trip() {
		let shaper = Shaper1D::identity(17);
		let lut = Lut3D::identity(9);
		assert!(lut.is_valid());
		let sample = [0.23, 0.57, 0.89];
		let shaped = shaper.sample(sample);
		let mapped = lut.sample(shaped);
		for i in 0..3 {
			assert!((mapped[i] - sample[i]).abs() < 1e-4);
		}
	}
}

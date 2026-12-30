// GPU tone sampler: 4x4 bilinear tap grid over a uv rectangle of the
// coarsest Kawase mip. One 1x2 column per region slot: row 0 carries luma
// stats, row 1 carries Cartesian chroma.

struct ToneParams {
	uv_rect: vec4<f32>,
}

@group(0)
@binding(0)
var src: texture_2d<f32>;

@group(0)
@binding(1)
var samp: sampler;

@group(0)
@binding(2)
var<uniform> params: ToneParams;

@vertex
fn vertex(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
	let x = f32((idx << 1u) & 2u) * 2.0 - 1.0;
	let y = f32(idx & 2u) * 2.0 - 1.0;
	return vec4<f32>(x, y, 0.0, 1.0);
}

@fragment
fn sample_tone(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
	let u0 = params.uv_rect[0];
	let v0 = params.uv_rect[1];
	let u1 = params.uv_rect[2];
	let v1 = params.uv_rect[3];

	var sum_luma = 0.0;
	var min_luma = 1.0;
	var max_luma = 0.0;
	var sum_cx = 0.0;
	var sum_cy = 0.0;

	var i = 0u;
	while (i < 4u) {
		var j = 0u;
		while (j < 4u) {
			let u = u0 + (u1 - u0) * (f32(i) + 0.5) / 4.0;
			let v = v0 + (v1 - v0) * (f32(j) + 0.5) / 4.0;
			let rgb = textureSampleLevel(src, samp, vec2<f32>(u, v), 0.0).rgb;
			let clamped = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
			let luma = dot(clamped, vec3<f32>(0.2126, 0.7152, 0.0722));
			sum_luma = sum_luma + luma;
			min_luma = min(min_luma, luma);
			max_luma = max(max_luma, luma);
			let cx = clamped.r - 0.5 * clamped.g - 0.5 * clamped.b;
			let cy = 0.8660254 * (clamped.g - clamped.b);
			sum_cx = sum_cx + cx;
			sum_cy = sum_cy + cy;
			j = j + 1u;
		}
		i = i + 1u;
	}

	let mean_luma = sum_luma / 16.0;
	let mean_cx = sum_cx / 16.0;
	let mean_cy = sum_cy / 16.0;

	if (pos.y < 1.0) {
		return vec4<f32>(mean_luma, min_luma, max_luma, 1.0);
	}
	return vec4<f32>(0.5 + 0.5 * mean_cx, 0.5 + 0.5 * mean_cy, 0.0, 1.0);
}

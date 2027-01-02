// GPU element ink hint sampler: 4x4 bilinear tap grid over a uv rectangle
// of the composited output texture. One 1x2 column per element slot:
// row 0 carries darkest sRGB (by Rec.709 luma), row 1 carries lightest sRGB.

struct InkHintParams {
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
var<uniform> params: InkHintParams;

@vertex
fn vertex(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
	let x = f32((idx << 1u) & 2u) * 2.0 - 1.0;
	let y = f32(idx & 2u) * 2.0 - 1.0;
	return vec4<f32>(x, y, 0.0, 1.0);
}

@fragment
fn sample_ink_hint(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
	let u0 = params.uv_rect[0];
	let v0 = params.uv_rect[1];
	let u1 = params.uv_rect[2];
	let v1 = params.uv_rect[3];

	var min_luma = 2.0;
	var max_luma = -1.0;
	var darkest = vec3<f32>(0.0);
	var lightest = vec3<f32>(0.0);

	var i = 0u;
	while (i < 4u) {
		var j = 0u;
		while (j < 4u) {
			let u = u0 + (u1 - u0) * (f32(i) + 0.5) / 4.0;
			let v = v0 + (v1 - v0) * (f32(j) + 0.5) / 4.0;
			let rgb = clamp(
				textureSampleLevel(src, samp, vec2<f32>(u, v), 0.0).rgb,
				vec3<f32>(0.0),
				vec3<f32>(1.0),
			);
			let luma = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
			if (luma < min_luma) {
				min_luma = luma;
				darkest = rgb;
			}
			if (luma > max_luma) {
				max_luma = luma;
				lightest = rgb;
			}
			j = j + 1u;
		}
		i = i + 1u;
	}

	if (pos.y < 1.0) {
		return vec4<f32>(darkest, 1.0);
	}
	return vec4<f32>(lightest, 1.0);
}

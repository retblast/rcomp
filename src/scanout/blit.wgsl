@group(0) @binding(0) var image: texture_2d<f32>;
@group(0) @binding(1) var linear_filter: sampler;
@group(0) @binding(2) var<uniform> source: vec4f;

@vertex
fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
	let p = array(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3));
	return vec4f(p[i], 0, 1);
}

@fragment
fn fragment(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
	let uv = (source.xy + pixel.xy * source.zw) / vec2f(textureDimensions(image));
	return textureSample(image, linear_filter, uv);
}

@fragment
fn clear_tile() -> @location(0) vec4f {
	return vec4f(0, 0, 0, 1);
}

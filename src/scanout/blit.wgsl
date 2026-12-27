@group(0) @binding(0) var image: texture_2d<f32>;
@group(0) @binding(1) var linear_filter: sampler;
struct Source {
	rect: vec4f,
	// left, top, right, bottom in output pixel coordinates.
	frame: vec4f,
	// opaque, corner_radius_px, reserved, reserved.
	params: vec4f,
}
@group(0) @binding(2) var<uniform> source: Source;

@vertex
fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
	let p = array(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3));
	return vec4f(p[i], 0, 1);
}

fn rounded_box_sdf(p: vec2f, half_size: vec2f, radius: f32) -> f32 {
	let q = abs(p) - half_size + vec2f(radius);
	return length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - radius;
}

@fragment
fn fragment(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
	let uv = (source.rect.xy + pixel.xy * source.rect.zw) / vec2f(textureDimensions(image));
	let color = textureSample(image, linear_filter, uv);
	let out_color = vec4f(color.rgb, max(color.a, source.params.x));
	if source.params.y <= 0.0 {
		return out_color;
	}
	let center = (source.frame.xy + source.frame.zw) * 0.5;
	let half_size = max((source.frame.zw - source.frame.xy) * 0.5, vec2f(1.0));
	let radius = min(source.params.y, min(half_size.x, half_size.y));
	let dist = rounded_box_sdf(pixel.xy - center, half_size, radius);
	if dist >= 0.5 {
		discard;
	}
	let cov = clamp(0.5 - dist, 0.0, 1.0);
	return out_color * cov;
}

@fragment
fn clear_tile() -> @location(0) vec4f {
	return vec4f(0, 0, 0, 1);
}

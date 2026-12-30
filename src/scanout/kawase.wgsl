@group(0) @binding(0) var image: texture_2d<f32>;
@group(0) @binding(1) var linear_filter: sampler;

struct OpticsUniform {
    // left, top, right, bottom in output pixel coordinates.
    rect: vec4f,
    // refraction_px, chromatic_fringe, corner_radius_px, absorption (0..1).
    optics: vec4f,
    // cursor_light_x, cursor_light_y, active (1.0 or 0.0), rim_opacity (0 = default 0.14).
    light: vec4f,
}
@group(0) @binding(2) var<uniform> params: OpticsUniform;

struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) @interpolate(flat) origin: vec2f,
}
@vertex
fn vertex(@builtin(vertex_index) index: u32, @builtin(instance_index) tile: u32) -> Vertex {
    let uv = array(vec2f(0,0), vec2f(2,0), vec2f(0,2))[index];
    let origin = vec2f(f32(tile & 65535u), f32(tile >> 16u)) * 4;
    return Vertex(vec4f(uv * vec2f(2,-2) + vec2f(-1,1),0,1),origin);
}
fn tap(uv: vec2f, offset: vec2f) -> vec4f {
    return textureSampleLevel(image,linear_filter,uv + offset / vec2f(textureDimensions(image)),0);
}
// Match positive half-up rounding in the reference at each UNORM8 level.
// Half floats store integer channels exactly and preserve fractional filter taps.
fn quantize(value: vec4f) -> vec4f {
    return floor(value + vec4f(0.5));
}
fn diagonals(uv: vec2f) -> vec4f {
    return tap(uv,vec2f(1,1)) + tap(uv,vec2f(1,-1))
         + tap(uv,vec2f(-1,1)) + tap(uv,vec2f(-1,-1));
}
fn reduce(pos: vec2f) -> vec4f {
    let uv = pos * 2 / vec2f(textureDimensions(image));
    return (4 * tap(uv,vec2f(0)) + diagonals(uv)) / 8;
}
fn expand(pos: vec2f) -> vec4f {
    let uv = pos * 0.5 / vec2f(textureDimensions(image));
    let axial = tap(uv,vec2f(2,0)) + tap(uv,vec2f(-2,0))
              + tap(uv,vec2f(0,2)) + tap(uv,vec2f(0,-2));
    // Bilinear weights at quarter texels are multiples of 1/16.
    // Remove normalized-coordinate error before rounding half ties.
    let sum = round((axial + 2 * diagonals(uv)) * 16);
    return quantize(sum / 192);
}
@fragment
fn start(v: Vertex) -> @location(0) vec4f {
    return quantize(round(reduce(v.position.xy + v.origin * 0.5) * 255 * 32) / 32);
}
@fragment
fn down(v: Vertex) -> @location(0) vec4f {
    return quantize(reduce(v.position.xy));
}
@fragment
fn up(v: Vertex) -> @location(0) vec4f {
    return expand(v.position.xy);
}
fn rounded_box_sdf(p: vec2f, half_size: vec2f, radius: f32) -> f32 {
    let q = abs(p) - half_size + vec2f(radius);
    return length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - radius;
}
fn rounded_box_normal(p: vec2f, half_size: vec2f, radius: f32) -> vec2f {
    let e = 0.5;
    let dx = rounded_box_sdf(p + vec2f(e, 0.0), half_size, radius)
           - rounded_box_sdf(p - vec2f(e, 0.0), half_size, radius);
    let dy = rounded_box_sdf(p + vec2f(0.0, e), half_size, radius)
           - rounded_box_sdf(p - vec2f(0.0, e), half_size, radius);
    let g = vec2f(dx, dy);
    let len = length(g);
    return select(vec2f(0.0), g / len, len > 1e-4);
}
@fragment
fn finish(v: Vertex) -> @location(0) vec4f {
    let base = v.position.xy - v.origin;
    let refraction = params.optics.x;
    let fringe = params.optics.y;
    let center = (params.rect.xy + params.rect.zw) * 0.5;
    let half_size = max((params.rect.zw - params.rect.xy) * 0.5, vec2f(1.0));
    let radius = min(params.optics.z, min(half_size.x, half_size.y));
    let rel = v.position.xy - center;
    let dist = rounded_box_sdf(rel, half_size, radius);
    // Rounded clipping ALWAYS applies, even when refraction/fringe are
    // disabled: discard outside the rounded box and anti-alias the rim.
    if dist >= 0.5 {
        discard;
    }
    if refraction <= 0.0 && fringe <= 0.0 {
        return (expand(base) / 255) * clamp(0.5 - dist, 0.0, 1.0);
    }
    let band = max(refraction, 1.0);
    let min_half = min(half_size.x, half_size.y);
    let pebble_band = min(max(band * 2.5, 4.0), min_half);
    if dist <= -pebble_band {
        var interior = expand(base) / 255;
        if params.optics.w > 0.0 {
            let absorb = 1.0 - clamp(params.optics.w, 0.0, 0.9) * 0.18;
            interior = vec4f(interior.rgb * absorb, interior.a);
        }
        return interior;
    }
    let normal = rounded_box_normal(rel, half_size, radius);
    var color = expand(base) / 255;
    if dist > -band {
        // Smooth weight peaking at the outer rim and reaching zero at -band.
        let t = clamp(1.0 + dist / band, 0.0, 1.0);
        let weight = t * t * (3.0 - 2.0 * t);
        // Limit each outward tap along the curved normal to the inner rim.
        let limit = max(-dist - 0.5, 0.0);
        let shift = refraction * weight;
        let center_sample = expand(base + normal * min(shift, limit)) / 255;
        color = center_sample;
        if fringe > 0.0 {
            let delta = shift * fringe * 0.25;
            let r = (expand(base + normal * min(shift + delta, limit)) / 255).r;
            let b = (expand(base + normal * min(shift - delta, limit)) / 255).b;
            color = vec4f(r, center_sample.g, b, center_sample.a);
        }
    }
    if params.light.z > 0.5 {
        let light_delta = params.light.xy - v.position.xy;
        let light_len = length(light_delta);
        let falloff = 1.0 - smoothstep(0.0, 240.0, light_len);
        if falloff > 0.0 {
            let to_light = select(vec2f(0.0), light_delta / light_len, light_len > 1e-4);
            let pt = clamp(1.0 + dist / pebble_band, 0.0, 1.0);
            let pebble_weight = pt * pt * (3.0 - 2.0 * pt);
            let rim_strength = select(0.14, params.light.w, params.light.w > 0.0) * 0.75;
            let rim = pow(max(dot(normal, to_light), 0.0), 2.8) * pebble_weight * rim_strength * falloff * falloff;
            // Screen-like roll-off keeps rounded pills soft instead of harsh additive edges.
            color = vec4f(color.rgb + (vec3f(1.0) - color.rgb) * clamp(rim, 0.0, 1.0), color.a);
        }
    }
    if params.optics.w > 0.0 {
        let absorb = 1.0 - clamp(params.optics.w, 0.0, 0.9) * 0.18;
        color = vec4f(color.rgb * absorb, color.a);
    }
    return color * clamp(0.5 - dist, 0.0, 1.0);
}

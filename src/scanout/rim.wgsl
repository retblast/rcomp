struct RimUniform {
    // Window rect: left, top, right, bottom in output pixel coordinates.
    rect: vec4f,
    // corner_radius_px, width_px, opacity (0..1), reserved.
    shape: vec4f,
    // cursor_light_x, cursor_light_y, reach_px, active (1.0 or 0.0).
    light: vec4f,
    // color r, g, b (0..1), reserved.
    color: vec4f,
    // outer dark bevel r, g, b, a (0..1) from Meniscus glass.rim.dark.
    dark_color: vec4f,
}

@group(0) @binding(0) var<uniform> params: RimUniform;

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let uv = array(vec2f(0.0, 0.0), vec2f(2.0, 0.0), vec2f(0.0, 2.0))[index];
    return vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), 0.0, 1.0);
}

fn rounded_box_sdf(p: vec2f, half_size: vec2f, radius: f32) -> f32 {
    let q = abs(p) - half_size + vec2f(radius);
    return length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - radius;
}

fn rounded_box_normal(p: vec2f, half_size: vec2f, radius: f32) -> vec2f {
    // Analytical gradient of rounded_box_sdf (1 evaluation instead of 4 finite differences).
    let s = select(vec2f(-1.0), vec2f(1.0), p >= vec2f(0.0));
    let q = abs(p) - half_size + vec2f(radius);
    if q.x > 0.0 || q.y > 0.0 {
        let mq = max(q, vec2f(0.0));
        let len = length(mq);
        return select(vec2f(0.0), (mq / len) * s, len > 1e-4);
    }
    if q.x > q.y {
        return vec2f(s.x, 0.0);
    }
    return vec2f(0.0, s.y);
}

@fragment
fn fragment(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    if params.light.w <= 0.5 {
        discard;
    }
    let width = max(params.shape.y, 1.0);
    let center = (params.rect.xy + params.rect.zw) * 0.5;
    let half_size = max((params.rect.zw - params.rect.xy) * 0.5, vec2f(1.0));
    let radius = min(max(params.shape.x, 0.0), min(half_size.x, half_size.y));
    let rel = pos.xy - center;
    let dist = rounded_box_sdf(rel, half_size, radius);
    // Dual sea-glass bevel: inner light rim plus 1 px outer dark hairline.
    if dist >= 1.5 || dist <= -(width + 1.0) {
        discard;
    }
    let reach = max(params.light.z, 1.0);
    let light_delta = params.light.xy - pos.xy;
    let light_len = length(light_delta);
    if light_len >= reach {
        discard;
    }
    let outer_cov = clamp(0.5 - dist, 0.0, 1.0);
    let inner_cov = clamp((dist + width + 0.5) / max(width, 0.5), 0.0, 1.0);
    let inner_ring = outer_cov * inner_cov;
    let outer_ring = clamp(dist + 0.5, 0.0, 1.0) * clamp(1.5 - dist, 0.0, 1.0);
    let falloff = 1.0 - smoothstep(0.0, reach, light_len);
    let smooth_falloff = falloff * falloff;
    let to_light = select(vec2f(0.0), light_delta / light_len, light_len > 1e-4);
    let normal = rounded_box_normal(rel, half_size, radius);
    let spec = pow(abs(dot(normal, to_light)), 6.0);
    // Pure specular vanishes when the light sits on the border
    // (light_len ~= 0, to_light is zero). Blend smoothly with a quadratic
    // proximity envelope so the glint fades in with zero abrupt pop.
    let proximity = smooth_falloff;
    let intensity = mix(0.55, 1.0, spec) * proximity;
    let light_alpha = params.shape.z * inner_ring * intensity;
    let dark_alpha = params.dark_color.a * outer_ring * proximity;
    let out_alpha = light_alpha + dark_alpha * (1.0 - light_alpha);
    if out_alpha <= 0.001 {
        discard;
    }
    let out_rgb = params.color.rgb * light_alpha
                + params.dark_color.rgb * dark_alpha * (1.0 - light_alpha);
    return vec4f(out_rgb, out_alpha);
}

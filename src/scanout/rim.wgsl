struct RimUniform {
    // Window rect: left, top, right, bottom in output pixel coordinates.
    rect: vec4f,
    // corner_radius_px, width_px, opacity (0..1), reserved.
    shape: vec4f,
    // cursor_light_x, cursor_light_y, reach_px, active (1.0 or 0.0).
    light: vec4f,
    // color r, g, b (0..1), reserved.
    color: vec4f,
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
    // Restrict strictly to the thin inner bevel ring with zero outer bleed.
    if dist >= 0.5 || dist <= -(width + 1.0) {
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
    let ring = outer_cov * inner_cov;
    let falloff = 1.0 - smoothstep(reach * 0.15, reach, light_len);
    let to_light = select(vec2f(0.0), light_delta / light_len, light_len > 1e-4);
    let normal = rounded_box_normal(rel, half_size, radius);
    let spec = pow(max(dot(normal, to_light), 0.0), 6.0);
    // Pure specular vanishes when the light sits on the border
    // (light_len ~= 0, to_light is zero) or just inside it (dot < 0).
    // Blend in a soft omnidirectional proximity glow that peaks on the
    // ring itself, so the border catches light smoothly from outside,
    // on the edge, and just inside. The directional accent stays on top.
    let proximity = clamp(1.0 - light_len / (reach * 0.4), 0.0, 1.0);
    let intensity = clamp(0.4 * proximity + spec, 0.0, 1.0);
    let alpha = params.shape.z * ring * falloff * intensity;
    if alpha <= 0.001 {
        discard;
    }
    return vec4f(params.color.rgb * alpha, alpha);
}

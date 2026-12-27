struct ShadowUniform {
    // Window rect: left, top, right, bottom in output pixel coordinates.
    rect: vec4f,
    // offset_x, offset_y, sigma, spread in output pixels.
    shape: vec4f,
    // color r, g, b (0..1), opacity (0..1).
    color: vec4f,
    // corner_radius_px, opaque (1.0 skips hidden interior pixels), reserved x2.
    extra: vec4f,
    // cursor_light_x, cursor_light_y, reach_px, active (1.0 or 0.0).
    light: vec4f,
}

@group(0) @binding(0) var<uniform> params: ShadowUniform;

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let uv = array(vec2f(0.0, 0.0), vec2f(2.0, 0.0), vec2f(0.0, 2.0))[index];
    return vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), 0.0, 1.0);
}

fn rounded_box_sdf(p: vec2f, half_size: vec2f, radius: f32) -> f32 {
    let q = abs(p) - half_size + vec2f(radius);
    return length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - radius;
}

@fragment
fn fragment(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let center = (params.rect.xy + params.rect.zw) * 0.5 + params.shape.xy;
    let half_size = max((params.rect.zw - params.rect.xy) * 0.5 + vec2f(params.shape.w), vec2f(1.0));
    let radius = min(max(params.extra.x + max(params.shape.w, 0.0), 0.0), min(half_size.x, half_size.y));
    let dist = rounded_box_sdf(pos.xy - center, half_size, radius);
    let sigma = max(params.shape.z, 1.0);
    // Smooth Gaussian-like falloff outside the expanded rounded box.
    let shifted_alpha = params.color.a * (1.0 - smoothstep(-sigma * 0.5, sigma * 2.0, dist));
    // Contact layer against the un-shifted window silhouette. The
    // shifted falloff drops away above the window, leaving a gap at
    // the top rounded corners. This tight layer, using the exact
    // window corner radius (extra.x, no spread), hugs every rounded
    // corner so the shadow meets the silhouette with no triangular gap.
    let unshifted_center = (params.rect.xy + params.rect.zw) * 0.5;
    let unshifted_half = max((params.rect.zw - params.rect.xy) * 0.5, vec2f(1.0));
    let corner_radius = min(max(params.extra.x, 0.0), min(unshifted_half.x, unshifted_half.y));
    let unshifted_dist = rounded_box_sdf(pos.xy - unshifted_center, unshifted_half, corner_radius);
    // Opaque windows completely cover their interior; skip pixels safely inside.
    if params.extra.y > 0.5 && unshifted_dist < -2.0 {
        discard;
    }
    let contact_tight = max(2.0, sigma * 0.5);
    let contact_alpha = params.color.a * (1.0 - smoothstep(0.0, contact_tight, unshifted_dist));
    var alpha = max(shifted_alpha, contact_alpha);
    if params.light.w > 0.5 {
        let reach = max(params.light.z, 1.0);
        let light_len = length(params.light.xy - pos.xy);
        let glow = (1.0 - smoothstep(0.0, reach * 0.45, light_len))
            * (1.0 - smoothstep(0.0, 24.0, abs(unshifted_dist)));
        alpha *= 1.0 - glow * 0.85;
    }
    if alpha <= 0.001 {
        discard;
    }
    return vec4f(params.color.rgb * alpha, alpha);
}

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;
@group(0) @binding(2) var shaper_tex: texture_2d<f32>;
@group(0) @binding(3) var lut3d_tex: texture_3d<f32>;

struct ColorParams {
    // Row-major 3x3 primaries matrix packed into three vec4f rows.
    primaries_r0: vec4f,
    primaries_r1: vec4f,
    primaries_r2: vec4f,
    // Row-major 3x3 night-light adaptation matrix packed into three vec4f rows.
    night_r0: vec4f,
    night_r1: vec4f,
    night_r2: vec4f,
    // x: src_transfer (0=lin,1=srgb,2=gamma22,3=pq,4=hlg)
    // y: dst_transfer
    // z: tone_map_mode (0=clip,1=reinhard,2=bt2390)
    // w: dither_mode (0=none,1=blue_noise,2=temporal)
    modes: vec4u,
    // x: luminance_factor, y: source_peak_ratio, z: target_peak_ratio, w: target_bpc
    scalers: vec4f,
    // x: frame_index, y: apply_calibration (0/1), z: unused, w: unused
    flags: vec4u,
}
@group(0) @binding(4) var<uniform> params: ColorParams;

@vertex
fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let p = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
    return vec4f(p[i], 0.0, 1.0);
}

fn srgb_eotf_ch(v: f32) -> f32 {
    if v <= 0.04045 {
        return v / 12.92;
    }
    return pow((v + 0.055) / 1.055, 2.4);
}

fn srgb_oetf_ch(v: f32) -> f32 {
    let x = max(v, 0.0);
    if x <= 0.0031308 {
        return x * 12.92;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

const PQ_M1: f32 = 2610.0 / 16384.0;
const PQ_M2: f32 = (2523.0 / 4096.0) * 128.0;
const PQ_C1: f32 = 3424.0 / 4096.0;
const PQ_C2: f32 = (2413.0 / 4096.0) * 32.0;
const PQ_C3: f32 = (2392.0 / 4096.0) * 32.0;

fn pq_eotf_ch(v: f32) -> f32 {
    let x = clamp(v, 0.0, 1.0);
    let vp = pow(x, 1.0 / PQ_M2);
    let num = max(vp - PQ_C1, 0.0);
    let den = max(PQ_C2 - PQ_C3 * vp, 1e-12);
    return pow(num / den, 1.0 / PQ_M1);
}

fn pq_oetf_ch(v: f32) -> f32 {
    let y = clamp(v, 0.0, 1.0);
    let yp = pow(y, PQ_M1);
    let num = PQ_C1 + PQ_C2 * yp;
    let den = 1.0 + PQ_C3 * yp;
    return pow(num / den, PQ_M2);
}

const HLG_A: f32 = 0.17883277;
const HLG_B: f32 = 0.28466892;
const HLG_C: f32 = 0.5599107;

fn hlg_eotf_ch(v: f32) -> f32 {
    let x = clamp(v, 0.0, 1.0);
    if x <= 0.5 {
        return (x * x) / 3.0;
    }
    return (exp((x - HLG_C) / HLG_A) + HLG_B) / 12.0;
}

fn hlg_oetf_ch(v: f32) -> f32 {
    let e = clamp(v, 0.0, 1.0);
    if e <= (1.0 / 12.0) {
        return sqrt(3.0 * e);
    }
    return HLG_A * log(12.0 * e - HLG_B) + HLG_C;
}

fn decode_eotf(tf: u32, c: vec3f) -> vec3f {
    switch tf {
        case 1u: { return vec3f(srgb_eotf_ch(c.r), srgb_eotf_ch(c.g), srgb_eotf_ch(c.b)); }
        case 2u: { return pow(max(c, vec3f(0.0)), vec3f(2.2)); }
        case 3u: { return vec3f(pq_eotf_ch(c.r), pq_eotf_ch(c.g), pq_eotf_ch(c.b)); }
        case 4u: { return vec3f(hlg_eotf_ch(c.r), hlg_eotf_ch(c.g), hlg_eotf_ch(c.b)); }
        default: { return c; }
    }
}

fn encode_oetf(tf: u32, c: vec3f) -> vec3f {
    switch tf {
        case 1u: { return vec3f(srgb_oetf_ch(c.r), srgb_oetf_ch(c.g), srgb_oetf_ch(c.b)); }
        case 2u: { return pow(max(c, vec3f(0.0)), vec3f(1.0 / 2.2)); }
        case 3u: { return vec3f(pq_oetf_ch(c.r), pq_oetf_ch(c.g), pq_oetf_ch(c.b)); }
        case 4u: { return vec3f(hlg_oetf_ch(c.r), hlg_oetf_ch(c.g), hlg_oetf_ch(c.b)); }
        default: { return c; }
    }
}

fn mul_rows(r0: vec4f, r1: vec4f, r2: vec4f, v: vec3f) -> vec3f {
    return vec3f(dot(r0.xyz, v), dot(r1.xyz, v), dot(r2.xyz, v));
}

fn tone_map(c: vec3f, mode: u32, src_max: f32, dst_max: f32) -> vec3f {
    if src_max <= dst_max || dst_max <= 0.0 {
        return c;
    }
    if mode == 0u {
        return clamp(c, vec3f(0.0), vec3f(dst_max));
    }
    if mode == 1u {
        let luma = max(dot(c, vec3f(0.2627, 0.6780, 0.0593)), 0.0);
        if luma <= 1e-6 {
            return vec3f(0.0);
        }
        let mapped = (luma * (1.0 + luma / (src_max * src_max))) / (1.0 + luma);
        let scale = (mapped * dst_max) / max(luma, 1e-6);
        return min(max(c, vec3f(0.0)) * scale, vec3f(dst_max));
    }
    let knee = 0.75 * dst_max;
    let denom = max(src_max - knee, 1e-6);
    let ratio = max(src_max / dst_max - 1.0, 0.0);
    var out = vec3f(0.0);
    for (var i = 0u; i < 3u; i = i + 1u) {
        let v = max(c[i], 0.0);
        if v <= knee {
            out[i] = v;
        } else {
            let t = clamp((v - knee) / denom, 0.0, 1.0);
            let compressed = t / (1.0 + t * ratio);
            out[i] = knee + compressed * (dst_max - knee);
        }
    }
    return out;
}

fn interleaved_gradient_noise(pixel: vec2f, frame: u32) -> f32 {
    let f = f32(frame);
    let fx = pixel.x + f * 17.0;
    let fy = pixel.y + f * 31.0;
    return fract(52.982918 * fract(0.06711056 * fx + 0.00583715 * fy));
}

@fragment
fn fragment(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let dims = vec2f(textureDimensions(src_tex));
    let uv = pos.xy / max(dims, vec2f(1.0));
    let sampled = textureSample(src_tex, src_sampler, uv);
    var rgb = sampled.rgb;

    rgb = decode_eotf(params.modes.x, rgb);
    rgb = mul_rows(params.primaries_r0, params.primaries_r1, params.primaries_r2, rgb);
    rgb = rgb * params.scalers.x;
    rgb = tone_map(rgb, params.modes.z, params.scalers.y, params.scalers.z);
    rgb = clamp(rgb, vec3f(0.0), vec3f(max(params.scalers.z, 1.0)));
    rgb = mul_rows(params.night_r0, params.night_r1, params.night_r2, rgb);

    if params.flags.y != 0u {
        let r = textureSample(shaper_tex, src_sampler, vec2f(clamp(rgb.r, 0.0, 1.0), 0.5)).r;
        let g = textureSample(shaper_tex, src_sampler, vec2f(clamp(rgb.g, 0.0, 1.0), 0.5)).g;
        let b = textureSample(shaper_tex, src_sampler, vec2f(clamp(rgb.b, 0.0, 1.0), 0.5)).b;
        rgb = textureSample(lut3d_tex, src_sampler, clamp(vec3f(r, g, b), vec3f(0.0), vec3f(1.0))).rgb;
    }

    rgb = encode_oetf(params.modes.y, rgb);

    let dither_mode = params.modes.w;
    if dither_mode != 0u && params.scalers.w > 0.0 {
        let levels = pow(2.0, params.scalers.w) - 1.0;
        let frame = select(0u, params.flags.x, dither_mode == 2u);
        let noise = interleaved_gradient_noise(pos.xy, frame) - 0.5;
        rgb = clamp(round(rgb * levels + noise) / levels, vec3f(0.0), vec3f(1.0));
    }

    return vec4f(rgb, sampled.a);
}

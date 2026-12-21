@group(0) @binding(0) var image: texture_2d<f32>;
@group(0) @binding(1) var linear_filter: sampler;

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
@fragment
fn finish(v: Vertex) -> @location(0) vec4f {
    return expand(v.position.xy - v.origin) / 255;
}

struct Vertex {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
}

@group(0) @binding(0) var<uniform> viewport: vec4<f32>;
@group(1) @binding(0) var image: texture_2d<f32>;
@group(1) @binding(1) var filtering: sampler;
@group(1) @binding(2) var<uniform> format: vec4<u32>;

@vertex
fn vertex(@location(0) xy: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) color: vec4<f32>) -> Vertex {
    let ndc = xy * viewport.xy + vec2(-1.0, 1.0);
    return Vertex(vec4(ndc, 0.0, 1.0), uv, color);
}

// Targets use BGRA byte order so wl_shm and DRM do not need a channel conversion.
@fragment
fn sample_color(v: Vertex) -> @location(0) vec4<f32> {
    var texel = textureSample(image, filtering, v.uv);
    if format.x != 0u { texel = texel.bgra; }
    if format.y != 0u { texel.a = 1.0; }
    if format.z != 0u { texel = vec4(1.0, 1.0, 1.0, texel.r); }
    return (texel * v.color).bgra;
}

@fragment
fn ink(v: Vertex) -> @location(0) vec4<f32> {
    let distance = length(vec2(v.uv.x - clamp(v.uv.x, 0.0, v.color.x), v.uv.y));
    let coverage = clamp(v.color.y + 0.5 - distance, 0.0, 1.0);
    let bgr = select(vec3(0.29, 0.20, 0.08), vec3(1.0), v.color.z > 0.5);
    return vec4(bgr, coverage);
}

@vertex
fn fullscreen(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4(p * 2.0 - vec2(1.0), 0.0, 1.0);
}

@fragment
fn present(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return vec4(textureLoad(image, vec2<i32>(pos.xy), 0).bgr, 1.0);
}

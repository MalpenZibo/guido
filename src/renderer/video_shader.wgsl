// One video frame, NV12 to RGBA, drawn over the whole of the stream's own
// texture. What is drawn on the surface is that texture, as an image.

struct Params {
    // Each channel as weights of (y, u, v, 1).
    red: vec4<f32>,
    green: vec4<f32>,
    blue: vec4<f32>,
    // Where a sample of the picture as it stands is in the one that was stored,
    // each as weights of (x, y, 1).
    across: vec4<f32>,
    down: vec4<f32>,
}

@group(0) @binding(0) var t_luma: texture_2d<f32>;
@group(0) @binding(1) var t_chroma: texture_2d<f32>;
@group(0) @binding(2) var s_chroma: sampler;
@group(0) @binding(3) var<uniform> params: Params;

// One triangle that covers the target.
@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    // The target has a fragment for every luma sample, however it is turned.
    let shown = vec4<f32>(position.xy, 1.0, 0.0);
    let stored = vec2<f32>(dot(params.across, shown), dot(params.down, shown));
    let y = textureLoad(t_luma, vec2<i32>(stored), 0).r;
    let chroma = vec2<f32>(textureDimensions(t_chroma));
    let uv = textureSample(t_chroma, s_chroma, stored / (2.0 * chroma)).rg;
    let yuv = vec4<f32>(y, uv, 1.0);
    let rgb = vec3<f32>(dot(params.red, yuv), dot(params.green, yuv), dot(params.blue, yuv));
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}

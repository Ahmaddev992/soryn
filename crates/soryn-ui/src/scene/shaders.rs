//! Scene shaders, inline WGSL. Two entry-point pairs over one module:
//! a fullscreen gradient (three-vertex triangle) and point-rasterized
//! particles with premultiplied alpha.

/// Gradient: deep navy → dark violet, slowly drifting with `u.phase`.
/// Particles: soft cool-white dots, color premultiplied by alpha.
pub const SCENE_WGSL: &str = r#"
struct PhaseUniforms {
    phase: f32,
    pad0: f32,
    pad1: f32,
    pad2: f32,
};

@group(0) @binding(0) var<uniform> u: PhaseUniforms;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_gradient(@builtin(vertex_index) index: u32) -> VertexOut {
    // Fullscreen triangle from three synthetic vertices.
    let xy = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: VertexOut;
    let pos = xy * 2.0 - 1.0;
    out.position = vec4<f32>(pos, 0.0, 1.0);
    out.uv = vec2<f32>(pos.x * 0.5 + 0.5, pos.y * 0.5 + 0.5);
    return out;
}

@fragment
fn fs_gradient(in: VertexOut) -> @location(0) vec4<f32> {
    let navy = vec3<f32>(0.043, 0.055, 0.11);
    let violet = vec3<f32>(0.10, 0.07, 0.18);
    // Slow vertical drift, restrained amplitude.
    let drift = sin(u.phase + in.uv.y * 2.5) * 0.5 + 0.5;
    let shade = in.uv.y * 0.75 + drift * 0.10;
    return vec4<f32>(mix(navy, violet, shade), 1.0);
}

@vertex
fn vs_particle(@location(0) position: vec2<f32>) -> @builtin(position) vec4<f32> {
    return vec4<f32>(position, 0.0, 1.0);
}

@fragment
fn fs_particle() -> @location(0) vec4<f32> {
    // Premultiplied alpha: rgb already carries the alpha factor.
    return vec4<f32>(0.20, 0.28, 0.38, 0.35);
}
"#;

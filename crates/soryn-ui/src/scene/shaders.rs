//! Scene shaders, inline WGSL. Two entry-point pairs over one module:
//! a fullscreen gradient (three-vertex triangle) and point-rasterized
//! particles with premultiplied alpha.
//!
//! Stage 4 (D4.1): the colors and motion shape stage 0 hardcoded as
//! literals are uniform inputs now (`s`, the style uniforms, binding 1) —
//! what a preset varies. The WGSL source itself stays compiled into the
//! binary: a preset can never carry shader code, only uniform values.

/// Gradient: `s.gradient_start` → `s.gradient_end`, slowly drifting with
/// `u.phase` at `s.camera.y` amplitude around a `s.camera.x` zoom of the
/// frame center. Particles: soft dots in `s.particle`, premultiplied by
/// alpha.
pub const SCENE_WGSL: &str = r#"
struct PhaseUniforms {
    phase: f32,
    pad0: f32,
    pad1: f32,
    pad2: f32,
};

struct StyleUniforms {
    gradient_start: vec4<f32>,
    gradient_end: vec4<f32>,
    particle: vec4<f32>,   // rgb (premultiplied by the author) + alpha
    camera: vec4<f32>,     // x = zoom, y = drift amplitude
};

@group(0) @binding(0) var<uniform> u: PhaseUniforms;
@group(0) @binding(1) var<uniform> s: StyleUniforms;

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
    // Camera zoom around the frame center; zoom = 1.0 is the identity.
    let zoom = max(s.camera.x, 0.0001);
    let uv = (in.uv - vec2<f32>(0.5)) / zoom + vec2<f32>(0.5);
    // Slow vertical drift, restrained amplitude.
    let drift = sin(u.phase + uv.y * 2.5) * 0.5 + 0.5;
    let shade = uv.y * 0.75 + drift * s.camera.y;
    return vec4<f32>(mix(s.gradient_start.xyz, s.gradient_end.xyz, shade), 1.0);
}

@vertex
fn vs_particle(@location(0) position: vec2<f32>) -> @builtin(position) vec4<f32> {
    return vec4<f32>(position, 0.0, 1.0);
}

@fragment
fn fs_particle() -> @location(0) vec4<f32> {
    // Premultiplied alpha: rgb arrives with the alpha factor already
    // carried in (the style is author data, not multiplied here).
    return vec4<f32>(s.particle.xyz, s.particle.w);
}
"#;

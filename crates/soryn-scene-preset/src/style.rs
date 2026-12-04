//! The preset-addressable look of the scene, and the particle capacity
//! the loader and renderer share.
//!
//! Moved here (stage 5) from `soryn-ui/src/scene/model.rs` so the pack
//! review pipeline can validate presets against the same types the
//! renderer consumes — one loader, one validation, no duplicated rules.
//! The definitions are byte-identical to the stage-4 originals.

/// Hard capacity for scene particles: the renderer sizes its vertex buffer
/// with it and the preset loader validates counts against it — one constant
/// so the two can never drift apart.
pub const PARTICLE_CAPACITY: usize = 4096;

/// The preset-addressable look of the scene: materials, camera, and shell
/// compositing parameters. Defaults are exactly the look stage 0 hardcoded
/// as WGSL literals, so the default style renders identically to the
/// pre-preset renderer. Color values live in the shader's output space
/// (the target is sRGB). This is the trusted in-memory form — ranges are
/// the preset loader's job, enforced before a preset ever reaches here.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SceneStyle {
    pub gradient_start: [f32; 3],
    pub gradient_end: [f32; 3],
    /// Premultiplied particle color: the author carries the alpha factor
    /// into rgb before it reaches the style (the blend is
    /// premultiplied-alpha; stage 0's literal shipped the same contract).
    pub particle_color: [f32; 3],
    pub particle_alpha: f32,
    /// The pass clear color behind the fullscreen gradient.
    pub clear_color: [f32; 3],
    /// Camera zoom around the frame center; 1.0 is the full-frame view.
    pub zoom: f32,
    /// Gradient drift amplitude, in shader shade units.
    pub drift_amplitude: f32,
    /// Phase speed: `phase = elapsed * drift_speed`.
    pub drift_speed: f32,
}

impl Default for SceneStyle {
    fn default() -> Self {
        Self {
            gradient_start: [0.043, 0.055, 0.11], // deep navy (was a WGSL literal)
            gradient_end: [0.10, 0.07, 0.18],     // dark violet (was a WGSL literal)
            particle_color: [0.20, 0.28, 0.38],
            particle_alpha: 0.35,
            clear_color: [0.02, 0.03, 0.07], // was hardcoded in render()
            zoom: 1.0,
            drift_amplitude: 0.10, // was hardcoded in fs_gradient
            drift_speed: 0.05,     // was hardcoded in params()
        }
    }
}

//! The cinematic scene layer: an independent wgpu renderer with its own
//! frame loop, deliberately free of any shell dependency.
//!
//! `model` is pure (no GPU types) and unit-testable; `renderer` owns the
//! wgpu device and pipelines; `preset` (D4.1) is the versioned, validated
//! preset surface that parameterizes both. The shell imports this module —
//! never the other way around — so the iced shell can be swapped (Slint
//! fallback) without touching the scene.

pub mod model;
pub mod preset;
pub mod renderer;
pub mod shaders;

pub use model::{AuroraParams, AuroraScene, MotionPolicy, SceneStateDump, SceneStyle};
pub use preset::{PresetError, ScenePreset, ScenePresetState};
pub use renderer::SceneRenderer;

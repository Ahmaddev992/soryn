//! The scene preset surface, stage 5 shape: the versioned, validated
//! loader lives in the `soryn-scene-preset` leaf crate — shared with the
//! pack review pipeline, so a pack preset is validated by exactly the
//! loader applied here. This module re-exports that loader and adds only
//! the stateful half that needs the renderer's scene model:
//! [`ScenePresetState`], the live scene behind `scene.preset.apply`.

pub use soryn_scene_preset::{
    builtin_presets, is_preset_path, CameraSection, CompositingSection, MaterialsSection,
    ParticleMaterial, PresetError, ScenePreset, DEFAULT_PRESET_NAME, PRESET_FILE_EXTENSION,
    SCHEMA_VERSION,
};

use std::sync::{Arc, Mutex};

use super::model::{AuroraScene, MotionPolicy, SceneStateDump};

/// The live scene behind `scene.preset.apply`: owns the model, applies
/// validated presets, and hands the scene handle to the frame loop so the
/// capability's changes are what the next rendered frame shows. No
/// permission logic lives here — the registry gate (scope, tier, policy)
/// is ahead of every apply (house owning-crate pattern).
pub struct ScenePresetState {
    scene: Arc<Mutex<AuroraScene>>,
    builtins: Vec<ScenePreset>,
}

impl ScenePresetState {
    pub fn new(scene: AuroraScene) -> Self {
        Self {
            scene: Arc::new(Mutex::new(scene)),
            builtins: vec![ScenePreset::aurora_default()],
        }
    }

    /// A state over the assembly's default scene.
    pub fn with_default_scene() -> Self {
        Self::new(AuroraScene::default_scene())
    }

    /// The shared scene handle for the frame loop ([`super::renderer::SceneLoop`]).
    pub fn scene_handle(&self) -> Arc<Mutex<AuroraScene>> {
        Arc::clone(&self.scene)
    }

    /// A built-in preset by name.
    pub fn builtin(&self, name: &str) -> Option<ScenePreset> {
        self.builtins
            .iter()
            .find(|preset| preset.name == name)
            .cloned()
    }

    /// Built-in preset names, for surfaces that list them.
    pub fn builtin_names(&self) -> Vec<String> {
        self.builtins
            .iter()
            .map(|preset| preset.name.clone())
            .collect()
    }

    /// Apply an already-validated preset and return the resulting
    /// deterministic state — the capability's output payload.
    pub fn apply(&self, preset: &ScenePreset) -> SceneStateDump {
        let mut scene = self.scene.lock().expect("scene mutex must not be poisoned");
        scene.apply_preset(preset);
        scene.state_dump()
    }

    /// Stage 8 (D8.1): mirror the user's theme choice onto the scene's
    /// motion policy. The freeze stays structural in the model's
    /// `advance`; this only records the choice on the shared model.
    pub fn set_motion(&self, motion: MotionPolicy) {
        let mut scene = self.scene.lock().expect("scene mutex must not be poisoned");
        scene.set_motion(motion);
    }

    /// The current deterministic state (no change).
    pub fn dump(&self) -> SceneStateDump {
        self.scene
            .lock()
            .expect("scene mutex must not be poisoned")
            .state_dump()
    }
}

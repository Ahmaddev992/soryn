//! `scene.preset.apply` — the scope-gated registry capability that drives
//! presets through the existing bridge chain (D4.2).
//!
//! Same owning-crate registration pattern as soryn-lab's `lab.*`: the
//! registry is the only gate — scope checks, planner visibility, executor
//! traces, tier entitlements, and admin policy denials all come from
//! `registry.invoke`, and this file adds no permission logic of its own.
//! Automation and Rhai packs reach it through the existing bridges
//! (`RegistryAutomationBridge` → per-script grants → `registry.invoke`);
//! the pack-side capability kind is stage-5 scope.
//!
//! The capability accepts a preset **name** (built-ins) or a **validated
//! preset struct** (inline JSON), never shader source: every path runs
//! the [`crate::scene::preset`] loader's validation first, and the loader
//! structurally rejects any non-data field. `MotionPolicy::Reduced` is
//! enforced below this layer (in the model's `advance`), so the
//! capability cannot re-enable motion.

use std::sync::Arc;

use serde_json::{json, Value};
use soryn_core::{CapabilityMetadata, CapabilityRegistry, CoreError, RegisteredCapability, Scope};

use crate::scene::model::SceneStateDump;
use crate::scene::preset::{PresetError, ScenePreset, ScenePresetState};

/// Registry name — natural token shape (`scene.<verb>`), scope named after
/// the capability exactly like `lab.*` and the kernel capabilities.
pub const SCENE_PRESET_APPLY_CAPABILITY: &str = "scene.preset.apply";

/// The error string a failed apply carries: the stable kind tag leads so
/// the executor trace shows a structured tag, not a bare message.
fn preset_error_string(error: &PresetError) -> String {
    format!("scene.preset.{}: {error}", error.kind())
}

/// Serialize the applied state — the capability's output payload, fully
/// deterministic for a given scene and preset.
fn dump_to_json(dump: &SceneStateDump) -> Value {
    json!({
        "applied": true,
        "style": {
            "gradient_start": dump.style.gradient_start,
            "gradient_end": dump.style.gradient_end,
            "particle_color": dump.style.particle_color,
            "particle_alpha": dump.style.particle_alpha,
            "clear_color": dump.style.clear_color,
            "zoom": dump.style.zoom,
            "drift_amplitude": dump.style.drift_amplitude,
            "drift_speed": dump.style.drift_speed,
        },
        "particle_count": dump.particle_count,
        "seed": dump.seed,
        "motion": if dump.motion == crate::scene::model::MotionPolicy::Reduced {
            "reduced"
        } else {
            "animated"
        },
        "elapsed": dump.elapsed,
        "phase": dump.phase,
        "particle_positions": dump.particle_positions,
    })
}

/// The capability body, sync (a mutex apply + a dump — no runtime needed).
fn apply_input(state: &ScenePresetState, input: &Value) -> Result<Value, String> {
    let preset = if let Some(name) = input.get("name").and_then(Value::as_str) {
        state.builtin(name).ok_or_else(|| {
            format!(
                "scene.preset.unknown_preset: no built-in preset named '{name}' (built-ins: {})",
                state.builtin_names().join(", ")
            )
        })?
    } else if let Some(value) = input.get("preset") {
        ScenePreset::from_value(value).map_err(|error| preset_error_string(&error))?
    } else {
        return Err(
            "scene.preset.parse: input must carry either a built-in preset 'name' \
             or an inline 'preset' object"
                .to_string(),
        );
    };
    Ok(dump_to_json(&state.apply(&preset)))
}

/// Register `scene.preset.apply`, requiring a scope named after itself.
pub fn register_scene_preset_capability(
    registry: &Arc<CapabilityRegistry>,
    state: Arc<ScenePresetState>,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        SCENE_PRESET_APPLY_CAPABILITY,
        "0.1.0",
        "Apply a validated scene preset (camera, materials, compositing) to the wgpu scene; reduced motion always wins over preset motion, and shader source can never load from a preset",
    )
    .requiring(Scope::new(SCENE_PRESET_APPLY_CAPABILITY));

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let state = Arc::clone(&state);
        async move { apply_input(&state, &input) }
    });

    pollster::block_on(registry.register(capability))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::model::{AuroraScene, MotionPolicy};
    use soryn_core::{grant_scope, Principal};

    fn registry_with(state: Arc<ScenePresetState>) -> Arc<CapabilityRegistry> {
        let registry = Arc::new(CapabilityRegistry::new());
        register_scene_preset_capability(&registry, state).expect("scene capability must register");
        registry
    }

    fn default_registry() -> Arc<CapabilityRegistry> {
        registry_with(Arc::new(ScenePresetState::with_default_scene()))
    }

    #[tokio::test]
    async fn apply_is_denied_without_the_scope() {
        let registry = default_registry();
        let nobody = Principal::new("test.unprivileged");
        let error = registry
            .invoke(
                SCENE_PRESET_APPLY_CAPABILITY,
                &nobody,
                json!({ "name": "aurora-default" }),
            )
            .await
            .expect_err("denied without the scope");
        assert!(
            matches!(error, CoreError::PermissionDenied { .. }),
            "typed denial, got {error:?}"
        );
    }

    #[tokio::test]
    async fn builtin_preset_applies_by_name_through_the_registry() {
        let registry = default_registry();
        let user = Principal::new("test.shell");
        grant_scope(
            &registry,
            user.clone(),
            Scope::new(SCENE_PRESET_APPLY_CAPABILITY),
        );
        let output = registry
            .invoke(
                SCENE_PRESET_APPLY_CAPABILITY,
                &user,
                json!({ "name": "aurora-default" }),
            )
            .await
            .expect("granted apply must succeed");
        assert_eq!(output["applied"], true);
        assert_eq!(output["style"]["zoom"], 1.0);
        // f32 uniform round-trip: compare with the f32 representation of 0.10.
        assert_eq!(
            output["style"]["drift_amplitude"].as_f64(),
            Some(0.10f32 as f64)
        );
    }

    #[tokio::test]
    async fn inline_preset_applies_and_matches_direct_application() {
        // The state-dump proof through the bridge chain: a preset applied
        // via registry.invoke lands the same deterministic state as a
        // direct model application of the same validated preset.
        let state = Arc::new(ScenePresetState::new(AuroraScene::new(
            8,
            42,
            MotionPolicy::Animated,
        )));
        let registry = registry_with(Arc::clone(&state));
        let user = Principal::new("test.shell");
        grant_scope(
            &registry,
            user.clone(),
            Scope::new(SCENE_PRESET_APPLY_CAPABILITY),
        );

        let input = json!({
            "preset": {
                "schema_version": 1,
                "name": "warm",
                "camera": { "zoom": 1.5 },
                "materials": { "gradient_start": [0.2, 0.05, 0.05] },
                "compositing": { "particle_count": 32, "seed": 9, "drift_speed": 1.0 }
            }
        });
        let output = registry
            .invoke(SCENE_PRESET_APPLY_CAPABILITY, &user, input.clone())
            .await
            .expect("granted inline apply must succeed");
        assert_eq!(output["style"]["zoom"], 1.5);
        assert_eq!(output["particle_count"], 32);

        let mut direct = AuroraScene::new(8, 42, MotionPolicy::Animated);
        let preset = ScenePreset::from_value(&input["preset"]).unwrap();
        direct.apply_preset(&preset);
        direct.advance(0.0); // no time passes; state only
        assert_eq!(
            state.dump(),
            direct.state_dump(),
            "capability path and direct apply must agree bitwise"
        );
    }

    #[tokio::test]
    async fn unknown_builtin_name_is_a_typed_failure() {
        let registry = default_registry();
        let user = Principal::new("test.shell");
        grant_scope(
            &registry,
            user.clone(),
            Scope::new(SCENE_PRESET_APPLY_CAPABILITY),
        );
        let error = registry
            .invoke(
                SCENE_PRESET_APPLY_CAPABILITY,
                &user,
                json!({ "name": "does-not-exist" }),
            )
            .await
            .expect_err("unknown name must fail typed");
        match error {
            CoreError::CapabilityFailed { message, .. } => {
                assert!(
                    message.contains("scene.preset.unknown_preset:"),
                    "stable kind tag leads: {message}"
                );
            }
            other => panic!("expected CapabilityFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn shader_source_in_the_capability_input_is_rejected() {
        let registry = default_registry();
        let user = Principal::new("test.shell");
        grant_scope(
            &registry,
            user.clone(),
            Scope::new(SCENE_PRESET_APPLY_CAPABILITY),
        );
        for smuggled in ["shader", "wgsl"] {
            let error = registry
                .invoke(
                    SCENE_PRESET_APPLY_CAPABILITY,
                    &user,
                    json!({
                        "preset": {
                            "schema_version": 1,
                            smuggled: "@fragment fn fs() -> @location(0) vec4<f32> { return vec4<f32>(1.0, 0.0, 0.0, 1.0); }"
                        }
                    }),
                )
                .await
                .expect_err("shader source must never load through the capability");
            match error {
                CoreError::CapabilityFailed { message, .. } => {
                    assert!(
                        message.contains("scene.preset.unknown_field:"),
                        "{smuggled}: {message}"
                    );
                }
                other => panic!("expected CapabilityFailed for {smuggled}, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn reduced_motion_capability_scene_stays_frozen_after_apply() {
        // End-to-end through the bridge chain: even with the scope granted
        // and a preset applied, a reduced-motion scene never moves.
        let state = Arc::new(ScenePresetState::new(AuroraScene::new(
            8,
            7,
            MotionPolicy::Reduced,
        )));
        let registry = registry_with(Arc::clone(&state));
        let user = Principal::new("test.shell");
        grant_scope(
            &registry,
            user.clone(),
            Scope::new(SCENE_PRESET_APPLY_CAPABILITY),
        );
        registry
            .invoke(
                SCENE_PRESET_APPLY_CAPABILITY,
                &user,
                json!({
                    "preset": {
                        "schema_version": 1,
                        "compositing": { "drift_amplitude": 0.5, "drift_speed": 10.0 }
                    }
                }),
            )
            .await
            .expect("the apply itself succeeds — motion is overridden below");

        let scene = state.scene_handle();
        {
            let mut guard = scene.lock().unwrap();
            guard.advance(1.0);
        }
        let dump = state.dump();
        assert_eq!(dump.elapsed, 0.0, "reduced motion freezes the field");
        assert_eq!(dump.motion, MotionPolicy::Reduced);
        assert_eq!(dump.style.drift_speed, 10.0, "the look still applied");
    }

    #[tokio::test]
    async fn missing_input_is_a_typed_failure_not_a_panic() {
        let registry = default_registry();
        let user = Principal::new("test.shell");
        grant_scope(
            &registry,
            user.clone(),
            Scope::new(SCENE_PRESET_APPLY_CAPABILITY),
        );
        let error = registry
            .invoke(SCENE_PRESET_APPLY_CAPABILITY, &user, json!({}))
            .await
            .expect_err("neither name nor preset is invalid input");
        match error {
            CoreError::CapabilityFailed { message, .. } => {
                assert!(message.contains("scene.preset.parse:"), "{message}");
            }
            other => panic!("expected CapabilityFailed, got {other:?}"),
        }
    }
}

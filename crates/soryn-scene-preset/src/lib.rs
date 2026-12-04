//! SORYN scene presets — the shared, versioned, validated preset loader.
//!
//! Stage 5 extraction: the stage-4 loader moves here from `soryn-ui` so
//! two consumers validate with one implementation — the wgpu renderer
//! (which applies presets) and the pack review pipeline (which gates
//! them). A pack preset is therefore validated by exactly the loader the
//! renderer applies; there is no second rule set to drift.
//!
//! The crate is a leaf: no dependency on the shell, the renderer, or any
//! other SORYN crate. The scene model types the loader needs (the look
//! struct and the particle capacity) live here in [`style`]; the
//! renderer's `AuroraScene` consumes validated presets through its own
//! `apply_preset` path.

mod preset;
mod style;

pub use preset::{
    builtin_presets, is_preset_path, CameraSection, CompositingSection, MaterialsSection,
    ParticleMaterial, PresetError, ScenePreset, DEFAULT_PRESET_NAME, PRESET_FILE_EXTENSION,
    SCHEMA_VERSION,
};
pub use style::{SceneStyle, PARTICLE_CAPACITY};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preset::{CALM_PRESET_TOML, HIGH_CONTRAST_PRESET_TOML, REDUCED_MOTION_PRESET_TOML};
    use serde_json::json;

    fn json_preset(value: serde_json::Value) -> ScenePreset {
        ScenePreset::from_value(&value).expect("preset must validate")
    }

    #[test]
    fn minimal_preset_takes_the_defaults() {
        let preset = json_preset(json!({ "schema_version": 1 }));
        assert_eq!(preset.name, "unnamed");
        // Every look field is the builtin default; only the name differs
        // (an inline preset without a name stays "unnamed").
        let mut nameless = ScenePreset::aurora_default();
        nameless.name = preset.name.clone();
        assert_eq!(preset, nameless);
    }

    #[test]
    fn toml_and_json_paths_agree() {
        let toml = ScenePreset::from_toml_str(
            "schema_version = 1\n\
             name = \"calm\"\n\
             [camera]\n\
             zoom = 1.5\n\
             [materials]\n\
             gradient_start = [0.0, 0.1, 0.2]\n\
             [materials.particle]\n\
             color = [0.1, 0.1, 0.1]\n\
             alpha = 0.5\n\
             [compositing]\n\
             particle_count = 64\n\
             seed = 9\n",
        )
        .expect("toml preset must parse");
        assert_eq!(toml.name, "calm");
        assert_eq!(toml.camera.zoom, 1.5);
        assert_eq!(toml.materials.gradient_start, [0.0, 0.1, 0.2]);
        assert_eq!(toml.materials.particle.color, [0.1, 0.1, 0.1]);
        assert_eq!(toml.compositing.particle_count, Some(64));
        assert_eq!(toml.compositing.seed, Some(9));
    }

    #[test]
    fn unknown_field_is_typed_and_names_the_path() {
        let error = ScenePreset::from_value(&json!({
            "schema_version": 1,
            "materials": { "particle": { "blend_mode": "add" } }
        }))
        .expect_err("unknown nested field must be rejected");
        assert_eq!(error.kind(), "unknown_field");
        assert_eq!(
            error.to_string(),
            "unknown preset field 'materials.particle.blend_mode' — presets carry data only; \
             shader source can never load from a preset"
        );
    }

    #[test]
    fn shader_source_in_a_preset_is_rejected() {
        // The exact abuse the loader exists for: shader text smuggled in
        // as a preset field. Every spelling is an unknown field, rejected
        // before any parse.
        for smuggled in ["shader", "wgsl", "fragment", "source", "code"] {
            let error = ScenePreset::from_value(&json!({
                "schema_version": 1,
                smuggled: "@fragment fn fs() -> @location(0) vec4<f32> { return vec4<f32>(1.0, 0.0, 0.0, 1.0); }"
            }))
            .expect_err("shader source must never load from a preset");
            assert_eq!(error.kind(), "unknown_field", "field '{smuggled}'");
        }
    }

    #[test]
    fn unsupported_schema_version_is_typed() {
        let error = ScenePreset::from_value(&json!({ "schema_version": 2 }))
            .expect_err("schema 2 is a new-package event, not a best-effort parse");
        assert_eq!(
            error,
            PresetError::Schema {
                found: 2,
                supported: SCHEMA_VERSION
            }
        );
    }

    #[test]
    fn out_of_range_values_are_typed_not_clamped() {
        for (value, field) in [
            (
                json!({ "schema_version": 1, "camera": { "zoom": 10.0 } }),
                "camera.zoom",
            ),
            (
                json!({ "schema_version": 1, "materials": { "gradient_start": [1.5, 0.0, 0.0] } }),
                "materials.gradient_start[0]",
            ),
            (
                json!({ "schema_version": 1, "compositing": { "drift_speed": 99.0 } }),
                "compositing.drift_speed",
            ),
            (
                json!({ "schema_version": 1, "compositing": { "particle_count": PARTICLE_CAPACITY + 1 } }),
                "compositing.particle_count",
            ),
            (
                json!({ "schema_version": 1, "compositing": { "particle_count": 0 } }),
                "compositing.particle_count",
            ),
        ] {
            let error =
                ScenePreset::from_value(&value).expect_err("out-of-range values must be rejected");
            assert_eq!(error.kind(), "range", "{field}: {error}");
            assert!(
                error.to_string().contains(field),
                "error must name the field: {error}"
            );
        }
    }

    #[test]
    fn alpha_above_one_is_rejected() {
        let error = ScenePreset::from_value(&json!({
            "schema_version": 1,
            "materials": { "particle": { "alpha": 1.5 } }
        }))
        .expect_err("alpha above 1.0 must be rejected");
        assert_eq!(error.kind(), "range");
        assert!(
            error.to_string().contains("materials.particle.alpha"),
            "{error}"
        );
    }

    #[test]
    fn nan_is_out_of_range_not_a_pass_through() {
        // serde_json cannot carry NaN, so inject through a string-parse
        // free path: build the struct and validate directly.
        let mut preset = ScenePreset::aurora_default();
        preset.camera.zoom = f32::NAN;
        let error = preset.validate().expect_err("NaN zoom must be rejected");
        assert_eq!(error.kind(), "range");
    }

    #[test]
    fn malformed_input_is_a_parse_error() {
        let error = ScenePreset::from_value(&json!({ "schema_version": "one" }))
            .expect_err("wrong type must not validate");
        assert_eq!(error.kind(), "parse");
        assert_eq!(
            ScenePreset::from_toml_str("schema_version = 1\ncamera = 3\n")
                .expect_err("non-table camera must not parse")
                .kind(),
            "parse"
        );
    }

    #[test]
    fn every_builtin_validates_through_the_loader() {
        // The stage-8 builtins are loader outputs; this pins the contract
        // against a future edit that authors a builtin by hand. The
        // default preset carries an omitted particle_count/seed (it IS
        // the fresh-assembly look); the stage-8 set pins both.
        let builtins = builtin_presets();
        assert_eq!(builtins.len(), 4);
        assert_eq!(builtins[0].name, DEFAULT_PRESET_NAME);
        for (index, preset) in builtins.iter().enumerate() {
            preset
                .validate()
                .unwrap_or_else(|error| panic!("builtin #{index} must validate: {error}"));
            assert_eq!(preset.schema_version, SCHEMA_VERSION);
        }
        assert_eq!(
            builtins[1].name, "calm",
            "order: default, calm, high-contrast, reduced-motion"
        );
        assert_eq!(builtins[2].name, "high-contrast");
        assert_eq!(builtins[3].name, "reduced-motion");
        // A theme is a look, not a reseed: the stage-8 builtins omit
        // particle_count/seed, so switching keeps the live particle field.
        for preset in &builtins[1..] {
            assert!(preset.compositing.particle_count.is_none());
            assert!(preset.compositing.seed.is_none());
        }
    }

    #[test]
    fn builtin_looks_differ_from_the_default() {
        // Each stage-8 builtin must actually change the look — a theme
        // identical to the default would be a silent no-op button.
        let default = ScenePreset::aurora_default();
        for (name, builtin) in [
            (
                "calm",
                ScenePreset::from_toml_str(CALM_PRESET_TOML).unwrap(),
            ),
            (
                "high-contrast",
                ScenePreset::from_toml_str(HIGH_CONTRAST_PRESET_TOML).unwrap(),
            ),
            (
                "reduced-motion",
                ScenePreset::from_toml_str(REDUCED_MOTION_PRESET_TOML).unwrap(),
            ),
        ] {
            assert_ne!(
                builtin, default,
                "builtin '{name}' must differ from the default look"
            );
        }
    }

    #[test]
    fn reduced_motion_builtin_demands_no_motion() {
        // The look itself is motion-free: zero drift speed and amplitude.
        // (The motion POLICY is not a preset field — it stays OS-driven.)
        let reduced = ScenePreset::from_toml_str(REDUCED_MOTION_PRESET_TOML).unwrap();
        assert_eq!(reduced.compositing.drift_speed, 0.0);
        assert_eq!(reduced.compositing.drift_amplitude, 0.0);
    }

    #[test]
    fn preset_paths_follow_the_convention() {
        assert!(is_preset_path("dusk.preset.toml"));
        assert!(is_preset_path("presets/dusk.preset.toml"));
        assert!(!is_preset_path("plugin.toml"));
        assert!(!is_preset_path("dusk.toml"));
        assert!(!is_preset_path("dusk.preset.json"));
        assert!(!is_preset_path("presets/dusk.preset.toml.lua"));
    }
}

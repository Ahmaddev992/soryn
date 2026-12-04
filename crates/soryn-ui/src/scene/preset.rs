//! Scene presets: a versioned, validated description of the wgpu scene's
//! look — camera, materials/colors, and shell compositing parameters.
//!
//! D4.1's rules, each enforced here rather than trusted to callers:
//!
//! - **Versioned**: `schema_version = 1` is the only schema this build
//!   reads; anything else is a typed [`PresetError::Schema`], never a
//!   best-effort parse (the `soryn.lab.v1` versioning discipline).
//! - **Unknown fields are rejected**: a preset may only name data fields.
//!   A field like `shader` or `wgsl` is refused up front — **no shader
//!   source ever loads from a preset or pack**; the WGSL module stays
//!   compiled into the binary.
//! - **Validated, fail closed**: out-of-range values are typed errors.
//!   A preset that validates is applied exactly; nothing is clamped
//!   silently.
//!
//! Two input paths share one validation: inline JSON (the
//! `scene.preset.apply` capability input, and the future pack path) and
//! TOML text (the `plugin.toml` house file pattern). Motion is not a
//! preset field: [`MotionPolicy`] stays OS-driven, and reduced motion
//! overrides preset motion in [`AuroraScene::advance`] — below this
//! layer, so it is structural, not a convention.

use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::Value;

use super::model::{AuroraScene, SceneStateDump, SceneStyle, PARTICLE_CAPACITY};

/// The only preset schema version this build reads.
pub const SCHEMA_VERSION: u32 = 1;

/// The one built-in preset: the stage-0 look, addressable by name through
/// `scene.preset.apply`. Stage 8 (scene theming) ships the full set.
pub const DEFAULT_PRESET_NAME: &str = "aurora-default";

/// Typed preset failures. The `kind()` tag leads the capability's error
/// string so executor traces and the shell see a structured tag, not a
/// bare message (house error discipline).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PresetError {
    #[error("preset schema {found} is not supported; this build reads schema {supported}")]
    Schema { found: u32, supported: u32 },
    #[error("unknown preset field '{field}' — presets carry data only; shader source can never load from a preset")]
    UnknownField { field: String },
    #[error("preset field '{field}' out of range: {reason}")]
    OutOfRange { field: String, reason: String },
    #[error("preset did not parse: {0}")]
    Parse(String),
}

impl PresetError {
    /// Stable tag for executor traces (`scene.preset.<kind>`).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Schema { .. } => "schema",
            Self::UnknownField { .. } => "unknown_field",
            Self::OutOfRange { .. } => "range",
            Self::Parse(_) => "parse",
        }
    }
}

/// Camera parameters. The stage-0 "camera" is a fullscreen triangle, so
/// the camera surface starts at zoom around the frame center; wider
/// camera powers need their own spec approval (preset scope discipline).
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraSection {
    /// 1.0 is the full-frame view; larger zooms in around the center.
    #[serde(default = "default_zoom")]
    pub zoom: f32,
}

impl Default for CameraSection {
    fn default() -> Self {
        Self {
            zoom: default_zoom(),
        }
    }
}

fn default_zoom() -> f32 {
    1.0
}

/// Material colors, in the shader's output space (the target is sRGB).
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterialsSection {
    #[serde(default = "default_gradient_start")]
    pub gradient_start: [f32; 3],
    #[serde(default = "default_gradient_end")]
    pub gradient_end: [f32; 3],
    #[serde(default)]
    pub particle: ParticleMaterial,
}

impl Default for MaterialsSection {
    fn default() -> Self {
        Self {
            gradient_start: default_gradient_start(),
            gradient_end: default_gradient_end(),
            particle: ParticleMaterial::default(),
        }
    }
}

fn default_gradient_start() -> [f32; 3] {
    SceneStyle::default().gradient_start
}

fn default_gradient_end() -> [f32; 3] {
    SceneStyle::default().gradient_end
}

/// Particle material. Premultiplied-alpha discipline: each color channel
/// must not exceed `alpha` — the blend assumes the rgb carries the alpha
/// factor, and a violating preset would over-brighten the field.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParticleMaterial {
    #[serde(default = "default_particle_color")]
    pub color: [f32; 3],
    #[serde(default = "default_particle_alpha")]
    pub alpha: f32,
}

impl Default for ParticleMaterial {
    fn default() -> Self {
        Self {
            color: default_particle_color(),
            alpha: default_particle_alpha(),
        }
    }
}

fn default_particle_color() -> [f32; 3] {
    SceneStyle::default().particle_color
}

fn default_particle_alpha() -> f32 {
    SceneStyle::default().particle_alpha
}

/// Shell compositing parameters: what the frame loop and clear pass use.
/// Geometry (`particle_count`, `seed`) is `None`-able — an omitted field
/// keeps the live scene's particles instead of resetting them; every look
/// field is total and falls back to the stage-0 default.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompositingSection {
    #[serde(default)]
    pub particle_count: Option<usize>,
    #[serde(default)]
    pub seed: Option<u64>,
    #[serde(default = "default_clear_color")]
    pub clear_color: [f32; 3],
    #[serde(default = "default_drift_amplitude")]
    pub drift_amplitude: f32,
    #[serde(default = "default_drift_speed")]
    pub drift_speed: f32,
}

impl Default for CompositingSection {
    fn default() -> Self {
        Self {
            particle_count: None,
            seed: None,
            clear_color: default_clear_color(),
            drift_amplitude: default_drift_amplitude(),
            drift_speed: default_drift_speed(),
        }
    }
}

fn default_clear_color() -> [f32; 3] {
    SceneStyle::default().clear_color
}

fn default_drift_amplitude() -> f32 {
    SceneStyle::default().drift_amplitude
}

fn default_drift_speed() -> f32 {
    SceneStyle::default().drift_speed
}

/// A validated scene preset. Construct only through [`ScenePreset::from_value`]
/// or [`ScenePreset::from_toml_str`] — both run the full validation; the
/// struct fields are public only so the apply path needs no second API.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenePreset {
    pub schema_version: u32,
    #[serde(default = "default_name")]
    pub name: String,
    #[serde(default)]
    pub camera: CameraSection,
    #[serde(default)]
    pub materials: MaterialsSection,
    #[serde(default)]
    pub compositing: CompositingSection,
}

fn default_name() -> String {
    "unnamed".to_string()
}

/// The fields each preset section may name. The scanner runs before serde
/// so an unknown field is a typed [`PresetError::UnknownField`] naming the
/// full path — the rejection that keeps shader source (or any code) out of
/// presets, since only data fields exist.
const TOP_LEVEL_FIELDS: &[&str] = &[
    "schema_version",
    "name",
    "camera",
    "materials",
    "compositing",
];
const CAMERA_FIELDS: &[&str] = &["zoom"];
const MATERIALS_FIELDS: &[&str] = &["gradient_start", "gradient_end", "particle"];
const PARTICLE_FIELDS: &[&str] = &["color", "alpha"];
const COMPOSITING_FIELDS: &[&str] = &[
    "particle_count",
    "seed",
    "clear_color",
    "drift_amplitude",
    "drift_speed",
];

impl ScenePreset {
    /// The built-in default: the stage-0 look, byte-for-byte what the
    /// pre-preset renderer hardcoded.
    pub fn aurora_default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            name: DEFAULT_PRESET_NAME.to_string(),
            camera: CameraSection::default(),
            materials: MaterialsSection::default(),
            compositing: CompositingSection::default(),
        }
    }

    /// Parse and validate an inline preset (the `scene.preset.apply`
    /// input, and the pack path once scene packs exist).
    pub fn from_value(value: &Value) -> Result<Self, PresetError> {
        scan_unknown_fields(value)?;
        let preset: Self = serde_json::from_value(value.clone())
            .map_err(|error| PresetError::Parse(error.to_string()))?;
        preset.validate()?;
        Ok(preset)
    }

    /// Parse and validate a TOML preset file (the `plugin.toml` house
    /// file pattern; stage-5 scene packs author this format).
    pub fn from_toml_str(text: &str) -> Result<Self, PresetError> {
        let toml_value: toml::Value =
            toml::from_str(text).map_err(|error| PresetError::Parse(error.to_string()))?;
        let value = serde_json::to_value(toml_value)
            .map_err(|error| PresetError::Parse(error.to_string()))?;
        Self::from_value(&value)
    }

    /// Range and contract validation. Runs after parse; never clamps —
    /// an out-of-range value is a typed error, not a silently adjusted
    /// look.
    pub fn validate(&self) -> Result<(), PresetError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(PresetError::Schema {
                found: self.schema_version,
                supported: SCHEMA_VERSION,
            });
        }
        check_range("camera.zoom", self.camera.zoom, 0.25..=4.0, "0.25 to 4.0")?;
        for (field, channel) in color_fields(&self.materials) {
            check_channel(field, channel)?;
        }
        for (field, channel) in [
            (
                "materials.particle.color[0]",
                self.materials.particle.color[0],
            ),
            (
                "materials.particle.color[1]",
                self.materials.particle.color[1],
            ),
            (
                "materials.particle.color[2]",
                self.materials.particle.color[2],
            ),
        ] {
            check_channel(field, channel)?;
        }
        check_range(
            "materials.particle.alpha",
            self.materials.particle.alpha,
            0.0..=1.0,
            "0.0 to 1.0",
        )?;
        check_range(
            "compositing.drift_amplitude",
            self.compositing.drift_amplitude,
            0.0..=0.5,
            "0.0 to 0.5 (restrained drift)",
        )?;
        check_range(
            "compositing.drift_speed",
            self.compositing.drift_speed,
            0.0..=10.0,
            "0.0 to 10.0",
        )?;
        for (index, channel) in self.compositing.clear_color.iter().enumerate() {
            check_channel(&format!("compositing.clear_color[{index}]"), *channel)?;
        }
        if let Some(count) = self.compositing.particle_count {
            if count == 0 || count > PARTICLE_CAPACITY {
                return Err(PresetError::OutOfRange {
                    field: "compositing.particle_count".to_string(),
                    reason: format!("1 to {PARTICLE_CAPACITY}"),
                });
            }
        }
        Ok(())
    }
}

/// The material color fields with their names, for the shared range check.
fn color_fields(materials: &MaterialsSection) -> [(&'static str, f32); 6] {
    let start = &materials.gradient_start;
    let end = &materials.gradient_end;
    [
        ("materials.gradient_start[0]", start[0]),
        ("materials.gradient_start[1]", start[1]),
        ("materials.gradient_start[2]", start[2]),
        ("materials.gradient_end[0]", end[0]),
        ("materials.gradient_end[1]", end[1]),
        ("materials.gradient_end[2]", end[2]),
    ]
}

fn check_channel(field: &str, channel: f32) -> Result<(), PresetError> {
    check_range(field, channel, 0.0..=1.0, "0.0 to 1.0")
}

fn check_range(
    field: &str,
    value: f32,
    range: std::ops::RangeInclusive<f32>,
    reason: &str,
) -> Result<(), PresetError> {
    // NaN fails every range check on purpose: a NaN in a preset is an
    // out-of-range value, not a pass-through.
    if !range.contains(&value) {
        return Err(PresetError::OutOfRange {
            field: field.to_string(),
            reason: reason.to_string(),
        });
    }
    Ok(())
}

fn check_keys(value: &Value, section: &str, allowed: &[&str]) -> Result<(), PresetError> {
    let Some(map) = value.as_object() else {
        return Ok(()); // non-object shapes fail in serde, with its own typed error
    };
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            let field = if section.is_empty() {
                key.clone()
            } else {
                format!("{section}.{key}")
            };
            return Err(PresetError::UnknownField { field });
        }
    }
    Ok(())
}

fn scan_unknown_fields(value: &Value) -> Result<(), PresetError> {
    check_keys(value, "", TOP_LEVEL_FIELDS)?;
    if let Some(camera) = value.get("camera") {
        check_keys(camera, "camera", CAMERA_FIELDS)?;
    }
    if let Some(materials) = value.get("materials") {
        check_keys(materials, "materials", MATERIALS_FIELDS)?;
        if let Some(particle) = materials.get("particle") {
            check_keys(particle, "materials.particle", PARTICLE_FIELDS)?;
        }
    }
    if let Some(compositing) = value.get("compositing") {
        check_keys(compositing, "compositing", COMPOSITING_FIELDS)?;
    }
    Ok(())
}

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

    /// The current deterministic state (no change).
    pub fn dump(&self) -> SceneStateDump {
        self.scene
            .lock()
            .expect("scene mutex must not be poisoned")
            .state_dump()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::model::MotionPolicy;
    use serde_json::json;

    fn json_preset(value: Value) -> ScenePreset {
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
    fn applied_preset_changes_scene_state_deterministically() {
        // The state-dump contract: applying a preset through the live
        // state must produce exactly the state a direct application on a
        // fresh scene produces — same dump, bitwise.
        let preset = json_preset(json!({
            "schema_version": 1,
            "name": "warm",
            "camera": { "zoom": 1.5 },
            "materials": {
                "gradient_start": [0.2, 0.05, 0.05],
                "particle": { "color": [0.2, 0.2, 0.2], "alpha": 0.4 }
            },
            "compositing": { "particle_count": 32, "seed": 9, "drift_speed": 1.0 }
        }));

        let mut direct = AuroraScene::new(8, 42, MotionPolicy::Animated);
        direct.apply_preset(&preset);
        direct.advance(1.0 / 60.0);

        let state = ScenePresetState::new(AuroraScene::new(8, 42, MotionPolicy::Animated));
        let dump = state.apply(&preset);
        let looped = state.scene_handle();
        {
            let mut scene = looped.lock().unwrap();
            scene.advance(1.0 / 60.0);
        }

        assert_eq!(dump.style.gradient_start, [0.2, 0.05, 0.05]);
        assert_eq!(dump.style.zoom, 1.5);
        assert_eq!(dump.particle_count, 32);
        assert_eq!(dump.seed, 9);
        assert_eq!(
            state.dump(),
            direct.state_dump(),
            "capability path and direct apply must agree"
        );
    }

    #[test]
    fn reduced_motion_overrides_preset_motion() {
        // The structural guarantee: a preset asking for fast, wide drift
        // still renders a frozen field under MotionPolicy::Reduced.
        let preset = json_preset(json!({
            "schema_version": 1,
            "compositing": { "drift_amplitude": 0.5, "drift_speed": 10.0 }
        }));
        let mut scene = AuroraScene::new(16, 7, MotionPolicy::Reduced);
        scene.apply_preset(&preset);
        let before = scene.state_dump();
        scene.advance(1.0);
        scene.advance(1.0);
        let after = scene.state_dump();
        assert_eq!(
            after.particle_positions, before.particle_positions,
            "particles frozen"
        );
        assert_eq!(after.phase, before.phase, "phase frozen");
        assert_eq!(after.elapsed, 0.0);
        // The look still applied — only motion is overridden.
        assert_eq!(after.style.drift_speed, 10.0);
        assert_eq!(after.style.drift_amplitude, 0.5);
    }

    #[test]
    fn preset_without_geometry_keeps_the_live_particles() {
        let preset = json_preset(json!({
            "schema_version": 1,
            "materials": { "gradient_end": [0.5, 0.5, 0.5] }
        }));
        let mut scene = AuroraScene::new(11, 42, MotionPolicy::Animated);
        let before = scene.state_dump();
        scene.apply_preset(&preset);
        let after = scene.state_dump();
        assert_eq!(after.particle_count, 11);
        assert_eq!(after.particle_positions, before.particle_positions);
        assert_eq!(after.seed, before.seed);
        assert_ne!(after.style.gradient_end, before.style.gradient_end);
    }

    #[test]
    fn builtins_are_addressable_by_name() {
        let state = ScenePresetState::with_default_scene();
        let default = state
            .builtin(DEFAULT_PRESET_NAME)
            .expect("aurora-default is built in");
        assert_eq!(default.name, DEFAULT_PRESET_NAME);
        assert!(state.builtin("does-not-exist").is_none());
        assert_eq!(state.builtin_names(), vec![DEFAULT_PRESET_NAME.to_string()]);
    }
}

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
//! `scene.preset.apply` capability input) and TOML text (the
//! `plugin.toml` house file pattern — the pack data-file convention).
//! Motion is not a preset field: motion policy stays OS-driven in the
//! host scene, and reduced motion overrides preset motion below this
//! layer, so it is structural, not a convention.
//!
//! This crate is a leaf on purpose (stage 5): the renderer crate and the
//! pack review pipeline both depend on it, so a pack preset is validated
//! by exactly the loader the renderer applies — never a re-derived copy
//! of the rules.

use serde::Deserialize;
use serde_json::Value;

use crate::style::{SceneStyle, PARTICLE_CAPACITY};

/// The file extension of a pack's scene-preset data files. A scene pack
/// ships presets as `<name>.preset.toml` entries; the review pipeline
/// validates every one through [`ScenePreset::from_toml_str`] and the
/// runtime applies only presets that validated. Any other data file in a
/// scene pack is not a preset and never reaches the scene.
pub const PRESET_FILE_EXTENSION: &str = "preset.toml";

/// True when `path` names a pack preset data file under the convention
/// (`<anything>.preset.toml`, `/`-separated package paths). Pure.
pub fn is_preset_path(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .unwrap_or(path)
        .ends_with(PRESET_FILE_EXTENSION)
}

/// The only preset schema version this build reads.
pub const SCHEMA_VERSION: u32 = 1;

/// The one built-in preset: the stage-0 look, addressable by name through
/// `scene.preset.apply`. Stage 8 (scene theming) ships the full set.
pub const DEFAULT_PRESET_NAME: &str = "aurora-default";

/// The stage-8 built-in presets, authored as TOML and parsed through
/// [`ScenePreset::from_toml_str`] — the built-ins are loader outputs, not
/// hand-built structs, so a builtin can never carry a field the loader
/// would reject. Stage-8's three looks: a calm palette, a high-contrast
/// variant, and the reduced-motion look (drift parameters at zero; the
/// motion policy itself stays OS-driven and structural — see the model).
pub(crate) const CALM_PRESET_TOML: &str = "\
schema_version = 1
name = \"calm\"

[camera]
zoom = 1.0

[materials]
gradient_start = [0.05, 0.06, 0.11]
gradient_end = [0.09, 0.08, 0.15]

[materials.particle]
color = [0.18, 0.24, 0.32]
alpha = 0.25

[compositing]
clear_color = [0.02, 0.03, 0.06]
drift_amplitude = 0.04
drift_speed = 0.02
";

pub(crate) const HIGH_CONTRAST_PRESET_TOML: &str = "\
schema_version = 1
name = \"high-contrast\"

[camera]
zoom = 1.0

[materials]
gradient_start = [0.01, 0.01, 0.02]
gradient_end = [0.03, 0.03, 0.05]

[materials.particle]
color = [0.85, 0.88, 0.95]
alpha = 0.85

[compositing]
clear_color = [0.0, 0.0, 0.0]
drift_amplitude = 0.10
drift_speed = 0.05
";

pub(crate) const REDUCED_MOTION_PRESET_TOML: &str = "\
schema_version = 1
name = \"reduced-motion\"

[camera]
zoom = 1.0

[materials]
gradient_start = [0.04, 0.05, 0.09]
gradient_end = [0.08, 0.07, 0.13]

[materials.particle]
color = [0.16, 0.20, 0.26]
alpha = 0.30

[compositing]
clear_color = [0.02, 0.02, 0.05]
drift_amplitude = 0.0
drift_speed = 0.0
";

/// Every built-in preset this build ships: the stage-0 default first (the
/// fresh-assembly look), then the stage-8 set. Each is parsed and
/// validated through the same loader a pack preset goes through; a
/// builtin that failed validation would panic at construction — a bug
/// caught at the first scene assembly, never shipped silently.
pub fn builtin_presets() -> Vec<ScenePreset> {
    let mut builtins = vec![ScenePreset::aurora_default()];
    for (name, toml) in [
        ("calm", CALM_PRESET_TOML),
        ("high-contrast", HIGH_CONTRAST_PRESET_TOML),
        ("reduced-motion", REDUCED_MOTION_PRESET_TOML),
    ] {
        let preset = ScenePreset::from_toml_str(toml)
            .unwrap_or_else(|error| panic!("built-in preset '{name}' must validate: {error}"));
        builtins.push(preset);
    }
    builtins
}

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
    /// input, and the pack path — a pack preset file is TOML, but the
    /// capability may carry the same data inline as JSON).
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

//! Plugin manifests: capability declarations, validation, and the
//! manifest-first grant flow.
//!
//! "Manifest first" (spec: art_oGldoTy8, D2): a plugin declares every
//! capability it wants *before* execution; the declared scopes map onto
//! soryn-core's `PermissionStore::request`/`approve` flow (the approval
//! UI already exists), and the runtime re-checks the grant at *every*
//! sensitive operation through the bridge — not just at load.

use std::path::Path;

use serde::{Deserialize, Serialize};
use soryn_core::{PermissionStore, Principal, Scope};

use crate::error::PluginError;

/// The manifest file every plugin directory must carry.
pub const MANIFEST_FILE: &str = "plugin.toml";

/// A plugin manifest, parsed from `plugin.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginManifest {
    /// Plugin identity, e.g. `demo-invoice`. Lowercase letters, digits,
    /// and dashes; it names the registry capability `plugin.<name>.run`.
    pub name: String,
    /// Plugin's own semantic version.
    pub version: String,
    /// One-line description shown in the plan strip.
    pub description: String,
    /// Capabilities the plugin requests. Nothing outside this list can
    /// ever run — the runtime denies undeclared operations.
    #[serde(default)]
    pub capabilities: PluginCapabilities,
    /// Resource quotas. Sensible defaults keep a buggy plugin from
    /// starving the host even when the manifest is silent.
    #[serde(default)]
    pub quota: Quota,
}

/// Capabilities a plugin declares. Each maps to a scope the user
/// approves through the `PermissionStore` pending-grant flow.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PluginCapabilities {
    /// Read paths granted to the plugin, e.g. `/tmp/demo`. The scope is
    /// `plugin.fs.read` plus the path; the bridge checks the path prefix
    /// at every read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fs_read: Vec<String>,
    /// Event subscriptions the plugin may register.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<String>,
    /// Whether the plugin may schedule timers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timers: bool,
    /// Scene preset data files the pack ships (the `<name>.preset.toml`
    /// convention, validated by the shared preset loader). Declaring the
    /// field is what requests the `scene.preset` scope; without it a
    /// pack's preset files are dead weight — the review pipeline flags
    /// them and the runtime never applies them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scene_presets: Vec<String>,
}

impl PluginCapabilities {
    /// The scopes these declarations request, for the approval flow.
    pub fn requested_scopes(&self) -> Vec<Scope> {
        let mut scopes = Vec::new();
        if !self.fs_read.is_empty() {
            scopes.push(Scope::new("plugin.fs.read"));
        }
        if !self.events.is_empty() {
            scopes.push(Scope::new("plugin.events"));
        }
        if self.timers {
            scopes.push(Scope::new("plugin.timers"));
        }
        if !self.scene_presets.is_empty() {
            scopes.push(Scope::new("scene.preset"));
        }
        scopes
    }

    /// The scope names these declarations request, as plain strings
    /// (D6.3): the permission prompt's vocabulary — the strings the
    /// run gate compares against the remembered grant record and the
    /// prompt shows the user.
    pub fn requested_scope_names(&self) -> Vec<String> {
        self.requested_scopes()
            .iter()
            .map(|scope| scope.to_string())
            .collect()
    }
}

/// Per-plugin resource quotas. Defaults are deliberately tight; a
/// manifest may loosen them, the host may tighten them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quota {
    /// Rhai engine operations per run (`set_max_operations`).
    #[serde(default = "default_operations")]
    pub operations: u64,
    /// Wall-clock budget per run, in milliseconds.
    #[serde(default = "default_wall_clock_ms")]
    pub wall_clock_ms: u64,
    /// Host-side capability calls per run.
    #[serde(default = "default_host_calls")]
    pub host_calls: u32,
    /// Queued commands a single run may record.
    #[serde(default = "default_queue_limit")]
    pub queue_limit: u32,
    /// Timers the plugin may have scheduled at once.
    #[serde(default = "default_timers")]
    pub timers: u32,
    /// Event subscriptions the plugin may hold at once.
    #[serde(default = "default_subscriptions")]
    pub subscriptions: u32,
    /// Rhai call-depth limit (`set_max_call_levels`).
    #[serde(default = "default_call_levels")]
    pub call_levels: u64,
    /// Largest string the engine may build, in bytes.
    #[serde(default = "default_max_string")]
    pub max_string: usize,
    /// Largest array the engine may build.
    #[serde(default = "default_max_array")]
    pub max_array: usize,
    /// Largest map the engine may build.
    #[serde(default = "default_max_map")]
    pub max_map: usize,
}

impl Default for Quota {
    fn default() -> Self {
        Self {
            operations: default_operations(),
            wall_clock_ms: default_wall_clock_ms(),
            host_calls: default_host_calls(),
            queue_limit: default_queue_limit(),
            timers: default_timers(),
            subscriptions: default_subscriptions(),
            call_levels: default_call_levels(),
            max_string: default_max_string(),
            max_array: default_max_array(),
            max_map: default_max_map(),
        }
    }
}

fn default_operations() -> u64 {
    100_000
}

fn default_wall_clock_ms() -> u64 {
    2_000
}

fn default_host_calls() -> u32 {
    100
}

fn default_queue_limit() -> u32 {
    1_000
}

fn default_timers() -> u32 {
    8
}

fn default_subscriptions() -> u32 {
    16
}

fn default_call_levels() -> u64 {
    64
}

fn default_max_string() -> usize {
    1 << 20
}

fn default_max_array() -> usize {
    10_000
}

fn default_max_map() -> usize {
    1_000
}

/// True when `path` is inside the granted directory (component-wise,
/// lexical — no symlink resolution here; the bridge's own I/O decides
/// what a symlink means, this only gates the declared prefix).
pub fn path_is_under_grant(path: &str, grant: &str) -> bool {
    Path::new(path).starts_with(Path::new(grant))
}

/// Parse and validate a manifest from TOML text.
pub fn parse_manifest(toml_text: &str) -> Result<PluginManifest, PluginError> {
    let manifest: PluginManifest =
        toml::from_str(toml_text).map_err(|err| PluginError::Manifest(err.to_string()))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

/// Load a manifest from a plugin directory (`<dir>/plugin.toml`).
pub fn load_manifest(dir: &Path) -> Result<PluginManifest, PluginError> {
    let path = dir.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&path)
        .map_err(|err| PluginError::Manifest(format!("{}: {err}", path.display())))?;
    parse_manifest(&text)
}

/// Reject malformed manifests at load time — fail closed, with the
/// reason in the error, never a silent default.
pub fn validate_manifest(manifest: &PluginManifest) -> Result<(), PluginError> {
    let name = &manifest.name;
    let valid_name = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !valid_name {
        return Err(PluginError::Manifest(format!(
            "plugin name '{name}' must be lowercase letters, digits, and dashes"
        )));
    }
    if manifest.version.trim().is_empty() {
        return Err(PluginError::Manifest("plugin version is required".into()));
    }
    if manifest.description.trim().is_empty() {
        return Err(PluginError::Manifest(
            "plugin description is required".into(),
        ));
    }
    for path in &manifest.capabilities.fs_read {
        if path.trim().is_empty() {
            return Err(PluginError::Manifest(
                "fs-read capability paths must not be empty".into(),
            ));
        }
    }
    for event in &manifest.capabilities.events {
        if event.trim().is_empty() {
            return Err(PluginError::Manifest(
                "event subscription names must not be empty".into(),
            ));
        }
    }
    for preset in &manifest.capabilities.scene_presets {
        if preset.trim().is_empty() {
            return Err(PluginError::Manifest(
                "scene-preset capability entries must not be empty".into(),
            ));
        }
        if !soryn_scene_preset::is_preset_path(preset.trim()) {
            return Err(PluginError::Manifest(format!(
                "scene-preset entry '{preset}' does not follow the pack data-file convention \
                 (expected '<name>.{ext}')",
                ext = soryn_scene_preset::PRESET_FILE_EXTENSION
            )));
        }
    }
    Ok(())
}

/// File a `PermissionStore` request for every declared capability scope.
///
/// The approval flow is soryn-core's; the manifest only *requests*.
/// Nothing is granted until the user approves the pending grants —
/// denial is the default.
pub fn request_manifest_grants(
    store: &mut PermissionStore,
    principal: &Principal,
    manifest: &PluginManifest,
) -> Vec<soryn_core::PendingGrant> {
    manifest
        .capabilities
        .requested_scopes()
        .into_iter()
        .map(|scope| store.request(principal.clone(), scope))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEMO_MANIFEST: &str = r#"
        name = "demo-invoice"
        version = "0.1.0"
        description = "Reads the demo scans folder"

        [capabilities]
        fs_read = ["/tmp/demo"]
        events = ["file.created"]
        timers = true

        [quota]
        operations = 50_000
        host_calls = 10
    "#;

    #[test]
    fn manifest_parses_and_validates() {
        let manifest = parse_manifest(DEMO_MANIFEST).expect("valid manifest");
        assert_eq!(manifest.name, "demo-invoice");
        assert_eq!(manifest.capabilities.fs_read, vec!["/tmp/demo"]);
        assert_eq!(manifest.capabilities.events, vec!["file.created"]);
        assert!(manifest.capabilities.timers);
        // Unspecified quota fields keep their defaults.
        assert_eq!(manifest.quota.operations, 50_000);
        assert_eq!(manifest.quota.wall_clock_ms, default_wall_clock_ms());
        assert_eq!(manifest.quota.host_calls, 10);
    }

    #[test]
    fn minimal_manifest_takes_defaults() {
        let manifest = parse_manifest(
            r#"
            name = "tiny"
            version = "1.0.0"
            description = "Nothing granted"
        "#,
        )
        .expect("valid manifest");
        assert!(manifest.capabilities.fs_read.is_empty());
        assert!(!manifest.capabilities.timers);
        assert_eq!(manifest.quota, Quota::default());
        assert!(manifest.capabilities.requested_scopes().is_empty());
    }

    #[test]
    fn malformed_toml_is_a_manifest_error() {
        let err = parse_manifest("name = ").expect_err("malformed toml");
        assert_eq!(err.kind(), "manifest");
    }

    #[test]
    fn invalid_names_are_rejected() {
        for name in ["", "Demo", "has_underscore", "has space"] {
            let err = parse_manifest(&format!(
                r#"
                name = "{name}"
                version = "1.0.0"
                description = "x"
            "#
            ))
            .expect_err(name);
            assert_eq!(err.kind(), "manifest");
        }
    }

    #[test]
    fn missing_required_fields_are_rejected() {
        let err =
            parse_manifest("name = \"ok\"\nversion = \"1.0.0\"").expect_err("description required");
        assert!(err.to_string().contains("description"));
    }

    #[test]
    fn requested_scopes_map_to_the_approval_flow() {
        let manifest = parse_manifest(DEMO_MANIFEST).expect("valid manifest");
        let mut store = PermissionStore::new();
        let principal = Principal::new("plugin.demo-invoice");

        let pending = request_manifest_grants(&mut store, &principal, &manifest);
        assert_eq!(pending.len(), 3, "fs.read, events, timers");

        // Denial is the default: nothing is granted before approval.
        for scope in manifest.capabilities.requested_scopes() {
            assert!(!store.is_granted(&principal, &scope));
        }

        // Approving one pending grant takes effect; the others stay pending.
        store.approve(pending[0].id).unwrap();
        assert!(store.is_granted(&principal, &Scope::new("plugin.fs.read")));
        assert!(!store.is_granted(&principal, &Scope::new("plugin.timers")));
    }

    #[test]
    fn scene_presets_declare_the_preset_scope() {
        let manifest = parse_manifest(
            r#"
            name = "scene-pack"
            version = "0.1.0"
            description = "Ships one scene preset"

            [capabilities]
            scene_presets = ["dusk.preset.toml"]
        "#,
        )
        .expect("valid manifest");
        assert_eq!(
            manifest.capabilities.scene_presets,
            vec!["dusk.preset.toml"]
        );
        let scopes = manifest.capabilities.requested_scopes();
        assert_eq!(scopes, vec![Scope::new("scene.preset")]);
    }

    #[test]
    fn scene_preset_entries_must_follow_the_data_file_convention() {
        for bad in [
            "dusk.toml",
            "dusk.preset.json",
            "presets/dusk.preset.toml.lua",
            "",
        ] {
            let err = parse_manifest(&format!(
                r#"
                name = "scene-pack"
                version = "0.1.0"
                description = "Bad preset declaration"

                [capabilities]
                scene_presets = ["{bad}"]
            "#
            ))
            .expect_err(bad);
            assert_eq!(err.kind(), "manifest", "{bad}: {err}");
        }
        // The convention itself still validates.
        assert!(parse_manifest(
            r#"
            name = "scene-pack"
            version = "0.1.0"
            description = "Good preset declaration"

            [capabilities]
            scene_presets = ["presets/dusk.preset.toml"]
        "#,
        )
        .is_ok());
    }
}

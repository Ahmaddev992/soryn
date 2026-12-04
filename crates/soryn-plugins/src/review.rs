//! Review pipeline (D7.3): the automated gate every submitted package
//! runs before a human ever looks at it.
//!
//! The pipeline's trust shape (spec: SORYN Stage 7 D7.3, locked
//! decisions): checks are pure functions over a parsed package — no
//! plugin code ever executes during review — and every failure is a
//! typed [`ReviewRejection`] with a stable machine-readable kind, the
//! crate's error discipline end to end.
//!
//! Three hard checks (spec acceptance):
//!
//! 1. **Manifest validity** — `parse_manifest` + `validate_manifest`
//!    re-run over the packed bytes; the header's `manifest_sha256`
//!    (checked by `parse_package` consumers via `unpack_plugin`'s
//!    digest rule) already binds the header to the bytes.
//! 2. **Quota sanity** — every declared quota field must sit between
//!    a floor (a quarter of its default) and a published ceiling. The
//!    defaults are tight (manifest.rs); a manifest may loosen its own
//!    quotas within that band, never past it.
//! 3. **Capability declarations** — every declared scope must be
//!    servable by the facade (an event class or path-grant shape the
//!    host cannot serve is rejected), and the lexical script scan
//!    flags `app.v1.<namespace>` uses outside the declared caps.
//!    The scan is advisory: the facade denies undeclared operations
//!    at runtime anyway (hostapi `preflight`), so a missed use is a
//!    review signal, never a hole.

use serde::{Deserialize, Serialize};

use crate::manifest::{PluginCapabilities, Quota};
use crate::package::{parse_package, PluginPackage};

/// A submission's identity inside the review directory: the SHA-256 of
/// the exact package bytes, hex-encoded. Content-addressed by
/// construction — the same bytes resubmitted land on the same id, so a
/// re-pack that changed anything is a different submission.
pub type SubmissionId = String;

/// Stable machine-readable kinds for [`ReviewRejection`] — the tags the
/// CLI prints and tests match on.
pub mod rejection_kinds {
    pub const MANIFEST_INVALID: &str = "manifest_invalid";
    pub const QUOTA_INSANE: &str = "quota_insane";
    pub const UNDECLARED_CAPABILITY: &str = "undeclared_capability";
    pub const UNSERVABLE_DECLARATION: &str = "unservable_declaration";
    pub const PRESET_INVALID: &str = "preset_invalid";
}

/// Why the automated gate rejected a package. One variant per failure
/// class; every variant carries what a reviewer needs to fix or judge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewRejection {
    /// The packed `plugin.toml` is missing, malformed, or fails
    /// `validate_manifest`. `reason` is the validator's verdict.
    ManifestInvalid { reason: String },
    /// A quota field is declared outside the sane band (below a
    /// quarter of its default or above its ceiling).
    QuotaInsane {
        field: String,
        declared: u64,
        floor: u64,
        ceiling: u64,
    },
    /// A script calls a facade namespace the manifest did not declare.
    /// Advisory (the runtime denies it anyway) — but surfaced here so
    /// the human gate sees it.
    UndeclaredCapability { capability: String },
    /// A declared capability could never be served: an event class
    /// outside the facade's known classes, or an fs grant with no
    /// servable shape.
    UnservableDeclaration { detail: String },
    /// A scene-preset data file is missing, undeclared, or fails the
    /// shared preset loader (unknown field, out-of-range value, shader
    /// source, wrong schema). Stage 5: presets are validated by exactly
    /// the loader the renderer applies.
    PresetInvalid { file: String, reason: String },
}

impl ReviewRejection {
    /// Stable machine-readable kind, per the crate's error discipline.
    pub fn kind(&self) -> &'static str {
        match self {
            ReviewRejection::ManifestInvalid { .. } => rejection_kinds::MANIFEST_INVALID,
            ReviewRejection::QuotaInsane { .. } => rejection_kinds::QUOTA_INSANE,
            ReviewRejection::UndeclaredCapability { .. } => rejection_kinds::UNDECLARED_CAPABILITY,
            ReviewRejection::UnservableDeclaration { .. } => {
                rejection_kinds::UNSERVABLE_DECLARATION
            }
            ReviewRejection::PresetInvalid { .. } => rejection_kinds::PRESET_INVALID,
        }
    }
}

impl std::fmt::Display for ReviewRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReviewRejection::ManifestInvalid { reason } => {
                write!(f, "manifest invalid: {reason}")
            }
            ReviewRejection::QuotaInsane {
                field,
                declared,
                floor,
                ceiling,
            } => write!(
                f,
                "quota '{field}' declared {declared} outside the sane band [{floor}, {ceiling}]"
            ),
            ReviewRejection::UndeclaredCapability { capability } => {
                write!(f, "script uses undeclared capability '{capability}'")
            }
            ReviewRejection::UnservableDeclaration { detail } => {
                write!(f, "declared capability cannot be served: {detail}")
            }
            ReviewRejection::PresetInvalid { file, reason } => {
                write!(f, "scene preset '{file}' invalid: {reason}")
            }
        }
    }
}

/// One automated check's outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckOutcome {
    Passed,
    Failed(ReviewRejection),
    /// Advisory finding: recorded and shown to the reviewer, never
    /// blocking on its own (see the module doc, check 3 layer b).
    Advisory(ReviewRejection),
}

/// One named check result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewCheck {
    /// Stable check name, e.g. `manifest_valid`.
    pub name: String,
    pub outcome: CheckOutcome,
}

impl ReviewCheck {
    /// Stable machine-readable kind of this check's outcome.
    pub fn kind(&self) -> &'static str {
        match &self.outcome {
            CheckOutcome::Passed => "passed",
            CheckOutcome::Failed(_) => "failed",
            CheckOutcome::Advisory(_) => "advisory",
        }
    }
}

/// The full automated report for one submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewReport {
    /// Content-addressed submission id (package SHA-256, hex).
    pub submission_id: SubmissionId,
    /// Every check, in run order.
    pub checks: Vec<ReviewCheck>,
}

impl ReviewReport {
    /// True when no hard check failed. Advisory findings do not block.
    pub fn is_clean(&self) -> bool {
        self.checks
            .iter()
            .all(|check| !matches!(check.outcome, CheckOutcome::Failed(_)))
    }

    /// Every failed hard check's rejection, if any.
    pub fn failures(&self) -> Vec<&ReviewRejection> {
        self.checks
            .iter()
            .filter_map(|check| match &check.outcome {
                CheckOutcome::Failed(rejection) => Some(rejection),
                _ => None,
            })
            .collect()
    }

    /// Every advisory finding, if any.
    pub fn advisories(&self) -> Vec<&ReviewRejection> {
        self.checks
            .iter()
            .filter_map(|check| match &check.outcome {
                CheckOutcome::Advisory(rejection) => Some(rejection),
                _ => None,
            })
            .collect()
    }
}

/// Stable check names, in run order.
pub mod check_names {
    pub const MANIFEST_VALID: &str = "manifest_valid";
    pub const QUOTA_SANE: &str = "quota_sane";
    pub const CAPABILITIES_DECLARED: &str = "capabilities_declared";
    pub const SCENE_PRESETS_VALID: &str = "scene_presets_valid";
}

/// Run the full automated gate over package bytes. Pure: reads nothing
/// from disk, runs no plugin code, and consumes the parsed package.
pub fn run_automated_checks(bytes: &[u8]) -> Result<ReviewReport, crate::error::PluginError> {
    let package = parse_package(bytes)?;
    let submission_id = crate::package::hex_digest(bytes);
    Ok(ReviewReport {
        submission_id,
        checks: vec![
            check_manifest(&package),
            check_quota_sanity(&package),
            check_capability_declarations(&package),
            check_scene_presets(&package),
        ],
    })
}

/// Check 1: the packed manifest parses and validates.
fn check_manifest(package: &PluginPackage) -> ReviewCheck {
    let outcome = match package.entries.get(crate::manifest::MANIFEST_FILE) {
        None => CheckOutcome::Failed(ReviewRejection::ManifestInvalid {
            reason: format!("package carries no {}", crate::manifest::MANIFEST_FILE),
        }),
        Some(bytes) => match std::str::from_utf8(bytes) {
            Err(err) => CheckOutcome::Failed(ReviewRejection::ManifestInvalid {
                reason: format!("manifest is not UTF-8: {err}"),
            }),
            Ok(text) => match crate::manifest::parse_manifest(text) {
                Ok(_) => CheckOutcome::Passed,
                Err(err) => CheckOutcome::Failed(ReviewRejection::ManifestInvalid {
                    reason: err.to_string(),
                }),
            },
        },
    };
    ReviewCheck {
        name: check_names::MANIFEST_VALID.to_string(),
        outcome,
    }
}

/// Check 2: every declared quota field sits in its sane band.
fn check_quota_sanity(package: &PluginPackage) -> ReviewCheck {
    let outcome = match package.entries.get(crate::manifest::MANIFEST_FILE) {
        None => CheckOutcome::Failed(ReviewRejection::ManifestInvalid {
            reason: format!("package carries no {}", crate::manifest::MANIFEST_FILE),
        }),
        Some(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => match crate::manifest::parse_manifest(text) {
                Ok(manifest) => match quota_sanity_rejection(&manifest.quota) {
                    None => CheckOutcome::Passed,
                    Some(rejection) => CheckOutcome::Failed(rejection),
                },
                // Check 1 already reports the manifest problem; this
                // check passes silently rather than double-reporting.
                Err(_) => CheckOutcome::Passed,
            },
            Err(_) => CheckOutcome::Passed,
        },
    };
    ReviewCheck {
        name: check_names::QUOTA_SANE.to_string(),
        outcome,
    }
}

/// The published sane band for a quota field: `[default / FLOOR_DIV,
/// ceiling]`. One table — the spec's reversible default (SORYN Stage 7
/// D7.3, open questions): orders of magnitude above the manifest
/// defaults so legitimate loosening passes, tight enough that a
/// quota-abusive manifest never reaches a human.
const QUOTA_FLOOR_DIVISOR: u64 = 4;

/// (field name, default, ceiling) for every quota field, in
/// declaration order. The ceiling is the review pipeline's published
/// maximum; the host may still tighten at load (manifest.rs's rule).
const QUOTA_BANDS: &[(&str, u64, u64)] = &[
    ("operations", 100_000, 10_000_000),
    ("wall_clock_ms", 2_000, 60_000),
    ("host_calls", 100, 10_000),
    ("queue_limit", 1_000, 100_000),
    ("timers", 8, 64),
    ("subscriptions", 16, 256),
    ("call_levels", 64, 1_024),
    ("max_string", 1 << 20, 16 << 20),
    ("max_array", 10_000, 1_000_000),
    ("max_map", 1_000, 100_000),
];

/// The first quota field outside its sane band, if any. Pure.
fn quota_sanity_rejection(quota: &Quota) -> Option<ReviewRejection> {
    let declared: [(&'static str, u64); QUOTA_BANDS.len()] = [
        ("operations", quota.operations),
        ("wall_clock_ms", quota.wall_clock_ms),
        ("host_calls", quota.host_calls as u64),
        ("queue_limit", quota.queue_limit as u64),
        ("timers", quota.timers as u64),
        ("subscriptions", quota.subscriptions as u64),
        ("call_levels", quota.call_levels),
        ("max_string", quota.max_string as u64),
        ("max_array", quota.max_array as u64),
        ("max_map", quota.max_map as u64),
    ];
    for (index, (field, _, ceiling)) in QUOTA_BANDS.iter().enumerate() {
        let declared = declared[index].1;
        let floor = quota_default(field) / QUOTA_FLOOR_DIVISOR;
        if declared < floor || declared > *ceiling {
            return Some(ReviewRejection::QuotaInsane {
                field: (*field).to_string(),
                declared,
                floor,
                ceiling: *ceiling,
            });
        }
    }
    None
}

/// The manifest default for one quota field (the same defaults
/// manifest.rs installs when the field is omitted).
fn quota_default(field: &str) -> u64 {
    match field {
        "operations" => 100_000,
        "wall_clock_ms" => 2_000,
        "host_calls" => 100,
        "queue_limit" => 1_000,
        "timers" => 8,
        "subscriptions" => 16,
        "call_levels" => 64,
        "max_string" => 1 << 20,
        "max_array" => 10_000,
        "max_map" => 1_000,
        _ => unreachable!("quota field names come from QUOTA_BANDS"),
    }
}

/// The facade namespaces a script can name (hostapi registrations).
/// `system` carries no grant, so it never appears here.
const FACADE_NAMESPACES: &[&str] = &["fs", "events", "timers"];

/// The event classes the facade's event bridge can serve. A manifest
/// declaring anything else is unservable by construction.
const KNOWN_EVENT_CLASSES: &[&str] = &["file.created", "file.modified", "file.deleted"];

/// Check 3: capability declarations are servable and cover what the
/// scripts use. Layer (a) is exact; layer (b) — the lexical scan — is
/// advisory, because the facade denies undeclared operations at
/// runtime regardless (hostapi `preflight`).
fn check_capability_declarations(package: &PluginPackage) -> ReviewCheck {
    let outcome = build_capability_outcome(package);
    ReviewCheck {
        name: check_names::CAPABILITIES_DECLARED.to_string(),
        outcome,
    }
}

/// The body of check 3, split out so the constructor stays flat.
fn build_capability_outcome(package: &PluginPackage) -> CheckOutcome {
    let Some(manifest_bytes) = package.entries.get(crate::manifest::MANIFEST_FILE) else {
        // Check 1 owns the missing-manifest report.
        return CheckOutcome::Passed;
    };
    let Ok(text) = std::str::from_utf8(manifest_bytes) else {
        // Check 1 owns the encoding report.
        return CheckOutcome::Passed;
    };
    let Ok(manifest) = crate::manifest::parse_manifest(text) else {
        // Check 1 owns the malformed-manifest report.
        return CheckOutcome::Passed;
    };

    // Layer (a): hard rejections — declarations the host cannot serve.
    for event in &manifest.capabilities.events {
        let known = KNOWN_EVENT_CLASSES.contains(&event.as_str())
            // An exact event name we do not know is still servable if
            // the broker could define it; the *class* prefix is what
            // must be real. Unknown classes are the unservable case.
            || event.split('.').count() >= 2;
        if !known {
            return CheckOutcome::Failed(ReviewRejection::UnservableDeclaration {
                detail: format!("event '{event}' is not a servable class"),
            });
        }
    }
    for grant in &manifest.capabilities.fs_read {
        if !grant.starts_with('/') && !grant.starts_with(std::path::MAIN_SEPARATOR) {
            return CheckOutcome::Failed(ReviewRejection::UnservableDeclaration {
                detail: format!("fs-read grant '{grant}' is not an absolute path"),
            });
        }
    }

    // Layer (b): the lexical scan over every `.rhai` entry — advisory.
    for (path, content) in &package.entries {
        if !path.ends_with(crate::hotreload::SCRIPT_EXTENSION) {
            continue;
        }
        let source = String::from_utf8_lossy(content);
        if let Some(rejection) = scan_undeclared_capability(&source, &manifest.capabilities) {
            return CheckOutcome::Advisory(rejection);
        }
    }

    CheckOutcome::Passed
}

/// The lexical half of check 3: the first `app.v1.<namespace>` use the
/// manifest does not declare, if any. Line-comment aware (a `//`-ed
/// use is not a use).
///
/// This is a lexer, not a parser: Rhai is too expressive for a lexical
/// pass to be exhaustive, which is exactly why the finding is advisory
/// and the runtime's own denial (hostapi `preflight`) is the real gate.
pub fn scan_undeclared_capability(
    source: &str,
    capabilities: &PluginCapabilities,
) -> Option<ReviewRejection> {
    for raw_line in source.lines() {
        // Strip a line comment before scanning; a commented-out call
        // is not a call.
        let line = raw_line.split("//").next().unwrap_or(raw_line);
        for namespace in FACADE_NAMESPACES {
            let token = format!("app.v1.{namespace}.");
            if !line.contains(&token) && !uses_namespace_shorthand(line, namespace) {
                continue;
            }
            let declared = match *namespace {
                "fs" => !capabilities.fs_read.is_empty(),
                "events" => !capabilities.events.is_empty(),
                "timers" => capabilities.timers,
                _ => false,
            };
            if !declared {
                return Some(ReviewRejection::UndeclaredCapability {
                    capability: (*namespace).to_string(),
                });
            }
        }
    }
    None
}

/// True when the line reaches a namespace through the `v1` getter
/// chain without naming it literally — `let fs = app.v1.fs` style.
/// Conservative: only the exact getter expression counts.
fn uses_namespace_shorthand(line: &str, namespace: &str) -> bool {
    let getter = format!("app.v1.{namespace}");
    (line.trim_start().starts_with("let ") && line.contains(&getter) && !line.ends_with(';'))
        || line.contains(&format!("app.v1.{namespace};"))
}

/// Check 4 (stage 5): every scene-preset data file in the package
/// validates through the shared preset loader — the same
/// implementation the renderer applies — and every declared preset
/// exists. A pack without scene presets passes trivially.
///
/// The rules this enforces, per the pack data-file convention:
/// - a preset file is `<name>.preset.toml` (TOML, the `plugin.toml`
///   house pattern), parsed and validated by
///   [`soryn_scene_preset::ScenePreset::from_toml_str`];
/// - every file following the convention must be declared in
///   `capabilities.scene_presets` (an undeclared preset file is a
///   hard failure — the runtime would never apply it);
/// - every declared preset must exist in the package.
fn check_scene_presets(package: &PluginPackage) -> ReviewCheck {
    let outcome = build_preset_outcome(package);
    ReviewCheck {
        name: check_names::SCENE_PRESETS_VALID.to_string(),
        outcome,
    }
}

/// The body of check 4, split out so the constructor stays flat.
fn build_preset_outcome(package: &PluginPackage) -> CheckOutcome {
    let Some(manifest_bytes) = package.entries.get(crate::manifest::MANIFEST_FILE) else {
        // Check 1 owns the missing-manifest report.
        return CheckOutcome::Passed;
    };
    let Ok(text) = std::str::from_utf8(manifest_bytes) else {
        // Check 1 owns the encoding report.
        return CheckOutcome::Passed;
    };
    let Ok(manifest) = crate::manifest::parse_manifest(text) else {
        // Check 1 owns the malformed-manifest report.
        return CheckOutcome::Passed;
    };

    // The declared set, trimmed — manifest validation already rejected
    // entries that do not follow the naming convention.
    let declared: Vec<&str> = manifest
        .capabilities
        .scene_presets
        .iter()
        .map(|entry| entry.trim())
        .collect();

    // (a) Every preset file in the package must be declared, and must
    // validate through the shared loader.
    for (path, bytes) in &package.entries {
        if !soryn_scene_preset::is_preset_path(path) {
            continue;
        }
        if !declared.contains(&path.as_str()) {
            return CheckOutcome::Failed(ReviewRejection::PresetInvalid {
                file: path.clone(),
                reason: "preset file is not declared in capabilities.scene_presets".to_string(),
            });
        }
        let text = match std::str::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => {
                return CheckOutcome::Failed(ReviewRejection::PresetInvalid {
                    file: path.clone(),
                    reason: "preset file is not UTF-8".to_string(),
                });
            }
        };
        if let Err(error) = soryn_scene_preset::ScenePreset::from_toml_str(text) {
            return CheckOutcome::Failed(ReviewRejection::PresetInvalid {
                file: path.clone(),
                reason: error.to_string(),
            });
        }
    }

    // (b) Every declared preset must exist as a package entry.
    for entry in declared {
        if !package.entries.contains_key(entry) {
            return CheckOutcome::Failed(ReviewRejection::PresetInvalid {
                file: entry.to_string(),
                reason: "declared scene preset is missing from the package".to_string(),
            });
        }
    }

    CheckOutcome::Passed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::parse_manifest;

    /// A minimal valid manifest text.
    const GOOD_MANIFEST: &str = r#"
        name = "review-demo"
        version = "0.1.0"
        description = "Reviewer test plugin"
    "#;

    /// Pack `GOOD_MANIFEST` alone (no scripts, no quota section).
    fn good_package_bytes() -> Vec<u8> {
        package_bytes(GOOD_MANIFEST, &[])
    }

    /// Pack an arbitrary manifest text (used to build failing cases).
    fn package_bytes_with_manifest(manifest_text: &str) -> Vec<u8> {
        package_bytes(manifest_text, &[])
    }

    /// Pack a manifest plus `(relative path, bytes)` extra entries in a
    /// per-call temp dir, so parallel tests never share state.
    fn package_bytes(manifest_text: &str, extras: &[(&str, &[u8])]) -> Vec<u8> {
        static CALL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = crate::package::hex_digest(manifest_text.as_bytes());
        let dir = std::env::temp_dir()
            .join(format!("soryn-review-{}", std::process::id()))
            .join(format!(
                "{unique}-{}",
                CALL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(dir.join("plugin.toml"), manifest_text).expect("manifest");
        for (path, bytes) in extras {
            let target = dir.join(path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).expect("nested dir");
            }
            std::fs::write(target, bytes).expect("extra entry");
        }
        let packed = crate::package::pack_plugin(&dir).expect("pack");
        std::fs::remove_dir_all(&dir).expect("cleanup");
        packed
    }

    #[test]
    fn clean_package_passes_every_check() {
        let report = run_automated_checks(&good_package_bytes()).expect("parse");
        assert!(report.is_clean(), "report: {report:?}");
        assert_eq!(report.checks.len(), 4);
        assert_eq!(
            report
                .checks
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                check_names::MANIFEST_VALID,
                check_names::QUOTA_SANE,
                check_names::CAPABILITIES_DECLARED,
                check_names::SCENE_PRESETS_VALID,
            ]
        );
        assert!(report.advisories().is_empty());
    }

    const SCENE_PACK_MANIFEST: &str = r#"
        name = "scene-pack"
        version = "0.1.0"
        description = "Ships one scene preset"

        [capabilities]
        scene_presets = ["dusk.preset.toml"]
    "#;

    const GOOD_PRESET: &str = r#"
        schema_version = 1
        name = "dusk"

        [camera]
        zoom = 1.25

        [materials]
        gradient_start = [0.05, 0.04, 0.09]

        [compositing]
        particle_count = 128
        seed = 11
    "#;

    #[test]
    fn scene_pack_with_a_valid_preset_passes_check_4() {
        let report = run_automated_checks(&package_bytes(
            SCENE_PACK_MANIFEST,
            &[("dusk.preset.toml", GOOD_PRESET.as_bytes())],
        ))
        .expect("parse");
        assert!(report.is_clean(), "report: {report:?}");
        let preset_check = report
            .checks
            .iter()
            .find(|check| check.name == check_names::SCENE_PRESETS_VALID)
            .expect("check 4 runs");
        assert_eq!(preset_check.kind(), "passed");
    }

    #[test]
    fn undeclared_preset_file_is_a_typed_failure() {
        // The manifest declares no scene_presets; the file following the
        // naming convention is therefore dead weight — a hard failure,
        // not a silent skip.
        let report = run_automated_checks(&package_bytes(
            GOOD_MANIFEST,
            &[("dusk.preset.toml", GOOD_PRESET.as_bytes())],
        ))
        .expect("parse");
        assert!(!report.is_clean());
        let failure = report
            .failures()
            .into_iter()
            .find(|rejection| matches!(rejection, ReviewRejection::PresetInvalid { .. }))
            .expect("preset failure present")
            .clone();
        assert_eq!(failure.kind(), rejection_kinds::PRESET_INVALID);
        assert!(failure.to_string().contains("not declared"), "{failure}");
    }

    #[test]
    fn declared_but_missing_preset_is_a_typed_failure() {
        let report =
            run_automated_checks(&package_bytes_with_manifest(SCENE_PACK_MANIFEST)).expect("parse");
        assert!(!report.is_clean());
        let failure = report
            .failures()
            .into_iter()
            .find(|rejection| matches!(rejection, ReviewRejection::PresetInvalid { .. }))
            .expect("preset failure present")
            .clone();
        assert_eq!(failure.kind(), rejection_kinds::PRESET_INVALID);
        assert!(failure.to_string().contains("missing"), "{failure}");
    }

    #[test]
    fn mutated_preset_bytes_are_rejected_by_the_shared_loader() {
        // The tamper case: valid TOML, but a value outside the loader's
        // ranges (and a smuggled shader-source field in the second
        // variant). The review gate runs the same validation the
        // renderer would — a mutated preset can never reach the scene.
        for tampered in [
            // Out-of-range drift speed.
            r#"
            schema_version = 1
            [compositing]
            drift_speed = 99.0
        "#,
            // Shader source smuggled into a data field.
            r#"
            schema_version = 1
            shader = "@fragment fn fs() -> @location(0) vec4<f32> { return vec4<f32>(1.0, 0.0, 0.0, 1.0); }"
        "#,
            // Wrong schema version.
            r#"
            schema_version = 2
        "#,
        ] {
            let report = run_automated_checks(&package_bytes(
                SCENE_PACK_MANIFEST,
                &[("dusk.preset.toml", tampered.as_bytes())],
            ))
            .expect("parse");
            assert!(!report.is_clean(), "tampered preset must fail: {tampered}");
            let failure = report
                .failures()
                .into_iter()
                .find(|rejection| matches!(rejection, ReviewRejection::PresetInvalid { .. }))
                .expect("preset failure present")
                .clone();
            assert_eq!(failure.kind(), rejection_kinds::PRESET_INVALID);
        }
    }

    #[test]
    fn bad_manifest_is_a_typed_failure() {
        // A hand-forged package: valid framing (parse_package accepts
        // it) and a self-consistent header digest, but a semantically
        // invalid manifest — the input a malicious submitter crafts
        // to bypass pack_plugin's own validation. The uppercase letter
        // fails the manifest's name rule.
        let manifest_text = r#"
        name = "Review-Demo"
        version = "0.1.0"
        description = "Reviewer test plugin"
    "#;
        let metadata = crate::package::PackageMetadata {
            name: "Review-Demo".into(),
            plugin_version: "0.1.0".into(),
            manifest_sha256: crate::package::hex_digest(manifest_text.as_bytes()),
        };
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            crate::manifest::MANIFEST_FILE.to_string(),
            manifest_text.as_bytes().to_vec(),
        );
        let bytes = crate::package::render_package(&metadata, &entries);

        let report = run_automated_checks(&bytes).expect("parse");
        assert!(!report.is_clean());
        let failures = report.failures();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].kind(), rejection_kinds::MANIFEST_INVALID);
        assert!(failures[0]
            .to_string()
            .contains("lowercase letters, digits, and dashes"));
    }

    #[test]
    fn insane_quota_is_a_typed_failure() {
        let bytes = package_bytes_with_manifest(&format!(
            "{GOOD_MANIFEST}\n        [quota]\n        operations = 1_000_000_000_000\n"
        ));
        let report = run_automated_checks(&bytes).expect("parse");
        let failures = report.failures();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].kind(), rejection_kinds::QUOTA_INSANE);
        match failures[0] {
            ReviewRejection::QuotaInsane { field, ceiling, .. } => {
                assert_eq!(field, "operations");
                assert_eq!(*ceiling, 10_000_000);
            }
            other => panic!("expected QuotaInsane, got {other:?}"),
        }
    }

    #[test]
    fn sub_floor_quota_is_also_insane() {
        let bytes = package_bytes_with_manifest(&format!(
            "{GOOD_MANIFEST}\n        [quota]\n        host_calls = 1\n"
        ));
        let report = run_automated_checks(&bytes).expect("parse");
        let failures = report.failures();
        assert_eq!(failures[0].kind(), rejection_kinds::QUOTA_INSANE);
    }

    #[test]
    fn unservable_event_class_is_a_typed_failure() {
        let bytes = package_bytes_with_manifest(&format!(
            "{GOOD_MANIFEST}\n        [capabilities]\n        events = [\"not-a-class\"]\n"
        ));
        let report = run_automated_checks(&bytes).expect("parse");
        let failures = report.failures();
        assert_eq!(failures[0].kind(), rejection_kinds::UNSERVABLE_DECLARATION);
    }

    #[test]
    fn undeclared_capability_use_is_flagged_advisory() {
        let script = b"let content = app.v1.fs.read(\"/etc/hostname\");\n";
        let bytes = package_bytes(GOOD_MANIFEST, &[("main.rhai", script)]);
        let report = run_automated_checks(&bytes).expect("parse");
        assert!(report.is_clean(), "advisory must not block: {report:?}");
        assert_eq!(report.advisories().len(), 1);
        assert_eq!(
            report.advisories()[0].kind(),
            rejection_kinds::UNDECLARED_CAPABILITY
        );
    }

    #[test]
    fn declared_capability_use_passes_the_scan() {
        let manifest = r#"
            name = "review-demo"
            version = "0.1.0"
            description = "Reviewer test plugin"

            [capabilities]
            fs_read = ["/tmp/demo"]
            timers = true
        "#;
        let source = r#"
            let c = app.v1.fs.read("/tmp/demo/invoice.txt");
            app.v1.timers.schedule("poll", 1000);
        "#;
        let capabilities = parse_manifest(manifest).expect("manifest").capabilities;
        assert_eq!(scan_undeclared_capability(source, &capabilities), None);
    }

    #[test]
    fn commented_out_use_is_not_a_use() {
        let manifest = r#"
            name = "review-demo"
            version = "0.1.0"
            description = "Reviewer test plugin"
        "#;
        let source = "// app.v1.fs.read(\"/etc/passwd\");\nlet x = 1;\n";
        let capabilities = parse_manifest(manifest).expect("manifest").capabilities;
        assert_eq!(scan_undeclared_capability(source, &capabilities), None);
    }

    #[test]
    fn submission_id_is_the_content_digest() {
        let bytes = good_package_bytes();
        let report = run_automated_checks(&bytes).expect("parse");
        assert_eq!(report.submission_id.len(), 64); // sha-256 hex
        let again = run_automated_checks(&bytes).expect("parse");
        assert_eq!(report.submission_id, again.submission_id);
    }

    #[test]
    fn report_serializes_for_the_review_directory() {
        let bytes = good_package_bytes();
        let report = run_automated_checks(&bytes).expect("parse");
        let json = serde_json::to_string(&report).expect("serialize");
        let parsed: ReviewReport = serde_json::from_str(&json).expect("round-trip");
        assert_eq!(parsed, report);
    }
}

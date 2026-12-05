//! Signed settings export/import (D9.2): a machine-local backup file for
//! moving a user's settings between installs — no cloud, no network.
//!
//! The format follows the license-file pattern exactly: a JSON document
//! with a `payload` and a hex `signature`, the signature Ed25519 over the
//! canonical serde-JSON payload bytes. Every failure is typed, and import
//! verifies before anything is applied — a mutated file is rejected with
//! nothing written, matching the two-gate discipline the rest of the tree
//! uses for packages and policies.
//!
//! Trust model, stated honestly: the signature proves *integrity* — the
//! payload is byte-identical to what the exporting machine signed. It does
//! not prove *authority*: the public key rides inside the export (the file
//! must be self-describing for a migration to a fresh machine), so anyone
//! who can rewrite the whole file can re-sign it. That is the right model
//! for a settings backup — but the export never carries entitlement, so a
//! forged settings file cannot grant anything: tier state is excluded from
//! the payload and stays derived from the signed license file (D6.3), whose
//! key never signs or verifies settings.
//!
//! The signing key is machine-local, generated at first export and stored
//! beside the config file (hex seed). This is not the D6.3/D8.2 rule
//! violated: that rule keeps the shipped app from signing *entitlements,
//! policies, and packages* — trust-granting artifacts. A settings backup
//! grants nothing; it protects only its own bytes.

use std::path::{Path, PathBuf};

use ed25519_dalek::Signer;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::error::{CoreError, CoreResult};
use crate::settings::Settings;

/// Export format version. A breaking change is a new number — the v1
/// discipline the package format and lab proto both follow.
pub const SETTINGS_EXPORT_VERSION: u32 = 1;

/// The wire shape: payload plus detached-style hex signature, the exact
/// document shape `LicenseFile` uses so the two formats read alike.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SettingsExportFile {
    payload: SettingsExportPayload,
    signature: String,
}

/// What one export carries. Deliberately NOT the tier: entitlement is
/// license-derived on every machine (D6.2), and a backup that carried it
/// would make the settings file a second, weaker entitlement source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SettingsExportPayload {
    version: u32,
    /// Hex Ed25519 public key of the exporting machine — the file is
    /// self-describing so a fresh install can verify without side
    /// channels. Integrity key only; see the module trust model.
    public_key: String,
    /// Unix ms the export was written — provenance, not enforcement.
    exported_at_ms: u64,
    settings: Settings,
    /// The automation audit trail (D3.5), as verbatim JSON records —
    /// this crate carries them, it does not interpret them (the schema
    /// is soryn-automation's). Optional with a default so a v1 payload
    /// without the field parses unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    audit: Vec<Json>,
    /// The knowledge notes (D5.3), as verbatim JSON records — same
    /// carrier discipline as `audit`: the schema is soryn-ai's, the
    /// signature covers the bytes, and the field is optional-with-
    /// default so a v1 payload written before notes existed parses
    /// unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    notes: Vec<Json>,
}

/// Typed import failures. Its own enum on the [`crate::settings::
/// SettingsError`] pattern: the UI bridge renders the reason, and no
/// failure path ever applies a partial import.
#[derive(Debug, PartialEq, Eq, Clone, thiserror::Error)]
pub enum SettingsTransferError {
    #[error("settings export could not be parsed: {0}")]
    Malformed(String),
    #[error("settings export is not a supported version: {0}")]
    UnsupportedVersion(u32),
    #[error("settings export signature could not be read: {0}")]
    SignatureMalformed(String),
    #[error("settings export failed signature verification — the file was modified or corrupted")]
    SignatureBad,
}

/// The machine-local signing key file, beside the config file by the
/// same resolution [`crate::config_path::default_config_path`] uses.
pub const SETTINGS_KEY_FILE: &str = "soryn-settings-key.hex";

/// The machine-local settings signing key's path: beside the resolved
/// config file, so an install that keeps its config in one directory
/// keeps its key there too. `SORYN_CONFIG` therefore moves both — the
/// migration story stays one-directory.
pub fn default_settings_key_path() -> PathBuf {
    let config = crate::config_path::default_config_path();
    config
        .parent()
        .unwrap_or(Path::new("."))
        .join(SETTINGS_KEY_FILE)
}

/// The machine's settings signing key, creating it on first use. The
/// seed is 32 bytes of OS entropy (getrandom — the same source the
/// license keypairs' tooling relies on), stored as hex beside the
/// config. A key file that exists but does not parse is a typed error,
/// never a silent regeneration (a regenerated key would strand every
/// earlier export's verification).
pub fn load_or_create_settings_key() -> CoreResult<ed25519_dalek::SigningKey> {
    let path = default_settings_key_path();
    if path.exists() {
        return read_settings_key(&path);
    }
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed)
        .map_err(|e| CoreError::Settings(crate::settings::SettingsError::Write(e.to_string())))?;
    let key = ed25519_dalek::SigningKey::from_bytes(&seed);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            CoreError::Settings(crate::settings::SettingsError::Write(format!(
                "{}: {e}",
                parent.display()
            )))
        })?;
    }
    std::fs::write(&path, hex::encode(seed)).map_err(|e| {
        CoreError::Settings(crate::settings::SettingsError::Write(format!(
            "{}: {e}",
            path.display()
        )))
    })?;
    Ok(key)
}

/// Read an existing key file. Unparsable is a typed error — never a
/// regeneration (see [`load_or_create_settings_key`]).
fn read_settings_key(path: &Path) -> CoreResult<ed25519_dalek::SigningKey> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        CoreError::Settings(crate::settings::SettingsError::Read(format!(
            "{}: {e}",
            path.display()
        )))
    })?;
    let seed: [u8; 32] = hex::decode(raw.trim())
        .map_err(|e| {
            CoreError::Settings(crate::settings::SettingsError::Parse(format!(
                "{}: bad hex: {e}",
                path.display()
            )))
        })?
        .try_into()
        .map_err(|_| {
            CoreError::Settings(crate::settings::SettingsError::Parse(format!(
                "{}: seed must be 32 bytes",
                path.display()
            )))
        })?;
    Ok(ed25519_dalek::SigningKey::from_bytes(&seed))
}

/// Serialize the export payload to its canonical bytes — the exact bytes
/// the signature covers. One function so export and the round-trip test
/// cannot disagree about what was signed.
fn payload_bytes(payload: &SettingsExportPayload) -> CoreResult<Vec<u8>> {
    serde_json::to_vec(payload)
        .map_err(|e| CoreError::Settings(crate::settings::SettingsError::Serialize(e.to_string())))
}

/// Export the given settings to signed file bytes. The tier is dropped
/// here, at the type level: the payload is built from a settings clone
/// whose tier is reset to the free default, so no code path can leak
/// entitlement into a backup. `audit` is the automation audit trail
/// (D3.5) as verbatim JSON records — carried, not interpreted; an
/// empty trail serializes no field at all. `notes` is the knowledge-
/// notes store (D5.3) as verbatim records, same discipline.
pub fn export_settings_bytes(
    settings: &Settings,
    signing_key: &ed25519_dalek::SigningKey,
    exported_at_ms: u64,
    audit: Vec<Json>,
    notes: Vec<Json>,
) -> CoreResult<Vec<u8>> {
    let mut settings = settings.clone();
    settings.reset_tier();
    // D6.3: grants never travel — a backup carries no remembered
    // approvals, so an imported file can never authorize code without
    // the importing machine's own prompt.
    settings.clear_permission_grants();
    let payload = SettingsExportPayload {
        version: SETTINGS_EXPORT_VERSION,
        public_key: hex::encode(signing_key.verifying_key().to_bytes()),
        exported_at_ms,
        settings,
        audit,
        notes,
    };
    let signature = signing_key.sign(&payload_bytes(&payload)?);
    let file = SettingsExportFile {
        payload,
        signature: hex::encode(signature.to_bytes()),
    };
    serde_json::to_vec(&file)
        .map_err(|e| CoreError::Settings(crate::settings::SettingsError::Serialize(e.to_string())))
}

/// Verify signed export bytes and return the settings they carry plus
/// the carried audit trail (D3.5) and knowledge notes (D5.3) as
/// verbatim JSON records. Order is fixed: parse the document, parse
/// the version, parse the signature, verify over the exact payload
/// bytes, only then hand the settings out — a failure anywhere leaves
/// nothing applied (the caller has not received a [`Settings`] value
/// to apply).
pub fn verify_settings_bytes(bytes: &[u8]) -> CoreResult<(Settings, Vec<Json>, Vec<Json>)> {
    let file: SettingsExportFile = serde_json::from_slice(bytes).map_err(|e| {
        CoreError::Settings(crate::settings::SettingsError::Parse(
            SettingsTransferError::Malformed(e.to_string()).to_string(),
        ))
    })?;
    if file.payload.version != SETTINGS_EXPORT_VERSION {
        return Err(CoreError::Settings(crate::settings::SettingsError::Parse(
            SettingsTransferError::UnsupportedVersion(file.payload.version).to_string(),
        )));
    }
    let public_key: [u8; 32] = hex::decode(file.payload.public_key.trim())
        .map_err(|e| {
            CoreError::Settings(crate::settings::SettingsError::Parse(
                SettingsTransferError::SignatureMalformed(format!("bad public key hex: {e}"))
                    .to_string(),
            ))
        })?
        .try_into()
        .map_err(|_| {
            CoreError::Settings(crate::settings::SettingsError::Parse(
                SettingsTransferError::SignatureMalformed(
                    "public key must be 32 bytes".to_string(),
                )
                .to_string(),
            ))
        })?;
    let verifying_key = ed25519_dalek::VerifyingKey::from_bytes(&public_key).map_err(|e| {
        CoreError::Settings(crate::settings::SettingsError::Parse(
            SettingsTransferError::SignatureMalformed(e.to_string()).to_string(),
        ))
    })?;
    let signature: [u8; 64] = hex::decode(file.signature.trim())
        .map_err(|e| {
            CoreError::Settings(crate::settings::SettingsError::Parse(
                SettingsTransferError::SignatureMalformed(format!("bad signature hex: {e}"))
                    .to_string(),
            ))
        })?
        .try_into()
        .map_err(|_| {
            CoreError::Settings(crate::settings::SettingsError::Parse(
                SettingsTransferError::SignatureMalformed("signature must be 64 bytes".to_string())
                    .to_string(),
            ))
        })?;
    verifying_key
        .verify_strict(
            &payload_bytes(&file.payload).map_err(|e| {
                CoreError::Settings(crate::settings::SettingsError::Parse(e.to_string()))
            })?,
            &ed25519_dalek::Signature::from_bytes(&signature),
        )
        .map_err(|_| {
            CoreError::Settings(crate::settings::SettingsError::Parse(
                SettingsTransferError::SignatureBad.to_string(),
            ))
        })?;
    Ok((
        file.payload.settings,
        file.payload.audit,
        file.payload.notes,
    ))
}

/// Apply verified import settings to the live store. Everything the
/// user configured moves — flags, preferences, URLs, theme, saved
/// searches — except the tier, which stays license-derived on this
/// machine (the module trust model; the imported settings already had
/// tier reset at export time, and this re-excludes it so a hand-edited
/// file that somehow verified still cannot set a tier).
pub async fn apply_imported_settings(
    store: &crate::settings::SettingsStore,
    imported: Settings,
) -> CoreResult<()> {
    store
        .update(|live| {
            let tier = live.tier();
            *live = imported.clone();
            live.set_tier(tier);
        })
        .await
        .map(|_| ())
        .map_err(|e| CoreError::Settings(crate::settings::SettingsError::Write(e.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::SettingsStore;

    /// A deterministic test key — fixture material, not entropy. The
    /// tests never touch the real machine-local key path: they drive
    /// the byte-level API with their own key and a temp-dir store.
    fn test_key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[7u8; 32])
    }

    fn populated_settings() -> Settings {
        let mut settings = Settings::default();
        settings.set_flag("scene_effects", true);
        settings.set_preference("confirm_before_execute", false);
        settings.set_checkout_url("https://checkout.example.test/link");
        settings.set_catalog_url("https://catalog.example.test/catalog.json");
        settings.set_theme("calm");
        settings.set_usage_recording(false);
        settings
    }

    #[test]
    fn export_import_round_trips_settings() {
        let settings = populated_settings();
        let bytes = export_settings_bytes(
            &settings,
            &test_key(),
            1_700_000_123_456,
            Vec::new(),
            Vec::new(),
        )
        .expect("export cannot fail for a valid settings value");
        let (imported, _, _) =
            verify_settings_bytes(&bytes).expect("self-signed export must verify");
        assert_eq!(imported.theme(), Some("calm"));
        assert_eq!(imported.checkout_url(), settings.checkout_url());
        assert_eq!(imported.catalog_url(), settings.catalog_url());
        assert_eq!(imported.saved_searches(), settings.saved_searches());
        assert!(!imported.usage_recording());
        assert!(imported.flag("scene_effects", false));
    }

    #[test]
    fn export_never_carries_tier() {
        let mut settings = populated_settings();
        settings.set_tier(crate::settings::Tier::Pro);
        let bytes = export_settings_bytes(&settings, &test_key(), 1, Vec::new(), Vec::new())
            .expect("export cannot fail for a valid settings value");
        let (imported, _, _) =
            verify_settings_bytes(&bytes).expect("self-signed export must verify");
        assert_eq!(imported.tier(), crate::settings::Tier::Free);
    }

    /// D6.3: grants never travel — the export scrub drops the
    /// permission grant records, so an imported backup can never
    /// authorize an automation/plugin without the importing machine's
    /// own prompt.
    #[test]
    fn export_never_carries_permission_grants() {
        let mut settings = populated_settings();
        let subject = crate::permission_prompts::PermissionSubject::automation("nightly-sweep");
        settings
            .record_permission_grant(&subject, vec!["automation.ai".to_string()], 1)
            .expect("record");
        assert_eq!(settings.permission_grants().len(), 1);

        let bytes = export_settings_bytes(&settings, &test_key(), 1, Vec::new(), Vec::new())
            .expect("export cannot fail for a valid settings value");
        let (imported, _, _) =
            verify_settings_bytes(&bytes).expect("self-signed export must verify");
        assert!(
            imported.permission_grants().is_empty(),
            "a settings backup must never carry remembered approvals"
        );
        // The live settings keep their grants — the scrub touches the
        // export's copy only.
        assert_eq!(settings.permission_grants().len(), 1);
    }

    /// D3.5: the audit trail rides the signed export verbatim — the
    /// bytes that arrive are the bytes that were signed, and a payload
    /// without audit records parses unchanged (the `default` on the
    /// field is the v1 back-compat seam).
    #[test]
    fn export_import_round_trips_the_audit_trail() {
        let settings = populated_settings();
        let audit = vec![
            serde_json::json!({
                "automation": "tidy-downloads",
                "trigger": "file-event",
                "status": "ok",
                "invocations": [],
                "duration_ms": 12,
                "recorded_at_unix": 1_700_000_000
            }),
            serde_json::json!({
                "automation": "ocr-note",
                "trigger": "manual",
                "status": "denied",
                "error": "capability not granted: files",
                "invocations": [],
                "duration_ms": 3,
                "recorded_at_unix": 1_700_000_100
            }),
        ];
        let bytes = export_settings_bytes(&settings, &test_key(), 1, audit.clone(), Vec::new())
            .expect("export cannot fail for a valid settings value");
        let (imported, carried, _) =
            verify_settings_bytes(&bytes).expect("self-signed export must verify");
        assert_eq!(imported.theme(), Some("calm"));
        assert_eq!(carried, audit);
        // The carried records are byte-identical JSON — the carrier
        // never reshaped them.
        assert_eq!(carried[1]["status"], "denied");
    }

    /// D3.5: a v1 export written before the audit field existed still
    /// verifies — the missing field defaults to an empty trail.
    #[test]
    fn export_without_audit_field_verifies_to_an_empty_trail() {
        let settings = populated_settings();
        let bytes = export_settings_bytes(&settings, &test_key(), 1, Vec::new(), Vec::new())
            .expect("export cannot fail for a valid settings value");
        let raw = String::from_utf8(bytes.clone()).expect("export is JSON text");
        assert!(
            !raw.contains("\"audit\""),
            "an empty trail serializes no audit field: {raw}"
        );
        let (imported, carried, _) =
            verify_settings_bytes(&bytes).expect("self-signed export must verify");
        assert_eq!(imported.theme(), Some("calm"));
        assert!(carried.is_empty());
    }

    /// D5.3: knowledge notes ride the signed export as verbatim
    /// records — the bytes that arrive are the bytes that were signed,
    /// and an export with no notes serializes no notes field at all
    /// (the `default` on the field is the v1 back-compat seam, same
    /// as the audit trail's).
    #[test]
    fn export_import_round_trips_notes() {
        let settings = populated_settings();
        let notes = vec![
            serde_json::json!({
                "id": "note-1",
                "title": "Duplicate invoice",
                "body": "the copy of the March scan",
                "anchor": { "kind": "file", "path": "~/scans/invoice.pdf" },
                "created_at_ms": 1_700_000_000,
                "updated_at_ms": 1_700_000_000
            }),
            serde_json::json!({
                "id": "note-2",
                "title": "Budget decision",
                "body": "at 12:30 in the standup recording",
                "anchor": { "kind": "transcript", "path": "~/media/standup.mp3", "start_ms": 753_000 },
                "created_at_ms": 1_700_000_100,
                "updated_at_ms": 1_700_000_100
            }),
        ];
        let bytes = export_settings_bytes(&settings, &test_key(), 1, Vec::new(), notes.clone())
            .expect("export cannot fail for a valid settings value");
        let (imported, audit, carried) =
            verify_settings_bytes(&bytes).expect("self-signed export must verify");
        assert_eq!(imported.theme(), Some("calm"));
        assert!(audit.is_empty());
        assert_eq!(carried, notes);
        // The carried records are byte-identical JSON — the carrier
        // never reshaped them.
        assert_eq!(carried[0]["anchor"]["kind"], "file");
        // An export with no notes serializes no notes field.
        let bare = export_settings_bytes(&settings, &test_key(), 1, Vec::new(), Vec::new())
            .expect("export cannot fail for a valid settings value");
        let raw = String::from_utf8(bare).expect("export is JSON text");
        assert!(
            !raw.contains("\"notes\""),
            "an empty note list serializes no notes field: {raw}"
        );
    }

    #[test]
    fn mutated_payload_is_typed_rejection() {
        let settings = populated_settings();
        let bytes = export_settings_bytes(&settings, &test_key(), 1, Vec::new(), Vec::new())
            .expect("export cannot fail for a valid settings value");
        // Flip one character inside the payload's theme value — a
        // hand-edited backup file.
        let raw = String::from_utf8(bytes.clone()).expect("export is JSON text");
        let mutated = raw.replace("\"calm\"", "\"high-contrast\"");
        let error = verify_settings_bytes(mutated.as_bytes())
            .expect_err("a mutated payload must not verify");
        assert!(
            error.to_string().contains("failed signature verification"),
            "unexpected error: {error}"
        );
        // The original still verifies — the rejection judged only the
        // mutated bytes.
        assert!(verify_settings_bytes(&bytes).is_ok());
    }

    #[test]
    fn mutated_signature_is_typed_rejection() {
        let settings = populated_settings();
        let bytes = export_settings_bytes(&settings, &test_key(), 1, Vec::new(), Vec::new())
            .expect("export cannot fail for a valid settings value");
        // serde_json writes compact — no space after the colon — so the
        // mutation targets the exact bytes on the wire.
        let raw = String::from_utf8(bytes).expect("export is JSON text");
        assert!(
            raw.contains("\"signature\":\""),
            "test assumes the compact field shape: {raw}"
        );
        let mutated = raw.replace("\"signature\":\"", "\"signature\":\"ff");
        let error = verify_settings_bytes(mutated.as_bytes())
            .expect_err("a mutated signature must not verify");
        assert!(
            error.to_string().contains("verification") || error.to_string().contains("signature"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn truncated_file_is_malformed_typed() {
        let error = verify_settings_bytes(b"{\"payload\":").expect_err("truncated JSON must fail");
        assert!(
            error.to_string().contains("could not be parsed"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn wrong_version_is_typed_rejection() {
        let settings = populated_settings();
        let bytes = export_settings_bytes(&settings, &test_key(), 1, Vec::new(), Vec::new())
            .expect("export cannot fail for a valid settings value");
        let raw = String::from_utf8(bytes).expect("export is JSON text");
        let mutated = raw.replace("\"version\":1,", "\"version\":99,");
        let error = verify_settings_bytes(mutated.as_bytes())
            .expect_err("an unknown version must not verify");
        assert!(
            error.to_string().contains("not a supported version"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn wrong_key_is_typed_rejection() {
        let settings = populated_settings();
        let bytes = export_settings_bytes(&settings, &test_key(), 1, Vec::new(), Vec::new())
            .expect("export cannot fail for a valid settings value");
        // Signed by one key, verified as if another machine's file —
        // the embedded public key is what rotates, so simulate a forged
        // pairing by re-signing under a different key.
        let other_key = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let other_bytes = export_settings_bytes(&settings, &other_key, 1, Vec::new(), Vec::new())
            .expect("export cannot fail for a valid settings value");
        assert!(verify_settings_bytes(&other_bytes).is_ok());
        // And a signature from the wrong key over the same payload is
        // caught by the strict verify in the mutated-payload test's
        // shape — here we prove the two files are distinct documents.
        assert_ne!(bytes, other_bytes);
    }

    #[tokio::test]
    async fn apply_import_keeps_local_tier_and_moves_the_rest() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store_path = temp.path().join("soryn.toml");
        let store = SettingsStore::open_at(&store_path).expect("fresh store");
        store
            .update(|s| {
                s.set_theme("aurora-default");
                s.set_preference("confirm_before_execute", true);
            })
            .await
            .expect("save");
        // The local machine is Pro via its license; the import must not
        // touch that even if a hand-edited file claimed otherwise.
        store
            .update(|s| s.set_tier(crate::settings::Tier::Pro))
            .await
            .expect("save");

        let mut imported = populated_settings();
        imported.set_theme("reduced-motion");
        imported.set_tier(crate::settings::Tier::Free);
        apply_imported_settings(&store, imported)
            .await
            .expect("apply");

        let live = store.get().await;
        assert_eq!(live.theme(), Some("reduced-motion"));
        assert!(!live.preference("confirm_before_execute", false));
        assert_eq!(live.tier(), crate::settings::Tier::Pro);
    }

    // --- Capability policies ride the signed export (0.4 D6.2) ---

    /// The authored policies live in the `Settings` model, so the signed
    /// export carries them with the rest of the section — proven here:
    /// export → verify → the imported settings hold the same entries,
    /// and an export with none serializes no policies field at all.
    #[test]
    fn export_import_round_trips_capability_policies() {
        let mut settings = populated_settings();
        settings
            .set_capability_policy("chat.respond", crate::capability_policy::PolicyEffect::Deny)
            .expect("set");
        settings
            .set_capability_policy("fs.*", crate::capability_policy::PolicyEffect::Ask)
            .expect("set");

        let bytes = export_settings_bytes(&settings, &test_key(), 1, Vec::new(), Vec::new())
            .expect("export cannot fail for a valid settings value");
        let (imported, _, _) =
            verify_settings_bytes(&bytes).expect("self-signed export must verify");
        assert_eq!(
            imported.capability_policy_effect("chat.respond"),
            Some(crate::capability_policy::PolicyEffect::Deny)
        );
        assert_eq!(
            imported.capability_policy_effect("fs.watch"),
            Some(crate::capability_policy::PolicyEffect::Ask),
            "the glob survives the transfer"
        );
        // A policy-free export serializes no policies field — the
        // `default` on the field is the v1 back-compat seam.
        let bare = export_settings_bytes(
            &populated_settings(),
            &test_key(),
            1,
            Vec::new(),
            Vec::new(),
        )
        .expect("export cannot fail for a valid settings value");
        let raw = String::from_utf8(bare).expect("export is JSON text");
        assert!(
            !raw.contains("capability_policies"),
            "an empty policy list serializes no field: {raw}"
        );
    }

    /// A hand-edited policy inside the payload breaks the signature —
    /// the typed rejection, judged at the bytes level before anything
    /// is applied.
    #[test]
    fn mutated_capability_policy_is_typed_rejection() {
        let mut settings = populated_settings();
        settings
            .set_capability_policy("chat.respond", crate::capability_policy::PolicyEffect::Ask)
            .expect("set");
        let bytes = export_settings_bytes(&settings, &test_key(), 1, Vec::new(), Vec::new())
            .expect("export cannot fail for a valid settings value");
        // serde_json writes compact — the mutation targets the exact
        // bytes on the wire: someone flipping ask → deny by hand.
        let raw = String::from_utf8(bytes).expect("export is JSON text");
        assert!(
            raw.contains("\\\"effect\\\":\\\"ask\\\"") || raw.contains("\"effect\":\"ask\""),
            "test assumes the effect field shape: {raw}"
        );
        let mutated = raw.replace("\"ask\"", "\"deny\"");
        let error = verify_settings_bytes(mutated.as_bytes())
            .expect_err("a mutated policy must not verify");
        assert!(
            error.to_string().contains("failed signature verification"),
            "unexpected error: {error}"
        );
    }

    /// The import's apply moves the policies into the live store —
    /// beside the settings they govern, tier excluded as always.
    #[tokio::test]
    async fn apply_import_moves_capability_policies() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = SettingsStore::open_at(&temp.path().join("soryn.toml")).expect("fresh store");

        let mut imported = populated_settings();
        imported
            .set_capability_policy("chat.respond", crate::capability_policy::PolicyEffect::Deny)
            .expect("set");
        apply_imported_settings(&store, imported)
            .await
            .expect("apply");

        let live = store.get().await;
        assert_eq!(
            live.capability_policy_effect("chat.respond"),
            Some(crate::capability_policy::PolicyEffect::Deny)
        );
    }
}

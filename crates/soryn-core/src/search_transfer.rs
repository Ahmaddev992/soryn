//! Signed saved-search snippets (D5.5): a focused export that moves the
//! user's saved searches — and their folder organization — between
//! machines, through the same signed-transfer discipline the settings
//! backup uses ([`crate::settings_transfer`]): a JSON document with a
//! `payload` and a hex Ed25519 `signature` over the canonical payload
//! bytes, verified before anything is applied, every failure typed.
//!
//! A snippet is deliberately not a settings backup: it carries only the
//! saved-search section (folders + searches), so sharing a search never
//! shares flags, preferences, URLs, theme, the audit trail, or the
//! indexed-folder list. The signature is made with the same machine-
//! local key the settings export uses
//! ([`crate::settings_transfer::load_or_create_settings_key`]) — one
//! key per install, one trust story to explain.
//!
//! Trust model, carried over honestly from the settings transfer: the
//! signature proves *integrity* — the payload is byte-identical to what
//! the exporting machine signed. It does not prove *authority* (the
//! self-describing public key rides inside the payload). A snippet
//! grants nothing: it composes into settings the receiving machine
//! already owns, carries no tier, no policy, and no capability grant,
//! and its members must pass the receiving store's own validation
//! before anything is applied.

use ed25519_dalek::Signer;
use serde::{Deserialize, Serialize};

use crate::error::CoreResult;
use crate::settings::{SavedSearch, SettingsStore};

/// Snippet format version. A breaking change is a new number — the v1
/// discipline the settings export and package formats both follow.
pub const SAVED_SEARCH_SNIPPET_VERSION: u32 = 1;

/// The wire shape: payload plus detached-style hex signature, the exact
/// document shape the settings export and `LicenseFile` use so all
/// three signed formats read alike.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SavedSearchSnippetFile {
    payload: SavedSearchSnippetPayload,
    signature: String,
}

/// What one snippet carries. Saved-search data only — no tier, no
/// policy, no other settings section (see the module trust model).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SavedSearchSnippetPayload {
    version: u32,
    /// Hex Ed25519 public key of the exporting machine — the file is
    /// self-describing so a fresh install can verify without side
    /// channels. Integrity key only.
    public_key: String,
    /// Unix ms the snippet was written — provenance, not enforcement.
    exported_at_ms: u64,
    /// The folder names the searches reference, in display order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    folders: Vec<String>,
    /// The saved searches, in display order.
    searches: Vec<SavedSearch>,
}

/// The verified content of a snippet, after signature checks — the
/// value [`apply_saved_search_snippet`] merges. Constructed only by
/// [`verify_saved_search_snippet_bytes`]: there is no public unchecked
/// constructor, so an unverified snippet cannot reach the import path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSearchSnippet {
    /// The carried folder names, in display order.
    pub folders: Vec<String>,
    /// The carried saved searches, in display order.
    pub searches: Vec<SavedSearch>,
}

/// Typed snippet failures — the
/// [`crate::settings_transfer::SettingsTransferError`] shape, named for
/// the snippet format. No failure path ever returns a snippet value.
#[derive(Debug, PartialEq, Eq, Clone, thiserror::Error)]
pub enum SavedSearchSnippetError {
    #[error("saved-search snippet could not be parsed: {0}")]
    Malformed(String),
    #[error("saved-search snippet could not be serialized: {0}")]
    Serialize(String),
    #[error("saved-search snippet is not a supported version: {0}")]
    UnsupportedVersion(u32),
    #[error("saved-search snippet signature could not be read: {0}")]
    SignatureMalformed(String),
    #[error(
        "saved-search snippet failed signature verification — the file was modified or corrupted"
    )]
    SignatureBad,
}

/// Serialize the snippet payload to its canonical bytes — the exact
/// bytes the signature covers. One function so export and the
/// round-trip tests cannot disagree about what was signed.
fn payload_bytes(payload: &SavedSearchSnippetPayload) -> Result<Vec<u8>, SavedSearchSnippetError> {
    serde_json::to_vec(payload).map_err(|e| SavedSearchSnippetError::Serialize(e.to_string()))
}

/// Export the given saved searches and their folders as signed snippet
/// bytes. Everything rides verbatim — the export is the store's own
/// display order, so the receiving machine inherits the organization,
/// not just the names. `signing_key` is the same machine-local key the
/// settings backup uses; the caller reads it from
/// [`crate::settings_transfer::load_or_create_settings_key`].
pub fn export_saved_search_snippet_bytes(
    searches: &[SavedSearch],
    folders: &[String],
    signing_key: &ed25519_dalek::SigningKey,
    exported_at_ms: u64,
) -> Result<Vec<u8>, SavedSearchSnippetError> {
    let payload = SavedSearchSnippetPayload {
        version: SAVED_SEARCH_SNIPPET_VERSION,
        public_key: hex::encode(signing_key.verifying_key().to_bytes()),
        exported_at_ms,
        folders: folders.to_vec(),
        searches: searches.to_vec(),
    };
    let signature = signing_key.sign(&payload_bytes(&payload)?);
    let file = SavedSearchSnippetFile {
        payload,
        signature: hex::encode(signature.to_bytes()),
    };
    serde_json::to_vec(&file).map_err(|e| SavedSearchSnippetError::Serialize(e.to_string()))
}

/// Verify signed snippet bytes and return the saved-search content they
/// carry. Order is fixed: parse the document, parse the version, parse
/// the signature, verify over the exact payload bytes, only then hand
/// the content out — a failure anywhere yields an error and nothing
/// else, so a rejected file can never reach the store.
pub fn verify_saved_search_snippet_bytes(
    bytes: &[u8],
) -> Result<SavedSearchSnippet, SavedSearchSnippetError> {
    let file: SavedSearchSnippetFile = serde_json::from_slice(bytes)
        .map_err(|e| SavedSearchSnippetError::Malformed(e.to_string()))?;
    if file.payload.version != SAVED_SEARCH_SNIPPET_VERSION {
        return Err(SavedSearchSnippetError::UnsupportedVersion(
            file.payload.version,
        ));
    }
    let public_key: [u8; 32] = hex::decode(file.payload.public_key.trim())
        .map_err(|e| {
            SavedSearchSnippetError::SignatureMalformed(format!("bad public key hex: {e}"))
        })?
        .try_into()
        .map_err(|_| {
            SavedSearchSnippetError::SignatureMalformed("public key must be 32 bytes".to_string())
        })?;
    let verifying_key = ed25519_dalek::VerifyingKey::from_bytes(&public_key)
        .map_err(|e| SavedSearchSnippetError::SignatureMalformed(e.to_string()))?;
    let signature: [u8; 64] = hex::decode(file.signature.trim())
        .map_err(|e| {
            SavedSearchSnippetError::SignatureMalformed(format!("bad signature hex: {e}"))
        })?
        .try_into()
        .map_err(|_| {
            SavedSearchSnippetError::SignatureMalformed("signature must be 64 bytes".to_string())
        })?;
    verifying_key
        .verify_strict(
            &payload_bytes(&file.payload)?,
            &ed25519_dalek::Signature::from_bytes(&signature),
        )
        .map_err(|_| SavedSearchSnippetError::SignatureBad)?;
    Ok(SavedSearchSnippet {
        folders: file.payload.folders,
        searches: file.payload.searches,
    })
}

/// Merge a verified snippet into the receiving machine's settings store
/// in one store update. Folders merge by name (existing folders keep
/// their position, new ones append); searches add by the store's
/// replace-by-name rule, so re-importing an updated snippet refreshes
/// the searches it carries without disturbing the rest of either list.
/// The merge runs through the store's own validation — a snippet member
/// the store would reject (a blank name or query) fails the whole
/// import, and nothing is applied.
pub async fn apply_saved_search_snippet(
    store: &SettingsStore,
    snippet: SavedSearchSnippet,
) -> CoreResult<()> {
    // Validation first, on a scratch clone: the store's update closure
    // is infallible by contract, so a snippet that would merge
    // invalidly is rejected before anything is applied — the same
    // two-step the bridge's save_search uses for input-derived checks.
    let mut scratch = store.get().await;
    scratch
        .merge_saved_search_snippet(&snippet.folders, &snippet.searches)
        .map_err(crate::error::CoreError::Settings)?;
    store
        .update(|s| {
            s.merge_saved_search_snippet(&snippet.folders, &snippet.searches)
                .expect("validated above: same rules, same input")
        })
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SettingsError, SAVED_SEARCH_FOLDERS_CAP};

    /// A deterministic test key — fixture material, not entropy (the
    /// settings-transfer tests' convention). The tests drive the
    /// byte-level API with their own keys and temp-dir stores; they
    /// never touch the real machine-local key path.
    fn test_key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[7u8; 32])
    }

    fn other_key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[9u8; 32])
    }

    fn sample_search(name: &str, query: &str, folder: Option<&str>) -> SavedSearch {
        SavedSearch {
            name: name.to_string(),
            query: query.to_string(),
            directory: None,
            content_type: None,
            after: None,
            folder: folder.map(str::to_string),
        }
    }

    fn snippet_fixture() -> (Vec<SavedSearch>, Vec<String>) {
        (
            vec![
                sample_search("invoices", "invoice total", Some("work")),
                sample_search("overdue", "invoice overdue", Some("work")),
                sample_search("notes", "type:note", None),
            ],
            vec!["work".to_string(), "personal".to_string()],
        )
    }

    #[test]
    fn snippet_export_import_round_trips() {
        let (searches, folders) = snippet_fixture();
        let bytes =
            export_saved_search_snippet_bytes(&searches, &folders, &test_key(), 1_700_000_123_456)
                .expect("export cannot fail for a valid fixture");
        let snippet =
            verify_saved_search_snippet_bytes(&bytes).expect("self-signed snippet must verify");
        assert_eq!(snippet.searches, searches);
        assert_eq!(snippet.folders, folders);
    }

    #[test]
    fn mutated_payload_is_typed_rejection() {
        let (searches, folders) = snippet_fixture();
        let bytes = export_saved_search_snippet_bytes(&searches, &folders, &test_key(), 1)
            .expect("export cannot fail for a valid fixture");
        // Flip one character inside a carried query — a hand-edited
        // snippet file.
        let raw = String::from_utf8(bytes.clone()).expect("snippet is JSON text");
        let mutated = raw.replace("invoice overdue", "invoice OVERDUE");
        let error = verify_saved_search_snippet_bytes(mutated.as_bytes())
            .expect_err("a mutated payload must not verify");
        assert_eq!(error, SavedSearchSnippetError::SignatureBad);
        // The original still verifies — the rejection judged only the
        // mutated bytes.
        assert!(verify_saved_search_snippet_bytes(&bytes).is_ok());
    }

    #[test]
    fn mutated_signature_is_typed_rejection() {
        let (searches, folders) = snippet_fixture();
        let bytes = export_saved_search_snippet_bytes(&searches, &folders, &test_key(), 1)
            .expect("export cannot fail for a valid fixture");
        // serde_json writes compact — no space after the colon — so the
        // mutation targets the exact bytes on the wire.
        let raw = String::from_utf8(bytes).expect("snippet is JSON text");
        assert!(
            raw.contains("\"signature\":\""),
            "test assumes the compact field shape: {raw}"
        );
        let mutated = raw.replace("\"signature\":\"", "\"signature\":\"ff");
        let error = verify_saved_search_snippet_bytes(mutated.as_bytes())
            .expect_err("a mutated signature must not verify");
        assert!(
            matches!(
                error,
                SavedSearchSnippetError::SignatureBad
                    | SavedSearchSnippetError::SignatureMalformed(_)
            ),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn truncated_file_is_malformed_typed() {
        let error = verify_saved_search_snippet_bytes(b"{\"payload\":")
            .expect_err("truncated JSON must fail");
        assert!(
            matches!(error, SavedSearchSnippetError::Malformed(_)),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn wrong_version_is_typed_rejection() {
        let (searches, folders) = snippet_fixture();
        let bytes = export_saved_search_snippet_bytes(&searches, &folders, &test_key(), 1)
            .expect("export cannot fail for a valid fixture");
        let raw = String::from_utf8(bytes).expect("snippet is JSON text");
        let mutated = raw.replace("\"version\":1,", "\"version\":99,");
        let error = verify_saved_search_snippet_bytes(mutated.as_bytes())
            .expect_err("an unknown version must not verify");
        assert_eq!(error, SavedSearchSnippetError::UnsupportedVersion(99));
    }

    #[test]
    fn empty_snippet_serializes_no_folder_field() {
        let bytes = export_saved_search_snippet_bytes(&[], &[], &test_key(), 1)
            .expect("export cannot fail for a valid fixture");
        let raw = String::from_utf8(bytes.clone()).expect("snippet is JSON text");
        assert!(
            !raw.contains("\"folders\""),
            "an empty folder list serializes no field: {raw}"
        );
        let snippet =
            verify_saved_search_snippet_bytes(&bytes).expect("self-signed snippet must verify");
        assert!(snippet.folders.is_empty());
        assert!(snippet.searches.is_empty());
    }

    #[tokio::test]
    async fn snippet_import_merges_into_a_fresh_machine() {
        let (searches, folders) = snippet_fixture();
        let bytes = export_saved_search_snippet_bytes(&searches, &folders, &test_key(), 1)
            .expect("export cannot fail for a valid fixture");
        let snippet =
            verify_saved_search_snippet_bytes(&bytes).expect("self-signed snippet must verify");

        // The receiving machine: a fresh store, its own settings, no
        // saved searches yet.
        let temp = tempfile::tempdir().expect("tempdir");
        let store = crate::settings::SettingsStore::open_at(&temp.path().join("soryn.toml"))
            .expect("fresh store");
        store.update(|s| s.set_theme("calm")).await.expect("save");

        apply_saved_search_snippet(&store, snippet)
            .await
            .expect("clean snippet applies");

        let live = store.get().await;
        assert_eq!(live.saved_search_folders(), ["work", "personal"]);
        assert_eq!(live.saved_searches().len(), 3);
        assert_eq!(live.saved_searches()[0].name, "invoices");
        assert_eq!(live.saved_searches()[0].folder.as_deref(), Some("work"));
        // The receiving machine's own settings survive the merge — a
        // snippet composes into them, never replaces them.
        assert_eq!(live.theme(), Some("calm"));
    }

    #[tokio::test]
    async fn reimport_refreshes_carried_searches_without_duplicating() {
        let (searches, folders) = snippet_fixture();
        let bytes = export_saved_search_snippet_bytes(&searches, &folders, &test_key(), 1)
            .expect("export cannot fail for a valid fixture");
        let snippet =
            verify_saved_search_snippet_bytes(&bytes).expect("self-signed snippet must verify");
        let temp = tempfile::tempdir().expect("tempdir");
        let store = crate::settings::SettingsStore::open_at(&temp.path().join("soryn.toml"))
            .expect("fresh store");
        apply_saved_search_snippet(&store, snippet.clone())
            .await
            .expect("first import");
        apply_saved_search_snippet(&store, snippet)
            .await
            .expect("second import");

        let live = store.get().await;
        assert_eq!(
            live.saved_searches().len(),
            3,
            "replace-by-name: a re-import refreshes, never duplicates"
        );
        assert_eq!(live.saved_search_folders().len(), 2);
    }

    #[tokio::test]
    async fn snippet_with_an_invalid_member_is_rejected_and_applies_nothing() {
        let (mut searches, folders) = snippet_fixture();
        // A snippet signed by a machine that crafted an invalid member:
        // integrity is fine, the receiving store's validation is the
        // second gate.
        searches.push(sample_search("", "blank name", None));
        let bytes = export_saved_search_snippet_bytes(&searches, &folders, &test_key(), 1)
            .expect("export cannot fail for a valid fixture");
        let snippet =
            verify_saved_search_snippet_bytes(&bytes).expect("self-signed snippet must verify");
        let temp = tempfile::tempdir().expect("tempdir");
        let store = crate::settings::SettingsStore::open_at(&temp.path().join("soryn.toml"))
            .expect("fresh store");

        let error = apply_saved_search_snippet(&store, snippet)
            .await
            .expect_err("an invalid member fails the whole import");
        assert!(
            error.to_string().contains("invalid saved search"),
            "unexpected error: {error}"
        );

        // Nothing applied: the store is byte-for-byte as it was.
        let live = store.get().await;
        assert!(live.saved_searches().is_empty());
        assert!(live.saved_search_folders().is_empty());
    }

    #[test]
    fn folder_cap_overflow_is_a_typed_error_on_merge() {
        let mut settings = crate::settings::Settings::default();
        let folders: Vec<String> = (0..SAVED_SEARCH_FOLDERS_CAP)
            .map(|i| format!("folder-{i}"))
            .collect();
        let result = settings.merge_saved_search_snippet(&folders, &[]);
        assert!(result.is_ok(), "exactly at the cap merges: {result:?}");
        let error = settings
            .merge_saved_search_snippet(&["one-too-many".to_string()], &[])
            .expect_err("past the cap is a typed error");
        assert!(
            matches!(error, SettingsError::InvalidSearchFolder(_)),
            "unexpected error: {error}"
        );
    }

    /// A snippet exported under a different key is a distinct document;
    /// both verify against their own embedded keys. (Integrity, not
    /// authority — the key rides in the file; see the module trust
    /// model. The test pins that the two files are distinct bytes.)
    #[test]
    fn snippets_from_different_machines_are_distinct_documents() {
        let (searches, folders) = snippet_fixture();
        let mine = export_saved_search_snippet_bytes(&searches, &folders, &test_key(), 1)
            .expect("export cannot fail for a valid fixture");
        let theirs = export_saved_search_snippet_bytes(&searches, &folders, &other_key(), 1)
            .expect("export cannot fail for a valid fixture");
        assert!(verify_saved_search_snippet_bytes(&mine).is_ok());
        assert!(verify_saved_search_snippet_bytes(&theirs).is_ok());
        assert_ne!(mine, theirs);
    }
}

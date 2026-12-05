//! Signed notes export/import and the markdown interchange format
//! (D1.7). Two transports, one content model ([`crate::notes::Note`]):
//!
//! **The signed snippet** moves notes machine-to-machine through the
//! same signed-transfer discipline the settings backup
//! ([`soryn_core::settings_transfer`]) and the saved-search snippets
//! ([`soryn_core::search_transfer`]) use: a JSON document with a
//! `payload` and a hex Ed25519 `signature` over the canonical payload
//! bytes, verified before anything is applied, every failure typed.
//! It is deliberately *focused* — a notebook's notes only — so sharing
//! a notebook never shares settings, the audit trail, or any other
//! store. Per-notebook export is the scoping unit: the caller picks
//! the notebook ([`crate::notes::NoteStore::list_in_notebook`]), and
//! the payload names it so the receiving side knows what it imported.
//!
//! **The markdown format** is the human-readable interchange: one note
//! as one markdown document with a deterministic metadata header
//! (id, timestamps, tags, notebook, anchor) followed by the body
//! verbatim. It exists so notes can leave and return without the
//! signed channel — a paste into an editor, a synced folder — while
//! round-tripping every field. The writer is pure and byte-exact
//! (the golden test pins the shape); the parser rejects anything it
//! cannot turn back into the exact same note, typed.
//!
//! Trust model, identical to the settings transfer: the signature
//! proves *integrity* — the payload is byte-identical to what the
//! exporting machine signed. It does not prove *authority* (the
//! self-describing public key rides inside the payload). A snippet
//! grants nothing: its notes merge into the receiving store under the
//! store's own merge rule (duplicate id keeps the local note), and no
//! path here touches the network.

use ed25519_dalek::Signer;
use serde::{Deserialize, Serialize};

use crate::notes::{Note, NoteAnchor};

/// Snippet format version. A breaking change is a new number — the v1
/// discipline the settings export and package formats both follow.
pub const NOTES_SNIPPET_VERSION: u32 = 1;

/// The wire shape: payload plus detached-style hex signature, the exact
/// document shape the settings export and `LicenseFile` use so all
/// signed formats read alike.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct NotesSnippetFile {
    payload: NotesSnippetPayload,
    signature: String,
}

/// What one snippet carries. Notes for at most one notebook — the
/// scoping unit named in the payload — and nothing else (see the
/// module trust model).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct NotesSnippetPayload {
    version: u32,
    /// Hex Ed25519 public key of the exporting machine — the file is
    /// self-describing so a fresh install can verify without side
    /// channels. Integrity key only.
    public_key: String,
    /// Unix ms the snippet was written — provenance, not enforcement.
    exported_at_ms: u64,
    /// The notebook the notes belong to; `None` is the uncategorized
    /// notebook. Every carried note's own `notebook` field agrees with
    /// this (the export filter guarantees it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notebook: Option<String>,
    /// The notes, in the store's stable id order.
    notes: Vec<Note>,
}

/// The verified content of a snippet, after signature checks — the
/// value [`apply_notes_snippet`] merges. Constructed only by
/// [`verify_notes_snippet_bytes`]: there is no public unchecked
/// constructor, so an unverified snippet cannot reach the import path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotesSnippet {
    /// The notebook the notes belong to (`None` = uncategorized).
    pub notebook: Option<String>,
    /// The carried notes, in the store's stable id order.
    pub notes: Vec<Note>,
}

/// Typed snippet failures — the
/// [`soryn_core::settings_transfer::SettingsTransferError`] shape,
/// named for the snippet format. No failure path ever returns a
/// snippet value.
#[derive(Debug, PartialEq, Eq, Clone, thiserror::Error)]
pub enum NotesSnippetError {
    #[error("notes snippet could not be parsed: {0}")]
    Malformed(String),
    #[error("notes snippet could not be serialized: {0}")]
    Serialize(String),
    #[error("notes snippet is not a supported version: {0}")]
    UnsupportedVersion(u32),
    #[error("notes snippet signature could not be read: {0}")]
    SignatureMalformed(String),
    #[error("notes snippet failed signature verification — the file was modified or corrupted")]
    SignatureBad,
}

/// Serialize the snippet payload to its canonical bytes — the exact
/// bytes the signature covers. One function so export and the
/// round-trip tests cannot disagree about what was signed.
fn payload_bytes(payload: &NotesSnippetPayload) -> Result<Vec<u8>, NotesSnippetError> {
    serde_json::to_vec(payload).map_err(|e| NotesSnippetError::Serialize(e.to_string()))
}

/// Export the given notes as signed snippet bytes. The caller scopes
/// the export (`NoteStore::list_in_notebook` for a notebook, `list`
/// for everything); the payload records the notebook name so the
/// receiving side knows what it imported. `signing_key` is the same
/// machine-local key the settings backup uses; the caller reads it
/// from `soryn_core::settings_transfer::load_or_create_settings_key`.
pub fn export_notes_snippet_bytes(
    notes: &[Note],
    notebook: Option<&str>,
    signing_key: &ed25519_dalek::SigningKey,
    exported_at_ms: u64,
) -> Result<Vec<u8>, NotesSnippetError> {
    let payload = NotesSnippetPayload {
        version: NOTES_SNIPPET_VERSION,
        public_key: hex::encode(signing_key.verifying_key().to_bytes()),
        exported_at_ms,
        notebook: notebook.map(str::to_owned),
        notes: notes.to_vec(),
    };
    let signature = signing_key.sign(&payload_bytes(&payload)?);
    let file = NotesSnippetFile {
        payload,
        signature: hex::encode(signature.to_bytes()),
    };
    serde_json::to_vec(&file).map_err(|e| NotesSnippetError::Serialize(e.to_string()))
}

/// Verify signed snippet bytes and return the notes content they
/// carry. Order is fixed: parse the document, parse the version, parse
/// the signature, verify over the exact payload bytes, only then hand
/// the content out — a failure anywhere yields an error and nothing
/// else, so a rejected file can never reach the store.
pub fn verify_notes_snippet_bytes(bytes: &[u8]) -> Result<NotesSnippet, NotesSnippetError> {
    let file: NotesSnippetFile =
        serde_json::from_slice(bytes).map_err(|e| NotesSnippetError::Malformed(e.to_string()))?;
    if file.payload.version != NOTES_SNIPPET_VERSION {
        return Err(NotesSnippetError::UnsupportedVersion(file.payload.version));
    }
    let public_key: [u8; 32] = hex::decode(file.payload.public_key.trim())
        .map_err(|e| NotesSnippetError::SignatureMalformed(format!("bad public key hex: {e}")))?
        .try_into()
        .map_err(|_| {
            NotesSnippetError::SignatureMalformed("public key must be 32 bytes".to_string())
        })?;
    let verifying_key = ed25519_dalek::VerifyingKey::from_bytes(&public_key)
        .map_err(|e| NotesSnippetError::SignatureMalformed(e.to_string()))?;
    let signature: [u8; 64] = hex::decode(file.signature.trim())
        .map_err(|e| NotesSnippetError::SignatureMalformed(format!("bad signature hex: {e}")))?
        .try_into()
        .map_err(|_| {
            NotesSnippetError::SignatureMalformed("signature must be 64 bytes".to_string())
        })?;
    verifying_key
        .verify_strict(
            &payload_bytes(&file.payload)?,
            &ed25519_dalek::Signature::from_bytes(&signature),
        )
        .map_err(|_| NotesSnippetError::SignatureBad)?;
    Ok(NotesSnippet {
        notebook: file.payload.notebook,
        notes: file.payload.notes,
    })
}

/// Merge a verified snippet into the receiving store. The signature
/// was already checked — this is the only way a snippet reaches the
/// store — and the merge itself is the store's own rule
/// ([`crate::notes::NoteStore::import_notes`]): duplicate id keeps the
/// local note, everything else is inserted and indexed. Returns the
/// count restored.
pub fn apply_notes_snippet(
    store: &crate::notes::NoteStore,
    service: &crate::capability::SearchService,
    snippet: NotesSnippet,
) -> usize {
    store.import_notes(service, &snippet.notes)
}

/// Typed markdown interchange failures: the writer refuses a note it
/// could not render losslessly; the parser refuses text it could not
/// turn back into the same note. No failure path returns a partial
/// note.
#[derive(Debug, PartialEq, Eq, Clone, thiserror::Error)]
pub enum NotesMarkdownError {
    #[error("note cannot be written as markdown losslessly: {0}")]
    Write(String),
    #[error("note markdown could not be parsed: {0}")]
    Parse(String),
}

/// The metadata-header line prefix, and the blank-line separator
/// between header and body. The parser reads `key: value` lines only
/// before the first blank line, so a body that repeats them verbatim
/// round-trips as body text.
const MD_META_PREFIX: &str = "- ";
const MD_BODY_SEPARATOR: &str = "\n\n";

/// Render one note as markdown: the title as an H1, a fixed-order
/// metadata header (id, created, updated, tags, notebook, anchor),
/// a blank line, then the body verbatim. Deterministic and byte-exact
/// for the same note — the golden test pins the exact bytes. Refuses
/// (typed) a note whose single-line fields carry a newline, which the
/// format could not round-trip.
pub fn note_to_markdown(note: &Note) -> Result<String, NotesMarkdownError> {
    for (field, value) in [("title", &note.title), ("id", &note.id)] {
        if value.contains('\n') {
            return Err(NotesMarkdownError::Write(format!(
                "{field} must not contain a newline"
            )));
        }
    }
    if let Some(name) = &note.notebook {
        if name.contains('\n') {
            return Err(NotesMarkdownError::Write(
                "notebook must not contain a newline".to_owned(),
            ));
        }
    }
    let anchor_lines = match &note.anchor {
        NoteAnchor::File { path } => {
            if path.contains('\n') {
                return Err(NotesMarkdownError::Write(
                    "file anchor path must not contain a newline".to_owned(),
                ));
            }
            format!("- anchor-file: {path}")
        }
        NoteAnchor::Search { query } => {
            if query.contains('\n') {
                return Err(NotesMarkdownError::Write(
                    "search anchor query must not contain a newline".to_owned(),
                ));
            }
            format!("- anchor-search: {query}")
        }
        NoteAnchor::Transcript { path, start_ms } => {
            if path.contains('\n') {
                return Err(NotesMarkdownError::Write(
                    "transcript anchor path must not contain a newline".to_owned(),
                ));
            }
            match start_ms {
                Some(ms) => format!("- anchor-transcript: {path}\n- anchor-start: {ms}"),
                None => format!("- anchor-transcript: {path}"),
            }
        }
    };
    let mut text = format!("# {}\n\n", note.title);
    text.push_str(&format!("- id: {}\n", note.id));
    text.push_str(&format!("- created: {}\n", note.created_at_ms));
    text.push_str(&format!("- updated: {}\n", note.updated_at_ms));
    if !note.tags.is_empty() {
        // JSON array encoding: lossless for any tag content, including
        // commas — the delimiter ambiguity a bare list would have.
        let tags = serde_json::to_string(&note.tags)
            .map_err(|e| NotesMarkdownError::Write(format!("tags: {e}")))?;
        text.push_str(&format!("- tags: {tags}\n"));
    }
    if let Some(name) = &note.notebook {
        text.push_str(&format!("- notebook: {name}\n"));
    }
    text.push_str(&anchor_lines);
    text.push_str(MD_BODY_SEPARATOR);
    text.push_str(&note.body);
    Ok(text)
}

/// Parse one note back out of [`note_to_markdown`]'s exact shape.
/// Every required header key must be present exactly once, unknown
/// header keys are typed rejections (format integrity, not leniency),
/// and the body is everything after the first blank line, verbatim.
pub fn note_from_markdown(text: &str) -> Result<Note, NotesMarkdownError> {
    let err = |msg: String| NotesMarkdownError::Parse(msg);
    let lines: Vec<&str> = text.split('\n').collect();
    let first = lines.first().ok_or_else(|| err("empty document".into()))?;
    let title = first
        .strip_prefix("# ")
        .filter(|t| !t.is_empty())
        .ok_or_else(|| err("the first line must be `# <title>`".into()))?
        .to_owned();

    // The header: `- key: value` lines up to the first blank line; the
    // body is everything after that blank line, verbatim (no trimming
    // — leading and trailing newlines in the body round-trip exactly).
    let mut id = None;
    let mut created_at_ms = None;
    let mut updated_at_ms = None;
    let mut tags = Vec::new();
    let mut notebook = None;
    let mut anchor_file = None;
    let mut anchor_search = None;
    let mut anchor_transcript = None;
    let mut anchor_start = None;
    let mut body: Option<String> = None;
    let mut first_body_line = true;
    let mut seen_title_blank = false;
    for line in lines.iter().skip(1) {
        let line = *line;
        if let Some(body) = &mut body {
            // The first body line completes the empty body buffer;
            // after that every line joins through a newline, so a
            // body that itself begins with a newline round-trips.
            if !first_body_line {
                body.push('\n');
            }
            first_body_line = false;
            body.push_str(line);
            continue;
        }
        if !seen_title_blank {
            if line.is_empty() {
                seen_title_blank = true;
                continue;
            }
            return Err(err("expected a blank line after the title".into()));
        }
        if line.is_empty() {
            body = Some(String::new());
            continue;
        }
        let rest = line
            .strip_prefix(MD_META_PREFIX)
            .ok_or_else(|| err(format!("unexpected line in the header: `{line}`")))?;
        let (key, value) = rest
            .split_once(": ")
            .ok_or_else(|| err(format!("malformed header line: `{line}`")))?;
        let duplicate = |name: &str| err(format!("duplicate `{name}` header line"));
        match key {
            "id" => {
                if id.replace(value.to_owned()).is_some() {
                    return Err(duplicate("id"));
                }
            }
            "created" => {
                let ms = value
                    .parse::<u64>()
                    .map_err(|_| err(format!("`created` must be unix ms: `{value}`")))?;
                if created_at_ms.replace(ms).is_some() {
                    return Err(duplicate("created"));
                }
            }
            "updated" => {
                let ms = value
                    .parse::<u64>()
                    .map_err(|_| err(format!("`updated` must be unix ms: `{value}`")))?;
                if updated_at_ms.replace(ms).is_some() {
                    return Err(duplicate("updated"));
                }
            }
            "tags" => {
                let parsed = serde_json::from_str::<Vec<String>>(value).map_err(|_| {
                    err(format!("`tags` must be a JSON array of strings: `{value}`"))
                })?;
                if !tags.is_empty() {
                    return Err(duplicate("tags"));
                }
                tags = parsed;
            }
            "notebook" => {
                if notebook.replace(value.to_owned()).is_some() {
                    return Err(duplicate("notebook"));
                }
            }
            "anchor-file" => {
                if anchor_file.replace(value.to_owned()).is_some() {
                    return Err(duplicate("anchor-file"));
                }
            }
            "anchor-search" => {
                if anchor_search.replace(value.to_owned()).is_some() {
                    return Err(duplicate("anchor-search"));
                }
            }
            "anchor-transcript" => {
                if anchor_transcript.replace(value.to_owned()).is_some() {
                    return Err(duplicate("anchor-transcript"));
                }
            }
            "anchor-start" => {
                let ms = value
                    .parse::<u64>()
                    .map_err(|_| err(format!("`anchor-start` must be unix ms: `{value}`")))?;
                if anchor_start.replace(ms).is_some() {
                    return Err(duplicate("anchor-start"));
                }
            }
            other => {
                return Err(err(format!("unknown header key `{other}`")));
            }
        }
    }
    let id = id.ok_or_else(|| err("missing `id` header line".into()))?;
    let created_at_ms = created_at_ms.ok_or_else(|| err("missing `created` header line".into()))?;
    let updated_at_ms = updated_at_ms.ok_or_else(|| err("missing `updated` header line".into()))?;
    // Exactly one anchor-kind line; `anchor-start` rides transcripts only.
    let anchor = match (anchor_file, anchor_search, anchor_transcript, anchor_start) {
        (Some(path), None, None, None) => NoteAnchor::File { path },
        (None, Some(query), None, None) => NoteAnchor::Search { query },
        (None, None, Some(path), start_ms) => NoteAnchor::Transcript { path, start_ms },
        (None, None, None, _) => return Err(err("missing an anchor header line".into())),
        _ => return Err(err("more than one anchor-kind header line".into())),
    };
    let body = body.ok_or_else(|| err("missing the blank line between header and body".into()))?;
    Ok(Note {
        id,
        title,
        body,
        anchor,
        tags,
        notebook,
        created_at_ms,
        updated_at_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::SearchService;
    use crate::notes::{NoteFields, NoteStore};

    /// A deterministic test key — fixture material, not entropy (the
    /// settings-transfer tests' convention).
    fn test_key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[11u8; 32])
    }

    fn file_anchor(path: &str) -> NoteAnchor {
        NoteAnchor::File {
            path: path.to_owned(),
        }
    }

    fn note_fixture() -> Note {
        Note {
            id: "note-abc".into(),
            title: "Duplicate invoice".into(),
            body: "This is the copy of the March scan.\n\nCheck the total.".into(),
            anchor: file_anchor("~/scans/invoice.pdf"),
            tags: vec!["invoices".into(), "march".into()],
            notebook: Some("work".into()),
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_001_000,
        }
    }

    // ---- The signed snippet ----

    #[test]
    fn snippet_export_verify_round_trips() {
        let note = note_fixture();
        let bytes = export_notes_snippet_bytes(
            std::slice::from_ref(&note),
            Some("work"),
            &test_key(),
            1_700_000_123_456,
        )
        .expect("export cannot fail for a valid fixture");
        let snippet = verify_notes_snippet_bytes(&bytes).expect("self-signed snippet must verify");
        assert_eq!(snippet.notebook.as_deref(), Some("work"));
        assert_eq!(snippet.notes, vec![note]);
    }

    #[test]
    fn mutated_payload_is_typed_rejection() {
        let note = note_fixture();
        let bytes = export_notes_snippet_bytes(&[note], Some("work"), &test_key(), 1)
            .expect("export cannot fail for a valid fixture");
        // Flip one word inside the carried note — a hand-edited
        // snippet file.
        let raw = String::from_utf8(bytes.clone()).expect("snippet is JSON text");
        let mutated = raw.replace("March scan", "March SCAM");
        assert_ne!(raw, mutated, "test mutation must change the bytes");
        let error = verify_notes_snippet_bytes(mutated.as_bytes())
            .expect_err("a mutated payload must not verify");
        assert_eq!(error, NotesSnippetError::SignatureBad);
        // The original still verifies — the rejection judged only the
        // mutated bytes.
        assert!(verify_notes_snippet_bytes(&bytes).is_ok());
    }

    #[test]
    fn truncated_file_is_malformed_typed() {
        let error =
            verify_notes_snippet_bytes(b"{\"payload\":").expect_err("truncated JSON must fail");
        assert!(
            matches!(error, NotesSnippetError::Malformed(_)),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn wrong_version_is_typed_rejection() {
        let note = note_fixture();
        let bytes = export_notes_snippet_bytes(&[note], None, &test_key(), 1)
            .expect("export cannot fail for a valid fixture");
        let raw = String::from_utf8(bytes).expect("snippet is JSON text");
        let mutated = raw.replace("\"version\":1", "\"version\":99");
        let error = verify_notes_snippet_bytes(mutated.as_bytes())
            .expect_err("an unknown version must not verify");
        assert_eq!(error, NotesSnippetError::UnsupportedVersion(99));
    }

    #[test]
    fn per_notebook_export_scopes_correctly() {
        let temp = tempfile::tempdir().expect("tempdir");
        let service = SearchService::new();
        let (store, _) = NoteStore::open_at(temp.path());
        let mut work_note = note_fixture();
        work_note.id = "note-work".into();
        let mut personal = note_fixture();
        personal.id = "note-personal".into();
        personal.notebook = Some("personal".into());
        let mut loose = note_fixture();
        loose.id = "note-loose".into();
        loose.notebook = None;
        for note in [&work_note, &personal, &loose] {
            store
                .create(
                    &service,
                    Some(note.id.clone()),
                    NoteFields {
                        title: note.title.clone(),
                        body: note.body.clone(),
                        tags: note.tags.clone(),
                        notebook: note.notebook.clone(),
                        anchor: note.anchor.clone(),
                    },
                    note.created_at_ms,
                )
                .expect("create fixture note");
        }

        // The work notebook exports exactly its own notes, and the
        // payload names the notebook — nothing from `personal` or the
        // uncategorized notes rides along.
        let scoped = store.list_in_notebook(Some("work"));
        assert_eq!(scoped.len(), 1, "precondition: one work note");
        let bytes = export_notes_snippet_bytes(&scoped, Some("work"), &test_key(), 1)
            .expect("export cannot fail");
        let snippet = verify_notes_snippet_bytes(&bytes).expect("verify");
        assert_eq!(snippet.notebook.as_deref(), Some("work"));
        assert_eq!(snippet.notes.len(), 1);
        assert_eq!(snippet.notes[0].id, "note-work");
        let raw = String::from_utf8(bytes).expect("snippet is JSON text");
        assert!(!raw.contains("note-personal"), "scoping leak: {raw}");
        assert!(!raw.contains("note-loose"), "scoping leak: {raw}");

        // The uncategorized notebook selects the None-notebook notes.
        let loose = store.list_in_notebook(None);
        assert_eq!(loose.len(), 1);
        assert_eq!(loose[0].id, "note-loose");
    }

    #[test]
    fn snippet_import_merges_into_a_fresh_store() {
        let temp = tempfile::tempdir().expect("tempdir");
        let service = SearchService::new();
        let (store, _) = NoteStore::open_at(temp.path());
        let note = note_fixture();
        let bytes =
            export_notes_snippet_bytes(std::slice::from_ref(&note), Some("work"), &test_key(), 1)
                .expect("export cannot fail");
        let snippet = verify_notes_snippet_bytes(&bytes).expect("verify");
        let restored = apply_notes_snippet(&store, &service, snippet);
        assert_eq!(restored, 1);
        // The imported note is in the store AND searchable — the
        // import path indexes like every other insert.
        assert_eq!(store.get(&note.id), Some(note.clone()));
        assert_eq!(store.list().len(), 1);

        // Re-import keeps the local note (merge-not-clobber), so the
        // count never grows.
        let snippet = verify_notes_snippet_bytes(&bytes).expect("verify");
        assert_eq!(apply_notes_snippet(&store, &service, snippet), 0);
        assert_eq!(store.list().len(), 1);
    }

    // ---- The markdown interchange ----

    #[test]
    fn markdown_golden_shape() {
        let note = note_fixture();
        let markdown = note_to_markdown(&note).expect("a fixture note renders");
        // The golden bytes: fixed header order, JSON tag array, blank
        // line, body verbatim.
        let expected = "\
# Duplicate invoice

- id: note-abc
- created: 1700000000000
- updated: 1700000001000
- tags: [\"invoices\",\"march\"]
- notebook: work
- anchor-file: ~/scans/invoice.pdf

This is the copy of the March scan.

Check the total.";
        assert_eq!(markdown, expected);
    }

    #[test]
    fn markdown_round_trips_anchors_and_tags() {
        let fixtures = vec![
            note_fixture(),
            Note {
                anchor: NoteAnchor::Search {
                    query: "type:invoice total".into(),
                },
                tags: vec![],
                notebook: None,
                ..note_fixture()
            },
            Note {
                anchor: NoteAnchor::Transcript {
                    path: "~/media/standup.mp3".into(),
                    start_ms: Some(753_000),
                },
                tags: vec!["one".into()],
                ..note_fixture()
            },
            Note {
                anchor: NoteAnchor::Transcript {
                    path: "~/media/standup.mp3".into(),
                    start_ms: None,
                },
                tags: vec![],
                ..note_fixture()
            },
        ];
        for note in fixtures {
            let markdown = note_to_markdown(&note).expect("renders");
            let parsed = note_from_markdown(&markdown).expect("parses");
            assert_eq!(parsed, note, "round-trip must be exact: {markdown}");
        }
    }

    #[test]
    fn markdown_body_repeating_the_header_round_trips() {
        let mut note = note_fixture();
        note.body = "- id: fake\n\n- tags: [\"nope\"]\n\nreal body".into();
        let markdown = note_to_markdown(&note).expect("renders");
        let parsed = note_from_markdown(&markdown).expect("parses");
        assert_eq!(parsed, note);
    }

    #[test]
    fn markdown_round_trips_leading_and_trailing_newline_bodies() {
        for body in ["\nstarts with a newline", "ends with a newline\n", ""] {
            let mut note = note_fixture();
            note.body = body.to_owned();
            let markdown = note_to_markdown(&note).expect("renders");
            let parsed = note_from_markdown(&markdown).expect("parses");
            assert_eq!(parsed.body, body, "body must round-trip: {markdown:?}");
        }
    }

    #[test]
    fn markdown_rejects_broken_documents_typed() {
        let error = note_from_markdown("no title here").expect_err("no H1");
        assert!(matches!(error, NotesMarkdownError::Parse(_)));
        let error = note_from_markdown("# t\n\nbody").expect_err("no header keys");
        assert!(matches!(error, NotesMarkdownError::Parse(_)));
        let error = note_from_markdown("# t\n\n- id: x\n\nbody").expect_err("missing keys");
        assert!(matches!(error, NotesMarkdownError::Parse(_)));
        let error = note_from_markdown("# t\n\n- id: x\n- unknown: y\n\nb")
            .expect_err("unknown header key");
        assert!(matches!(error, NotesMarkdownError::Parse(_)));
        let error = note_from_markdown(
            "# t\n\n- id: x\n- created: 1\n- updated: 2\n- anchor-file: a\n- anchor-search: b\n\nb",
        )
        .expect_err("two anchor kinds");
        assert!(matches!(error, NotesMarkdownError::Parse(_)));
        // A note whose title carries a newline is refused by the
        // writer, typed — the format could not round-trip it.
        let mut note = note_fixture();
        note.title = "two\nlines".into();
        let error = note_to_markdown(&note).expect_err("newline in title");
        assert!(matches!(error, NotesMarkdownError::Write(_)));
    }

    #[test]
    fn markdown_import_through_the_store_round_trips() {
        // The markdown path feeds the same typed import the snippet
        // uses: parse, then insert through NoteStore::import_notes.
        let note = note_fixture();
        let markdown = note_to_markdown(&note).expect("renders");
        let parsed = note_from_markdown(&markdown).expect("parses");
        let temp = tempfile::tempdir().expect("tempdir");
        let service = SearchService::new();
        let (store, _) = NoteStore::open_at(temp.path());
        assert_eq!(store.import_notes(&service, &[parsed]), 1);
        assert_eq!(store.get(&note.id), Some(note));
    }
}

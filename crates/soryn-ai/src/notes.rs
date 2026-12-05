//! Knowledge notes (D5.3): machine-local notes anchored to files, search
//! results, and transcripts, indexed into the same [`SearchService`] the
//! file corpus lives in.
//!
//! A note is a small, user-authored document that *points at* something
//! else: a file ("this invoice is the duplicate of the March one"), a
//! search ("everything under this query needs review"), or a transcript
//! ("the action items start here"). Anchors are typed, not strings, so a
//! file anchor can follow its target when the file moves (the ingest
//! loop calls [`NoteStore::apply_file_move`] on a rename event) and the
//! UI can render each anchor kind differently later.
//!
//! Storage mirrors the index snapshot's discipline (crate::persist):
//! one versioned JSON document in the data directory, written atomically
//! (temp file + rename, flushed before the rename), loaded at boot with
//! a typed degrade — a corrupt file starts empty with a logged reason,
//! never a failed launch and never a silent loss of the old file (the
//! corrupt file is left in place for inspection).
//!
//! Search integration: every note is indexed under the doc id
//! `note://{id}`. The content-type classifier (crate::content_type)
//! maps the `note://` prefix to [`ContentType::Knowledge`], so notes
//! appear in results with their own distinct type and `type:knowledge`
//! filters find them — one classification rule, no per-surface drift.
//! The indexed text is title + body + a rendered anchor, so searching
//! for an anchored file's name surfaces the note that points at it.
//!
//! Everything here is machine-local: notes live in the data directory,
//! export rides the signed settings transfer as verbatim records (the
//! audit-trail pattern) plus the focused signed snippet and markdown
//! interchange of [`crate::notes_transfer`] (D1.7), and no path touches
//! the network.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use soryn_core::{CapabilityMetadata, RegisteredCapability, Scope};

use crate::capability::{DocMeta, SearchService};
use crate::error::{AiError, AiResult};

/// Registry name of the notes capability.
pub const NOTES_CAPABILITY: &str = "notes.manage";

/// The doc-id scheme every note is indexed under. The classifier keys
/// off this prefix — keep the two in sync by construction (the constant
/// is the only place the scheme is written).
pub const NOTE_DOC_SCHEME: &str = "note://";

/// The notes store's on-disk file, inside the index data directory.
const NOTES_FILE: &str = "notes.json";

/// Storage format version. A breaking change is a new number; an older
/// file degrades to a rebuild with the found version logged (the index
/// snapshot's rule).
const NOTES_FORMAT_VERSION: u32 = 1;

/// What a note is anchored to. Typed, so move-following and rendering
/// are exhaustive `match`es the compiler checks, not string parsing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NoteAnchor {
    /// A file in (or plausibly moving within) the watched scope. The
    /// path is the anchor: a rename of the target retargets the note.
    File { path: String },
    /// A search the user ran — the query text is the anchor.
    Search { query: String },
    /// A transcript (a media file's transcription result). Anchored to
    /// the source media path; `start_ms` optionally points into it.
    Transcript { path: String, start_ms: Option<u64> },
}

/// The backlink key: one note anchor's exact target. Equality is the
/// store's own (a file anchor's path string, a search anchor's query
/// string, a transcript's path — offsets refine display, not identity,
/// so two transcript anchors on one media file share the key).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum BacklinkKey {
    File { path: String },
    Search { query: String },
    Transcript { path: String },
}

/// The target→note reverse index over a set of notes (D1.4). Pure
/// derivation: [`BacklinkIndex::build`] walks the notes' anchors and
/// indexes every note id per anchor target — no persistence change,
/// nothing to invalidate. An index built from a store's `list()`
/// matches that store by construction.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BacklinkIndex {
    ids: BTreeMap<BacklinkKey, BTreeSet<String>>,
}

impl BacklinkIndex {
    /// Build from the notes' anchors, in the store's stable id order —
    /// the same traversal `list()` answers from.
    pub fn build<'a>(notes: impl IntoIterator<Item = &'a Note>) -> Self {
        let mut ids: BTreeMap<BacklinkKey, BTreeSet<String>> = BTreeMap::new();
        for note in notes {
            for key in BacklinkKey::anchors_of(&note.anchor) {
                ids.entry(key).or_default().insert(note.id.clone());
            }
        }
        Self { ids }
    }

    /// Every note id anchored to this file path, ascending.
    pub fn for_file(&self, path: &str) -> Vec<String> {
        self.ids_for(&BacklinkKey::File {
            path: path.to_owned(),
        })
    }

    /// Every note id anchored to this search query, ascending.
    pub fn for_query(&self, query: &str) -> Vec<String> {
        self.ids_for(&BacklinkKey::Search {
            query: query.to_owned(),
        })
    }

    /// Every note id anchored to this transcript media path, ascending.
    pub fn for_transcript(&self, path: &str) -> Vec<String> {
        self.ids_for(&BacklinkKey::Transcript {
            path: path.to_owned(),
        })
    }

    fn ids_for(&self, key: &BacklinkKey) -> Vec<String> {
        self.ids
            .get(key)
            .map(|ids| ids.iter().cloned().collect())
            .unwrap_or_default()
    }
}

impl BacklinkKey {
    /// The key(s) one anchor contributes. One anchor, one key — the
    /// array exists so a future anchor carrying two targets composes
    /// without a call-site change.
    fn anchors_of(anchor: &NoteAnchor) -> [BacklinkKey; 1] {
        match anchor {
            NoteAnchor::File { path } => [BacklinkKey::File {
                path: path.clone(),
            }],
            NoteAnchor::Search { query } => [BacklinkKey::Search {
                query: query.clone(),
            }],
            NoteAnchor::Transcript { path, .. } => [BacklinkKey::Transcript {
                path: path.clone(),
            }],
        }
    }
}

impl NoteStore {
    /// D1.4: the notes anchored to a file path, ascending by id — the
    /// backlink index built over `list()`, so it matches the store's
    /// state exactly by construction (nothing cached, nothing stale).
    pub fn backlinks_for_file(&self, path: &str) -> Vec<Note> {
        self.backlinks_for(&BacklinkKey::File {
            path: path.to_owned(),
        })
    }

    /// D1.4: the notes anchored to a search query, ascending by id.
    pub fn backlinks_for_query(&self, query: &str) -> Vec<Note> {
        self.backlinks_for(&BacklinkKey::Search {
            query: query.to_owned(),
        })
    }

    /// D1.4: the notes anchored to a transcript media path, ascending
    /// by id.
    pub fn backlinks_for_transcript(&self, path: &str) -> Vec<Note> {
        self.backlinks_for(&BacklinkKey::Transcript {
            path: path.to_owned(),
        })
    }

    fn backlinks_for(&self, key: &BacklinkKey) -> Vec<Note> {
        let notes = self.notes.read().expect("notes mutex poisoned");
        let index = BacklinkIndex::build(notes.values());
        index
            .ids
            .get(key)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| notes.get(id).cloned())
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl NoteAnchor {
    /// The anchor text indexed alongside title and body — what makes
    /// "search for the file's name, find the note about it" work.
    fn indexed_text(&self) -> String {
        match self {
            NoteAnchor::File { path } => format!("about: {path}"),
            NoteAnchor::Search { query } => format!("about search: {query}"),
            NoteAnchor::Transcript { path, .. } => format!("about transcript: {path}"),
        }
    }

    /// The retargeted anchor after a file move, if this anchor is a
    /// file anchor for `old`. Non-file anchors never match a move.
    fn retargeted(&self, old: &str, new: &str) -> Option<NoteAnchor> {
        match self {
            NoteAnchor::File { path } if path == old => Some(NoteAnchor::File {
                path: new.to_owned(),
            }),
            _ => None,
        }
    }
}

/// One knowledge note. `id` is stable across edits — it is the doc id
/// (`note://{id}`) and the storage key; edits rewrite the body, never
/// the identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub id: String,
    pub title: String,
    pub body: String,
    pub anchor: NoteAnchor,
    /// Unix ms of creation and last edit — provenance, supplied by the
    /// caller (the capability layer reads the clock; the store stays
    /// pure and deterministic for tests).
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    /// User tags. Normalized on entry (trimmed; an empty tag is a typed
    /// rejection) so export, markdown, and search all see one shape.
    /// Serde-defaulted: a stored note from before D1.2 loads unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// The notebook this note belongs to, if any — the scoping unit for
    /// per-notebook export (D1.7). `None` is the uncategorized notebook.
    /// Serde-defaulted for the same backward-compatibility reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notebook: Option<String>,
}

impl Note {
    /// The doc id this note is indexed under.
    pub fn doc_id(&self) -> String {
        format!("{NOTE_DOC_SCHEME}{}", self.id)
    }

    /// The full text the note is indexed as: title, body, the tags,
    /// and the anchor's rendered text (a tag is searchable text —
    /// finding a note by its tag is the point of tagging it).
    fn indexed_text(&self) -> String {
        let mut text = format!("{}\n{}", self.title, self.body);
        if !self.tags.is_empty() {
            text.push('\n');
            text.push_str(&self.tags.join(" "));
        }
        text.push('\n');
        text.push_str(&self.anchor.indexed_text());
        text
    }
}

/// The editable content of a note — everything `create` writes and
/// `update` rewrites in one shape. The two calls share it so a new
/// field (tags, then notebook) lands in one struct, not one more
/// positional argument on each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteFields {
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub notebook: Option<String>,
    pub anchor: NoteAnchor,
}

/// The boot outcome for the notes file — the [`crate::persist::IndexLoad`]
/// pattern: a bad file is a degraded start with a reason, never a panic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotesLoad {
    Loaded,
    Absent,
    /// The file existed but was unusable; the reason is logged and the
    /// store starts empty. The corrupt file is left on disk untouched.
    Rebuilt {
        reason: String,
    },
}

/// The versioned on-disk shape.
#[derive(Debug, Serialize, Deserialize)]
struct NotesFile {
    version: u32,
    notes: Vec<Note>,
}

/// One file-move repair, as the UI surfaces it: a note's file anchor
/// was retargeted from `from_path` to `to_path`. Journal-only —
/// session-scoped, never persisted; the standing truth is the note's
/// own retargeted anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorRepair {
    pub note_id: String,
    pub note_title: String,
    pub from_path: String,
    pub to_path: String,
    pub at_ms: u64,
}

/// The machine-local notes store: every note in memory, persisted as
/// one versioned JSON document with atomic writes.
pub struct NoteStore {
    notes: RwLock<BTreeMap<String, Note>>,
    data_dir: PathBuf,
    /// D1.3: repairs since the last `take_repairs` — what the notes
    /// surface drains to show a move's repair state. In-memory only;
    /// a restart re-derives truth from the retargeted anchors.
    repairs: RwLock<Vec<AnchorRepair>>,
}

impl NoteStore {
    /// Open (or create) the store for a data directory, loading any
    /// existing notes file. The outcome is returned for the caller to
    /// surface; a corrupt file degrades typed (empty store, logged).
    pub fn open_at(data_dir: &Path) -> (Arc<Self>, NotesLoad) {
        let path = data_dir.join(NOTES_FILE);
        let outcome = match std::fs::read(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => NotesLoad::Absent,
            Err(e) => NotesLoad::Rebuilt {
                reason: format!("read failed: {e}"),
            },
            Ok(bytes) => match serde_json::from_slice::<NotesFile>(&bytes) {
                Ok(file) if file.version == NOTES_FORMAT_VERSION => {
                    let notes = file
                        .notes
                        .into_iter()
                        .map(|note| (note.id.clone(), note))
                        .collect::<BTreeMap<_, _>>();
                    return (
                        Arc::new(Self {
                            notes: RwLock::new(notes),
                            data_dir: data_dir.to_path_buf(),
                            repairs: RwLock::new(Vec::new()),
                        }),
                        NotesLoad::Loaded,
                    );
                }
                Ok(file) => NotesLoad::Rebuilt {
                    reason: format!(
                        "format version {} is not supported (expected {NOTES_FORMAT_VERSION})",
                        file.version
                    ),
                },
                Err(e) => NotesLoad::Rebuilt {
                    reason: format!("parse failed: {e}"),
                },
            },
        };
        if let NotesLoad::Rebuilt { reason } = &outcome {
            tracing::warn!(
                reason = %reason,
                path = %path.display(),
                "notes file unusable — starting empty; the file is left in place"
            );
        }
        (
            Arc::new(Self {
                notes: RwLock::new(BTreeMap::new()),
                data_dir: data_dir.to_path_buf(),
                repairs: RwLock::new(Vec::new()),
            }),
            outcome,
        )
    }

    /// Persist every note atomically (temp file, flush, rename — the
    /// snapshot's discipline). A failure is typed; the in-memory store
    /// is untouched either way.
    pub fn save(&self) -> AiResult<()> {
        let notes = self.notes.read().expect("notes mutex poisoned");
        let file = NotesFile {
            version: NOTES_FORMAT_VERSION,
            notes: notes.values().cloned().collect(),
        };
        let bytes = serde_json::to_vec_pretty(&file)
            .map_err(|e| AiError::Io(format!("notes serialize failed: {e}")))?;
        let path = self.data_dir.join(NOTES_FILE);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| AiError::Io(format!("{}: {e}", parent.display())))?;
        }
        let temp = temp_sibling(&path);
        {
            use std::io::Write as _;
            let mut f = std::fs::File::create(&temp)
                .map_err(|e| AiError::Io(format!("{}: {e}", temp.display())))?;
            f.write_all(&bytes)
                .map_err(|e| AiError::Io(format!("{}: {e}", temp.display())))?;
            // Flush before the rename: the rename is atomic, the bytes
            // it publishes must already be durable.
            f.sync_all()
                .map_err(|e| AiError::Io(format!("{}: {e}", temp.display())))?;
        }
        std::fs::rename(&temp, &path)
            .map_err(|e| AiError::Io(format!("{}: {e}", path.display())))?;
        Ok(())
    }

    /// Create a note. The id may be supplied (tests, imports) or
    /// generated; a duplicate id is a typed error, never an overwrite.
    /// Indexes the note and persists the store before returning.
    pub fn create(
        &self,
        service: &SearchService,
        id: Option<String>,
        fields: NoteFields,
        now_ms: u64,
    ) -> AiResult<Note> {
        let NoteFields {
            title,
            body,
            tags,
            notebook,
            anchor,
        } = fields;
        validate_title(&title)?;
        validate_body(&body)?;
        validate_anchor(&anchor)?;
        let tags = normalize_tags(tags)?;
        let notebook = normalize_notebook(notebook);
        let id = match id {
            Some(id) => {
                let id = id.trim().to_owned();
                if id.is_empty() {
                    return Err(AiError::InvalidInput("note id is empty".to_owned()));
                }
                if self
                    .notes
                    .read()
                    .expect("notes mutex poisoned")
                    .contains_key(&id)
                {
                    return Err(AiError::InvalidInput(format!(
                        "note id `{id}` already exists"
                    )));
                }
                id
            }
            None => self.generate_id(now_ms),
        };
        let note = Note {
            id,
            title,
            body,
            anchor,
            tags,
            notebook,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        self.index_note(service, &note);
        self.notes
            .write()
            .expect("notes mutex poisoned")
            .insert(note.id.clone(), note.clone());
        self.save()?;
        Ok(note)
    }

    /// Update a note's title, body, tags, notebook, and anchor. Unknown
    /// ids are typed errors. Re-indexes (the text may have changed) and
    /// persists.
    pub fn update(
        &self,
        service: &SearchService,
        id: &str,
        fields: NoteFields,
        now_ms: u64,
    ) -> AiResult<Note> {
        let NoteFields {
            title,
            body,
            tags,
            notebook,
            anchor,
        } = fields;
        validate_title(&title)?;
        validate_body(&body)?;
        validate_anchor(&anchor)?;
        let tags = normalize_tags(tags)?;
        let notebook = normalize_notebook(notebook);
        let mut notes = self.notes.write().expect("notes mutex poisoned");
        let note = notes
            .get_mut(id)
            .ok_or_else(|| AiError::InvalidInput(format!("no note `{id}`")))?;
        note.title = title;
        note.body = body;
        note.anchor = anchor;
        note.tags = tags;
        note.notebook = notebook;
        note.updated_at_ms = now_ms;
        let note = note.clone();
        drop(notes);
        self.index_note(service, &note);
        self.save()?;
        Ok(note)
    }

    /// Delete a note by id, removing it from the index and the store.
    /// Unknown ids are typed errors (a delete of nothing is a bug in
    /// the caller, not a no-op to swallow). Persists.
    pub fn delete(&self, service: &SearchService, id: &str) -> AiResult<Note> {
        let mut notes = self.notes.write().expect("notes mutex poisoned");
        let note = notes
            .remove(id)
            .ok_or_else(|| AiError::InvalidInput(format!("no note `{id}`")))?;
        drop(notes);
        service.remove_document(&note.doc_id());
        self.save()?;
        Ok(note)
    }

    /// One note by id, cloned.
    pub fn get(&self, id: &str) -> Option<Note> {
        self.notes
            .read()
            .expect("notes mutex poisoned")
            .get(id)
            .cloned()
    }

    /// Every note, ordered by id (the store's stable order).
    pub fn list(&self) -> Vec<Note> {
        self.notes
            .read()
            .expect("notes mutex poisoned")
            .values()
            .cloned()
            .collect()
    }

    /// Every note in one notebook, ordered by id — the scoping unit for
    /// per-notebook export (D1.7). `None` selects the uncategorized
    /// notes (those whose `notebook` field is `None`).
    pub fn list_in_notebook(&self, notebook: Option<&str>) -> Vec<Note> {
        self.notes
            .read()
            .expect("notes mutex poisoned")
            .values()
            .filter(|note| note.notebook.as_deref() == notebook)
            .cloned()
            .collect()
    }

    /// D6.4: remove every note, unindex its document, and persist the
    /// now-empty store. Returns the notes removed — the privacy
    /// dashboard surfaces the count so a clear is never silent. The
    /// search service is the same instance the notes were indexed
    /// into, so the index empties in the same call.
    ///
    /// The in-memory clear always happens; a persist failure is the
    /// returned error, because a stale file would resurrect the notes
    /// at the next boot — the caller must render that as a failed
    /// clear, never paper over it.
    pub fn clear_all(&self, service: &SearchService) -> AiResult<usize> {
        let mut notes = self.notes.write().expect("notes mutex poisoned");
        let cleared = notes.len();
        for note in notes.values() {
            service.remove_document(&note.doc_id());
        }
        notes.clear();
        drop(notes);
        self.save()?;
        Ok(cleared)
    }

    /// Retarget every file anchor pointing at `old` to `new`, re-index
    /// the moved notes (their anchor text changed), and persist. The
    /// ingest loop calls this on a rename event, before the batch's
    /// snapshot save — a note follows its file within the watched
    /// scope. Returns the notes that moved.
    pub fn apply_file_move(&self, service: &SearchService, old: &str, new: &str) -> Vec<Note> {
        let mut moved = Vec::new();
        {
            let mut notes = self.notes.write().expect("notes mutex poisoned");
            for note in notes.values_mut() {
                if let Some(retargeted) = note.anchor.retargeted(old, new) {
                    note.anchor = retargeted;
                    // A move is not an edit: updated_at_ms is unchanged.
                    moved.push(note.clone());
                }
            }
        }
        for note in &moved {
            self.index_note(service, note);
        }
        if moved.is_empty() {
            return moved;
        }
        // D1.3: journal the repair so the notes surface can show what
        // just moved — take-semantics, never persisted; the retargeted
        // anchor above is the durable truth.
        {
            let at = now_ms();
            let mut repairs = self.repairs.write().expect("repairs mutex poisoned");
            for note in &moved {
                repairs.push(AnchorRepair {
                    note_id: note.id.clone(),
                    note_title: note.title.clone(),
                    from_path: old.to_owned(),
                    to_path: new.to_owned(),
                    at_ms: at,
                });
            }
        }
        if let Err(error) = self.save() {
            // The anchor update is in memory; the next successful save
            // persists it. Never fatal to the ingest path.
            tracing::warn!(error = %error, "moved-note anchors could not be persisted yet");
        }
        moved
    }

    /// D1.3: drain the repair journal — every file-move repair since
    /// the last call, and empty thereafter. Take-semantics by design:
    /// each repair is surfaced once, then the note's retargeted anchor
    /// (its current state) is what the UI shows standing.
    pub fn take_repairs(&self) -> Vec<AnchorRepair> {
        std::mem::take(&mut *self.repairs.write().expect("repairs mutex poisoned"))
    }

    /// Index (or re-index) one note into the search service. The doc
    /// carries no date/size meta — notes are not files; `type:` and
    /// text predicates are how they are found.
    fn index_note(&self, service: &SearchService, note: &Note) {
        service.add_document_with_meta(note.doc_id(), &note.indexed_text(), DocMeta::default());
    }

    /// Index every note — the boot path after the store loads and the
    /// search service is up (a note restored from disk is searchable
    /// again without a reindex of anything else).
    pub fn index_all(&self, service: &SearchService) {
        for note in self.list() {
            self.index_note(service, &note);
        }
    }

    /// A fresh, unique id: `note-<hex nanos>` with a numeric suffix if
    /// that id somehow exists. The clock is the caller's (the
    /// capability layer's), keeping the store deterministic in tests.
    fn generate_id(&self, now_ms: u64) -> String {
        let base = format!("note-{:x}", now_ms);
        let exists = |id: &str| {
            self.notes
                .read()
                .expect("notes mutex poisoned")
                .contains_key(id)
        };
        if !exists(&base) {
            return base;
        }
        (1..)
            .map(|n| format!("{base}-{n}"))
            .find(|id| !exists(id))
            .unwrap_or_else(|| format!("{base}-overflow"))
    }

    /// The signed-export view: every note as a verbatim JSON record —
    /// the audit-trail pattern. The records round-trip through
    /// [`Self::import_records`] on another machine.
    pub fn export_records(&self) -> Vec<Value> {
        self.list()
            .iter()
            .map(|note| serde_json::to_value(note).expect("a Note serializes"))
            .collect()
    }

    /// Restore notes from signed-export records. Merge semantics match
    /// the audit trail's: a record that parses and whose id is new is
    /// inserted and indexed; a duplicate id keeps the local note (the
    /// machine's own state wins); an unparseable record is skipped
    /// with a log. Returns the count restored. Persists.
    pub fn import_records(&self, service: &SearchService, records: &[Value]) -> usize {
        let parsed = records
            .iter()
            .filter_map(
                |record| match serde_json::from_value::<Note>(record.clone()) {
                    Ok(note) => Some(note),
                    Err(error) => {
                        tracing::warn!("imported note record skipped: {error}");
                        None
                    }
                },
            )
            .collect::<Vec<_>>();
        self.import_notes(service, &parsed)
    }

    /// Restore already-typed notes (the verified-snippet path, D1.7).
    /// Same merge semantics as [`Self::import_records`]: a duplicate id
    /// keeps the local note, everything else is inserted and indexed.
    /// Returns the count restored. Persists.
    pub fn import_notes(&self, service: &SearchService, notes: &[Note]) -> usize {
        let mut restored = 0usize;
        for note in notes {
            let mut notes = self.notes.write().expect("notes mutex poisoned");
            if notes.contains_key(&note.id) {
                continue;
            }
            notes.insert(note.id.clone(), note.clone());
            drop(notes);
            self.index_note(service, note);
            restored += 1;
        }
        if restored == 0 {
            return restored;
        }
        if let Err(error) = self.save() {
            tracing::warn!(error = %error, "restored notes could not be persisted yet");
        }
        restored
    }
}

/// `${NOTES_FILE}.tmp-<pid>-<nanos>` — the snapshot's temp-sibling
/// pattern, local to this store's file name.
fn temp_sibling(path: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    path.with_extension(format!(
        "{}.tmp-{}-{}",
        path.extension().and_then(|e| e.to_str()).unwrap_or(""),
        std::process::id(),
        nanos
    ))
}

fn validate_title(title: &str) -> AiResult<()> {
    if title.trim().is_empty() {
        return Err(AiError::InvalidInput("note title is empty".to_owned()));
    }
    Ok(())
}

fn validate_body(body: &str) -> AiResult<()> {
    if body.trim().is_empty() {
        return Err(AiError::InvalidInput("note body is empty".to_owned()));
    }
    Ok(())
}

fn validate_anchor(anchor: &NoteAnchor) -> AiResult<()> {
    match anchor {
        NoteAnchor::File { path } | NoteAnchor::Transcript { path, .. } => {
            if path.trim().is_empty() {
                return Err(AiError::InvalidInput(
                    "file/transcript anchor needs a path".to_owned(),
                ));
            }
        }
        NoteAnchor::Search { query } => {
            if query.trim().is_empty() {
                return Err(AiError::InvalidInput(
                    "search anchor needs a query".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

/// Normalize a tag list on entry: trim each tag, reject a tag that is
/// empty after trimming (a caller bug, not a value to silently drop),
/// dedupe exact repeats keeping first occurrence. One function so
/// create, update, and the capability handler normalize identically.
fn normalize_tags(tags: Vec<String>) -> AiResult<Vec<String>> {
    let mut normalized = Vec::with_capacity(tags.len());
    for tag in tags {
        let tag = tag.trim().to_owned();
        if tag.is_empty() {
            return Err(AiError::InvalidInput("note tag is empty".to_owned()));
        }
        if !normalized.contains(&tag) {
            normalized.push(tag);
        }
    }
    Ok(normalized)
}

/// Normalize a notebook name on entry: trim; an empty name means "no
/// notebook" (clearing the notebook is a legitimate update).
fn normalize_notebook(notebook: Option<String>) -> Option<String> {
    notebook
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

/// D1.4: the notes anchored to a target, ascending by id — the same
/// backlinks the store answers, over the exact notes given. Pure, so
/// the property test can hold it against `BacklinkIndex` on random
/// graphs and the store path can cite it as the derivation it runs.
/// Order: the store's id order (the input slice's order), which for
/// a `list()` input is the store's stable ascending ids.
pub fn backlinks_for<'a>(notes: &'a [Note], key: &BacklinkKey) -> Vec<&'a Note> {
    let index = BacklinkIndex::build(notes.iter());
    index
        .ids
        .get(key)
        .map(|ids| {
            notes
                .iter()
                .filter(|note| ids.contains(&note.id))
                .collect()
        })
        .unwrap_or_default()
}

/// The typed input contract for `notes.manage` (D1.5): the `operation`
/// switch plus the fields every operation reads, and the anchor object
/// shape `parse_anchor` accepts. Plan validation (`validate_plan`) walks
/// this schema's `properties` — required keys, string types, and the
/// `operation` enum — so a malformed notes step is rejected before any
/// step runs, exactly like `vision.ask`'s contract (D4.5). Handlers own
/// the deeper checks (trim-empty titles, unknown ids); the schema pins
/// the shape the planner composes against.
///
/// Pure and public for tests: the registration path and the planner
/// tests must cite the same contract, so the schema is built in one
/// place.
pub fn notes_capability_metadata() -> CapabilityMetadata {
    CapabilityMetadata::new(
        NOTES_CAPABILITY,
        "0.4.0",
        "Manage knowledge notes: create, get, update, delete, list, move (D5.3)",
    )
    .with_input_schema(json!({
        "properties": {
            "operation": {
                "type": "string",
                "required": true,
                "enum": ["create", "get", "update", "delete", "list", "move"],
                "description": "the notes.manage operation switch"
            },
            "id": {
                "type": "string", "required": false,
                "description": "note id (get/update/delete); generated when omitted on create"
            },
            "title": {
                "type": "string", "required": false,
                "description": "note title (create/update)"
            },
            "body": {
                "type": "string", "required": false,
                "description": "note body (create/update)"
            },
            "tags": {
                "type": "array", "required": false,
                "description": "note tags as an array of strings (create/update); trimmed, deduped"
            },
            "notebook": {
                "type": "string", "required": false,
                "description": "notebook name (create/update); empty or omitted = uncategorized"
            },
            "anchor": {
                "type": "object", "required": false,
                "description": "anchor object: {kind: file|search|transcript, path?, query?, start_ms?}"
            },
            "from": {
                "type": "string", "required": false,
                "description": "old file path (move)"
            },
            "to": {
                "type": "string", "required": false,
                "description": "new file path (move)"
            }
        }
    }))
}

/// Register the `notes.manage` capability: the one registry surface for
/// note CRUD, listing, and file-move retargeting. The single
/// `operation` switch is the whole protocol, mirroring `folders.manage`.
pub fn register_notes_capability(
    registry: &soryn_core::CapabilityRegistry,
    service: Arc<SearchService>,
    store: Arc<NoteStore>,
    scope: Scope,
) -> Result<(), soryn_core::CoreError> {
    let metadata = notes_capability_metadata().requiring(scope);

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let service = Arc::clone(&service);
        let store = Arc::clone(&store);
        async move { notes_manage(&service, &store, input).await }
    });

    pollster::block_on(registry.register(capability))
}

/// Unix ms for note timestamps. Notes are user actions, not events —
/// the lab determinism rule (no wall clock on event paths) does not
/// apply here; provenance wants the real time.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Parse the anchor out of capability input: `{"anchor": {"kind": "file",
/// "path": ...}}` / `{"kind": "search", "query": ...}` / `{"kind":
/// "transcript", "path": ..., "start_ms": ...}`.
fn parse_anchor(value: Option<&Value>) -> Result<NoteAnchor, String> {
    let anchor = value.ok_or("notes.manage needs an anchor object")?;
    let kind = anchor["kind"]
        .as_str()
        .ok_or("anchor.kind must be a string")?;
    match kind {
        "file" => Ok(NoteAnchor::File {
            path: anchor["path"]
                .as_str()
                .map(str::to_owned)
                .ok_or("file anchor needs a path")?,
        }),
        "search" => Ok(NoteAnchor::Search {
            query: anchor["query"]
                .as_str()
                .map(str::to_owned)
                .ok_or("search anchor needs a query")?,
        }),
        "transcript" => Ok(NoteAnchor::Transcript {
            path: anchor["path"]
                .as_str()
                .map(str::to_owned)
                .ok_or("transcript anchor needs a path")?,
            start_ms: anchor["start_ms"].as_u64(),
        }),
        other => Err(format!(
            "anchor.kind '{other}' is not one of file, search, transcript"
        )),
    }
}

/// Parse the optional tags array out of capability input: a JSON array
/// of strings (`"tags": ["invoices", "q3"]`). A non-array or a
/// non-string member is a typed rejection, never a silent drop.
fn parse_tags(value: Option<&Value>) -> Result<Vec<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "tags must be an array of strings".to_owned())
            })
            .collect(),
        Some(_) => Err("tags must be an array of strings".to_owned()),
    }
}

/// One `notes.manage` invocation. Every path answers the note (or the
/// list) so callers render one shape.
async fn notes_manage(
    service: &Arc<SearchService>,
    store: &Arc<NoteStore>,
    input: Value,
) -> Result<Value, String> {
    let operation = input["operation"]
        .as_str()
        .map(str::trim)
        .filter(|op| !op.is_empty())
        .ok_or("notes.manage needs an operation (create, get, update, delete, list, move)")?;
    let id = input["id"].as_str().map(str::to_owned);
    let now = now_ms();

    match operation {
        "create" => {
            let title = input["title"]
                .as_str()
                .map(str::to_owned)
                .ok_or("notes.manage create needs a title")?;
            let body = input["body"]
                .as_str()
                .map(str::to_owned)
                .ok_or("notes.manage create needs a body")?;
            let anchor = parse_anchor(input.get("anchor"))?;
            let tags = parse_tags(input.get("tags"))?;
            let notebook = input["notebook"].as_str().map(str::to_owned);
            let note = store
                .create(
                    service,
                    id,
                    NoteFields {
                        title,
                        body,
                        tags,
                        notebook,
                        anchor,
                    },
                    now,
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({ "note": serde_json::to_value(note).expect("a Note serializes") }))
        }
        "get" => {
            let id = id.ok_or("notes.manage get needs an id")?;
            let note = store.get(&id).ok_or_else(|| format!("no note `{id}`"))?;
            Ok(json!({ "note": serde_json::to_value(note).expect("a Note serializes") }))
        }
        "update" => {
            let id = id.ok_or("notes.manage update needs an id")?;
            let title = input["title"]
                .as_str()
                .map(str::to_owned)
                .ok_or("notes.manage update needs a title")?;
            let body = input["body"]
                .as_str()
                .map(str::to_owned)
                .ok_or("notes.manage update needs a body")?;
            let anchor = parse_anchor(input.get("anchor"))?;
            let tags = parse_tags(input.get("tags"))?;
            let notebook = input["notebook"].as_str().map(str::to_owned);
            let note = store
                .update(
                    service,
                    &id,
                    NoteFields {
                        title,
                        body,
                        tags,
                        notebook,
                        anchor,
                    },
                    now,
                )
                .map_err(|e| e.to_string())?;
            Ok(json!({ "note": serde_json::to_value(note).expect("a Note serializes") }))
        }
        "delete" => {
            let id = id.ok_or("notes.manage delete needs an id")?;
            let note = store.delete(service, &id).map_err(|e| e.to_string())?;
            Ok(json!({ "deleted": note.id }))
        }
        "list" => {
            let notes = store
                .list()
                .iter()
                .map(|note| serde_json::to_value(note).expect("a Note serializes"))
                .collect::<Vec<_>>();
            Ok(json!({ "notes": notes }))
        }
        "move" => {
            // The ingest loop owns automatic move-following; this
            // operation is the manual path (the UI's "re-anchor"
            // action): retarget every file anchor from `from` to `to`.
            let from = input["from"]
                .as_str()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .ok_or("notes.manage move needs a from path")?;
            let to = input["to"]
                .as_str()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .ok_or("notes.manage move needs a to path")?;
            let moved = store.apply_file_move(service, from, to);
            Ok(json!({
                "moved": moved.iter()
                    .map(|note| serde_json::to_value(note).expect("a Note serializes"))
                    .collect::<Vec<_>>(),
            }))
        }
        other => Err(format!(
            "notes.manage operation '{other}' is not one of create, get, update, delete, list, move"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use proptest::strategy::Strategy;

    fn store() -> Arc<NoteStore> {
        let dir = tempfile::tempdir().expect("tempdir");
        // Leak the tempdir for the test's lifetime — the store holds
        // the path and the tests never restart the process.
        let dir = std::mem::ManuallyDrop::new(dir);
        let (store, load) = NoteStore::open_at(dir.path());
        assert_eq!(load, NotesLoad::Absent);
        store
    }

    fn file_anchor(path: &str) -> NoteAnchor {
        NoteAnchor::File {
            path: path.to_owned(),
        }
    }

    #[test]
    fn crud_round_trips_and_persists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = SearchService::new();
        let (store, load) = NoteStore::open_at(dir.path());
        assert_eq!(load, NotesLoad::Absent);

        let note = store
            .create(
                &service,
                Some("n1".into()),
                NoteFields {
                    title: "Duplicate invoice".into(),
                    body: "This is the copy of the March scan".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("~/scans/invoice.pdf"),
                },
                1_000,
            )
            .expect("create");
        assert_eq!(note.id, "n1");
        assert_eq!(note.created_at_ms, 1_000);

        // Update rewrites body and bumps updated_at, keeps created_at.
        let updated = store
            .update(
                &service,
                "n1",
                NoteFields {
                    title: "Duplicate invoice".into(),
                    body: "Copy of the March scan — verified".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("~/scans/invoice.pdf"),
                },
                2_000,
            )
            .expect("update");
        assert_eq!(updated.updated_at_ms, 2_000);
        assert_eq!(updated.created_at_ms, 1_000);

        // A fresh store over the same directory sees the persisted note.
        store.save().expect("save");
        let (reopened, load) = NoteStore::open_at(dir.path());
        assert_eq!(load, NotesLoad::Loaded);
        let restored = reopened.get("n1").expect("note survives restart");
        assert_eq!(restored.body, "Copy of the March scan — verified");
        assert_eq!(restored.updated_at_ms, 2_000);

        // Delete removes from store and index.
        reopened.delete(&service, "n1").expect("delete");
        assert!(reopened.get("n1").is_none());
        assert!(!service.doc_ids().iter().any(|id| id == "note://n1"));
    }

    #[test]
    fn duplicate_id_and_unknown_ids_are_typed() {
        let store = store();
        let service = SearchService::new();
        store
            .create(
                &service,
                Some("n1".into()),
                NoteFields {
                    title: "t".into(),
                    body: "b".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("~/a.txt"),
                },
                1,
            )
            .expect("first create");
        let dup = store.create(
            &service,
            Some("n1".into()),
            NoteFields {
                title: "t".into(),
                body: "b".into(),
                tags: vec![],
                notebook: None,
                anchor: file_anchor("~/a.txt"),
            },
            2,
        );
        assert!(dup.is_err(), "duplicate id must be typed-rejected");
        assert!(store
            .update(
                &service,
                "missing",
                NoteFields {
                    title: "t".into(),
                    body: "b".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("~/a"),
                },
                3,
            )
            .is_err());
        assert!(store.delete(&service, "missing").is_err());
    }

    #[test]
    fn anchored_note_follows_its_file() {
        let store = store();
        let service = SearchService::new();
        store
            .create(
                &service,
                Some("n1".into()),
                NoteFields {
                    title: "About the invoice".into(),
                    body: "check the total".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("~/docs/invoice.pdf"),
                },
                1,
            )
            .expect("create");
        store
            .create(
                &service,
                Some("n2".into()),
                NoteFields {
                    title: "About something else".into(),
                    body: "other file".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("~/docs/other.pdf"),
                },
                2,
            )
            .expect("create other");

        let moved =
            store.apply_file_move(&service, "~/docs/invoice.pdf", "~/docs/2024/invoice.pdf");
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].id, "n1");
        match &store.get("n1").expect("note exists").anchor {
            NoteAnchor::File { path } => assert_eq!(path, "~/docs/2024/invoice.pdf"),
            other => panic!("anchor should be a file anchor, got {other:?}"),
        }
        // The untouched note keeps its anchor.
        match &store.get("n2").expect("note exists").anchor {
            NoteAnchor::File { path } => assert_eq!(path, "~/docs/other.pdf"),
            other => panic!("anchor should be a file anchor, got {other:?}"),
        }
        // A move matching nothing is a no-op.
        assert!(store
            .apply_file_move(&service, "~/nowhere", "~/elsewhere")
            .is_empty());
    }

    #[test]
    fn notes_index_under_the_knowledge_type() {
        let store = store();
        let service = SearchService::new();
        store
            .create(
                &service,
                Some("n1".into()),
                NoteFields {
                    title: "Invoice follow-up".into(),
                    body: "the duplicate of the March scan needs review".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("~/scans/invoice.pdf"),
                },
                1,
            )
            .expect("create");

        // The note is searchable, under its note:// doc id.
        let (hits, _skipped) = service.query_filtered("invoice follow-up", 10, None);
        assert!(
            hits.iter().any(|hit| hit.doc_id == "note://n1"),
            "note content must be indexed, hits: {hits:?}"
        );

        // The classifier types it as knowledge — the distinct type.
        assert_eq!(
            crate::content_type::content_type("note://n1"),
            crate::content_type::ContentType::Knowledge
        );
    }

    /// D1.1 regression: the notes-only filter is `type:knowledge` —
    /// a `note://` doc is exactly the knowledge type, while a .md
    /// file is a `type:note` (document) hit and never a knowledge
    /// hit. The two types must never blur, or the notes library's
    /// full-text search would mix files into the note list.
    #[test]
    fn knowledge_scoped_full_text_search_returns_notes_not_markdown() {
        let store = store();
        let service = SearchService::new();
        service.add_document("~/docs/scratch.md", "check the total due on the invoice");
        store
            .create(
                &service,
                Some("n1".into()),
                NoteFields {
                    title: "Invoice follow-up".into(),
                    body: "check the total".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("~/scans/invoice.pdf"),
                },
                1,
            )
            .expect("create");

        let (knowledge_hits, _) = service
            .query_structured("type:knowledge AND total", 10)
            .expect("structured query");
        assert_eq!(knowledge_hits.len(), 1);
        assert_eq!(knowledge_hits[0].doc_id, "note://n1");

        let (note_type_hits, _) = service
            .query_structured("type:note AND total", 10)
            .expect("structured query");
        assert!(
            note_type_hits.iter().all(|hit| hit.doc_id != "note://n1"),
            "type:note must not catch knowledge notes; hits: {note_type_hits:?}"
        );
        assert!(
            note_type_hits
                .iter()
                .any(|hit| hit.doc_id == "~/docs/scratch.md"),
            "the .md file is the type:note hit; hits: {note_type_hits:?}"
        );
    }

    #[test]
    fn export_import_round_trips_notes() {
        let dir_a = tempfile::tempdir().expect("tempdir");
        let dir_b = tempfile::tempdir().expect("tempdir");
        let service_a = SearchService::new();
        let service_b = SearchService::new();
        let (store_a, _) = NoteStore::open_at(dir_a.path());
        let (store_b, _) = NoteStore::open_at(dir_b.path());

        store_a
            .create(
                &service_a,
                Some("n1".into()),
                NoteFields {
                    title: "Meeting actions".into(),
                    body: "budget decision at 12:30".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: NoteAnchor::Transcript {
                        path: "~/media/standup.mp3".into(),
                        start_ms: Some(753_000),
                    },
                },
                1,
            )
            .expect("create");
        store_a
            .create(
                &service_a,
                Some("n2".into()),
                NoteFields {
                    title: "Search follow-up".into(),
                    body: "review everything here".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: NoteAnchor::Search {
                        query: "type:invoice total".into(),
                    },
                },
                2,
            )
            .expect("create search-anchored");

        let records = store_a.export_records();
        assert_eq!(records.len(), 2);
        let restored = store_b.import_records(&service_b, &records);
        assert_eq!(restored, 2);
        assert_eq!(store_b.list().len(), 2);
        // The restored note is searchable on the importing machine.
        assert!(service_b.doc_ids().iter().any(|id| id == "note://n1"));

        // Import is merge-not-clobber: a duplicate id keeps the local
        // note; a garbage record is skipped, not fatal.
        let local_before = store_b.get("n1").expect("local note");
        let restored_again = store_b.import_records(
            &service_b,
            &[records[0].clone(), serde_json::json!({ "not": "a note" })],
        );
        assert_eq!(restored_again, 0);
        assert_eq!(store_b.get("n1").expect("local note"), local_before);
    }

    #[test]
    fn corrupt_notes_file_degrades_typed_and_keeps_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(NOTES_FILE);
        std::fs::write(&path, "{ not json").expect("write corrupt file");

        let (_, load) = NoteStore::open_at(dir.path());
        match load {
            NotesLoad::Rebuilt { reason } => {
                assert!(reason.contains("parse failed"), "{reason}");
            }
            other => panic!("corrupt file must degrade typed, got {other:?}"),
        }
        // The corrupt file is left in place for inspection.
        assert!(path.exists(), "the corrupt file must not be deleted");
    }

    #[test]
    fn future_version_degrades_with_the_version_logged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(NOTES_FILE);
        let future = serde_json::json!({ "version": 999, "notes": [] });
        std::fs::write(&path, future.to_string()).expect("write future file");

        let (_, load) = NoteStore::open_at(dir.path());
        match load {
            NotesLoad::Rebuilt { reason } => {
                assert!(reason.contains("999"), "{reason}");
            }
            other => panic!("future version must degrade typed, got {other:?}"),
        }
    }

    #[test]
    fn empty_fields_are_typed_rejections() {
        let store = store();
        let service = SearchService::new();
        assert!(store
            .create(
                &service,
                None,
                NoteFields {
                    title: "  ".into(),
                    body: "b".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("~/a"),
                },
                1,
            )
            .is_err());
        assert!(store
            .create(
                &service,
                None,
                NoteFields {
                    title: "t".into(),
                    body: "".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("~/a"),
                },
                2,
            )
            .is_err());
        assert!(store
            .create(
                &service,
                None,
                NoteFields {
                    title: "t".into(),
                    body: "b".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: NoteAnchor::File { path: " ".into() },
                },
                3,
            )
            .is_err());
    }

    // ---- D1.3: anchor management ----

    /// AC (D1.3): a file move journals one repair per moved note —
    /// old path, new path, the note it belongs to — and the journal
    /// is take-semantics: the first drain surfaces it, the second is
    /// empty (each repair is shown once; the retargeted anchor is the
    /// standing truth afterwards).
    #[test]
    fn apply_file_move_journals_the_repair_drained_once() {
        let store = store();
        let service = SearchService::new();
        store
            .create(
                &service,
                Some("n1".into()),
                NoteFields {
                    title: "Invoice".into(),
                    body: "b".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("~/scans/invoice.pdf"),
                },
                1,
            )
            .expect("note create");

        // A move of the anchored file journals one repair.
        let moved = store.apply_file_move(&service, "~/scans/invoice.pdf", "~/2026/invoice.pdf");
        assert_eq!(moved.len(), 1);
        let repairs = store.take_repairs();
        assert_eq!(repairs.len(), 1, "one moved note, one journal entry");
        assert_eq!(repairs[0].note_id, "n1");
        assert_eq!(repairs[0].note_title, "Invoice");
        assert_eq!(repairs[0].from_path, "~/scans/invoice.pdf");
        assert_eq!(repairs[0].to_path, "~/2026/invoice.pdf");

        // Take-semantics: the drain empties the journal.
        assert!(
            store.take_repairs().is_empty(),
            "a drained repair must not resurface"
        );

        // A move touching no file anchor journals nothing.
        store.apply_file_move(&service, "~/unrelated.txt", "~/elsewhere.txt");
        assert!(store.take_repairs().is_empty());
    }

    /// AC (D1.3): a re-anchor is a store update — it persists, so a
    /// fresh store opened from the same data dir (a restart) serves
    /// the new anchor, never the old one.
    #[test]
    fn reanchor_persists_across_a_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dir = std::mem::ManuallyDrop::new(dir);
        let (store, _) = NoteStore::open_at(dir.path());
        let service = SearchService::new();
        store
            .create(
                &service,
                Some("n1".into()),
                NoteFields {
                    title: "Interview".into(),
                    body: "b".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("~/media/interview.wav"),
                },
                1,
            )
            .expect("note create");

        // Re-anchor: file → transcript with an offset.
        let updated = store
            .update(
                &service,
                "n1",
                NoteFields {
                    title: "Interview".into(),
                    body: "b".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: NoteAnchor::Transcript {
                        path: "~/media/interview.wav".into(),
                        start_ms: Some(90_000),
                    },
                },
                2,
            )
            .expect("reanchor update");
        assert_eq!(
            updated.anchor,
            NoteAnchor::Transcript {
                path: "~/media/interview.wav".into(),
                start_ms: Some(90_000),
            }
        );

        // Restart: a fresh store from the same data dir.
        let (rebooted, load) = NoteStore::open_at(dir.path());
        assert_eq!(load, NotesLoad::Loaded);
        let note = rebooted.get("n1").expect("note survives the restart");
        assert_eq!(
            note.anchor,
            NoteAnchor::Transcript {
                path: "~/media/interview.wav".into(),
                start_ms: Some(90_000),
            },
            "the re-anchored anchor is the standing truth"
        );
    }

    // ---- D1.5: the typed input contract ----

    use soryn_core::{validate_plan, FallbackPlanner, Intent, Plan, PlanStep, Planner};

    /// The registered card, exactly as `register_notes_capability`
    /// attaches it — the tests must validate against the real contract,
    /// not a hand-copied fixture.
    fn notes_card() -> soryn_core::CapabilityMetadata {
        let metadata = notes_capability_metadata();
        assert!(
            !metadata.input_schema.is_null(),
            "the notes card must carry a typed input schema (D1.5)"
        );
        metadata
    }

    #[test]
    fn schema_rejects_an_unknown_operation_at_plan_time() {
        let plan = Plan {
            steps: vec![PlanStep {
                capability: NOTES_CAPABILITY.to_owned(),
                input: json!({"operation": "purge"}),
            }],
        };
        let err = validate_plan(&plan, &[notes_card()]).unwrap_err();
        match err {
            soryn_core::CoreError::InvalidPlan(message) => {
                assert!(message.contains("operation"), "{message}");
                assert!(message.contains("purge"), "{message}");
            }
            other => panic!("expected InvalidPlan, got {other:?}"),
        }
    }

    #[test]
    fn schema_rejects_a_missing_operation_at_plan_time() {
        let plan = Plan {
            steps: vec![PlanStep {
                capability: NOTES_CAPABILITY.to_owned(),
                input: json!({"title": "no operation"}),
            }],
        };
        let err = validate_plan(&plan, &[notes_card()]).unwrap_err();
        match err {
            soryn_core::CoreError::InvalidPlan(message) => {
                assert!(message.contains("operation"), "{message}");
            }
            other => panic!("expected InvalidPlan, got {other:?}"),
        }
    }

    #[test]
    fn schema_rejects_a_malformed_anchor_at_plan_time() {
        // The anchor is a typed object in the contract: a string anchor
        // — the shape a confused planner might emit — is rejected before
        // any step runs.
        let plan = Plan {
            steps: vec![PlanStep {
                capability: NOTES_CAPABILITY.to_owned(),
                input: json!({"operation": "create", "title": "t", "body": "b", "anchor": "~/a"}),
            }],
        };
        let err = validate_plan(&plan, &[notes_card()]).unwrap_err();
        match err {
            soryn_core::CoreError::InvalidPlan(message) => {
                assert!(message.contains("anchor"), "{message}");
            }
            other => panic!("expected InvalidPlan, got {other:?}"),
        }
    }

    #[test]
    fn schema_accepts_the_canonical_create_step() {
        let plan = Plan {
            steps: vec![PlanStep {
                capability: NOTES_CAPABILITY.to_owned(),
                input: json!({
                    "operation": "create",
                    "title": "Duplicate invoice",
                    "body": "This is the copy of the March scan",
                    "anchor": {"kind": "file", "path": "~/scans/invoice.pdf"}
                }),
            }],
        };
        assert!(validate_plan(&plan, &[notes_card()]).is_ok());
    }

    #[test]
    fn fallback_planner_composes_a_validated_notes_plan() {
        // The canonical intent: an automation or user ask that names the
        // capability, with the note payload as the intent's structured
        // context. The fallback planner (the typed floor the stage-2
        // LLM planner degrades to) composes the step; validation against
        // the real card accepts it.
        let intent = Intent::new("save a note with notes.manage").with_payload(json!({
            "operation": "create",
            "title": "Follow up",
            "body": "Re-check the March duplicate",
            "anchor": {"kind": "file", "path": "~/scans/invoice.pdf"}
        }));
        let plan = FallbackPlanner
            .plan(&intent, &[notes_card()])
            .expect("the intent names notes.manage, so it plans");
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].capability, NOTES_CAPABILITY);
        validate_plan(&plan, &[notes_card()]).expect("the composed notes plan validates");
    }

    // D1.4: backlinks ----------------------------------------------------

    /// A random anchor over a small shared-target pool: several notes
    /// per target, one note alone, and untouched targets all occur
    /// across the generated graphs.
    fn prop_anchor() -> impl Strategy<Value = NoteAnchor> {
        (0..6u64).prop_map(|n| match n % 3 {
            0 => NoteAnchor::File {
                path: "/shared/file.pdf".into(),
            },
            1 => NoteAnchor::Search {
                query: "shared query".into(),
            },
            _ => NoteAnchor::Transcript {
                path: "/shared/media.wav".into(),
                start_ms: (n % 2 == 0).then_some(n * 1_000),
            },
        })
    }

    /// D1.4 acceptance (property test over random note/anchor graphs):
    /// the backlink index matches the NoteStore state exactly — for
    /// every target, the store's `backlinks_for_*` answers exactly the
    /// notes whose anchor targets it, ascending by id, and a
    /// `BacklinkIndex` built over `list()` answers the same ids.
    proptest! {
        #[test]
        fn prop_backlink_index_matches_the_store_exactly(
            anchors in prop::collection::vec(prop_anchor(), 0..24),
        ) {
            fn key_of(anchor: &NoteAnchor) -> BacklinkKey {
                BacklinkKey::anchors_of(anchor)[0].clone()
            }

            let dir = tempfile::tempdir().expect("tempdir");
            let store = NoteStore::open_at(dir.path()).0;
            let service = SearchService::new();
            let notes: Vec<Note> = anchors
                .into_iter()
                .enumerate()
                .map(|(i, anchor)| Note {
                    id: format!("n{i:02}"),
                    title: format!("note {i}"),
                    body: format!("body {i}"),
                    tags: Vec::new(),
                    notebook: None,
                    anchor,
                    created_at_ms: 1_000,
                    updated_at_ms: 1_000,
                })
                .collect();
            for note in &notes {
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
                        1_000,
                    )
                    .expect("ids are unique and anchors valid");
            }
            let stored = store.list();
            assert_eq!(stored.len(), notes.len());
            let index = BacklinkIndex::build(stored.iter());

            // Every fixed pool target plus targets the graph missed.
            for key in [
                BacklinkKey::File { path: "/shared/file.pdf".into() },
                BacklinkKey::Search { query: "shared query".into() },
                BacklinkKey::Transcript { path: "/shared/media.wav".into() },
                BacklinkKey::File { path: "/absent".into() },
                BacklinkKey::Search { query: "absent".into() },
                BacklinkKey::Transcript { path: "/absent".into() },
            ] {
                let expected: Vec<String> = stored
                    .iter()
                    .filter(|note| key_of(&note.anchor) == key)
                    .map(|note| note.id.clone())
                    .collect();
                let answered = match &key {
                    BacklinkKey::File { path } => store.backlinks_for_file(path),
                    BacklinkKey::Search { query } => store.backlinks_for_query(query),
                    BacklinkKey::Transcript { path } => store.backlinks_for_transcript(path),
                };
                let answered_ids: Vec<String> =
                    answered.iter().map(|note| note.id.clone()).collect();
                assert_eq!(answered_ids, expected, "store mismatch for {key:?}");
                // Ascending by id, always — the BTreeSet contract.
                let mut sorted = answered_ids.clone();
                sorted.sort();
                assert_eq!(answered_ids, sorted, "order mismatch for {key:?}");
                // The standalone index answers the same ids.
                let index_ids = match &key {
                    BacklinkKey::File { path } => index.for_file(path),
                    BacklinkKey::Search { query } => index.for_query(query),
                    BacklinkKey::Transcript { path } => index.for_transcript(path),
                };
                assert_eq!(index_ids, expected, "index mismatch for {key:?}");
            }
        }
    }

    /// D1.4: two notes on one file both answer; transcript anchors on
    /// the same media share the key regardless of offset (offsets
    /// refine display, not identity); a re-anchor moves the answer
    /// with the store — nothing cached.
    #[test]
    fn backlinks_answer_shared_targets_and_follow_the_store() {
        let store = store();
        let service = SearchService::new();
        for (id, anchor) in [
            ("n1", file_anchor("/shared/a.pdf")),
            ("n2", file_anchor("/shared/a.pdf")),
            (
                "n3",
                NoteAnchor::Transcript {
                    path: "/shared/m.wav".into(),
                    start_ms: None,
                },
            ),
            (
                "n4",
                NoteAnchor::Transcript {
                    path: "/shared/m.wav".into(),
                    start_ms: Some(90_000),
                },
            ),
        ] {
            store
                .create(
                    &service,
                    Some(id.into()),
                    NoteFields {
                        title: format!("t {id}"),
                        body: "b".into(),
                        tags: vec![],
                        notebook: None,
                        anchor,
                    },
                    1_000,
                )
                .expect("create");
        }
        let ids = |notes: &[Note]| -> Vec<String> {
            notes.iter().map(|note| note.id.clone()).collect()
        };
        assert_eq!(
            ids(&store.backlinks_for_file("/shared/a.pdf")),
            vec!["n1".to_string(), "n2".to_string()]
        );
        assert_eq!(
            ids(&store.backlinks_for_transcript("/shared/m.wav")),
            vec!["n3".to_string(), "n4".to_string()],
            "offsets refine display, not identity"
        );
        assert!(store.backlinks_for_file("/other.pdf").is_empty());

        store
            .update(
                &service,
                "n2",
                NoteFields {
                    title: "t n2".into(),
                    body: "b".into(),
                    tags: vec![],
                    notebook: None,
                    anchor: file_anchor("/other.pdf"),
                },
                2_000,
            )
            .expect("update");
        assert_eq!(
            ids(&store.backlinks_for_file("/shared/a.pdf")),
            vec!["n1".to_string()],
            "the answer follows the store, never a cache"
        );
        assert_eq!(
            ids(&store.backlinks_for_file("/other.pdf")),
            vec!["n2".to_string()]
        );
    }

    /// D1.4 (unit): the pure derivation over a slice answers the ids
    /// the index holds — slice order for `backlinks_for` (the store
    /// passes its ascending `list()`), ascending for the index.
    #[test]
    fn backlinks_for_over_a_slice_matches_the_index() {
        let note = |id: &str, anchor: NoteAnchor| Note {
            id: id.to_owned(),
            title: id.to_owned(),
            body: String::new(),
            tags: Vec::new(),
            notebook: None,
            anchor,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let notes = vec![
            note("b", NoteAnchor::File { path: "/f".into() }),
            note("a", NoteAnchor::File { path: "/f".into() }),
            note(
                "c",
                NoteAnchor::Transcript {
                    path: "/m.wav".into(),
                    start_ms: Some(5_000),
                },
            ),
            note("d", NoteAnchor::Search { query: "q".into() }),
        ];
        let key = BacklinkKey::File {
            path: "/f".into(),
        };
        let rows = backlinks_for(&notes, &key);
        assert_eq!(
            rows.iter().map(|note| note.id.as_str()).collect::<Vec<_>>(),
            vec!["b", "a"],
            "slice order, the store's stable id order for a list() input"
        );
        let index = BacklinkIndex::build(notes.iter());
        assert_eq!(index.for_file("/f"), vec!["a".to_string(), "b".to_string()]);
        assert_eq!(index.for_file("/absent"), Vec::<String>::new());
        assert_eq!(index.for_query("q"), vec!["d".to_string()]);
        assert_eq!(index.for_transcript("/m.wav"), vec!["c".to_string()]);
    }
}

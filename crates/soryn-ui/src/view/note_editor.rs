//! D1.2: the note editor — create/edit/delete a knowledge note in a
//! dedicated pane, with debounced autosave, typed conflict handling,
//! and a session-scoped undo for deletes. Plain state machine, no
//! widgets: the shell's editor pane is a thin projection over this
//! module, exactly the `NotesLibrary` contract.
//!
//! Autosave model: every keystroke marks the draft dirty and — the
//! moment no save is in flight — dispatches one; a landing save that
//! finds the draft dirty again re-dispatches immediately
//! (leading-edge on change, trailing-edge on landing). Each tick of
//! that cycle first snapshots the draft into `last_autosave`, the
//! durable artifact. A crash therefore loses at most the keystroke
//! inside the in-flight save, never a whole draft. Runtime-agnostic:
//! no timer dependency, only the view-model's one-save-at-a-time
//! rule pacing the writes.
//!
//! Conflicts: an edit save carries the `updated_at_ms` the editor
//! opened on (its optimistic base). The backend compares it to the
//! store's copy and answers [`NoteSaveOutcome::Conflict`] with the
//! store's current note when they disagree — nothing is overwritten
//! silently; the editor offers keep-mine / reload-theirs.
//!
//! Tags ride as a first-class store field (`Note.tags`, additive with
//! `serde(default)` under format version 1); the editor's tag draft
//! is comma-separated text, normalized by the same rules the store
//! applies ([`parse_tags`] mirrors `soryn_ai::normalize_tags`; the
//! backend's golden round-trip test pins the two as identical).

use crate::view::notes::{NoteAnchorKind, NoteSummary};

/// The editor's tag draft (`"invoices, march"`) as the tags a note
/// persists — trimmed, empties dropped, duplicates deduped in
/// first-seen order. Pure and byte-exact: what this returns is what
/// the store normalizes to.
pub fn parse_tags(draft: &str) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    draft
        .split(',')
        .map(|tag| tag.trim().to_owned())
        .filter(|tag| !tag.is_empty())
        .filter(|tag| seen.insert(tag.clone()))
        .collect()
}

/// The content a save carries. `anchor_kind`/`anchor_value` matter on
/// create only (a new note must be anchored — the store has no
/// unanchored variant); an update preserves the stored anchor. For
/// transcripts, `anchor_start_ms` is the optional offset into the
/// media (D1.3); the backend ignores it on non-transcript kinds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteDraft {
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub anchor_kind: NoteAnchorKind,
    pub anchor_value: String,
    /// D1.3: the transcript anchor's offset, create-only (updates
    /// preserve the stored anchor). `None` = start at the beginning.
    pub anchor_start_ms: Option<u64>,
}

/// What the shell should dispatch for the editor's current draft —
/// the one decision autosave ticks, the Done button, and Escape's
/// close-with-save all share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorSave {
    Create(NoteDraft),
    Update {
        id: String,
        base_updated_at_ms: u64,
        draft: NoteDraft,
    },
}

/// A deleted note, exactly as it was — the undo buffer. The anchor
/// rides as the store's own serde value so a restore is exact without
/// this module importing soryn-ai types.
#[derive(Debug, Clone, PartialEq)]
pub struct DeletedNote {
    pub id: String,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    /// The notebook, carried verbatim — restore re-categorizes the
    /// note exactly where deletion found it.
    pub notebook: Option<String>,
    pub created_at_ms: u64,
    /// The anchor serialized verbatim (`{"kind": ..., ...}`) — handed
    /// back untouched on restore.
    pub anchor_json: serde_json::Value,
}

/// What the editor is editing: a fresh note, or an existing one with
/// the optimistic base its edits were opened on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorTarget {
    New,
    Existing { id: String, base_updated_at_ms: u64 },
}

/// The note editor's state machine. Lives in `ShellState` for the
/// whole session: the undo buffer survives the pane closing, so a
/// delete stays undoable until the session ends (or the undo lands).
#[derive(Debug, Clone, PartialEq)]
pub struct NoteEditor {
    target: Option<EditorTarget>,
    title: String,
    body: String,
    tags_draft: String,
    /// Create-only: the anchor the new note claims.
    anchor_kind: NoteAnchorKind,
    anchor_value: String,
    /// Create-only, transcript-kind only: the offset draft, verbatim
    /// text; the parse happens at dispatch (`parse_offset_ms`).
    anchor_start_ms: String,
    dirty: bool,
    save_in_flight: bool,
    /// The content as of the last autosave snapshot — the durable
    /// artifact a crash recovery reads. `None` until a dirty draft
    /// first snapshots.
    last_autosave: Option<NoteDraft>,
    /// The typed conflict: the store's current copy, held until the
    /// user keeps theirs (reload) or overwrites (keep mine).
    conflict: Option<NoteSummary>,
    error: Option<String>,
    confirm_delete: bool,
    deleted: Option<DeletedNote>,
    undo_in_flight: bool,
}

impl NoteEditor {
    pub fn new() -> Self {
        Self {
            target: None,
            title: String::new(),
            body: String::new(),
            tags_draft: String::new(),
            anchor_kind: NoteAnchorKind::File,
            anchor_value: String::new(),
            anchor_start_ms: String::new(),
            dirty: false,
            save_in_flight: false,
            last_autosave: None,
            conflict: None,
            error: None,
            confirm_delete: false,
            deleted: None,
            undo_in_flight: false,
        }
    }

    // ---- open / close ----

    pub fn is_open(&self) -> bool {
        self.target.is_some()
    }

    /// The id being edited (`None` on a new note).
    pub fn target_id(&self) -> Option<&str> {
        match &self.target {
            Some(EditorTarget::Existing { id, .. }) => Some(id),
            _ => None,
        }
    }

    pub fn is_new(&self) -> bool {
        matches!(self.target, Some(EditorTarget::New))
    }

    /// Start a new note. The undo buffer is untouched — a session's
    /// undo outlives the editor closing and reopening.
    pub fn start_new(&mut self) {
        let deleted = self.deleted.clone();
        *self = Self {
            deleted,
            target: Some(EditorTarget::New),
            anchor_kind: NoteAnchorKind::File,
            anchor_start_ms: String::new(),
            ..Self::new()
        };
    }

    /// Open on an existing note; the note's `updated_at_ms` becomes
    /// the optimistic base every edit save carries.
    pub fn start_edit(&mut self, note: NoteSummary) {
        let deleted = self.deleted.clone();
        *self = Self {
            deleted,
            target: Some(EditorTarget::Existing {
                id: note.id,
                base_updated_at_ms: note.updated_at_ms,
            }),
            title: note.title,
            body: note.body,
            tags_draft: note.tags.join(", "),
            anchor_kind: note.anchor_kind,
            anchor_value: note.anchor_label,
            anchor_start_ms: note
                .anchor_start_ms
                .map(|ms| ms.to_string())
                .unwrap_or_default(),
            ..Self::new()
        };
    }

    /// Close the pane. A dirty draft is not dropped: its content is
    /// snapshotted and, if a save is not already in flight, returned
    /// as the save to dispatch — closing loses nothing the store
    /// would accept. A pending conflict is dropped with the pane (the
    /// draft it guarded is abandoned).
    pub fn close(&mut self) -> Option<EditorSave> {
        let save = self.save_if_dirty();
        self.target = None;
        self.confirm_delete = false;
        self.conflict = None;
        save
    }

    /// The shared close/autosave tail: snapshot the dirty draft and,
    /// when no save is in flight, hand out the dispatch.
    fn save_if_dirty(&mut self) -> Option<EditorSave> {
        if !self.dirty || self.target.is_none() {
            return None;
        }
        let draft = self.draft();
        match &self.target {
            Some(EditorTarget::New) => {
                if !Self::is_persistable(&draft) {
                    return None;
                }
                self.last_autosave = Some(draft.clone());
                if self.save_in_flight {
                    return None;
                }
                self.save_in_flight = true;
                Some(EditorSave::Create(draft))
            }
            Some(EditorTarget::Existing {
                id,
                base_updated_at_ms,
            }) => {
                self.last_autosave = Some(draft.clone());
                if self.save_in_flight {
                    return None;
                }
                self.save_in_flight = true;
                Some(EditorSave::Update {
                    id: id.clone(),
                    base_updated_at_ms: *base_updated_at_ms,
                    draft,
                })
            }
            None => None,
        }
    }

    /// A note the store would accept: the store validates both title
    /// and body non-empty. A draft below the bar is not autosaved —
    /// there is nothing to persist yet.
    fn is_persistable(draft: &NoteDraft) -> bool {
        !draft.title.trim().is_empty() && !draft.body.trim().is_empty()
    }

    // ---- field edits ----

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn body(&self) -> &str {
        &self.body
    }

    pub fn tags_draft(&self) -> &str {
        &self.tags_draft
    }

    pub fn anchor_kind(&self) -> NoteAnchorKind {
        self.anchor_kind
    }

    pub fn anchor_value(&self) -> &str {
        &self.anchor_value
    }

    /// The transcript offset draft, verbatim (D1.3).
    pub fn anchor_start_ms(&self) -> &str {
        &self.anchor_start_ms
    }

    pub fn title_changed(&mut self, title: String) {
        self.title = title;
        self.dirty = true;
    }

    pub fn body_changed(&mut self, body: String) {
        self.body = body;
        self.dirty = true;
    }

    pub fn tags_changed(&mut self, tags: String) {
        self.tags_draft = tags;
        self.dirty = true;
    }

    pub fn anchor_kind_cycled(&mut self) {
        self.anchor_kind = match self.anchor_kind {
            NoteAnchorKind::File => NoteAnchorKind::Search,
            NoteAnchorKind::Search => NoteAnchorKind::Transcript,
            NoteAnchorKind::Transcript => NoteAnchorKind::File,
        };
    }

    pub fn anchor_value_changed(&mut self, value: String) {
        self.anchor_value = value;
        self.dirty = true;
    }

    /// The transcript offset draft changed (D1.3, create-time).
    pub fn anchor_start_ms_changed(&mut self, draft: String) {
        self.anchor_start_ms = draft;
        self.dirty = true;
    }

    /// The offset draft as the request carries it — blank is "no
    /// offset"; anything else must be a whole number. Pure and
    /// public: the anchor panel applies the same rule, so both
    /// surfaces reject identically.
    pub fn parse_offset_ms(draft: &str) -> Result<Option<u64>, String> {
        let trimmed = draft.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        trimmed
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("start offset `{trimmed}` is not a whole number of milliseconds"))
    }

    /// The editor's current content as a save-shaped draft.
    pub fn draft(&self) -> NoteDraft {
        NoteDraft {
            title: self.title.clone(),
            body: self.body.clone(),
            tags: parse_tags(&self.tags_draft),
            anchor_kind: self.anchor_kind,
            anchor_value: self.anchor_value.clone(),
            anchor_start_ms: Self::parse_offset_ms(&self.anchor_start_ms).unwrap_or(None),
        }
    }

    // ---- autosave ----

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn is_saving(&self) -> bool {
        self.save_in_flight
    }

    /// The autosave check: snapshot the dirty draft into the durable
    /// artifact, and dispatch a save if one is not already in flight.
    /// A not-dirty editor is a no-op (the shell calls this on every
    /// keystroke and on every save landing).
    pub fn autosave_due(&mut self) -> Option<EditorSave> {
        self.save_if_dirty()
    }

    /// The last autosave snapshot — what a crash recovery would find.
    pub fn autosave_snapshot(&self) -> Option<&NoteDraft> {
        self.last_autosave.as_ref()
    }

    /// The save (or a retried one) landed. The optimistic base moves
    /// to the stored note; the draft is clean exactly when the typed
    /// content now matches what came back (keystrokes during the save
    /// keep it dirty — the next tick saves them).
    pub fn save_landed(&mut self, summary: &NoteSummary) {
        self.save_in_flight = false;
        self.error = None;
        match &mut self.target {
            Some(EditorTarget::Existing {
                base_updated_at_ms, ..
            }) => {
                *base_updated_at_ms = summary.updated_at_ms;
            }
            Some(EditorTarget::New) => {
                self.target = Some(EditorTarget::Existing {
                    id: summary.id.clone(),
                    base_updated_at_ms: summary.updated_at_ms,
                });
            }
            None => {}
        }
        let draft = self.draft();
        self.dirty = draft.title != summary.title
            || draft.body != summary.body
            || draft.tags != summary.tags;
    }

    /// The save failed typed: the reason renders; the draft stays
    /// dirty so the next tick retries — an autosave failure never
    /// silently stops saving.
    pub fn save_failed(&mut self, reason: String) {
        self.save_in_flight = false;
        self.error = Some(reason);
    }

    // ---- conflicts ----

    /// The typed conflict: the store's copy no longer matches the
    /// editor's base. Held (with the store's note) until resolved.
    pub fn conflict_detected(&mut self, theirs: NoteSummary) {
        self.save_in_flight = false;
        self.error = None;
        self.conflict = Some(theirs);
    }

    pub fn conflict(&self) -> Option<&NoteSummary> {
        self.conflict.as_ref()
    }

    /// Keep mine: overwrite the store's copy with the editor's draft,
    /// based on the store's current stamp (the one just observed) so
    /// the overwrite is itself conflict-checked.
    pub fn keep_mine(&mut self) -> Option<EditorSave> {
        let theirs = self.conflict.take()?;
        let id = match &self.target {
            Some(EditorTarget::Existing { id, .. }) => id.clone(),
            _ => return None,
        };
        let draft = self.draft();
        self.last_autosave = Some(draft.clone());
        self.save_in_flight = true;
        Some(EditorSave::Update {
            id,
            base_updated_at_ms: theirs.updated_at_ms,
            draft,
        })
    }

    /// Reload theirs: abandon the draft and load the store's copy.
    /// Answers whether the body buffer must be re-synced (the shell
    /// owns the text_editor projection).
    pub fn reload_theirs(&mut self) -> bool {
        let Some(theirs) = self.conflict.take() else {
            return false;
        };
        let target = self.target.take();
        self.start_edit(theirs);
        self.target = target;
        true
    }

    // ---- delete & undo ----

    pub fn confirm_delete(&self) -> bool {
        self.confirm_delete
    }

    /// Delete asks once: the first press arms the confirm; nothing
    /// re-asks and nothing deletes yet.
    pub fn begin_delete(&mut self) -> bool {
        match &self.target {
            Some(EditorTarget::Existing { .. }) => {
                self.confirm_delete = true;
                true
            }
            _ => false,
        }
    }

    pub fn cancel_delete(&mut self) {
        self.confirm_delete = false;
    }

    /// The confirmed delete: answer the id to dispatch. The pane
    /// closes only when the delete lands ([`Self::deleted`]).
    pub fn delete_dispatch(&mut self) -> Option<String> {
        if !self.confirm_delete {
            return None;
        }
        self.confirm_delete = false;
        self.target_id().map(str::to_owned)
    }

    /// The delete landed: the pane closes onto the deleted state and
    /// the undo buffer takes the note (session-scoped).
    pub fn deleted(&mut self, deleted: DeletedNote) {
        self.target = None;
        self.title = String::new();
        self.body = String::new();
        self.tags_draft = String::new();
        self.anchor_value = String::new();
        self.anchor_start_ms = String::new();
        self.dirty = false;
        self.save_in_flight = false;
        self.last_autosave = None;
        self.conflict = None;
        self.error = None;
        self.confirm_delete = false;
        self.deleted = Some(deleted);
        self.undo_in_flight = false;
    }

    /// The delete failed typed: the pane stays open on the note.
    pub fn delete_failed(&mut self, reason: String) {
        self.error = Some(format!("delete failed — {reason}"));
    }

    /// The undo banner's note, if one awaits.
    pub fn deleted_note(&self) -> Option<&DeletedNote> {
        self.deleted.as_ref()
    }

    pub fn is_undo_in_flight(&self) -> bool {
        self.undo_in_flight
    }

    /// The Undo press: hand out a copy for the backend while the
    /// buffer stays — a failed restore must still be undoable.
    pub fn undo_dispatch(&mut self) -> Option<DeletedNote> {
        if self.undo_in_flight {
            return None;
        }
        self.undo_in_flight = true;
        self.deleted.clone()
    }

    /// The restore failed typed: the buffer stays, the button lives.
    pub fn undo_failed(&mut self, reason: String) {
        self.undo_in_flight = false;
        self.error = Some(format!("undo failed — {reason}"));
    }

    /// The restore landed: the undo is spent.
    pub fn restored(&mut self) {
        self.undo_in_flight = false;
        self.deleted = None;
        self.error = None;
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

impl Default for NoteEditor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(id: &str, title: &str, body: &str, updated: u64) -> NoteSummary {
        NoteSummary {
            id: id.to_string(),
            title: title.to_string(),
            body: body.to_string(),
            tags: vec!["invoices".to_string()],
            anchor_kind: NoteAnchorKind::File,
            anchor_label: "~/scans/invoice.pdf".to_string(),
            anchor_start_ms: None,
            created_at_ms: 1_000,
            updated_at_ms: updated,
        }
    }

    // ---- parse_tags ----

    #[test]
    fn parse_tags_trims_dedupes_and_drops_empties_in_order() {
        assert_eq!(
            parse_tags("  invoices , , invoices ,march,  "),
            vec!["invoices".to_string(), "march".to_string()]
        );
        assert_eq!(parse_tags(""), Vec::<String>::new());
        assert_eq!(parse_tags("   "), Vec::<String>::new());
    }

    // ---- golden round-trip ----

    /// D1.2 acceptance (golden): the editor's typed content is
    /// byte-identical after the full draft → save-shape → reopened
    /// editor cycle — the fixture carries unicode, newlines, and a
    /// messy tag draft.
    #[test]
    fn editor_content_round_trips_byte_identically_through_a_save() {
        const TITLE: &str = "Résumé — invoices 明细";
        const BODY: &str = "line one\n\nline three\t(tabbed) — ✓";
        const TAGS_DRAFT: &str = "  invoices , march , invoices , 明细 ";

        let mut editor = NoteEditor::new();
        editor.start_new();
        editor.title_changed(TITLE.to_string());
        editor.body_changed(BODY.to_string());
        editor.tags_changed(TAGS_DRAFT.to_string());

        // The save the shell dispatches carries the exact typed bytes.
        let draft = match editor.autosave_due().expect("a dirty draft saves") {
            EditorSave::Create(draft) => draft,
            EditorSave::Update { .. } => panic!("a new note creates"),
        };
        assert_eq!(draft.title, TITLE);
        assert_eq!(draft.body, BODY);
        assert_eq!(draft.tags, parse_tags(TAGS_DRAFT));

        // The store's answer (as notes_list would report it) reopens
        // byte-identical — tags normalized exactly as parse_tags did.
        let mut stored = summary("n1", TITLE, BODY, 2_000);
        stored.tags = draft.tags.clone();
        editor.save_landed(&stored);
        let mut reopened = NoteEditor::new();
        reopened.start_edit(stored.clone());
        assert_eq!(reopened.title(), TITLE);
        assert_eq!(reopened.body(), BODY);
        assert_eq!(reopened.tags_draft(), "invoices, march, 明细");
        assert_eq!(reopened.draft().tags, draft.tags);
    }

    // ---- autosave / fault injection ----

    /// D1.2 acceptance (fault injection): a crash while a save is in
    /// flight loses at most that keystroke. Keystrokes land, the
    /// save dispatches (the snapshot is the durable artifact), one
    /// more keystroke lands mid-flight, the process "dies" — the
    /// recovery reads the last snapshot and finds everything but the
    /// keystroke that was being written.
    #[test]
    fn a_crash_loses_at_most_the_last_keystroke() {
        let mut editor = NoteEditor::new();
        editor.start_edit(summary("n1", "Shopping", "milk", 2_000));

        // Four keystrokes, then the save dispatches (the snapshot is
        // the durable artifact, taken at dispatch).
        for c in ["a", "b", "c", "d"] {
            editor.body_changed(format!("milk {c}"));
        }
        editor.autosave_due();
        assert_eq!(
            editor.autosave_snapshot().expect("snapshotted").body,
            "milk d"
        );

        // One more keystroke, then the crash — nothing further
        // persists.
        editor.body_changed("milk d+".to_string());

        // Recovery: what the store holds is the last snapshot —
        // exactly one keystroke behind the draft.
        let recovered = editor.autosave_snapshot().expect("snapshot survives");
        assert_eq!(recovered.body, "milk d");
        assert_eq!(recovered.body, editor.body().strip_suffix('+').unwrap());
    }

    /// The tick on a clean editor is a no-op; a failed autosave keeps
    /// the draft dirty so the next tick retries; a keystroke during an
    /// in-flight save stays dirty and lands on a later tick.
    #[test]
    fn autosave_never_stops_on_failure_or_races_a_keystroke() {
        let mut editor = NoteEditor::new();
        editor.start_edit(summary("n1", "t", "b", 2_000));
        assert!(editor.autosave_due().is_none(), "clean draft never saves");

        editor.body_changed("b2".into());
        assert!(matches!(
            editor.autosave_due(),
            Some(EditorSave::Update { ref id, base_updated_at_ms: 2_000, .. }) if id == "n1"
        ));
        // Keystroke while the save is in flight: snapshot updates, no
        // second dispatch.
        editor.body_changed("b3".into());
        assert!(editor.autosave_due().is_none(), "one save at a time");
        assert_eq!(
            editor.autosave_snapshot().expect("snapshot").body,
            "b3",
            "the durable snapshot tracks the newest draft"
        );

        // The stale save lands: the newer keystroke keeps it dirty.
        editor.save_landed(&summary("n1", "t", "b2", 3_000));
        assert!(editor.is_dirty(), "b3 never landed");
        // …and the failure path keeps it dirty too.
        editor.save_failed("disk full".into());
        assert!(editor.error().is_some());
        assert!(editor.is_dirty());
        assert!(matches!(
            editor.autosave_due(),
            Some(EditorSave::Update {
                base_updated_at_ms: 3_000,
                ..
            })
        ));
    }

    // ---- conflicts ----

    /// A conflict lands typed with the store's copy; keep-mine
    /// overwrites on the store's fresh stamp; reload-theirs abandons
    /// the draft byte-faithfully.
    #[test]
    fn conflicts_offer_keep_mine_and_reload_theirs() {
        let mut editor = NoteEditor::new();
        editor.start_edit(summary("n1", "t", "b", 2_000));
        editor.body_changed("mine".into());

        let theirs = summary("n1", "t", "theirs", 9_000);
        editor.conflict_detected(theirs.clone());
        assert_eq!(editor.conflict().map(|c| c.body.as_str()), Some("theirs"));

        // Keep mine: an overwrite based on the store's current stamp.
        assert!(matches!(
            editor.keep_mine(),
            Some(EditorSave::Update { ref id, base_updated_at_ms: 9_000, .. }) if id == "n1"
        ));

        // Reload theirs: the draft becomes the store's copy, byte for
        // byte, clean and re-based.
        editor.conflict_detected(theirs.clone());
        assert!(editor.reload_theirs());
        assert_eq!(editor.body(), "theirs");
        assert!(!editor.is_dirty());
        assert!(editor.conflict().is_none());
        assert!(
            !editor.reload_theirs(),
            "a second reload without a conflict is a no-op"
        );
        assert_eq!(editor.body(), "theirs");
    }

    // ---- delete & undo ----

    /// D1.2 acceptance: delete asks once and is undoable within the
    /// session — the confirm arms exactly once, the landing fills the
    /// undo buffer, and a failed undo keeps the buffer alive.
    #[test]
    fn delete_asks_once_and_stays_undoable_within_the_session() {
        let mut editor = NoteEditor::new();
        editor.start_edit(summary("n1", "t", "b", 2_000));

        // Delete asks once — never twice, never silently.
        assert!(editor.begin_delete());
        assert!(editor.confirm_delete());
        editor.cancel_delete();
        assert!(!editor.confirm_delete());
        assert!(editor.begin_delete());

        // The confirmed delete hands out the id…
        assert_eq!(editor.delete_dispatch().as_deref(), Some("n1"));
        assert!(!editor.confirm_delete(), "the ask is spent");
        assert!(
            editor.delete_dispatch().is_none(),
            "a spent ask re-fires nothing"
        );

        // …the landing closes the pane and fills the undo buffer.
        editor.deleted(DeletedNote {
            id: "n1".into(),
            title: "t".into(),
            body: "b".into(),
            tags: vec![],
            notebook: None,
            created_at_ms: 1_000,
            anchor_json: serde_json::json!({"kind": "file", "path": "~/a"}),
        });
        assert!(!editor.is_open());
        assert_eq!(editor.deleted_note().expect("undo buffer").id, "n1");

        // Undo hands out a copy and stays alive through a failure…
        assert!(editor.undo_dispatch().is_some());
        editor.undo_failed("disk full".into());
        assert!(
            editor.deleted_note().is_some(),
            "a failed undo keeps the buffer"
        );
        // …and the retry spends it on success.
        assert!(editor.undo_dispatch().is_some());
        editor.restored();
        assert!(editor.deleted_note().is_none(), "a landed undo is spent");
    }

    /// A delete on a brand-new note is refused (nothing to delete),
    /// and the undo buffer survives the editor closing and reopening.
    #[test]
    fn the_undo_buffer_outlives_the_pane_and_new_notes_cannot_delete() {
        let mut editor = NoteEditor::new();
        editor.start_new();
        assert!(!editor.begin_delete(), "a new note has nothing to delete");

        editor.deleted(DeletedNote {
            id: "n1".into(),
            title: "t".into(),
            body: "b".into(),
            tags: vec![],
            notebook: None,
            created_at_ms: 1_000,
            anchor_json: serde_json::json!({"kind": "file", "path": "~/a"}),
        });
        editor.start_new();
        assert!(editor.is_open(), "a fresh draft opens");
        assert!(editor.deleted_note().is_some(), "the undo survives reopen");
        assert!(!editor.is_dirty());
    }

    /// Closing a dirty pane returns the save (nothing a store-valid
    /// draft holds is lost); closing a clean pane returns nothing; a
    /// new note below the store's validation bar closes without a
    /// doomed save.
    #[test]
    fn closing_a_dirty_pane_saves_and_a_empty_new_note_does_not() {
        let mut editor = NoteEditor::new();
        editor.start_edit(summary("n1", "t", "b", 2_000));
        assert!(editor.close().is_none(), "clean close dispatches nothing");
        assert!(!editor.is_open());

        editor.start_edit(summary("n1", "t", "b", 2_000));
        editor.body_changed("b2".into());
        assert!(matches!(
            editor.close(),
            Some(EditorSave::Update { ref id, base_updated_at_ms: 2_000, .. }) if id == "n1"
        ));

        // A new note with only a title: nothing the store would
        // accept — close drops the draft rather than saving a typed
        // rejection.
        editor.start_new();
        editor.title_changed("just a title".into());
        assert!(editor.close().is_none());
    }
}

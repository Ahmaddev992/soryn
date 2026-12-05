//! D1.3: the anchor panel — re-anchor an existing note (kind, value,
//! and the transcript's offset) from the notes library's preview pane.
//! Plain state machine, no widgets: the shell's panel is a thin
//! projection over this module, exactly the `NoteEditor` contract.
//!
//! The dispatch is explicit (an Apply press), not autosave — an anchor
//! is a claim about the world, and a half-typed path must never fire.
//! The optimistic base is the note's `updated_at_ms`, the D1.2
//! pattern: a stale base answers the typed conflict instead of
//! overwriting.

use crate::view::notes::{NoteAnchorKind, NoteSummary};

/// What a confirmed Apply carries — the backend builds the store's
/// `NoteAnchor` from it and runs the concurrency-checked update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReanchorRequest {
    pub id: String,
    pub base_updated_at_ms: u64,
    pub kind: NoteAnchorKind,
    pub value: String,
    pub start_ms: Option<u64>,
}

/// The anchor panel's state machine. Lives in `ShellState` while open;
/// closing discards the draft (re-anchoring is explicit — there is
/// nothing autosaved to lose).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorPanel {
    note_id: String,
    base_updated_at_ms: u64,
    kind: NoteAnchorKind,
    /// The path (file/transcript) or query (search).
    value: String,
    /// The transcript offset as typed — an empty draft means "no
    /// offset"; anything else must parse to a `u64` before dispatch.
    start_ms_draft: String,
    dirty: bool,
    save_in_flight: bool,
    error: Option<String>,
}

impl AnchorPanel {
    /// Open on a note: the draft starts as the note's current anchor —
    /// the panel shows what is, and edits move from there.
    pub fn open_for(note: &NoteSummary) -> Self {
        Self {
            note_id: note.id.clone(),
            base_updated_at_ms: note.updated_at_ms,
            kind: note.anchor_kind,
            value: note.anchor_label.clone(),
            start_ms_draft: note
                .anchor_start_ms
                .map(|ms| ms.to_string())
                .unwrap_or_default(),
            dirty: false,
            save_in_flight: false,
            error: None,
        }
    }

    pub fn note_id(&self) -> &str {
        &self.note_id
    }

    pub fn kind(&self) -> NoteAnchorKind {
        self.kind
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    /// The offset draft, verbatim — the shell's text input projects it.
    pub fn start_ms_draft(&self) -> &str {
        &self.start_ms_draft
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn is_saving(&self) -> bool {
        self.save_in_flight
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Cycle file → search → transcript → file, the editor's order.
    /// Leaving transcript drops the offset draft — an offset belongs
    /// to a transcript anchor only; carrying it into the new kind
    /// would be a stale claim.
    pub fn kind_cycled(&mut self) {
        if self.kind == NoteAnchorKind::Transcript {
            self.start_ms_draft = String::new();
        }
        self.kind = match self.kind {
            NoteAnchorKind::File => NoteAnchorKind::Search,
            NoteAnchorKind::Search => NoteAnchorKind::Transcript,
            NoteAnchorKind::Transcript => NoteAnchorKind::File,
        };
        self.dirty = true;
    }

    pub fn value_changed(&mut self, value: String) {
        self.value = value;
        self.dirty = true;
    }

    /// The offset draft changed — stored verbatim; the parse happens
    /// at dispatch so the error can name the exact problem.
    pub fn start_ms_changed(&mut self, draft: String) {
        self.start_ms_draft = draft;
        self.dirty = true;
    }

    /// The offset as the request carries it: a blank draft is "none",
    /// anything else must be a non-negative integer.
    fn parsed_start_ms(&self) -> Result<Option<u64>, String> {
        let draft = self.start_ms_draft.trim();
        if draft.is_empty() {
            return Ok(None);
        }
        draft
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("start offset `{draft}` is not a whole number of milliseconds"))
    }

    /// The confirmed Apply: snapshot the request and hand it out —
    /// when the draft is clean (nothing to save), a save is in flight
    /// (one at a time), or validation fails (the typed reason is set
    /// for the panel to render), the answer is `None` and nothing
    /// dispatches.
    pub fn dispatch(&mut self) -> Option<ReanchorRequest> {
        if !self.dirty || self.save_in_flight {
            return None;
        }
        let value = self.value.trim().to_owned();
        if value.is_empty() {
            self.error = Some(
                match self.kind {
                    NoteAnchorKind::File => "a file anchor needs a path",
                    NoteAnchorKind::Search => "a search anchor needs a query",
                    NoteAnchorKind::Transcript => "a transcript anchor needs a media path",
                }
                .to_owned(),
            );
            return None;
        }
        let start_ms = match self.parsed_start_ms() {
            Ok(start_ms) => start_ms,
            Err(reason) => {
                self.error = Some(reason);
                return None;
            }
        };
        // An offset is a transcript-anchor concept — never carried on
        // the other kinds, however the draft got there.
        let start_ms = if self.kind == NoteAnchorKind::Transcript {
            start_ms
        } else {
            None
        };
        self.error = None;
        self.save_in_flight = true;
        Some(ReanchorRequest {
            id: self.note_id.clone(),
            base_updated_at_ms: self.base_updated_at_ms,
            kind: self.kind,
            value,
            start_ms,
        })
    }

    /// The re-anchor landed: the optimistic base moves to the stored
    /// note and the draft is clean exactly when it matches what came
    /// back (edits during the save keep it dirty for the next Apply).
    pub fn saved(&mut self, summary: &NoteSummary) {
        self.save_in_flight = false;
        self.error = None;
        self.base_updated_at_ms = summary.updated_at_ms;
        self.dirty = self.kind != summary.anchor_kind
            || self.value.trim() != summary.anchor_label
            || self.start_ms_draft.trim()
                != summary
                    .anchor_start_ms
                    .map(|ms| ms.to_string())
                    .unwrap_or_default();
    }

    /// The re-anchor failed typed: the reason renders; the draft stays
    /// dirty so the next Apply retries — a failure never silently
    /// drops the edit.
    pub fn failed(&mut self, reason: String) {
        self.save_in_flight = false;
        self.error = Some(reason);
    }

    /// Drop the draft and close — Escape and the Cancel button.
    pub fn close(&mut self) {
        *self = Self {
            note_id: String::new(),
            base_updated_at_ms: 0,
            kind: NoteAnchorKind::File,
            value: String::new(),
            start_ms_draft: String::new(),
            dirty: false,
            save_in_flight: false,
            error: None,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note() -> NoteSummary {
        NoteSummary {
            id: "n1".to_string(),
            title: "Interview".to_string(),
            body: "b".to_string(),
            tags: Vec::new(),
            anchor_kind: NoteAnchorKind::Transcript,
            anchor_label: "~/media/interview.wav".to_string(),
            anchor_start_ms: Some(90_000),
            created_at_ms: 1,
            updated_at_ms: 2,
        }
    }

    #[test]
    fn opens_on_the_note_current_anchor() {
        let panel = AnchorPanel::open_for(&note());
        assert_eq!(panel.note_id(), "n1");
        assert_eq!(panel.kind(), NoteAnchorKind::Transcript);
        assert_eq!(panel.value(), "~/media/interview.wav");
        assert_eq!(panel.start_ms_draft(), "90000");
        assert!(!panel.is_dirty());
        assert!(panel.error().is_none());
    }

    #[test]
    fn a_clean_or_in_flight_panel_never_dispatches() {
        let mut panel = AnchorPanel::open_for(&note());
        assert!(panel.dispatch().is_none(), "nothing edited, nothing fires");

        panel.value_changed("~/media/other.wav".into());
        let request = panel.dispatch().expect("dirty and valid");
        assert_eq!(
            request,
            ReanchorRequest {
                id: "n1".to_string(),
                base_updated_at_ms: 2,
                kind: NoteAnchorKind::Transcript,
                value: "~/media/other.wav".to_string(),
                start_ms: Some(90_000),
            }
        );
        // One save at a time: a second dispatch while in flight is a
        // no-op.
        assert!(panel.dispatch().is_none());
        assert!(panel.is_saving());
    }

    #[test]
    fn a_blank_value_is_a_typed_error_nothing_dispatches() {
        let mut panel = AnchorPanel::open_for(&note());
        panel.value_changed("   ".into());
        assert!(panel.dispatch().is_none());
        assert_eq!(
            panel.error(),
            Some("a transcript anchor needs a media path"),
            "the error names the anchor kind's requirement"
        );
        // Fixing it clears the error and dispatches.
        panel.value_changed("~/media/interview.wav".into());
        assert!(panel.dispatch().is_some());
    }

    #[test]
    fn a_non_numeric_offset_is_a_typed_error() {
        let mut panel = AnchorPanel::open_for(&note());
        panel.start_ms_changed("ninety".into());
        assert!(panel.dispatch().is_none());
        assert!(
            panel
                .error()
                .is_some_and(|e| e.contains("not a whole number")),
            "the error names the parse problem"
        );

        // A blank offset means "no offset" and dispatches fine.
        panel.start_ms_changed(String::new());
        panel.value_changed("~/media/interview.wav".into());
        let request = panel.dispatch().expect("valid now");
        assert_eq!(request.start_ms, None);
    }

    #[test]
    fn kind_cycles_and_the_request_carries_the_kind() {
        let mut panel = AnchorPanel::open_for(&note());
        panel.kind_cycled(); // transcript → file
        assert_eq!(panel.kind(), NoteAnchorKind::File);
        panel.value_changed("~/scans/new.pdf".into());
        let request = panel.dispatch().expect("valid");
        assert_eq!(request.kind, NoteAnchorKind::File);
        assert_eq!(request.start_ms, None, "a file anchor has no offset");
    }

    #[test]
    fn save_landing_moves_the_base_and_resolves_dirty() {
        let mut panel = AnchorPanel::open_for(&note());
        panel.value_changed("~/media/other.wav".into());
        assert!(panel.dispatch().is_some(), "dispatch 1");

        // The store's note came back with the new anchor and a later
        // stamp: base moves, draft reads clean.
        let saved = NoteSummary {
            anchor_label: "~/media/other.wav".to_string(),
            updated_at_ms: 7,
            ..note()
        };
        panel.saved(&saved);
        assert!(!panel.is_saving());
        assert!(!panel.is_dirty());
        assert_eq!(panel.note_id(), "n1");
        // A later base: the next request carries stamp 7, not 2.
        panel.value_changed("~/media/third.wav".into());
        let request = panel.dispatch().expect("dispatch 2");
        assert_eq!(request.base_updated_at_ms, 7);
    }

    #[test]
    fn a_failed_apply_keeps_the_draft_and_stays_retryable() {
        let mut panel = AnchorPanel::open_for(&note());
        panel.value_changed("~/media/other.wav".into());
        assert!(panel.dispatch().is_some());
        panel.failed("capability failed: registry down".to_string());
        assert!(!panel.is_saving());
        assert_eq!(panel.error(), Some("capability failed: registry down"));
        // Retry: still dirty, not in flight — dispatches again.
        assert!(panel.dispatch().is_some());
    }

    #[test]
    fn close_discards_the_draft() {
        let mut panel = AnchorPanel::open_for(&note());
        panel.value_changed("~/media/other.wav".into());
        panel.close();
        assert_eq!(panel.value(), "");
        assert!(!panel.is_dirty());
        assert!(panel.dispatch().is_none());
    }
}

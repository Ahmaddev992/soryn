//! D1.1: the notes library — the knowledge notes store's first-class
//! surface. List, sort (updated/created/title), anchor-kind filter,
//! full-text search, and a preview pane, as a plain state machine the
//! shell's widgets project.
//!
//! The full-text search rides the same `search.query` capability the
//! search pane drives, scoped to the knowledge type (the notes-only
//! filter: `note://` docs classify as knowledge, and nothing else
//! does). The backend answers ranked note ids; this module intersects
//! them with the loaded notes — order comes from retrieval, never
//! re-scored here.

/// Which kind of thing a note is anchored to — the filter dimension
/// the library exposes. Mirrors `soryn_ai::NoteAnchor`'s kinds; the
/// backend does the conversion so this module stays soryn-ai-free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteAnchorKind {
    File,
    Search,
    Transcript,
}

impl NoteAnchorKind {
    /// Every kind, in cycle order — the filter button walks this.
    pub const ALL: [NoteAnchorKind; 3] = [
        NoteAnchorKind::File,
        NoteAnchorKind::Search,
        NoteAnchorKind::Transcript,
    ];

    /// The stable key (the anchor's serde tag) — test and label input.
    pub fn key(&self) -> &'static str {
        match self {
            NoteAnchorKind::File => "file",
            NoteAnchorKind::Search => "search",
            NoteAnchorKind::Transcript => "transcript",
        }
    }

    /// The filter button's human label.
    pub fn label(&self) -> &'static str {
        match self {
            NoteAnchorKind::File => "file",
            NoteAnchorKind::Search => "search",
            NoteAnchorKind::Transcript => "transcript",
        }
    }
}

/// Sort orders for the library list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteSort {
    /// Last edit, newest first (the default — the freshest work up top).
    UpdatedDesc,
    /// Creation, newest first.
    CreatedDesc,
    /// Title, case-insensitive ascending.
    TitleAsc,
}

impl NoteSort {
    /// The next sort in cycle order — the sort button walks this.
    pub fn cycled(self) -> Self {
        match self {
            NoteSort::UpdatedDesc => NoteSort::CreatedDesc,
            NoteSort::CreatedDesc => NoteSort::TitleAsc,
            NoteSort::TitleAsc => NoteSort::UpdatedDesc,
        }
    }

    /// The sort button's human label.
    pub fn label(&self) -> &'static str {
        match self {
            NoteSort::UpdatedDesc => "updated",
            NoteSort::CreatedDesc => "created",
            NoteSort::TitleAsc => "title",
        }
    }
}

/// One note, display-ready: what the list and the preview pane render.
/// The backend builds this from the store's `Note` — the view-model
/// never touches soryn-ai types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteSummary {
    pub id: String,
    pub title: String,
    pub body: String,
    /// D1.2: the note's editor tags (trimmed, deduped by the store).
    pub tags: Vec<String>,
    pub anchor_kind: NoteAnchorKind,
    /// The anchor's raw value — path or query — exactly what the
    /// editor and the anchor panel edit (D1.3). Display decoration
    /// (transcript offsets) happens at render via `anchor_display`.
    pub anchor_label: String,
    /// D1.3: the transcript offset, structured; `None` on file and
    /// search anchors and on transcripts starting at the beginning.
    pub anchor_start_ms: Option<u64>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// D1.3: one file-move repair, drained from the store's journal —
/// the note whose anchor moved, and both paths. The overlay renders
/// these as a banner and marks the affected rows; take-semantics
/// backend-side means each repair shows once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorRepairNotice {
    pub note_id: String,
    pub note_title: String,
    pub from_label: String,
    pub to_label: String,
    pub at_ms: u64,
}

/// The library's state machine: load → browse (filter, sort, select,
/// search). A failed load is a typed degraded state the overlay
/// renders — never a silent empty list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotesLibrary {
    notes: Vec<NoteSummary>,
    loaded: bool,
    load_error: Option<String>,
    anchor_filter: Option<NoteAnchorKind>,
    sort: NoteSort,
    search_draft: String,
    /// The full-text search's ranked note ids, `Some` while a search's
    /// results drive the list order; `None` means show-all.
    ranked_ids: Option<Vec<String>>,
    search_in_flight: bool,
    search_error: Option<String>,
    selected: Option<String>,
    /// D1.3: repairs drained from the store's journal — newest last,
    /// shown as a banner and per-row markers until the session ends.
    repairs: Vec<AnchorRepairNotice>,
    /// D1.4: a backlink press on a not-yet-loaded library — held
    /// until `notes_loaded` applies it (see `request_select`).
    select_request: Option<String>,
}

impl NotesLibrary {
    pub fn new() -> Self {
        Self {
            notes: Vec::new(),
            loaded: false,
            load_error: None,
            anchor_filter: None,
            sort: NoteSort::UpdatedDesc,
            search_draft: String::new(),
            ranked_ids: None,
            search_in_flight: false,
            search_error: None,
            selected: None,
            repairs: Vec::new(),
            select_request: None,
        }
    }

    /// The backend's read landed: the list holds exactly the store's
    /// notes (no re-derivation), the degraded state clears, and the
    /// first visible note is selected so the preview is never empty
    /// while a note exists. A selection that survives the refresh
    /// (the common edit-then-reload path) is kept.
    pub fn notes_loaded(&mut self, notes: Vec<NoteSummary>) {
        self.notes = notes;
        self.loaded = true;
        self.load_error = None;
        // D1.4: a backlink opened the library on a specific note —
        // the request wins over keep-or-first (the note exists in
        // the store or it could not have been a backlink). A stale
        // request (the note vanished between fetch and load) falls
        // through to the keep-or-first logic.
        if let Some(requested) = self.select_request.take() {
            if self.notes.iter().any(|note| note.id == requested) {
                self.selected = Some(requested);
                return;
            }
        }
        let keep = self
            .selected
            .as_ref()
            .is_some_and(|id| self.notes.iter().any(|note| &note.id == id));
        if !keep {
            self.selected = self.visible().first().map(|note| note.id.clone());
        }
    }

    /// The backend's read failed: the typed degraded state — the
    /// overlay renders the reason; a previous load's data is kept
    /// (a failed refresh never blanks the library).
    pub fn load_failed(&mut self, reason: String) {
        self.load_error = Some(reason);
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// The typed degraded state's reason, when the backend could not
    /// read the store (e.g. "notes store not attached").
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    pub fn notes(&self) -> &[NoteSummary] {
        &self.notes
    }

    pub fn anchor_filter(&self) -> Option<NoteAnchorKind> {
        self.anchor_filter
    }

    pub fn sort(&self) -> NoteSort {
        self.sort
    }

    pub fn search_draft(&self) -> &str {
        &self.search_draft
    }

    /// Whether a full-text search's results currently drive the list.
    pub fn is_searching(&self) -> bool {
        self.search_in_flight
    }

    pub fn search_error(&self) -> Option<&str> {
        self.search_error.as_deref()
    }

    /// Cycle all → file → search → transcript → all.
    pub fn cycle_anchor_filter(&mut self) {
        self.anchor_filter = match self.anchor_filter {
            None => Some(NoteAnchorKind::File),
            Some(NoteAnchorKind::Transcript) => None,
            Some(kind) => Some(
                NoteAnchorKind::ALL[NoteAnchorKind::ALL
                    .iter()
                    .position(|k| k == &kind)
                    .expect("kind is from ALL")
                    + 1],
            ),
        };
    }

    /// Cycle updated → created → title.
    pub fn cycle_sort(&mut self) {
        self.sort = self.sort.cycled();
    }

    /// The search box's draft changed. An empty (or blank) draft clears
    /// the ranked order and any search error — the list returns to
    /// show-all immediately, never stuck behind a stale result set.
    pub fn search_changed(&mut self, draft: String) {
        self.search_draft = draft;
        if self.search_draft.trim().is_empty() {
            self.ranked_ids = None;
            self.search_error = None;
            self.search_in_flight = false;
        }
    }

    /// Enter (or the search button): arm the in-flight marker and
    /// answer whether a search should fire — a blank draft is a
    /// show-all reset, not a round-trip.
    pub fn begin_search(&mut self) -> bool {
        if self.search_draft.trim().is_empty() {
            self.ranked_ids = None;
            self.search_error = None;
            return false;
        }
        self.search_in_flight = true;
        true
    }

    /// The search's ranked note ids landed — retrieval order becomes
    /// list order (the filter still applies on top).
    pub fn search_landed(&mut self, ranked_ids: Vec<String>) {
        self.ranked_ids = Some(ranked_ids);
        self.search_in_flight = false;
        self.search_error = None;
        // Keep the selection if it survived the new ordering; follow
        // the first result otherwise.
        let first = self.visible().first().map(|note| note.id.clone());
        let keep = self
            .selected
            .as_ref()
            .is_some_and(|id| self.visible().iter().any(|note| &note.id == id));
        if !keep {
            self.selected = first;
        }
    }

    /// The search failed typed: the reason renders; the previous list
    /// order is kept (a failed search never blanks the library).
    pub fn search_failed(&mut self, reason: String) {
        self.search_in_flight = false;
        self.search_error = Some(reason);
    }

    /// The store's repair journal landed (D1.3): append what the
    /// backend drained — take-semantics backend-side means each entry
    /// is new. A failed fetch is a no-op (the banner lags, never lies).
    pub fn repairs_landed(&mut self, repairs: Vec<AnchorRepairNotice>) {
        self.repairs.extend(repairs);
    }

    /// Every repair surfaced this session, oldest first — the banner.
    pub fn repairs(&self) -> &[AnchorRepairNotice] {
        &self.repairs
    }

    /// The latest repair for a note, if any — the row marker.
    pub fn repair_for(&self, note_id: &str) -> Option<&AnchorRepairNotice> {
        self.repairs
            .iter()
            .rev()
            .find(|repair| repair.note_id == note_id)
    }

    /// Select a note by id — an unknown id is ignored (a stale row
    /// press after a refresh is a no-op, not an error).
    pub fn select(&mut self, id: &str) {
        if self.notes.iter().any(|note| note.id == id) {
            self.selected = Some(id.to_string());
        }
    }

    /// D1.4: open a backlink — the library lands on this note. When
    /// the list is already loaded the selection applies immediately;
    /// otherwise the request is held and applied when `notes_loaded`
    /// arrives (the search-pane entry path, where the list may never
    /// have loaded).
    pub fn request_select(&mut self, id: &str) {
        if self.is_loaded() {
            self.select(id);
        } else {
            self.select_request = Some(id.to_string());
        }
    }

    /// Whether a ranked search result set is active (the list shows
    /// retrieval-ranked ids instead of the show-all order). Drives
    /// the overlay's "full-text results" hint line.
    pub fn is_ranked(&self) -> bool {
        self.ranked_ids.is_some()
    }

    /// Move the selection cursor over the visible list, with
    /// wraparound — the keyboard-only walk (↑/↓ while the overlay is
    /// open). An empty list is a no-op.
    pub fn move_selection(&mut self, delta: isize) {
        let ids: Vec<String> = self.visible().iter().map(|note| note.id.clone()).collect();
        if ids.is_empty() {
            return;
        }
        let current = self
            .selected
            .as_ref()
            .and_then(|id| ids.iter().position(|candidate| candidate == id));
        let next = match current {
            Some(index) => {
                let len = ids.len();
                ((index as isize + delta).rem_euclid(len as isize)) as usize
            }
            None => 0,
        };
        self.selected = Some(ids[next].clone());
    }

    pub fn selected_id(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// The selected note, for the preview pane.
    pub fn selected_note(&self) -> Option<&NoteSummary> {
        self.selected
            .as_deref()
            .and_then(|id| self.notes.iter().find(|note| note.id == id))
    }

    /// The list the overlay renders: anchor filter, then ranked
    /// search order or the sort order. Delegates to the pure
    /// [`visible_notes`].
    pub fn visible(&self) -> Vec<&NoteSummary> {
        visible_notes(
            &self.notes,
            self.anchor_filter,
            self.sort,
            self.ranked_ids.as_deref(),
        )
    }
}

impl Default for NotesLibrary {
    fn default() -> Self {
        Self::new()
    }
}

/// The pure list composition: filter by anchor kind, then order —
/// ranked ids (full-text search) when present, the sort otherwise.
/// Ranked ids unknown to the loaded notes are skipped, duplicates
/// deduped; `ranked` present-but-empty means "no matches", not
/// "fall back to the sort".
pub fn visible_notes<'a>(
    notes: &'a [NoteSummary],
    filter: Option<NoteAnchorKind>,
    sort: NoteSort,
    ranked: Option<&[String]>,
) -> Vec<&'a NoteSummary> {
    let filtered = || {
        notes
            .iter()
            .filter(|note| filter.is_none_or(|kind| note.anchor_kind == kind))
    };
    match ranked {
        Some(ranked) => {
            let mut seen = std::collections::BTreeSet::new();
            ranked
                .iter()
                .filter_map(|id| {
                    seen.insert(id.clone());
                    filtered().find(|note| &note.id == id)
                })
                .collect()
        }
        None => {
            let mut visible: Vec<&NoteSummary> = filtered().collect();
            match sort {
                NoteSort::UpdatedDesc => visible.sort_by(|a, b| {
                    b.updated_at_ms
                        .cmp(&a.updated_at_ms)
                        .then_with(|| a.id.cmp(&b.id))
                }),
                NoteSort::CreatedDesc => visible.sort_by(|a, b| {
                    b.created_at_ms
                        .cmp(&a.created_at_ms)
                        .then_with(|| a.id.cmp(&b.id))
                }),
                NoteSort::TitleAsc => visible.sort_by(|a, b| {
                    a.title
                        .to_lowercase()
                        .cmp(&b.title.to_lowercase())
                        .then_with(|| a.id.cmp(&b.id))
                }),
            }
            visible
        }
    }
}

/// The anchor's display text: the raw value, with a transcript's
/// offset appended — the one decoration `anchor_label` (raw) never
/// carries. Pure; the shell renders this.
pub fn anchor_display(note: &NoteSummary) -> String {
    match (note.anchor_kind, note.anchor_start_ms) {
        (NoteAnchorKind::Transcript, Some(at_ms)) => {
            format!("{} @ {at_ms} ms", note.anchor_label)
        }
        _ => note.anchor_label.clone(),
    }
}

/// A unix-ms timestamp as a UTC `YYYY-MM-DD` date — the list and
/// preview meta line. Pure (days-from-civil inverse), no timezone
/// dependency, so tests pin exact dates.
pub fn date_label(unix_ms: u64) -> String {
    let days = (unix_ms / 86_400_000) as i64;
    // Howard Hinnant's civil-from-days, inlined — the one place date
    // math lives in the shell.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// D1.4: one note anchored to a target — the backlink row's display
/// data (press it and the library opens on that note).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacklinkRow {
    pub id: String,
    pub title: String,
}

/// D1.4: the notes anchored to a target, over the loaded summaries —
/// the target→note direction (the anchor row beside it is the
/// note→target one). `except` drops a note from its own target's row
/// set — the preview reads "also anchored here", never "anchored
/// here" pointing at itself.
pub fn backlink_rows(
    notes: &[NoteSummary],
    kind: NoteAnchorKind,
    target: &str,
    except: Option<&str>,
) -> Vec<BacklinkRow> {
    notes
        .iter()
        .filter(|note| {
            note.anchor_kind == kind
                && note.anchor_label == target
                && except.is_none_or(|id| note.id != id)
        })
        .map(|note| BacklinkRow {
            id: note.id.clone(),
            title: note.title.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(
        id: &str,
        title: &str,
        kind: NoteAnchorKind,
        created: u64,
        updated: u64,
    ) -> NoteSummary {
        NoteSummary {
            id: id.to_string(),
            title: title.to_string(),
            body: format!("body of {title}"),
            tags: Vec::new(),
            anchor_kind: kind,
            anchor_label: format!("{title} anchor"),
            anchor_start_ms: None,
            created_at_ms: created,
            updated_at_ms: updated,
        }
    }

    fn fixture() -> Vec<NoteSummary> {
        vec![
            note(
                "n1",
                "Invoice follow-up",
                NoteAnchorKind::File,
                1_700_000_100_000,
                1_700_000_300_000,
            ),
            note(
                "n2",
                "Meeting scratch",
                NoteAnchorKind::Search,
                1_700_000_200_000,
                1_700_000_200_000,
            ),
            note(
                "n3",
                "Interview turns",
                NoteAnchorKind::Transcript,
                1_700_000_000_000,
                1_700_000_500_000,
            ),
        ]
    }

    #[test]
    fn load_lands_verbatim_and_selects_the_first_visible() {
        let mut library = NotesLibrary::new();
        assert!(!library.is_loaded());
        library.notes_loaded(fixture());
        assert!(library.is_loaded());
        assert_eq!(library.notes().len(), 3);
        assert_eq!(library.selected_id(), Some("n3")); // newest updated under UpdatedDesc
        assert!(library.load_error().is_none());
    }

    /// D1.2: a refresh that still contains the selected note keeps
    /// the selection (the save-then-reload loop must not jump the
    /// preview to another row); one that drops it re-selects.
    #[test]
    fn reload_keeps_a_surviving_selection() {
        let mut library = NotesLibrary::new();
        library.notes_loaded(fixture());
        library.select("n1");
        library.notes_loaded(fixture());
        assert_eq!(library.selected_id(), Some("n1"));

        library.notes_loaded(fixture().into_iter().skip(1).collect());
        assert_eq!(
            library.selected_id(),
            Some("n3"),
            "n1 is gone — re-select the first visible"
        );
    }

    #[test]
    fn failed_load_is_a_typed_degraded_state_keeping_old_data() {
        let mut library = NotesLibrary::new();
        library.load_failed("notes store not attached".to_string());
        assert_eq!(library.load_error(), Some("notes store not attached"));
        assert!(!library.is_loaded());

        // A later successful load clears it.
        library.notes_loaded(fixture());
        assert!(library.load_error().is_none());

        // A failed refresh keeps the loaded notes (never blanks).
        library.load_failed("registry unavailable".to_string());
        assert_eq!(library.notes().len(), 3);
    }

    #[test]
    fn anchor_filter_cycles_through_all_then_none() {
        let mut library = NotesLibrary::new();
        assert_eq!(library.anchor_filter(), None);
        library.cycle_anchor_filter();
        assert_eq!(library.anchor_filter(), Some(NoteAnchorKind::File));
        library.cycle_anchor_filter();
        assert_eq!(library.anchor_filter(), Some(NoteAnchorKind::Search));
        library.cycle_anchor_filter();
        assert_eq!(library.anchor_filter(), Some(NoteAnchorKind::Transcript));
        library.cycle_anchor_filter();
        assert_eq!(library.anchor_filter(), None);
    }

    #[test]
    fn anchor_filter_leaves_only_matching_notes_visible() {
        let mut library = NotesLibrary::new();
        library.notes_loaded(fixture());
        library.cycle_anchor_filter(); // file
        let visible: Vec<&str> = library.visible().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(visible, vec!["n1"]);
    }

    #[test]
    fn sort_cycles_and_orders() {
        let mut library = NotesLibrary::new();
        library.notes_loaded(fixture());

        // UpdatedDesc: n3 (500) > n1 (300) > n2 (200).
        let visible: Vec<&str> = library.visible().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(visible, vec!["n3", "n1", "n2"]);

        library.cycle_sort(); // CreatedDesc: n2 (200) > n1 (100) > n3 (0).
        let visible: Vec<&str> = library.visible().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(visible, vec!["n2", "n1", "n3"]);

        library.cycle_sort(); // TitleAsc: Interview < Invoice < Meeting.
        let visible: Vec<&str> = library.visible().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(visible, vec!["n3", "n1", "n2"]);
        assert_eq!(library.sort().label(), "title");
    }

    #[test]
    fn search_ranks_override_sort_but_not_filter() {
        let mut library = NotesLibrary::new();
        library.notes_loaded(fixture());

        library.search_changed("invoice".into());
        assert!(library.begin_search(), "a non-blank draft fires a search");
        library.search_landed(vec!["n2".into(), "n1".into()]);
        let visible: Vec<&str> = library.visible().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(visible, vec!["n2", "n1"], "retrieval order wins");

        // The anchor filter still applies on top of the ranking.
        library.cycle_anchor_filter(); // file
        let visible: Vec<&str> = library.visible().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(visible, vec!["n1"]);

        // Ranked ids unknown to the library are skipped, not invented.
        library.search_landed(vec!["ghost".into(), "n1".into()]);
        let visible: Vec<&str> = library.visible().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(visible, vec!["n1"]);

        // An empty result set is "no matches", not a fallback to sort.
        library.search_landed(vec![]);
        assert!(library.visible().is_empty());
    }

    #[test]
    fn clearing_the_draft_returns_to_show_all() {
        let mut library = NotesLibrary::new();
        library.notes_loaded(fixture());
        library.search_changed("invoice".into());
        assert!(library.begin_search());
        library.search_landed(vec!["n1".into()]);
        assert!(!library.visible().is_empty());

        library.search_changed(String::new());
        assert!(library.ranked_ids.is_none());
        assert_eq!(library.visible().len(), 3);
        // A blank draft never fires a round-trip.
        assert!(!library.begin_search());
    }

    #[test]
    fn failed_search_keeps_the_last_order_and_reports_typed() {
        let mut library = NotesLibrary::new();
        library.notes_loaded(fixture());
        library.search_changed("invoice".into());
        assert!(library.begin_search());
        library.search_failed("capability failed: registry down".to_string());
        assert_eq!(
            library.search_error(),
            Some("capability failed: registry down")
        );
        // Not stuck in-flight, list unchanged.
        assert!(!library.is_searching());
        assert_eq!(library.visible().len(), 3);
    }

    #[test]
    fn selection_moves_with_wraparound_over_visible_rows() {
        let mut library = NotesLibrary::new();
        library.notes_loaded(fixture()); // UpdatedDesc: n3, n1, n2
        assert_eq!(library.selected_id(), Some("n3"));

        library.move_selection(1);
        assert_eq!(library.selected_id(), Some("n1"));
        library.move_selection(1);
        assert_eq!(library.selected_id(), Some("n2"));
        library.move_selection(1);
        assert_eq!(library.selected_id(), Some("n3"), "wraps forward");
        library.move_selection(-1);
        assert_eq!(library.selected_id(), Some("n2"), "wraps backward");

        // The cursor skips filtered-out rows (they are not visible).
        library.cycle_anchor_filter(); // file: only n1 visible
        library.move_selection(1);
        assert_eq!(library.selected_id(), Some("n1"));

        // An explicit row press selects; an unknown id is a no-op.
        library.select("n2");
        assert_eq!(library.selected_id(), Some("n2"));
        library.select("ghost");
        assert_eq!(library.selected_id(), Some("n2"));

        // The preview reads the selection.
        assert_eq!(library.selected_note().map(|n| n.id.as_str()), Some("n2"));
    }

    #[test]
    fn move_selection_on_an_empty_list_is_a_noop() {
        let mut library = NotesLibrary::new();
        library.move_selection(1); // nothing loaded
        assert_eq!(library.selected_id(), None);

        library.notes_loaded(vec![]);
        library.move_selection(-1);
        assert_eq!(library.selected_id(), None);
    }

    // ---- D1.3: repairs ----

    fn repair(note_id: &str) -> AnchorRepairNotice {
        AnchorRepairNotice {
            note_id: note_id.to_string(),
            note_title: "Invoice".to_string(),
            from_label: "~/scans/invoice.pdf".to_string(),
            to_label: "~/2026/invoice.pdf".to_string(),
            at_ms: 1_700_000_400_000,
        }
    }

    #[test]
    fn repairs_land_and_mark_their_notes() {
        let mut library = NotesLibrary::new();
        library.notes_loaded(fixture());
        assert!(library.repairs().is_empty());
        assert!(library.repair_for("n1").is_none());

        library.repairs_landed(vec![repair("n1")]);
        assert_eq!(library.repairs().len(), 1);
        let marked = library.repair_for("n1").expect("the moved note");
        assert_eq!(marked.from_label, "~/scans/invoice.pdf");
        assert_eq!(marked.to_label, "~/2026/invoice.pdf");
        assert!(
            library.repair_for("n2").is_none(),
            "only the moved note is marked"
        );

        // A later drain appends (take-semantics backend-side: every
        // entry is new); the marker follows the latest entry.
        library.repairs_landed(vec![repair("n1")]);
        assert_eq!(library.repairs().len(), 2);
        assert_eq!(
            library.repair_for("n1").map(|r| r.to_label.as_str()),
            Some("~/2026/invoice.pdf")
        );
    }

    #[test]
    fn repairs_survive_a_list_refresh() {
        // A refresh (edit → reload) must not erase the session's
        // repair surface — the marker and banner outlive reloads.
        let mut library = NotesLibrary::new();
        library.notes_loaded(fixture());
        library.repairs_landed(vec![repair("n1")]);
        library.notes_loaded(fixture());
        assert_eq!(library.repairs().len(), 1);
        assert!(library.repair_for("n1").is_some());
    }

    #[test]
    fn date_label_pins_utc_dates() {
        assert_eq!(date_label(0), "1970-01-01");
        assert_eq!(date_label(1_700_000_000_000), "2023-11-14");
        assert_eq!(date_label(1_767_139_200_000), "2025-12-31");
        assert_eq!(date_label(1_767_225_600_000), "2026-01-01");
    }

    /// D1.4: backlink_rows — same-kind, same-target matches only
    /// (a search anchor with the same label is a different key), the
    /// `except` note dropped from its own target's rows, order
    /// following the input (the store's id order).
    #[test]
    fn backlink_rows_match_kind_and_target_and_drop_the_except_note() {
        let mut notes = fixture();
        // Two notes on the same file, plus same-label decoys.
        notes[1].anchor_kind = NoteAnchorKind::File;
        notes[1].anchor_label = notes[0].anchor_label.clone();
        notes.push(note("n4", "Decoy search", NoteAnchorKind::Search, 4, 4));
        notes[3].anchor_label = notes[0].anchor_label.clone();

        let target = notes[0].anchor_label.clone();
        let rows = backlink_rows(&notes, NoteAnchorKind::File, &target, None);
        assert_eq!(
            rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["n1", "n2"],
            "same kind, same target; the search-anchor decoy is a different key"
        );

        let except_self = backlink_rows(&notes, NoteAnchorKind::File, &target, Some("n1"));
        assert_eq!(
            except_self
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec!["n2"],
            "the selected note never points at itself"
        );
    }
}

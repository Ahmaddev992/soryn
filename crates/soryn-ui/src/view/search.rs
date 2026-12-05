//! Search pane state: query, filters, pending, results, saved searches,
//! empty, error. Result presentation (D7.1): grouping and reason lines
//! are pure functions of the parsed response — tested against the
//! actual scoring inputs, never display text.

use crate::backend::SearchResponse;
use soryn_ai::content_type::{content_type, ContentType};

/// The recent-searches row cap (D5.4): the affordance stays one row —
/// buttons beyond the cap are simply not rendered (the store's own cap
/// bounds the list itself).
pub const RECENT_ROW_CAP: usize = 8;

/// Scoped-filter inputs the pane edits (D7.2). Raw strings: the user's
/// typed values, validated at the capability boundary (unknown type
/// keys and bad dates fail typed there, and the pane renders the
/// message — a filter typo is visible, never silent).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchFilterState {
    /// Path prefix (e.g. `~/scans`).
    pub directory: String,
    /// Content-type key (document/note/image/code/other).
    pub content_type: String,
    /// Inclusive ISO date lower bound (`YYYY-MM-DD`).
    pub after: String,
}

impl SearchFilterState {
    /// True when no filter is set — the unscoped default state.
    pub fn is_empty(&self) -> bool {
        self.directory.trim().is_empty()
            && self.content_type.trim().is_empty()
            && self.after.trim().is_empty()
    }
}

/// Which filter input changed — the shell's filter-edit messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterField {
    Directory,
    Type,
    After,
}

/// One content-type group of hits, display-ready.
#[derive(Debug, Clone, PartialEq)]
pub struct HitGroup {
    pub content_type: ContentType,
    pub hits: Vec<crate::backend::SearchHit>,
}

/// Group hits by content type in the fixed display order. Classification
/// uses the payload's `content_type` when the core supplied one and the
/// shared classifier otherwise, so grouping and filtering can never
/// disagree about what a hit is. Hits without a recognized type group
/// under `Other`.
pub fn group_hits(hits: &[crate::backend::SearchHit]) -> Vec<HitGroup> {
    let mut groups: Vec<HitGroup> = ContentType::DISPLAY_ORDER
        .iter()
        .map(|kind| HitGroup {
            content_type: *kind,
            hits: Vec::new(),
        })
        .collect();
    for hit in hits {
        // Payload type first (shared classifier only for hits the core
        // did not type) so grouping and the type filter can never
        // disagree about what a hit is.
        let kind =
            ContentType::from_key(&hit.content_type).unwrap_or_else(|| content_type(&hit.path));
        groups
            .iter_mut()
            .find(|group| group.content_type == kind)
            .expect("group exists for every display-order kind")
            .hits
            .push(hit.clone());
    }
    groups.retain(|group| !group.hits.is_empty());
    groups
}

/// The reason line for one hit (D7.1): which index side produced it and
/// which query terms matched. `None` when the payload carries no reason
/// data (older core) — the pane then shows no reason line rather than
/// inventing one.
pub fn reason_line(hit: &crate::backend::SearchHit) -> Option<String> {
    let sources = hit.sources.clone();
    if sources.is_empty() {
        return None;
    }
    let sides: Vec<String> = sources
        .iter()
        .map(|source| match source.as_str() {
            "bm25" => "lexical (bm25)".to_string(),
            other => other.to_string(),
        })
        .collect();
    let matched = if hit.matched_terms.is_empty() {
        String::new()
    } else {
        format!(" — terms: {}", hit.matched_terms.join(", "))
    };
    Some(format!("matched {}{matched}", sides.join(" + ")))
}

/// The preview line for one hit (D7.1): the extracted snippet when one
/// exists, else the honest statement that extraction has not run for
/// this file — never a fabricated excerpt.
pub fn preview_line(hit: &crate::backend::SearchHit) -> String {
    let snippet = hit.snippet.trim();
    if snippet.is_empty() {
        "No preview — text extraction has not run for this file.".to_string()
    } else {
        snippet.to_string()
    }
}

/// The semantic-group summary band (D5.2): one `label · preview` row
/// per group, above the content-type sections. Empty when the payload
/// carries no groups (older core, typed degradation) — the band
/// renders only from real grouping data.
pub fn semantic_band_rows(
    grouping: Option<&crate::backend::SearchGrouping>,
) -> Vec<(String, String)> {
    match grouping {
        Some(crate::backend::SearchGrouping::Grouped { groups }) => groups
            .iter()
            .map(|group| (group.label.clone(), group.preview.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

/// The typed degradation line (D5.2): why the result set did not
/// group, when the payload says so. Older payloads (no field) render
/// nothing — the absence of grouping data is not a reason.
pub fn ungrouped_reason(grouping: Option<&crate::backend::SearchGrouping>) -> Option<&str> {
    match grouping {
        Some(crate::backend::SearchGrouping::Ungrouped { reason }) if !reason.is_empty() => {
            Some(reason.as_str())
        }
        _ => None,
    }
}
/// The four states the pane can be in; illegal states unrepresentable.
#[derive(Debug, Clone, PartialEq)]
pub enum SearchStatus {
    /// Nothing submitted yet — call to action.
    Idle,
    /// Query in flight — pending state.
    Loading,
    /// Results in (possibly zero hits — still results, rendered as
    /// "no matches" guidance).
    Results,
    /// Backend failure with its display text and a retry hint.
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchState {
    query: String,
    status: SearchStatus,
    hits: Vec<crate::backend::SearchHit>,
    /// Query the current results belong to.
    results_for: String,
    /// Scoped-filter inputs (D7.2) edited alongside the query.
    filters: SearchFilterState,
    /// Saved searches (D7.2), oldest first, loaded from the settings
    /// store at pane start and refreshed after each save.
    saved: Vec<soryn_core::SavedSearch>,
    /// Recent searches (D5.4), oldest first, loaded from the settings
    /// store at pane start and refreshed after each submit or clear.
    recent: Vec<soryn_core::SearchHistoryEntry>,
    /// Docs a date-scoped query could not verify (no recorded date),
    /// reported by the core — the pane shows it rather than letting
    /// hits vanish silently.
    date_unknown_skipped: u64,
    /// Semantic grouping of the current results (D5.2). `None` for
    /// older payloads — no band renders, nothing invented.
    grouping: Option<crate::backend::SearchGrouping>,
}

impl SearchState {
    pub fn new() -> Self {
        Self {
            query: String::new(),
            status: SearchStatus::Idle,
            hits: Vec::new(),
            results_for: String::new(),
            filters: SearchFilterState::default(),
            saved: Vec::new(),
            recent: Vec::new(),
            date_unknown_skipped: 0,
            grouping: None,
        }
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn status(&self) -> &SearchStatus {
        &self.status
    }

    pub fn hits(&self) -> &[crate::backend::SearchHit] {
        &self.hits
    }

    pub fn filters(&self) -> &SearchFilterState {
        &self.filters
    }

    pub fn saved_searches(&self) -> &[soryn_core::SavedSearch] {
        &self.saved
    }

    /// The honest skip counter from the last date-scoped response.
    pub fn date_unknown_skipped(&self) -> u64 {
        self.date_unknown_skipped
    }

    /// The semantic grouping of the current results (D5.2).
    pub fn grouping(&self) -> Option<&crate::backend::SearchGrouping> {
        self.grouping.as_ref()
    }

    /// One filter input changed.
    pub fn filter_changed(&mut self, field: FilterField, value: String) {
        match field {
            FilterField::Directory => self.filters.directory = value,
            FilterField::Type => self.filters.content_type = value,
            FilterField::After => self.filters.after = value,
        }
    }

    /// Saved searches loaded from the settings store (pane start,
    /// after each save).
    pub fn saved_searches_loaded(&mut self, saved: Vec<soryn_core::SavedSearch>) {
        self.saved = saved;
    }

    /// The recent searches (D5.4), oldest first.
    pub fn recent_searches(&self) -> &[soryn_core::SearchHistoryEntry] {
        &self.recent
    }

    /// Recent searches loaded from the settings store (pane start,
    /// after each submit or clear).
    pub fn recent_searches_loaded(&mut self, recent: Vec<soryn_core::SearchHistoryEntry>) {
        self.recent = recent;
    }

    /// The recent-search queries to render, newest first, capped at
    /// [`RECENT_ROW_CAP`] so the pane row stays one row.
    pub fn recent_query_buttons(&self) -> Vec<String> {
        self.recent
            .iter()
            .rev()
            .take(RECENT_ROW_CAP)
            .map(|entry| entry.query.clone())
            .collect()
    }

    /// The current query + filters as a backend request (what submit
    /// sends and what a save persists).
    pub fn current_request(&self) -> crate::backend::SearchRequest {
        crate::backend::SearchRequest {
            query: self.query.trim().to_string(),
            directory: Some(self.filters.directory.clone()).filter(|d| !d.trim().is_empty()),
            content_type: Some(self.filters.content_type.clone()).filter(|t| !t.trim().is_empty()),
            after: Some(self.filters.after.clone()).filter(|a| !a.trim().is_empty()),
        }
    }

    /// Refill query + filters from a saved search and stage the submit.
    /// Returns the query to run, or `None` if the saved search is
    /// somehow blank (a blank query cannot be saved, so this is
    /// defensive only).
    pub fn run_saved_search(&mut self, name: &str) -> Option<String> {
        let saved = self.saved.iter().find(|s| s.name == name)?.clone();
        self.query = saved.query.clone();
        self.filters.directory = saved.directory.unwrap_or_default();
        self.filters.content_type = saved.content_type.unwrap_or_default();
        self.filters.after = saved.after.unwrap_or_default();
        self.submit()
    }

    /// Whether a save is meaningful right now: a query must be present
    /// (the name is the query — see the pane), and it must be new or
    /// have changed since the save with this name.
    pub fn can_save(&self) -> bool {
        let query = self.query.trim();
        if query.is_empty() {
            return false;
        }
        let request = self.current_request();
        match self.saved.iter().find(|s| s.name == query) {
            Some(existing) => {
                existing.query != request.query
                    || existing.directory != request.directory
                    || existing.content_type != request.content_type
                    || existing.after != request.after
            }
            None => true,
        }
    }

    pub fn query_changed(&mut self, text: String) {
        self.query = text;
    }

    /// Submit the query; returns it for the backend call, or `None` when
    /// there is nothing to search for.
    pub fn submit(&mut self) -> Option<String> {
        let query = self.query.trim().to_string();
        if query.is_empty() {
            return None;
        }
        self.status = SearchStatus::Loading;
        Some(query)
    }

    pub fn results_arrived(&mut self, response: SearchResponse) {
        self.status = SearchStatus::Results;
        self.results_for = response.query;
        self.hits = response.hits;
        self.date_unknown_skipped = response.date_unknown_skipped;
        self.grouping = response.grouping;
    }

    pub fn failed(&mut self, message: String) {
        self.status = SearchStatus::Error(message);
        self.hits = Vec::new();
        self.grouping = None;
    }

    /// Retry after an error: re-submits the last query text.
    pub fn retry(&mut self) -> Option<String> {
        if matches!(self.status, SearchStatus::Error(_)) {
            self.submit()
        } else {
            None
        }
    }

    /// The query the displayed hits answer — stale-result guard for the
    /// view: a pane shows hits only for the query last submitted.
    pub fn results_for(&self) -> &str {
        &self.results_for
    }
}

impl Default for SearchState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::SearchHit;

    fn response(query: &str, hit_count: usize) -> SearchResponse {
        SearchResponse {
            query: query.to_string(),
            hits: (0..hit_count)
                .map(|i| SearchHit {
                    path: format!("~/file-{i}.pdf"),
                    score: 0.5,
                    snippet: String::new(),
                    matched_terms: Vec::new(),
                    sources: Vec::new(),
                    content_type: String::new(),
                })
                .collect(),
            date_unknown_skipped: 0,
            grouping: None,
        }
    }

    #[test]
    fn idle_then_loading_then_results() {
        let mut state = SearchState::new();
        assert_eq!(*state.status(), SearchStatus::Idle);
        state.query_changed("invoice".to_string());
        assert_eq!(state.submit().as_deref(), Some("invoice"));
        assert_eq!(*state.status(), SearchStatus::Loading);
        state.results_arrived(response("invoice", 2));
        assert_eq!(*state.status(), SearchStatus::Results);
        assert_eq!(state.hits().len(), 2);
        assert_eq!(state.results_for(), "invoice");
    }

    #[test]
    fn empty_query_is_not_submitted() {
        let mut state = SearchState::new();
        state.query_changed("  ".to_string());
        assert!(state.submit().is_none());
        assert_eq!(*state.status(), SearchStatus::Idle);
    }

    #[test]
    fn error_state_carries_message_and_retries() {
        let mut state = SearchState::new();
        state.query_changed("invoice".to_string());
        state.submit();
        state.failed("capability failed".to_string());
        assert_eq!(
            *state.status(),
            SearchStatus::Error("capability failed".to_string())
        );
        assert!(state.hits().is_empty());
        assert_eq!(state.retry().as_deref(), Some("invoice"));
        assert_eq!(*state.status(), SearchStatus::Loading);
    }

    #[test]
    fn retry_outside_error_is_noop() {
        let mut state = SearchState::new();
        assert!(state.retry().is_none());
    }

    // ---- D7.1: grouping, reason lines, previews ----

    fn hit(
        path: &str,
        snippet: &str,
        terms: &[&str],
        sources: &[&str],
        kind: &str,
    ) -> crate::backend::SearchHit {
        crate::backend::SearchHit {
            path: path.to_string(),
            score: 0.5,
            snippet: snippet.to_string(),
            matched_terms: terms.iter().map(|t| t.to_string()).collect(),
            sources: sources.iter().map(|s| s.to_string()).collect(),
            content_type: kind.to_string(),
        }
    }

    #[test]
    fn groups_follow_display_order_and_classifier_fallback() {
        let hits = vec![
            hit("~/notes/lisbon.md", "", &[], &[], "note"),
            hit("~/scans/invoice.pdf", "", &[], &[], "document"),
            hit("~/notes/quarter.md", "", &[], &[], ""), // no payload type → classifier
            hit("~/code/main.rs", "", &[], &[], ""),
        ];
        let groups = group_hits(&hits);
        // Display order, only non-empty groups kept.
        let kinds: Vec<ContentType> = groups.iter().map(|g| g.content_type).collect();
        assert_eq!(
            kinds,
            vec![ContentType::Document, ContentType::Note, ContentType::Code]
        );
        assert_eq!(groups[0].hits[0].path, "~/scans/invoice.pdf");
        // The untyped md file classified as a note and joined the note
        // group, after the payload-typed one.
        assert_eq!(groups[1].hits.len(), 2);
        assert_eq!(groups[1].hits[1].path, "~/notes/quarter.md");
    }

    #[test]
    fn semantic_band_renders_only_from_real_grouping_data() {
        use crate::backend::{SearchGrouping, SemanticGroup};
        let grouped = SearchGrouping::Grouped {
            groups: vec![
                SemanticGroup {
                    label: "invoice".to_string(),
                    members: vec!["~/a.pdf".into()],
                    preview: "2 results · invoice-1.pdf, invoice-2.pdf".to_string(),
                },
                SemanticGroup {
                    label: "receipt".to_string(),
                    members: Vec::new(),
                    preview: "3 results · receipt-1.pdf".to_string(),
                },
            ],
        };
        assert_eq!(
            semantic_band_rows(Some(&grouped)),
            vec![
                (
                    "invoice".to_string(),
                    "2 results · invoice-1.pdf, invoice-2.pdf".to_string()
                ),
                (
                    "receipt".to_string(),
                    "3 results · receipt-1.pdf".to_string()
                ),
            ]
        );
        // Older payload / typed degradation: no band, nothing invented.
        assert!(semantic_band_rows(None).is_empty());
        assert!(semantic_band_rows(Some(&SearchGrouping::Ungrouped {
            reason: "no embedded documents in the result set".to_string()
        }))
        .is_empty());
    }

    #[test]
    fn ungrouped_reason_surfaces_only_when_typed() {
        use crate::backend::SearchGrouping;
        assert_eq!(
            ungrouped_reason(Some(&SearchGrouping::Ungrouped {
                reason: "results are not similar enough to group".to_string()
            })),
            Some("results are not similar enough to group")
        );
        assert_eq!(ungrouped_reason(None), None);
    }

    #[test]
    fn results_arrival_carries_grouping_and_failure_clears_it() {
        use crate::backend::SearchGrouping;
        let mut state = SearchState::new();
        let mut resp = response("q", 2);
        resp.grouping = Some(SearchGrouping::Ungrouped {
            reason: "no embedded documents in the result set".to_string(),
        });
        state.results_arrived(resp);
        assert!(state.grouping().is_some());
        state.failed("boom".to_string());
        assert!(state.grouping().is_none());
    }

    #[test]
    fn group_order_stays_stable_for_empty_input() {
        assert!(group_hits(&[]).is_empty());
    }

    #[test]
    fn reason_line_names_side_and_terms() {
        let scored = hit(
            "~/scans/a.pdf",
            "",
            &["invoice", "total"],
            &["bm25"],
            "document",
        );
        assert_eq!(
            reason_line(&scored).as_deref(),
            Some("matched lexical (bm25) — terms: invoice, total")
        );
        // A side with no matched terms still says which side matched.
        let side_only = hit("~/scans/a.pdf", "", &[], &["bm25"], "document");
        assert_eq!(
            reason_line(&side_only).as_deref(),
            Some("matched lexical (bm25)")
        );
        // Unknown side names pass through verbatim, never dropped.
        let future = hit("~/scans/a.pdf", "", &["invoice"], &["semantic"], "document");
        assert_eq!(
            reason_line(&future).as_deref(),
            Some("matched semantic — terms: invoice")
        );
    }

    /// Older-core payloads carry no reason data: no line, not a guess.
    #[test]
    fn reason_line_is_none_without_source_data() {
        let bare = hit("~/scans/a.pdf", "", &[], &[], "document");
        assert!(reason_line(&bare).is_none());
    }

    #[test]
    fn preview_line_honors_extraction_reality() {
        let extracted = hit("~/scans/a.pdf", "  total due  ", &[], &[], "document");
        assert_eq!(preview_line(&extracted), "total due");
        let none = hit("~/scans/b.pdf", "", &[], &[], "document");
        assert_eq!(
            preview_line(&none),
            "No preview — text extraction has not run for this file."
        );
    }

    // ---- D7.2: filter state and saved searches ----

    #[test]
    fn filter_state_tracks_edits_and_emptiness() {
        let mut state = SearchState::new();
        assert!(state.filters().is_empty());
        state.filter_changed(FilterField::Directory, "~/scans".to_string());
        state.filter_changed(FilterField::Type, "document".to_string());
        state.filter_changed(FilterField::After, "2026-01-01".to_string());
        assert!(!state.filters().is_empty());
        let request = state.current_request();
        assert_eq!(request.query, "");
        assert_eq!(request.directory.as_deref(), Some("~/scans"));
        assert_eq!(request.content_type.as_deref(), Some("document"));
        assert_eq!(request.after.as_deref(), Some("2026-01-01"));
        // Clearing every filter returns to the unscoped default.
        state.filter_changed(FilterField::Directory, "  ".to_string());
        state.filter_changed(FilterField::Type, String::new());
        state.filter_changed(FilterField::After, String::new());
        assert!(state.filters().is_empty());
        assert!(!state.current_request().is_scoped());
    }

    #[test]
    fn running_a_saved_search_restores_query_and_filters() {
        let mut state = SearchState::new();
        state.saved_searches_loaded(vec![soryn_core::SavedSearch {
            name: "invoices".to_string(),
            query: "invoice total".to_string(),
            directory: Some("~/scans".to_string()),
            content_type: Some("document".to_string()),
            after: Some("2026-01-01".to_string()),
            folder: None,
        }]);
        let submitted = state.run_saved_search("invoices");
        assert_eq!(submitted.as_deref(), Some("invoice total"));
        assert_eq!(state.query(), "invoice total");
        assert_eq!(state.filters().directory, "~/scans");
        assert_eq!(state.filters().content_type, "document");
        assert_eq!(state.filters().after, "2026-01-01");
        // Unknown name: nothing staged.
        let mut empty = SearchState::new();
        assert!(empty.run_saved_search("nope").is_none());
        assert_eq!(empty.query(), "");
    }

    #[test]
    fn save_is_gated_on_a_query_and_a_change() {
        let mut state = SearchState::new();
        // No query → nothing to save.
        assert!(!state.can_save());
        state.query_changed("invoice".to_string());
        assert!(state.can_save());
        state.saved_searches_loaded(vec![soryn_core::SavedSearch {
            name: "invoice".to_string(),
            query: "invoice".to_string(),
            directory: None,
            content_type: None,
            after: None,
            folder: None,
        }]);
        // Same query, no filters → already saved in this exact shape.
        assert!(!state.can_save());
        state.filter_changed(FilterField::Directory, "~/scans".to_string());
        assert!(state.can_save());
    }

    // ---- D5.4: recent searches ----

    fn history_entry(query: &str, timestamp_ms: u64) -> soryn_core::SearchHistoryEntry {
        soryn_core::SearchHistoryEntry {
            query: query.to_string(),
            timestamp_ms,
        }
    }

    #[test]
    fn recent_buttons_render_newest_first_capped() {
        let mut state = SearchState::new();
        // Empty history: no buttons, honest empty state.
        assert!(state.recent_query_buttons().is_empty());
        let history: Vec<_> = (0..RECENT_ROW_CAP + 4)
            .map(|i| history_entry(&format!("q{i}"), i as u64))
            .collect();
        state.recent_searches_loaded(history);
        let buttons = state.recent_query_buttons();
        assert_eq!(buttons.len(), RECENT_ROW_CAP);
        // Newest first: the store keeps oldest-last order, the row
        // reverses it.
        assert_eq!(buttons[0], "q11");
        assert_eq!(buttons.last().expect("non-empty"), "q4");
    }

    #[test]
    fn pressing_a_recent_entry_refills_and_submits() {
        let mut state = SearchState::new();
        state.recent_searches_loaded(vec![history_entry("invoice total", 1_000)]);
        // The shell's RecentSearchPressed handler: refill, then submit.
        state.query_changed(state.recent_query_buttons()[0].clone());
        let staged = state.submit();
        assert_eq!(staged.as_deref(), Some("invoice total"));
        assert!(matches!(state.status(), SearchStatus::Loading));
    }
}

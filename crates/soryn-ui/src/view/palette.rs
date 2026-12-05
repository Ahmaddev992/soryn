//! Command palette state: Ctrl+K overlay over the capability registry.
//!
//! D6.1: every registered capability appears with its typed permission
//! state (computed by the backend in the registry's gate order), the
//! filter is a deterministic fuzzy rank, and choosing an entry invokes
//! it through the existing permission bridge — the palette renders the
//! typed outcome and never decides permissions itself.

use crate::backend::{KindTimingRow, PaletteCapabilityState, PermissionState};

/// One selectable palette entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteEntry {
    /// Registry capability name, e.g. `search.query`.
    pub id: String,
    /// One-line description shown under the id.
    pub description: String,
    /// Typed permission state as of the last backend snapshot (D6.1).
    pub state: PermissionState,
    /// D4.5: the capability's typed parameter contract, rendered as a
    /// parameter prompt line under the description. Empty when the
    /// card declares no schema — no prompt, no invented parameters.
    pub parameters: String,
}

impl From<PaletteCapabilityState> for PaletteEntry {
    fn from(state: PaletteCapabilityState) -> Self {
        Self {
            id: state.id,
            description: state.description,
            state: state.state,
            parameters: state.parameters,
        }
    }
}

/// What choosing an entry asks the shell to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    /// Fill the chat draft with a canned prompt for the capability
    /// (the chat pane routes through the permission bridge itself).
    PromptChat(String),
    /// Fill the search box with the capability id and submit (same).
    PromptSearch(String),
    /// Invoke the capability through the permission bridge now, with
    /// the empty input — every capability without a pane flow.
    Invoke(String),
}

/// The typed outcome of a palette invocation, rendered inline in the
/// open palette. `Denied` carries the backend error's typed text —
/// scope named, tier named, or policy rule quoted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteOutcome {
    Invoked { capability: String, summary: String },
    Denied { capability: String, detail: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommandPalette {
    open: bool,
    query: String,
    entries: Vec<PaletteEntry>,
    selected: usize,
    /// The capability whose invocation is in flight, if any. A second
    /// Enter is inert until the outcome lands — one gate round at a
    /// time, no double-submits.
    in_flight: Option<String>,
    outcome: Option<PaletteOutcome>,
}

impl CommandPalette {
    pub fn new() -> Self {
        Self {
            open: false,
            query: String::new(),
            entries: Vec::new(),
            selected: 0,
            in_flight: None,
            outcome: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// Replace the catalog (loaded from the backend at boot).
    pub fn set_entries(&mut self, entries: Vec<PaletteEntry>) {
        self.entries = entries;
        self.selected = 0;
    }

    pub fn open(&mut self) {
        self.open = true;
        self.query = String::new();
        self.selected = 0;
        // A fresh open is a fresh gate round — the previous outcome
        // refers to an action that has already rendered.
        self.outcome = None;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query = String::new();
        self.selected = 0;
    }

    pub fn query_changed(&mut self, text: String) {
        self.query = text;
        self.selected = 0;
    }

    /// Entries matching the fuzzy filter, ranked: strongest match
    /// first, ties by id byte order. Empty query = catalog order.
    pub fn filtered(&self) -> Vec<PaletteEntry> {
        rank_entries(&self.query, &self.entries)
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn move_selection(&mut self, delta: isize) {
        let count = self.filtered().len();
        if count == 0 {
            self.selected = 0;
            return;
        }
        // Wrapping navigation so Up at the top lands on the last entry.
        let current = self.selected.min(count - 1) as isize;
        self.selected = (current + delta).rem_euclid(count as isize) as usize;
    }

    /// Choose the highlighted entry: the action it maps to. `None`
    /// when nothing is highlighted (empty filter) or an invocation is
    /// already in flight. Closing is the shell's call — an `Invoke`
    /// keeps the palette open to render the outcome.
    pub fn choose(&mut self) -> Option<PaletteAction> {
        if self.in_flight.is_some() {
            return None;
        }
        let entry = self.filtered().into_iter().nth(self.selected)?;
        Some(Self::action_for(&entry))
    }

    /// The two pane-owned capabilities keep their pane flows (the
    /// panes route through the permission bridge themselves); every
    /// other capability invokes directly.
    fn action_for(entry: &PaletteEntry) -> PaletteAction {
        Self::action_for_capability(&entry.id)
    }

    /// The action a capability id maps to, without an entry — the
    /// quick-action pins route through the same dispatch (D4.4), so a
    /// pinned `search.query` opens the search pane exactly like
    /// choosing the catalog row does.
    pub fn action_for_capability(id: &str) -> PaletteAction {
        if id.starts_with("search.") {
            PaletteAction::PromptSearch(id.to_string())
        } else if id.starts_with("chat.") {
            PaletteAction::PromptChat(id.to_string())
        } else {
            PaletteAction::Invoke(id.to_string())
        }
    }

    /// An invocation left the palette: record it and clear the last
    /// outcome, so exactly one gate round renders at a time.
    pub fn invocation_started(&mut self, capability: &str) {
        self.in_flight = Some(capability.to_string());
        self.outcome = None;
    }

    /// The invocation's outcome landed. Pure mapping happened in the
    /// shell (`palette_outcome`); this only stores and clears flight.
    pub fn invocation_finished(&mut self, outcome: PaletteOutcome) {
        self.in_flight = None;
        self.outcome = Some(outcome);
    }

    pub fn in_flight(&self) -> Option<&str> {
        self.in_flight.as_deref()
    }

    pub fn outcome(&self) -> Option<&PaletteOutcome> {
        self.outcome.as_ref()
    }
}

impl Default for CommandPalette {
    fn default() -> Self {
        Self::new()
    }
}

/// Fuzzy-rank entries against the query. Pure and deterministic:
/// strongest score first, ties by id byte order — the same total-order
/// discipline the lab pipelines pin. An empty query keeps the input
/// (catalog) order.
pub fn rank_entries(query: &str, entries: &[PaletteEntry]) -> Vec<PaletteEntry> {
    if query.is_empty() {
        return entries.to_vec();
    }
    let needle = query.to_lowercase();
    let mut scored: Vec<(u32, &PaletteEntry)> = entries
        .iter()
        .filter_map(|entry| {
            let id_score = subsequence_score(&needle, &entry.id.to_lowercase());
            // Descriptions aid discovery but never outrank an id match.
            let desc_score =
                subsequence_score(&needle, &entry.description.to_lowercase()).map(|s| s / 100);
            let score = match (id_score, desc_score) {
                (Some(id), Some(desc)) => Some(id.max(desc)),
                (id, desc) => id.or(desc),
            }?;
            Some((score, entry))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
    scored.into_iter().map(|(_, entry)| entry.clone()).collect()
}

/// Subsequence-match score: `Some(score)` when every character of
/// `needle` appears in `haystack` in order. Deterministic components —
/// contiguous runs, word-boundary starts, and a whole-prefix match add
/// on top of the base, so "se" ranks `search.query` above
/// `scene.preset.apply` and "sq" still reaches `search.query`.
fn subsequence_score(needle: &str, haystack: &str) -> Option<u32> {
    if needle.is_empty() {
        return Some(0);
    }
    let mut score = 1u32;
    let mut contiguous = 0u32;
    let mut last_index: Option<usize> = None;
    let mut chars = haystack.char_indices().peekable();
    for nc in needle.chars() {
        let mut found = None;
        for (index, hc) in chars.by_ref() {
            if hc == nc {
                found = Some(index);
                break;
            }
        }
        let index = found?;
        // Contiguity: this match continues a run (adjacent in haystack).
        contiguous = if last_index == Some(index.wrapping_sub(1)) {
            contiguous + 1
        } else {
            0
        };
        score += 2 * contiguous;
        // Word boundary: a segment start (after a separator or at 0).
        if index == 0 {
            score += 8;
        } else if let Some(prev) = haystack[..index].chars().next_back() {
            if matches!(prev, '.' | '-' | '_' | '/' | ' ') {
                score += 8;
            }
        }
        last_index = Some(index);
    }
    // Whole-prefix match outranks everything but stays within one ladder.
    if haystack.starts_with(needle) {
        score += 32;
    }
    Some(score)
}

impl PaletteEntry {
    /// The parameter prompt line this entry renders (D4.5): `None` when
    /// the card declares no schema — an honest absence, never a guessed
    /// parameter. Pure, so tests pin the exact wording.
    pub fn parameter_line(&self) -> Option<String> {
        (!self.parameters.is_empty()).then(|| format!("params: {}", self.parameters))
    }
}

/// The "slowest capability" quick-action line (D6.2): the pipeline's
/// own first row — rows arrive sorted slowest median cadence first.
pub fn slowest_line(rows: &[KindTimingRow]) -> Option<String> {
    let first = rows.first()?;
    Some(format!(
        "slowest capability: {} · median {:.0}ms · p90 {:.0}ms · {} calls",
        first.kind, first.gap_median_ms, first.gap_p90_ms, first.count
    ))
}

/// The "top by recent use" quick-action line (D6.2): the same rows
/// re-ranked by last-seen instant, descending — recent use, not
/// cadence. Ties by kind byte order.
pub fn recent_line(rows: &[KindTimingRow]) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let mut by_recent: Vec<&KindTimingRow> = rows.iter().collect();
    by_recent.sort_by(|a, b| b.last_ms.cmp(&a.last_ms).then_with(|| a.kind.cmp(&b.kind)));
    let top: Vec<String> = by_recent
        .iter()
        .take(3)
        .map(|row| row.kind.clone())
        .collect();
    Some(format!("top by recent use: {}", top.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, description: &str) -> PaletteEntry {
        PaletteEntry {
            id: id.to_string(),
            description: description.to_string(),
            state: PermissionState::Allowed,
            parameters: String::new(),
        }
    }

    fn entries() -> Vec<PaletteEntry> {
        vec![
            entry("search.query", "hybrid search"),
            entry("chat.respond", "cited chat"),
            entry("automation.run", "run an automation"),
        ]
    }

    #[test]
    fn open_resets_filter_and_selection() {
        let mut palette = CommandPalette::new();
        palette.set_entries(entries());
        palette.query_changed("chat".to_string());
        palette.open();
        assert!(palette.is_open());
        assert_eq!(palette.filtered().len(), 3);
        assert_eq!(palette.selected_index(), 0);
    }

    #[test]
    fn filter_matches_id_or_description() {
        let mut palette = CommandPalette::new();
        palette.set_entries(entries());
        palette.query_changed("SEARCH".to_string());
        assert_eq!(palette.filtered().len(), 1);
        palette.query_changed("automation".to_string());
        assert_eq!(palette.filtered().len(), 1);
        palette.query_changed("zzz".to_string());
        assert!(palette.filtered().is_empty());
    }

    #[test]
    fn selection_wraps_both_directions() {
        let mut palette = CommandPalette::new();
        palette.set_entries(entries());
        palette.move_selection(-1);
        assert_eq!(palette.selected_index(), 2);
        palette.move_selection(1);
        assert_eq!(palette.selected_index(), 0);
        palette.move_selection(1);
        assert_eq!(palette.selected_index(), 1);
    }

    #[test]
    fn choose_returns_pane_action_and_closes_for_panes() {
        let mut palette = CommandPalette::new();
        palette.set_entries(entries());
        palette.query_changed("search".to_string());
        let action = palette.choose().unwrap();
        assert_eq!(
            action,
            PaletteAction::PromptSearch("search.query".to_string())
        );
    }

    #[test]
    fn choosing_from_empty_filter_is_none() {
        let mut palette = CommandPalette::new();
        palette.open();
        palette.set_entries(entries());
        palette.query_changed("zzz".to_string());
        assert!(palette.choose().is_none());
        assert!(palette.is_open());
    }

    #[test]
    fn subsequence_reaches_abbreviations() {
        // "sq" matches search.query by subsequence; "au" reaches
        // automation.run; "cr" reaches chat.respond.
        let mut palette = CommandPalette::new();
        palette.set_entries(entries());
        palette.query_changed("sq".to_string());
        assert_eq!(palette.filtered()[0].id, "search.query");
        palette.query_changed("au".to_string());
        assert_eq!(palette.filtered()[0].id, "automation.run");
        palette.query_changed("cr".to_string());
        assert_eq!(palette.filtered()[0].id, "chat.respond");
    }

    #[test]
    fn prefix_match_outranks_scattered_match() {
        // "se" prefix-matches search.query; nothing else should win.
        let ranked = rank_entries(
            "se",
            &[
                entry("fuse.reset", "reset the fuse"),
                entry("search.query", "hybrid search"),
            ],
        );
        assert_eq!(ranked[0].id, "search.query");
    }

    #[test]
    fn contiguous_match_outranks_scattered_match() {
        // Same boundary treatment, no prefix: a contiguous run of the
        // needle inside the haystack outscores a scattered one.
        let contiguous = subsequence_score("res", "aaareszzz").unwrap();
        let scattered = subsequence_score("res", "arzezsz").unwrap();
        assert!(contiguous > scattered);
    }

    #[test]
    fn id_match_outranks_description_match() {
        let ranked = rank_entries(
            "run",
            &[
                entry("chat.respond", "run a cited reply"),
                entry("automation.run", "run an automation"),
            ],
        );
        assert_eq!(ranked[0].id, "automation.run");
    }

    #[test]
    fn ranking_ties_resolve_by_id_byte_order() {
        let ranked = rank_entries("a", &[entry("zeta.a", "zz"), entry("alpha.a", "aa")]);
        assert_eq!(ranked[0].id, "alpha.a");
        assert_eq!(ranked[1].id, "zeta.a");
    }

    #[test]
    fn empty_query_keeps_catalog_order() {
        let ranked = rank_entries("", &entries());
        let ids: Vec<&str> = ranked.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["search.query", "chat.respond", "automation.run"]);
    }

    #[test]
    fn invocation_round_trips_through_the_palette() {
        let mut palette = CommandPalette::new();
        palette.open();
        palette.set_entries(entries());
        palette.query_changed("automation".to_string());
        // While in flight, a second Enter is inert.
        palette.invocation_started("automation.run");
        assert!(palette.choose().is_none());
        assert_eq!(palette.in_flight(), Some("automation.run"));
        // The typed denial renders and clears flight; the palette
        // stays open — a denial is never a silent close.
        palette.invocation_finished(PaletteOutcome::Denied {
            capability: "automation.run".to_string(),
            detail: "permission denied: missing scope 'automation.run'".to_string(),
        });
        assert_eq!(palette.in_flight(), None);
        assert!(palette.is_open());
        match palette.outcome() {
            Some(PaletteOutcome::Denied { capability, detail }) => {
                assert_eq!(capability, "automation.run");
                assert!(detail.contains("missing scope"));
            }
            other => panic!("expected a denial outcome, got {other:?}"),
        }
    }

    #[test]
    fn invocation_started_clears_the_previous_outcome() {
        let mut palette = CommandPalette::new();
        palette.set_entries(entries());
        palette.invocation_finished(PaletteOutcome::Invoked {
            capability: "a.b".to_string(),
            summary: "completed".to_string(),
        });
        palette.invocation_started("c.d");
        assert!(palette.outcome().is_none());
        palette.invocation_finished(PaletteOutcome::Invoked {
            capability: "c.d".to_string(),
            summary: "completed".to_string(),
        });
        match palette.outcome() {
            Some(PaletteOutcome::Invoked { capability, .. }) => {
                assert_eq!(capability, "c.d")
            }
            other => panic!("expected an invoked outcome, got {other:?}"),
        }
    }

    #[test]
    fn every_non_pane_capability_maps_to_invoke() {
        let mut palette = CommandPalette::new();
        palette.set_entries(vec![
            entry("lab.rank", "recency ranking"),
            entry("scene.preset.apply", "apply a scene preset"),
            entry("native.scan_tokens", "tokenize bytes"),
        ]);
        assert_eq!(
            palette.choose().unwrap(),
            PaletteAction::Invoke("lab.rank".to_string())
        );
        palette.query_changed("scene".to_string());
        assert_eq!(
            palette.choose().unwrap(),
            PaletteAction::Invoke("scene.preset.apply".to_string())
        );
    }

    #[test]
    fn quick_action_lines_render_the_pipeline_rows() {
        let rows = vec![
            KindTimingRow {
                kind: "chat.respond".to_string(),
                count: 12,
                last_ms: 900,
                gap_median_ms: 42_000.0,
                gap_p90_ms: 61_000.0,
            },
            KindTimingRow {
                kind: "search.query".to_string(),
                count: 30,
                last_ms: 1_500,
                gap_median_ms: 5_000.0,
                gap_p90_ms: 9_000.0,
            },
        ];
        // Slowest = the pipeline's own first row, untouched.
        let slowest = slowest_line(&rows).unwrap();
        assert!(slowest.starts_with("slowest capability: chat.respond"));
        assert!(slowest.contains("median 42000ms"));
        // Recent = re-ranked by last_ms descending: search (1500)
        // before chat (900).
        let recent = recent_line(&rows).unwrap();
        assert!(recent.starts_with("top by recent use: search.query, chat.respond"));
    }

    #[test]
    fn quick_action_lines_are_none_on_empty_output() {
        assert!(slowest_line(&[]).is_none());
        assert!(recent_line(&[]).is_none());
    }

    // ---- D4.5: parameter prompts on palette entries ----

    #[test]
    fn schema_carrying_entry_renders_a_parameter_line() {
        let entry = PaletteEntry::from(PaletteCapabilityState {
            id: "vision.ask".to_string(),
            description: "ask about an image".to_string(),
            state: PermissionState::Allowed,
            parameters: "image: array · required, question: string · required".to_string(),
        });
        assert_eq!(
            entry.parameter_line().as_deref(),
            Some("params: image: array · required, question: string · required")
        );
        // The From conversion keeps the contract on the entry, so the
        // palette renders what the backend read off the card.
        assert_eq!(
            entry.parameters,
            "image: array · required, question: string · required"
        );
    }

    #[test]
    fn schemaless_entry_renders_no_parameter_line() {
        let entry = PaletteEntry {
            id: "lab.rank".to_string(),
            description: "no declared contract".to_string(),
            state: PermissionState::Allowed,
            parameters: String::new(),
        };
        // An absent contract is an honest absence: no line, no guess.
        assert_eq!(entry.parameter_line(), None);
    }

    #[test]
    fn palette_entry_from_backend_state_keeps_the_parameter_prompt() {
        let entry = PaletteEntry::from(PaletteCapabilityState {
            id: "transcribe.audio".to_string(),
            description: "transcribe a clip".to_string(),
            state: PermissionState::TierLocked {
                required_tier: "pro".to_string(),
            },
            parameters: "samples: array · required".to_string(),
        });
        assert_eq!(
            entry.parameter_line().as_deref(),
            Some("params: samples: array · required")
        );
    }
}

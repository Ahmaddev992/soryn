//! Search pane state: query, pending, results, empty, error.

use crate::backend::SearchResponse;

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
}

impl SearchState {
    pub fn new() -> Self {
        Self {
            query: String::new(),
            status: SearchStatus::Idle,
            hits: Vec::new(),
            results_for: String::new(),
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
    }

    pub fn failed(&mut self, message: String) {
        self.status = SearchStatus::Error(message);
        self.hits = Vec::new();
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
                })
                .collect(),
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
}

//! BM25 lexical index — an in-crate Okapi BM25 implementation.
//!
//! Tantivy was considered, but stage 0 needs incremental add/remove over a
//! tiny corpus surface, offline determinism, and zero C toolchain risk in
//! CI; a documented, unit-tested BM25 here is smaller than the binding.
//! Swapping in an engine behind the same [`crate::hybrid::Scorer`] trait is
//! a drop-in change when the corpus outgrows this one.
//!
//! Tokenization is deliberately simple (lowercased alphanumeric runs):
//! the embedding path carries the semantic load, BM25 carries exact
//! matches — filenames, error codes, invoice numbers.

use std::collections::{BTreeSet, HashMap};

use crate::hybrid::{ScoredHit, Scorer};
use crate::{AiError, AiResult};

/// One scored hit with the query terms that produced it (D7.1). Same
/// ranking and score as [`ScoredHit`] — the terms are extra surface,
/// never a scoring input.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredMatch {
    pub doc_id: String,
    pub score: f32,
    /// Query terms present in this document, sorted ascending.
    pub terms: Vec<String>,
}

/// Default Okapi k1 term-frequency saturation constant.
pub const DEFAULT_K1: f64 = 1.2;
/// Default Okapi `b` length-normalization strength.
pub const DEFAULT_B: f64 = 0.75;

/// One document's canonical index state: id, `(term, frequency)` pairs,
/// total token length. The shape persistence writes and reloads (D2.1)
/// — postings and total length are pure functions of it.
type IndexEntry = (String, Vec<(String, u32)>, u32);

/// A token-frequency entry for one indexed document.
#[derive(Debug, Default, Clone)]
struct DocEntry {
    /// term -> term frequency inside this document
    term_freqs: HashMap<String, u32>,
    /// total token count (used for length normalization)
    length: u32,
}

/// In-memory BM25 index with incremental add/remove and a scored query API.
#[derive(Debug, Clone)]
pub struct Bm25Index {
    k1: f64,
    b: f64,
    docs: HashMap<String, DocEntry>,
    /// term -> (doc id -> term frequency); a doc is removed from every
    /// posting list it appears in when [`Bm25Index::remove_document`] runs.
    postings: HashMap<String, HashMap<String, u32>>,
    total_length: u64,
}

impl Default for Bm25Index {
    fn default() -> Self {
        Self::new()
    }
}

impl Bm25Index {
    pub fn new() -> Self {
        Self::with_params(DEFAULT_K1, DEFAULT_B)
    }

    /// Custom Okapi parameters (`k1` term saturation, `b` length norm).
    pub fn with_params(k1: f64, b: f64) -> Self {
        Self {
            k1,
            b,
            docs: HashMap::new(),
            postings: HashMap::new(),
            total_length: 0,
        }
    }

    /// Number of indexed documents.
    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// True when a document with this id is currently indexed.
    pub fn contains(&self, doc_id: &str) -> bool {
        self.docs.contains_key(doc_id)
    }

    /// The Okapi parameters in force — persistence records them with
    /// the snapshot so a rebuild never blends parameter regimes.
    pub fn params(&self) -> (f64, f64) {
        (self.k1, self.b)
    }

    /// Every indexed document as `(id, term frequencies, token length)` —
    /// the canonical state `add_document` consumes. Persistence writes
    /// this; a snapshot reload reconstructs the exact index from it
    /// (postings and total length are derived, never stored).
    pub fn entries(&self) -> Vec<IndexEntry> {
        let mut entries: Vec<_> = self
            .docs
            .iter()
            .map(|(doc_id, entry)| {
                // Sorted term order keeps the snapshot byte-stable for a
                // given logical index (golden tests and diffs).
                let mut freqs: Vec<(String, u32)> = entry
                    .term_freqs
                    .iter()
                    .map(|(term, tf)| (term.clone(), *tf))
                    .collect();
                freqs.sort();
                (doc_id.clone(), freqs, entry.length)
            })
            .collect();
        entries.sort();
        entries
    }

    /// Add (or replace) a document. Re-adding an id replaces the old
    /// content exactly — index statistics never double-count.
    pub fn add_document(&mut self, doc_id: impl Into<String>, text: &str) {
        let doc_id = doc_id.into();
        let term_freqs = term_frequencies(text);
        // Replace = remove first, so postings and total length stay exact.
        if self.docs.contains_key(&doc_id) {
            self.remove_document(&doc_id);
        }
        self.insert_entry(doc_id, term_freqs);
    }

    /// Rebuild from canonical entries — the exact shape
    /// [`Bm25Index::entries`] emits. This is the snapshot-restore path
    /// (D2.1): the reconstructed index is identical to the one the
    /// entries came from, because postings and total length are pure
    /// functions of the entries.
    ///
    /// Entries failing internal consistency (length ≠ Σ term frequencies)
    /// are rejected typed by the caller before reaching here; the
    /// persistence layer treats a rejected snapshot as a corrupt one and
    /// rebuilds from source paths.
    pub fn from_entries(entries: Vec<IndexEntry>) -> AiResult<Self> {
        let mut index = Self::new();
        for (doc_id, freqs, length) in entries {
            let computed: u32 = freqs.iter().map(|(_, tf)| *tf).sum();
            if computed != length {
                return Err(AiError::InvalidInput(format!(
                    "index entry `{doc_id}` is inconsistent: recorded length {length} \
                     != sum of term frequencies {computed}"
                )));
            }
            let freqs = freqs.into_iter().collect::<HashMap<String, u32>>();
            index.insert_entry(doc_id, freqs);
        }
        Ok(index)
    }

    /// Shared write path for `add_document` and `from_entries`: update
    /// postings and totals from one document's term frequencies. Callers
    /// have already removed any previous version of `doc_id`.
    fn insert_entry(&mut self, doc_id: String, term_freqs: HashMap<String, u32>) {
        let length: u32 = term_freqs.values().sum();
        self.total_length += u64::from(length);
        for (term, tf) in &term_freqs {
            self.postings
                .entry(term.clone())
                .or_default()
                .insert(doc_id.clone(), *tf);
        }
        self.docs.insert(doc_id, DocEntry { term_freqs, length });
    }

    /// Remove a document; unknown ids are a no-op. Returns whether the
    /// document was present.
    pub fn remove_document(&mut self, doc_id: &str) -> bool {
        let Some(entry) = self.docs.remove(doc_id) else {
            return false;
        };
        for term in entry.term_freqs.keys() {
            if let Some(postings) = self.postings.get_mut(term) {
                postings.remove(doc_id);
                if postings.is_empty() {
                    self.postings.remove(term);
                }
            }
        }
        self.total_length -= u64::from(entry.length);
        true
    }

    /// Docs containing at least one token of `text` — the planner's
    /// resolution for a text atom, so `NOT invoice` excludes exactly the
    /// docs that match the term (and a text-only query's candidate set
    /// equals the scored set). Read-only over the postings; df/idf are
    /// untouched.
    pub(crate) fn docs_with_any_term(&self, text: &str) -> BTreeSet<String> {
        let mut docs = BTreeSet::new();
        for term in term_frequencies(text).into_keys() {
            if let Some(postings) = self.postings.get(&term) {
                docs.extend(postings.keys().cloned());
            }
        }
        docs
    }

    /// Query the index, returning up to `limit` hits, best first.
    /// An empty index or a query with no indexed terms returns no hits —
    /// never an error.
    pub fn search(&self, query: &str, limit: usize) -> Vec<ScoredHit> {
        self.search_with_terms(query, limit)
            .into_iter()
            .map(|hit| ScoredHit {
                doc_id: hit.doc_id,
                score: hit.score,
            })
            .collect()
    }

    /// The same ranking as [`Bm25Index::search`], with each hit's
    /// matched query terms surfaced (D7.1 reason lines). Scores come
    /// from the same accumulation loop `search` projects, so the two
    /// can never drift; a pinning test in this module asserts it.
    pub fn search_with_terms(&self, query: &str, limit: usize) -> Vec<ScoredMatch> {
        self.search_restricted(query, limit, None).0
    }

    /// The same ranking, restricted to a candidate doc-id set (D5.1).
    /// Docs outside `allowed` are skipped before any score accumulates;
    /// document frequencies (and so idf) stay global, so a candidate's
    /// score is exactly its unrestricted score. Returns the hits plus
    /// the number of docs score was accumulated for — the planner's
    /// structural proof that scoring tracked the candidates, not the
    /// corpus. `None` means every doc is allowed (the plain path).
    pub fn search_restricted(
        &self,
        query: &str,
        limit: usize,
        allowed: Option<&std::collections::BTreeSet<String>>,
    ) -> (Vec<ScoredMatch>, usize) {
        let doc_count = self.docs.len();
        if doc_count == 0 {
            return (Vec::new(), 0);
        }
        let avg_len = self.total_length as f64 / doc_count as f64;

        let mut scores: HashMap<&str, f64> = HashMap::new();
        // Per-doc matched terms, in sorted (deterministic) order.
        let mut matched: HashMap<&str, BTreeSet<String>> = HashMap::new();
        // Query terms in sorted order: per-document score accumulation
        // then happens in a fixed term order, so scores are bit-identical
        // across processes and restarts — the D2.1 persistence golden test
        // relies on it (HashMap iteration order would otherwise reorder
        // the floating-point additions and wiggle low bits).
        let mut query_terms: Vec<String> = term_frequencies(query).into_keys().collect();
        query_terms.sort();
        for term in query_terms {
            let Some(postings) = self.postings.get(&term) else {
                continue;
            };
            let df = postings.len() as f64;
            let idf = (1.0 + (doc_count as f64 - df + 0.5) / (df + 0.5)).ln();
            for (doc_id, tf) in postings {
                if let Some(allowed) = allowed {
                    if !allowed.contains(doc_id.as_str()) {
                        // The planner's candidate set — never scored, so
                        // a selective predicate cannot pay full-corpus
                        // scoring cost.
                        continue;
                    }
                }
                let length = self.docs[&**doc_id].length as f64;
                let norm = self.k1 * (1.0 - self.b + self.b * length / avg_len);
                let tf = *tf as f64;
                let contribution = idf * (tf * (self.k1 + 1.0)) / (tf + norm);
                *scores.entry(&**doc_id).or_insert(0.0) += contribution;
                matched.entry(&**doc_id).or_default().insert(term.clone());
            }
        }
        let scored = scores.len();

        let mut hits: Vec<ScoredMatch> = scores
            .into_iter()
            .map(|(doc_id, score)| ScoredMatch {
                doc_id: doc_id.to_owned(),
                score: score as f32,
                terms: matched
                    .remove(doc_id)
                    .map(|terms| terms.into_iter().collect())
                    .unwrap_or_default(),
            })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        });
        hits.truncate(limit);
        (hits, scored)
    }
}

impl Scorer for Bm25Index {
    fn name(&self) -> &str {
        "bm25"
    }

    fn search(&self, query: &str, limit: usize) -> AiResult<Vec<ScoredHit>> {
        Ok(Bm25Index::search(self, query, limit))
    }
}

/// Tokenize into lowercase alphanumeric runs.
fn tokenize(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_lowercase)
}

/// Term frequencies for a text, in deterministic (first-seen) order is not
/// required — HashMap order is fine because scoring is order-independent.
fn term_frequencies(text: &str) -> HashMap<String, u32> {
    let mut freqs: HashMap<String, u32> = HashMap::new();
    for token in tokenize(text) {
        *freqs.entry(token).or_insert(0) += 1;
    }
    freqs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_and_search_finds_terms() {
        let mut index = Bm25Index::new();
        index.add_document("doc1", "the quick brown fox");
        index.add_document("doc2", "lazy dogs sleep all day");

        let hits = index.search("quick fox", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_id, "doc1");
        assert!(hits[0].score > 0.0);
    }

    #[test]
    fn empty_query_or_index_yields_no_hits() {
        let mut index = Bm25Index::new();
        assert!(index.search("anything", 10).is_empty());
        index.add_document("doc1", "some content");
        assert!(index.search("", 10).is_empty());
    }

    #[test]
    fn shorter_documents_score_higher_for_same_term() {
        let mut index = Bm25Index::new();
        // Equal term frequency: only length normalization can separate
        // them. (With unequal TF, saturation correctly lets the higher-
        // frequency doc win even when longer.)
        index.add_document("long", "invoice payment terms record fiscal year summary");
        index.add_document("short", "invoice record");

        let hits = index.search("invoice", 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].doc_id, "short");
        assert!(hits[0].score > hits[1].score);
    }

    #[test]
    fn term_frequency_saturates_but_still_ranks_up() {
        let mut index = Bm25Index::new();
        index.add_document(
            "long",
            "invoice invoice invoice invoice payment terms record",
        );
        index.add_document("short", "invoice record");

        // Saturation: TF 4 beats TF 1 despite the longer document.
        let hits = index.search("invoice", 10);
        assert_eq!(hits[0].doc_id, "long");
    }

    #[test]
    fn rarer_terms_score_higher_idf() {
        let mut index = Bm25Index::new();
        index.add_document("a", "common common rare");
        index.add_document("b", "common word here");
        index.add_document("c", "common another word");

        let hits = index.search("rare", 10);
        assert_eq!(hits[0].doc_id, "a");

        let common_hits = index.search("common", 10);
        // all three match, none dominates on the generic term
        assert_eq!(common_hits.len(), 3);
    }

    #[test]
    fn replace_document_does_not_double_count() {
        let mut index = Bm25Index::new();
        index.add_document("doc", "alpha beta");
        index.add_document("doc", "gamma");

        assert_eq!(index.len(), 1);
        assert!(index.search("alpha", 10).is_empty());
        let hits = index.search("gamma", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_id, "doc");
    }

    #[test]
    fn remove_document_clears_hits_and_postings() {
        let mut index = Bm25Index::new();
        index.add_document("doc1", "unique term");
        index.add_document("doc2", "other content");

        assert!(index.remove_document("doc1"));
        assert!(!index.remove_document("doc1")); // second remove is a no-op
        assert!(index.search("unique", 10).is_empty());
        assert!(index.contains("doc2"));
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn limit_truncates_best_first() {
        let mut index = Bm25Index::new();
        for id in ["a", "b", "c", "d"] {
            index.add_document(id, "shared term");
        }
        let hits = index.search("shared term", 2);
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn works_as_scorer_trait_object() {
        let mut index = Bm25Index::new();
        index.add_document("doc1", "hello world");
        let scorer: Box<dyn Scorer> = Box::new(index);
        let hits = scorer.search("hello", 5).expect("bm25 search");
        assert_eq!(hits[0].doc_id, "doc1");
        assert_eq!(scorer.name(), "bm25");
    }

    /// D7.1 pinning contract: `search_with_terms` ranks and scores
    /// identically to `search` — the terms are surface, never a scoring
    /// input. A change to either side that breaks this is a ranking
    /// regression.
    #[test]
    fn search_with_terms_matches_search_exactly() {
        let mut index = Bm25Index::new();
        index.add_document("a", "invoice total due invoice amount");
        index.add_document("b", "vacation photos from lisbon");
        index.add_document("c", "total vacation budget");

        let plain = index.search("invoice vacation total", 10);
        let with = index.search_with_terms("invoice vacation total", 10);
        assert_eq!(plain.len(), with.len());
        for (hit, match_hit) in plain.iter().zip(&with) {
            assert_eq!(hit.doc_id, match_hit.doc_id);
            assert_eq!(hit.score, match_hit.score);
            assert!(!match_hit.terms.is_empty());
        }
    }

    /// Reason-line content is tested against the actual scoring inputs:
    /// a term appears in `terms` exactly when it contributed BM25 score
    /// to that document — no more, no less.
    #[test]
    fn matched_terms_are_the_scored_terms() {
        let mut index = Bm25Index::new();
        index.add_document("a", "invoice total due");
        index.add_document("b", "unrelated words entirely");

        let hits = index.search_with_terms("invoice total missing", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_id, "a");
        // "missing" is in the query but not in any doc — it contributed
        // nothing and must not be listed.
        assert_eq!(hits[0].terms, vec!["invoice", "total"]);
        assert!(!hits.iter().any(|hit| hit.doc_id == "b"));
    }

    #[test]
    fn terms_are_sorted_and_deduplicated() {
        let mut index = Bm25Index::new();
        index.add_document("a", "beta alpha beta alpha");
        let hits = index.search_with_terms("beta alpha", 10);
        assert_eq!(hits[0].terms, vec!["alpha", "beta"]);
    }
}

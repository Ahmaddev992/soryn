//! Hybrid merge: BM25 + embedding scores behind one trait, fused with
//! configurable weights. Reciprocal-rank fusion is the default because it
//! needs no score calibration between heterogeneous scorers — a BM25 score
//! of 3.7 and a cosine of 0.81 are never added, only their ranks blended.
//!
//! The blueprint's search-pipeline rule lives here: vector-only retrieval
//! loses on the things desktops are full of (filenames, error codes, exact
//! phrases), so the lexical scorer is always present and the vector side
//! degrades gracefully when its model is missing.

use std::collections::HashMap;

use crate::{AiError, AiResult};
/// One scored hit from any retriever. Scores are scorer-local — they only
/// rank within one scorer's output, never across scorers.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredHit {
    pub doc_id: String,
    pub score: f32,
}

/// A retrieval side of the hybrid merge: BM25, vectors, or a future
/// reranker. Implementors own their scoring semantics; the hybrid layer
/// only consumes the ranking.
pub trait Scorer: Send + Sync {
    /// Stable identifier for tracing which side produced a hit.
    fn name(&self) -> &str;

    /// Scored hits for `query`, best first, at most `limit` returned.
    fn search(&self, query: &str, limit: usize) -> AiResult<Vec<ScoredHit>>;
}

/// Fusion method for [`HybridSearch`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fusion {
    /// Reciprocal-rank fusion: `weight_s / (rrf_k + rank_s)` per scorer.
    /// Rank-based, so uncalibratable score scales never meet.
    ReciprocalRank { k: u64 },
    /// Weighted linear blend of min-max normalized scores per query.
    /// Use only when scorer outputs are meaningfully calibrated.
    Weighted,
}

impl Default for Fusion {
    fn default() -> Self {
        Fusion::ReciprocalRank { k: 60 }
    }
}

impl Fusion {
    /// Default per-scorer weight for this fusion's `scorer_weights` map.
    fn default_weight(&self) -> f64 {
        match self {
            Fusion::ReciprocalRank { .. } => 1.0,
            Fusion::Weighted => 0.5,
        }
    }
}

/// Merge of one lexical and one vector scorer with configurable weights.
///
/// A scorer that errors (e.g. the embedding model is absent) is skipped
/// with its error surfaced through the returned [`HybridOutcome`] — the
/// query still runs on the remaining side. An empty scorer list is a
/// configuration error, never a silent no-op.
pub struct HybridSearch {
    scorers: Vec<(String, Box<dyn Scorer>)>,
    weights: HashMap<String, f64>,
    fusion: Fusion,
}

/// What a hybrid query actually used — the honest status the shell shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridOutcome {
    /// Names of scorers that contributed hits to this result.
    pub contributing_scorers: Vec<String>,
    /// Names of scorers that were configured but skipped (with reason).
    pub skipped: Vec<(String, String)>,
}

impl HybridSearch {
    /// Build with one scorer per side; at least one is required.
    pub fn new(fusion: Fusion) -> Self {
        Self {
            scorers: Vec::new(),
            weights: HashMap::new(),
            fusion,
        }
    }

    /// Register a scorer under a stable name; duplicates are rejected.
    pub fn add_scorer(&mut self, name: impl Into<String>, scorer: Box<dyn Scorer>) -> AiResult<()> {
        let name = name.into();
        if self.scorers.iter().any(|(existing, _)| *existing == name) {
            return Err(AiError::DuplicateScorer(name));
        }
        self.scorers.push((name, scorer));
        Ok(())
    }

    /// Set a scorer's weight; unset scorers use the fusion default.
    /// Zero is allowed — a side can be tuned off without removing it.
    pub fn set_weight(&mut self, scorer: &str, weight: f64) {
        self.weights.insert(scorer.to_owned(), weight);
    }

    pub fn scorer_names(&self) -> Vec<String> {
        self.scorers.iter().map(|(name, _)| name.clone()).collect()
    }

    /// Run every scorer and fuse. Scorer errors degrade (skipped + reported)
    /// as long as at least one side contributes; if every scorer fails the
    /// error of the first is returned so nothing is swallowed.
    pub fn search(&self, query: &str, limit: usize) -> AiResult<(Vec<ScoredHit>, HybridOutcome)> {
        if self.scorers.is_empty() {
            return Err(AiError::NoScorers);
        }

        let mut fused: HashMap<String, f64> = HashMap::new();
        let mut contributing = Vec::new();
        let mut skipped = Vec::new();
        let mut first_error: Option<AiError> = None;

        for (name, scorer) in &self.scorers {
            match scorer.search(query, limit) {
                Ok(hits) => {
                    if hits.is_empty() {
                        continue;
                    }
                    let weight = self
                        .weights
                        .get(name)
                        .copied()
                        .unwrap_or_else(|| self.fusion.default_weight());
                    fuse_scores(&mut fused, &self.fusion, weight, &hits);
                    contributing.push(name.clone());
                }
                Err(err) => {
                    skipped.push((name.clone(), err.to_string()));
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }

        if contributing.is_empty() {
            match first_error {
                // Every side failed: surface why, never swallow it.
                Some(err) => return Err(err),
                // Every side ran and simply matched nothing: an honest
                // empty result, not an error.
                None => {
                    return Ok((
                        Vec::new(),
                        HybridOutcome {
                            contributing_scorers: contributing,
                            skipped,
                        },
                    ))
                }
            }
        }

        let mut hits: Vec<ScoredHit> = fused
            .into_iter()
            .map(|(doc_id, score)| ScoredHit {
                doc_id,
                score: score as f32,
            })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        });
        hits.truncate(limit);

        Ok((
            hits,
            HybridOutcome {
                contributing_scorers: contributing,
                skipped,
            },
        ))
    }
}

/// Apply one scorer's ranked hits to the fused accumulator.
fn fuse_scores(fused: &mut HashMap<String, f64>, fusion: &Fusion, weight: f64, hits: &[ScoredHit]) {
    match fusion {
        Fusion::ReciprocalRank { k } => {
            for (index, hit) in hits.iter().enumerate() {
                let contribution = weight / (*k as f64 + (index as f64 + 1.0));
                *fused.entry(hit.doc_id.clone()).or_insert(0.0) += contribution;
            }
        }
        Fusion::Weighted => {
            let max = hits.iter().map(|hit| hit.score).fold(f32::MIN, f32::max);
            let min = hits.iter().map(|hit| hit.score).fold(f32::MAX, f32::min);
            let span = (max - min).max(1e-9);
            for hit in hits {
                let normalized = ((hit.score - min) / span) as f64;
                *fused.entry(hit.doc_id.clone()).or_insert(0.0) += weight * normalized;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic stub: returns doc ids matching a prefix, all with the
    /// same score — ranking order is the insertion order.
    struct StubScorer {
        prefix: String,
        docs: Vec<&'static str>,
        fail: bool,
    }

    impl StubScorer {
        fn working(prefix: &str, docs: Vec<&'static str>) -> Self {
            Self {
                prefix: prefix.to_owned(),
                docs,
                fail: false,
            }
        }

        fn failing(prefix: &str) -> Self {
            Self {
                prefix: prefix.to_owned(),
                docs: Vec::new(),
                fail: true,
            }
        }
    }

    impl Scorer for StubScorer {
        fn name(&self) -> &str {
            &self.prefix
        }

        fn search(&self, query: &str, limit: usize) -> AiResult<Vec<ScoredHit>> {
            if self.fail {
                return Err(AiError::BackendUnavailable("stub down".to_owned()));
            }
            if query.is_empty() {
                return Ok(Vec::new());
            }
            Ok(self
                .docs
                .iter()
                .take(limit)
                .enumerate()
                .map(|(rank, doc)| ScoredHit {
                    doc_id: (*doc).to_owned(),
                    score: 10.0 - rank as f32,
                })
                .collect())
        }
    }

    #[test]
    fn rrf_fuses_both_scorers() {
        let mut hybrid = HybridSearch::new(Fusion::ReciprocalRank { k: 60 });
        hybrid
            .add_scorer(
                "bm25",
                Box::new(StubScorer::working("bm25", vec!["d1", "d2"])),
            )
            .expect("add");
        hybrid
            .add_scorer(
                "vector",
                Box::new(StubScorer::working("vector", vec!["d2", "d3"])),
            )
            .expect("add");

        let (hits, outcome) = hybrid.search("query", 10).expect("search");
        // d2 appears on both sides → fused top; both sides contributed.
        assert_eq!(hits[0].doc_id, "d2");
        assert_eq!(outcome.contributing_scorers, vec!["bm25", "vector"]);
        assert!(outcome.skipped.is_empty());
        assert_eq!(hits.len(), 3);
    }

    #[test]
    fn weights_shift_fusion() {
        let mut hybrid = HybridSearch::new(Fusion::ReciprocalRank { k: 60 });
        hybrid
            .add_scorer("bm25", Box::new(StubScorer::working("bm25", vec!["a"])))
            .expect("add");
        hybrid
            .add_scorer("vector", Box::new(StubScorer::working("vector", vec!["b"])))
            .expect("add");

        // Equal weights → tie broken by doc id: a first.
        let (hits, _) = hybrid.search("q", 10).expect("search");
        assert_eq!(hits[0].doc_id, "a");

        // Vector weighted 10x → b first.
        hybrid.set_weight("vector", 10.0);
        let (hits, _) = hybrid.search("q", 10).expect("search");
        assert_eq!(hits[0].doc_id, "b");
    }

    #[test]
    fn failing_scorer_degrades_gracefully() {
        let mut hybrid = HybridSearch::new(Fusion::default());
        hybrid
            .add_scorer("bm25", Box::new(StubScorer::working("bm25", vec!["d1"])))
            .expect("add");
        hybrid
            .add_scorer("vector", Box::new(StubScorer::failing("vector")))
            .expect("add");

        let (hits, outcome) = hybrid.search("q", 10).expect("lex-only search");
        assert_eq!(hits[0].doc_id, "d1");
        assert_eq!(outcome.contributing_scorers, vec!["bm25"]);
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].0, "vector");
        assert!(outcome.skipped[0].1.contains("stub down"));
    }

    #[test]
    fn all_scorers_failing_is_an_error_not_silence() {
        let mut hybrid = HybridSearch::new(Fusion::default());
        hybrid
            .add_scorer("bm25", Box::new(StubScorer::failing("bm25")))
            .expect("add");
        hybrid
            .add_scorer("vector", Box::new(StubScorer::failing("vector")))
            .expect("add");

        let err = hybrid.search("q", 10).expect_err("must fail");
        assert!(err.to_string().contains("stub down"));
    }

    #[test]
    fn empty_scorer_set_is_a_configuration_error() {
        let hybrid = HybridSearch::new(Fusion::default());
        assert!(matches!(
            hybrid.search("q", 10).expect_err("must fail"),
            AiError::NoScorers
        ));
    }

    #[test]
    fn duplicate_scorer_names_rejected() {
        let mut hybrid = HybridSearch::new(Fusion::default());
        hybrid
            .add_scorer("bm25", Box::new(StubScorer::working("bm25", vec!["d"])))
            .expect("first add");
        assert!(matches!(
            hybrid.add_scorer("bm25", Box::new(StubScorer::working("bm25", vec!["d"]))),
            Err(AiError::DuplicateScorer(_))
        ));
    }

    #[test]
    fn weighted_fusion_normalizes_per_scorer() {
        let mut hybrid = HybridSearch::new(Fusion::Weighted);
        hybrid
            .add_scorer(
                "bm25",
                Box::new(StubScorer::working("bm25", vec!["a", "b"])),
            )
            .expect("add");
        hybrid
            .add_scorer("vector", Box::new(StubScorer::working("vector", vec!["b"])))
            .expect("add");

        let (hits, outcome) = hybrid.search("q", 10).expect("search");
        // "a" is rank 1 on bm25 only (norm 1.0); "b" is rank 2 on bm25
        // (0.0) plus rank 1 on vector (1.0 * 0.5) → tie at 0.5 → a wins
        // by doc-id tiebreak. Both sides contributed either way.
        assert_eq!(hits[0].doc_id, "a");
        assert_eq!(outcome.contributing_scorers.len(), 2);
    }
}

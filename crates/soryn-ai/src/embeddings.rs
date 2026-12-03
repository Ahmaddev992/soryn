//! The vector side of hybrid search: an in-memory cosine index over
//! embedding vectors, plus a deterministic stage-0 stub backend that
//! stands in for ONNX Runtime until the `embeddings` feature loads a
//! real model from disk.
//!
//! The stub is not a toy — it is the offline-safe seam CI and the
//! degradation tests run against. Its embedding is a deterministic
//! hashed bag-of-character-ngrams projected to a fixed width: stable
//! across platforms, no network, no model file.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::backend::{model_exists, BackendInfo, BackendStatus, EmbeddingBackend};
use crate::hybrid::{ScoredHit, Scorer};
use crate::{AiError, AiResult};

/// Number of dimension buckets the stub encoder projects into.
/// Deliberately small: the stub proves plumbing, not quality.
const STUB_DIMENSIONS: usize = 64;

/// Width of the character n-grams the stub hashes.
const STUB_NGRAM_LEN: usize = 3;

/// In-memory cosine-similarity index over embedding vectors.
/// `remove_document` keeps statistics exact, mirroring the BM25 index.
#[derive(Debug, Default, Clone)]
pub struct VectorIndex {
    vectors: HashMap<String, Vec<f32>>,
}

impl VectorIndex {
    /// Add (or replace) a document vector.
    pub fn add_document(&mut self, doc_id: impl Into<String>, vector: Vec<f32>) {
        self.vectors.insert(doc_id.into(), vector);
    }

    /// Remove a document vector; returns whether it was present.
    pub fn remove_document(&mut self, doc_id: &str) -> bool {
        self.vectors.remove(doc_id).is_some()
    }

    pub fn len(&self) -> usize {
        self.vectors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.vectors.is_empty()
    }

    /// Top-`limit` documents by cosine similarity to `query`. The query
    /// is L2-normalized first; zero vectors score 0 and are filtered.
    pub fn search(&self, query: &[f32], limit: usize) -> Vec<ScoredHit> {
        let q = normalize(query);
        let mut hits: Vec<ScoredHit> = self
            .vectors
            .iter()
            .map(|(doc_id, vector)| ScoredHit {
                doc_id: doc_id.clone(),
                score: cosine(&q, vector),
            })
            .filter(|hit| hit.score > 0.0)
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        });
        hits.truncate(limit);
        hits
    }
}

impl Scorer for VectorIndex {
    fn name(&self) -> &str {
        "vector"
    }

    fn search(&self, query: &str, limit: usize) -> AiResult<Vec<ScoredHit>> {
        // The index itself stores pre-computed vectors; querying it with
        // raw text requires an encoder. Without one there is nothing the
        // vector side can contribute — report no hits rather than guess.
        let _ = (query, limit);
        Err(AiError::NotImplemented(
            "embed the query with an EmbeddingBackend first, then call VectorIndex::search \
             with the vector"
                .to_owned(),
        ))
    }
}

/// Cosine similarity of two vectors (either may be unnormalized).
fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let na = normalize(a);
    let nb = normalize(b);
    na.iter().zip(nb.iter()).map(|(x, y)| x * y).sum()
}

/// L2-normalized copy; a zero vector stays zero.
fn normalize(vector: &[f32]) -> Vec<f32> {
    let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm == 0.0 {
        vector.to_vec()
    } else {
        vector.iter().map(|x| x / norm).collect()
    }
}

/// Stage-0 deterministic embedding stub. Reports `Unavailable` whenever the
/// configured model path does not exist, and a hashed n-gram embedding when
/// it does — standing in for the ONNX model behind the same trait.
#[derive(Debug, Clone)]
pub struct StubEmbeddingBackend {
    model_path: PathBuf,
}

impl StubEmbeddingBackend {
    pub fn new(model_path: impl Into<PathBuf>) -> Self {
        Self {
            model_path: model_path.into(),
        }
    }
}

impl EmbeddingBackend for StubEmbeddingBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            name: "stub-embeddings",
            runtime: "stub",
            model: self.model_path.display().to_string(),
        }
    }

    fn status(&self) -> BackendStatus {
        if model_exists(&self.model_path) {
            BackendStatus::Ready
        } else {
            BackendStatus::Unavailable(format!(
                "model file not found: {}",
                self.model_path.display()
            ))
        }
    }

    fn dimensions(&self) -> AiResult<usize> {
        match self.status() {
            BackendStatus::Ready => Ok(STUB_DIMENSIONS),
            BackendStatus::Degraded(reason) | BackendStatus::Unavailable(reason) => {
                Err(AiError::BackendUnavailable(reason))
            }
        }
    }

    fn embed(&self, text: &str) -> AiResult<Vec<f32>> {
        match self.status() {
            BackendStatus::Ready => Ok(hashed_ngrams(text, STUB_NGRAM_LEN, STUB_DIMENSIONS)),
            BackendStatus::Degraded(reason) | BackendStatus::Unavailable(reason) => {
                Err(AiError::BackendUnavailable(reason))
            }
        }
    }
}

/// Deterministic hashed character-n-gram embedding: bucket the FNV-1a
/// hash of every n-gram into a fixed-width vector, then L2-normalize.
/// Same text in, same vector out, on every platform.
pub fn hashed_ngrams(text: &str, ngram_len: usize, dimensions: usize) -> Vec<f32> {
    let mut vector = vec![0.0_f32; dimensions];
    let lower = text.to_lowercase();
    let chars: Vec<char> = lower.chars().collect();
    if chars.len() < ngram_len {
        // Degenerate short input: hash the whole string once.
        if !lower.is_empty() {
            let bucket = (fnv1a(&lower) % dimensions as u64) as usize;
            vector[bucket] += 1.0;
        }
        return vector;
    }
    for window in chars.windows(ngram_len) {
        let ngram: String = window.iter().collect();
        let bucket = (fnv1a(&ngram) % dimensions as u64) as usize;
        vector[bucket] += 1.0;
    }
    normalize(&vector)
}

fn fnv1a(input: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_search_ranks_matching_documents_first() {
        let mut index = VectorIndex::default();
        index.add_document("doc1", vec![1.0, 0.0, 0.0]);
        index.add_document("doc2", vec![0.0, 1.0, 0.0]);

        let hits = index.search(&[1.0, 0.0, 0.0], 10);
        // doc2 is orthogonal → cosine 0.0 → filtered; only doc1 returns.
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_id, "doc1");
        assert!((hits[0].score - 1.0).abs() < 1e-6);
    }

    #[test]
    fn vector_index_remove_and_replace() {
        let mut index = VectorIndex::default();
        index.add_document("doc", vec![1.0, 0.0]);
        assert!(index.remove_document("doc"));
        assert!(!index.remove_document("doc"));
        assert!(index.is_empty());
        assert!(index.search(&[1.0, 0.0], 10).is_empty());
    }

    #[test]
    fn zero_vectors_and_orthogonal_score_zero() {
        let mut index = VectorIndex::default();
        index.add_document("zero", vec![0.0, 0.0]);
        index.add_document("orth", vec![0.0, 1.0]);
        let hits = index.search(&[1.0, 0.0], 10);
        // zero vector filtered; orthogonal filtered by score > 0
        assert!(hits.is_empty());
    }

    #[test]
    fn vector_scorer_trait_reports_not_implemented() {
        let index = VectorIndex::default();
        let scorer: Box<dyn Scorer> = Box::new(index);
        assert!(scorer.search("text", 5).is_err());
        assert_eq!(scorer.name(), "vector");
    }

    #[test]
    fn stub_backend_unavailable_without_model_file() {
        let backend = StubEmbeddingBackend::new("/definitely/not/a/model.onnx");
        assert!(backend.status().is_unavailable());
        assert!(backend.embed("hello").is_err());
        assert!(backend.dimensions().is_err());
    }

    #[test]
    fn stub_backend_ready_with_model_file() {
        let path = std::env::temp_dir().join("soryn-ai-stub-model-test.onnx");
        std::fs::write(&path, b"placeholder").expect("write stub model");
        let backend = StubEmbeddingBackend::new(&path);
        assert_eq!(backend.status(), BackendStatus::Ready);
        assert_eq!(backend.dimensions().expect("dims"), STUB_DIMENSIONS);

        let vector = backend.embed("Hello world").expect("embed");
        assert_eq!(vector.len(), STUB_DIMENSIONS);
        let norm: f32 = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5, "embedding should be normalized");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn hashed_ngrams_deterministic_and_case_insensitive() {
        let a = hashed_ngrams("Invoice #1234 total", 3, 32);
        let b = hashed_ngrams("invoice #1234 total", 3, 32);
        assert_eq!(a, b);

        let c = hashed_ngrams("completely different text", 3, 32);
        assert_ne!(a, c);
    }
}

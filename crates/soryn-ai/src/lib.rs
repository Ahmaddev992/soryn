//! SORYN AI — local inference backends and the hybrid search spine.
//!
//! Fully local per the product invariant: no cloud calls, no network at
//! inference time, no model downloads in the default build. The pieces:
//!
//! - [`bm25`] — lexical index (exact matches: filenames, codes, phrases)
//! - [`embeddings`] — vector index plus the stage-0 deterministic stub
//!   encoder; the ONNX Runtime encoder swaps in behind the same trait
//! - [`backend`] — the `EmbeddingBackend`/`ChatBackend` traits and the
//!   status/degradation contract
//! - [`hybrid`] — reciprocal-rank fusion of the two sides with
//!   configurable weights
//! - [`chat`] — Candle generation behind the `chat` feature flag
//!
//! Degradation is the design: when a model file is missing the relevant
//! backend reports `Unavailable` with the reason, and search keeps
//! working on the lexical side alone.

pub mod acquire;
pub mod backend;
pub mod bm25;
/// The incremental embedding budget (D2.5): idle-first scheduling and a
/// rolling-hour CPU ceiling for background embedding work — the same
/// contract for the ONNX encoder and the stub fallback.
pub mod budget;
pub mod capability;
pub mod chat;
pub mod cluster;
/// Model-directory configuration (D5.4): `soryn.toml` `[models]` table
/// with `SORYN_*_MODEL_DIR` env override.
pub mod config;
/// Content-type classification for indexed paths (D7.1): one classifier
/// for the capability output, the shell grouping, and the type filter.
pub mod content_type;
pub mod embeddings;
/// Feature-gated ONNX embedding encoder (feature `embeddings`); compiles
/// to nothing without it, exactly like `chat`, `transcribe`, `vision`.
pub mod encoder;
pub mod error;
/// Runtime device-fallback composite for chat (always compiled; the
/// kill test and the shell's resilience path exercise it).
pub mod fallback;
pub mod folders;
pub mod hybrid;
/// Live ingestion (D2.2): the debounced watch→index loop that keeps the
/// search index current as watched files change, persisting the snapshot
/// on every flush.
pub mod ingest;
/// D4.3: media file decode (symphonia) for the transcribe surface —
/// compiles only with `transcribe`, the one feature that ships the
/// symphonia/rubato pair.
#[cfg(feature = "transcribe")]
pub mod media;
/// On-disk index persistence (D2.1): versioned, atomically written
/// snapshots of the search index in the machine-local data directory.
pub mod persist;
/// Pure pre/post-processing math — always compiled; its synthetic tests
/// are the default-CI proof the pipelines are wired correctly.
pub mod pipeline;

/// Knowledge notes (D5.3): machine-local, anchored notes indexed into
/// the search service, persisted beside the index, and exported with
/// the signed settings transfer.
pub mod notes;
/// Signed notes snippets and the markdown interchange format (D1.7):
/// the focused, notebook-scoped export path beside the settings
/// transfer, and the human-readable round-trip.
pub mod notes_transfer;
/// Feature-gated local-LLM planner (D1.1): reuses the chat backend's
/// Candle stack, so it compiles behind the `chat` feature (which the
/// `planner` feature implies) — never a separate runtime.
#[cfg(feature = "chat")]
mod planner;
pub mod query;
/// Feature-gated backends ( Whisper `transcribe`, CLIP/OCR `vision`);
/// compile to nothing without their features, exactly like `chat`.
pub mod transcribe;
pub mod vision;

#[cfg(feature = "download")]
pub use acquire::HttpFetcher;

pub use acquire::{
    install_model, install_model_file, install_verified, manifest_from_path, sha256_hex,
    verify_bytes, verify_file, Fetch, ModelFile, ModelManifest, ModelSpec,
};
pub use backend::{
    BackendInfo, BackendStatus, ChatBackend, ChatDelta, EmbeddingBackend, ImageEmbeddingBackend,
    OcrBackend, Transcript, TranscriptionBackend, UnavailableBackend,
};
pub use bm25::{Bm25Index, ScoredMatch, DEFAULT_B, DEFAULT_K1};
pub use budget::{
    BudgetedEmbeddingBackend, DeferReason, EmbeddingBudget, EmbeddingBudgetConfig, ForegroundGuard,
    DEFAULT_MAX_CPU_MINUTES_PER_HOUR,
};
pub use capability::{
    chat_backend_from_dirs, chunk_ranges, embedding_backend_from_dirs, ocr_backend_from_dirs,
    register_chat_capability, register_embed_text_capability, register_index_health_capability,
    register_index_reindex_capability, register_search_capability, register_transcribe_capability,
    register_transcribe_file_capability, register_vision_ask_capability,
    register_vision_embed_capability, register_vision_ocr_capability, timestamp_label,
    transcription_backend_from_dirs, vision_embedding_backend_from_dirs, DemoChatBackend, DocMeta,
    IndexError, IndexHealth, ModelDirUsage, ReindexOutcome, ReindexProgress, ReindexState,
    SearchService, SharedChatBackend, CHAT_CAPABILITY, CHAT_MODEL_DIR_ENV, EMBEDDING_MODEL_DIR_ENV,
    EMBED_TEXT_CAPABILITY, INDEX_ERROR_RING_CAPACITY, INDEX_HEALTH_CAPABILITY,
    INDEX_REINDEX_CAPABILITY, SEARCH_CAPABILITY, TOKEN_CHANNEL_CAPACITY, TRANSCRIBE_CAPABILITY,
    TRANSCRIBE_FILE_CAPABILITY, VISION_ASK_CAPABILITY, VISION_EMBED_CAPABILITY,
    VISION_OCR_CAPABILITY,
};
pub use config::{default_config_path, load_config_file, ModelDirs, CONFIG_FILE, CONFIG_PATH_ENV};
pub use embeddings::{StubEmbeddingBackend, VectorIndex};
pub use error::{AiError, AiResult};
pub use fallback::FallbackChat;
pub use folders::{index_folder, register_folders_capability, FolderScan, FOLDERS_CAPABILITY};
pub use hybrid::{Fusion, HybridOutcome, HybridSearch, ScoredHit, Scorer};
pub use ingest::{
    fold_action, IngestConfig, IngestHandle, IngestStats, IngestStatsSnapshot, PendingOp,
};
pub use notes::{
    notes_capability_metadata, register_notes_capability, BacklinkIndex, BacklinkKey, Note,
    NoteAnchor, NoteFields, NoteStore, NotesLoad, NOTES_CAPABILITY, NOTE_DOC_SCHEME,
};
pub use persist::{
    delete_snapshot, load_snapshot, snapshot_path, write_snapshot_atomic, IndexLoad, IndexSnapshot,
    INDEX_SNAPSHOT_VERSION, SNAPSHOT_FILE,
};

#[cfg(feature = "chat")]
pub use chat::{CandleChatBackend, CandleChatConfig};
#[cfg(feature = "embeddings")]
pub use encoder::OnnxEmbeddingBackend;
#[cfg(feature = "chat")]
pub use planner::{CandlePlanner, CandlePlannerConfig, ModelPlan, ModelStep};
#[cfg(feature = "transcribe")]
pub use transcribe::WhisperBackend;
#[cfg(feature = "vision")]
pub use vision::{ClipBackend, PaddleOcrBackend};

/// Crate version, reported by the shell status line.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_set() {
        assert!(!version().is_empty());
    }

    /// The spine integration: index one tiny corpus on both sides, query
    /// through the hybrid merge, and degrade the vector side on demand.
    #[test]
    fn hybrid_search_end_to_end_with_stub_backend() {
        // A stub "model file" makes the embedding backend ready; its
        // hashed n-gram vectors then stand in for ONNX embeddings.
        let model_path = std::env::temp_dir().join("soryn-ai-e2e-model.onnx");
        std::fs::write(&model_path, b"stub").expect("write stub model");

        let embedder = StubEmbeddingBackend::new(&model_path);
        assert_eq!(embedder.status(), BackendStatus::Ready);

        let mut bm25 = Bm25Index::new();
        let mut vectors = VectorIndex::default();

        let corpus: [(&str, &str); 3] = [
            (
                "invoice-2024-001",
                "Invoice 2024-001 from Acme Corp, total due 1500",
            ),
            (
                "invoice-2024-002",
                "Invoice 2024-002 from Globex, total due 900",
            ),
            ("photo-album", "Vacation photos from Lisbon and Porto"),
        ];
        for (doc_id, text) in corpus {
            bm25.add_document(doc_id, text);
            vectors.add_document(doc_id, embedder.embed(text).expect("embed"));
        }

        let mut hybrid = HybridSearch::new(Fusion::default());
        hybrid.add_scorer("bm25", Box::new(bm25)).expect("bm25 add");
        hybrid
            .add_scorer("vector", Box::new(vectors))
            .expect("vector add");
        hybrid.set_weight("vector", 0.3);

        // Exact-phrase query: the lexical side must dominate.
        let (hits, outcome) = hybrid.search("2024-002 globex", 3).expect("hybrid search");
        assert_eq!(hits[0].doc_id, "invoice-2024-002");
        assert!(outcome.contributing_scorers.contains(&"bm25".to_owned()));

        // Now kill the embedding backend's model file: the vector scorer
        // (embedding-backed queries) can no longer produce vectors, but
        // lexical search still answers.
        std::fs::remove_file(&model_path).expect("remove stub model");
        assert!(embedder.status().is_unavailable());
        assert!(embedder.embed("anything").is_err());

        let mut bm25_only = HybridSearch::new(Fusion::default());
        bm25_only
            .add_scorer("bm25", Box::new(Bm25Index::new()))
            .expect("add");
        // (the empty index still answers with no hits and no error)
        let (hits, outcome) = bm25_only.search("globex", 3).expect("lex-only");
        assert!(hits.is_empty());
        assert!(outcome.skipped.is_empty());
    }
}

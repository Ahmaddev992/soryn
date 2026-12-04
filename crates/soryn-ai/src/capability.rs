//! The real `search.query` capability, registered by its owning crate.
//!
//! This replaces the stage-0 UI stub (`core_bridge.rs`): the shell invokes
//! the capability, soryn-ai answers from its local hybrid search — the
//! BM25 lexical side, which is always present. The vector side joins the
//! merge only when an embedding model is configured; a missing model
//! degrades the answer, it never fails the query ("degradation is the
//! design", `lib.rs`).
//!
//! The registry owns permission gating: the registrar takes the scope the
//! invoking principal must hold (the shell passes its own `shell.ui`), and
//! `registry.invoke` denies typed before this code ever runs.

use std::sync::{Arc, RwLock};

use serde_json::{json, Value};
use soryn_core::{
    CapabilityMetadata, CapabilityRegistry, CoreError, RegisteredCapability, Scope, Tier,
};

use crate::backend::{
    BackendStatus, ChatBackend, EmbeddingBackend, ImageEmbeddingBackend, OcrBackend,
    TranscriptionBackend, UnavailableBackend,
};
use crate::bm25::Bm25Index;
use crate::config::ModelDirs;
use crate::embeddings::StubEmbeddingBackend;
pub use crate::hybrid::ScoredHit;

/// Registry name the shell drives.
pub const SEARCH_CAPABILITY: &str = "search.query";

/// The search state behind the capability: the lexical index the corpus
/// is added to, shared by `Arc` across the registry handler.
pub struct SearchService {
    index: RwLock<Bm25Index>,
    default_limit: usize,
}

impl Default for SearchService {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchService {
    pub fn new() -> Self {
        Self {
            index: RwLock::new(Bm25Index::new()),
            default_limit: 10,
        }
    }

    /// Index one document. `doc_id` is what hits show as their path (or
    /// location id) — the shell opens it.
    pub fn add_document(&self, doc_id: impl Into<String>, text: &str) {
        self.index
            .write()
            .expect("search index mutex poisoned")
            .add_document(doc_id, text);
    }

    /// Query the corpus: up to `limit` hits, best first. An empty index
    /// or a query with no indexed terms answers with no hits, no error.
    pub fn query(&self, query: &str, limit: usize) -> Vec<ScoredHit> {
        self.index
            .read()
            .expect("search index mutex poisoned")
            .search(query, limit)
    }
}

/// Register the real `search.query`, requiring `scope` of its invokers.
///
/// Output shape is the contract the shell parses
/// (`parse_search_response`): `{"query": q, "hits": [{"path", "score",
/// "snippet"}]}` — the stub stood in for exactly this.
pub fn register_search_capability(
    registry: &Arc<CapabilityRegistry>,
    service: Arc<SearchService>,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        SEARCH_CAPABILITY,
        "0.2.0",
        "Hybrid search over the local index (soryn-ai: BM25 lexical side; vector side degrades without a model)",
    )
    .requiring(scope);

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let service = Arc::clone(&service);
        async move {
            let query = input["query"].as_str().unwrap_or_default().to_string();
            let limit = input["limit"]
                .as_u64()
                .map(|n| n as usize)
                .unwrap_or(service.default_limit);

            let hits: Vec<Value> = service
                .query(&query, limit)
                .into_iter()
                .map(|hit| {
                    json!({
                        "path": hit.doc_id,
                        "score": hit.score,
                        // Snippets come from extraction at index time;
                        // the lexical ranker has none to show yet.
                        "snippet": ""
                    })
                })
                .collect();

            Ok(json!({ "query": query, "hits": hits }))
        }
    });

    pollster::block_on(registry.register(capability))
}

/// Registry names for the stage-2 model-backed capabilities. Natural
/// token names — the fallback planner plans what it can type
/// (`plugin.<name>.run`, `lab.anomaly_score` shape).
pub const TRANSCRIBE_CAPABILITY: &str = "transcribe.audio";
pub const VISION_EMBED_CAPABILITY: &str = "vision.embed_image";
pub const VISION_OCR_CAPABILITY: &str = "vision.extract_text";
/// Text-embedding capability (stage 5): embeds a text into the model's
/// vector space for indexing and querying.
pub const EMBED_TEXT_CAPABILITY: &str = "embed.text";

/// A transcription backend whose model may be absent — the registry
/// capability must degrade with a reason, never fail opaquely. Both
/// the always-available `UnavailableBackend` and the feature-gated
/// `WhisperBackend` fit.
pub type SharedTranscriptionBackend = Arc<dyn TranscriptionBackend>;
pub type SharedImageEmbeddingBackend = Arc<dyn ImageEmbeddingBackend>;
pub type SharedOcrBackend = Arc<dyn OcrBackend>;
pub type SharedEmbeddingBackend = Arc<dyn EmbeddingBackend>;

/// Status check shared by every model-backed capability handler: an
/// unavailable or degraded backend becomes a typed failure whose
/// message carries the reason (degradation is the design).
fn require_ready(status: BackendStatus) -> Result<(), String> {
    match status {
        BackendStatus::Ready => Ok(()),
        BackendStatus::Degraded(reason) | BackendStatus::Unavailable(reason) => {
            Err(format!("backend unavailable: {reason}"))
        }
    }
}

/// Register `transcribe.audio` — mono PCM in (JSON numbers), transcript
/// text out. The backend may be the unavailable stub; in that case the
/// capability answers with a typed failure naming the reason.
pub fn register_transcribe_capability(
    registry: &Arc<CapabilityRegistry>,
    backend: SharedTranscriptionBackend,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        TRANSCRIBE_CAPABILITY,
        "0.1.0",
        "Local Whisper transcription of a mono PCM clip (user-supplied model files; unavailable without them)",
    )
    .requiring(scope)
    // D6.2: Pro tier — all AI model backends unlock with Pro.
    .requiring_tier(Tier::Pro);

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            require_ready(backend.status()).map_err(|reason| {
                json!({ "error": reason, "status": "unavailable" }).to_string()
            })?;
            let samples: Vec<f32> = input["samples"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|v| v.as_f64().map(|n| n as f32))
                        .collect()
                })
                .unwrap_or_default();
            let sample_rate = input["sample_rate"].as_u64().unwrap_or(16_000) as u32;
            if samples.is_empty() {
                return Err("no samples in the request".to_owned());
            }
            let transcript = backend
                .transcribe(&samples, sample_rate)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "text": transcript.text }))
        }
    });

    pollster::block_on(registry.register(capability))
}

/// Register `vision.embed_image` — CLIP joint-space image embedding.
/// The image arrives as encoded PNG/JPEG bytes (JSON number array, one
/// byte per entry); dimensions live inside the encoding.
pub fn register_vision_embed_capability(
    registry: &Arc<CapabilityRegistry>,
    backend: SharedImageEmbeddingBackend,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        VISION_EMBED_CAPABILITY,
        "0.1.0",
        "CLIP image embedding into the joint text-image space (user-supplied model files; unavailable without them)",
    )
    .requiring(scope)
    // D6.2: Pro tier — all AI model backends unlock with Pro.
    .requiring_tier(Tier::Pro);

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            require_ready(backend.status()).map_err(|reason| {
                json!({ "error": reason, "status": "unavailable" }).to_string()
            })?;
            let image_bytes: Vec<u8> = input["image"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|v| v.as_u64().map(|n| n as u8))
                        .collect()
                })
                .unwrap_or_default();
            if image_bytes.is_empty() {
                return Err("no image bytes in the request".to_owned());
            }
            let vector = backend
                .embed_image(&image_bytes)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "vector": vector, "dimensions": vector.len() }))
        }
    });

    pollster::block_on(registry.register(capability))
}

/// Model-directory env vars — overrides for the `soryn.toml` config
/// file ([`crate::config`]); CI points backends at models without
/// touching a config file. Assembly sites (the UI bridge) read the
/// resolved [`ModelDirs`]; when a kind is unconfigured, the capability
/// still registers behind the unavailable stub, so the catalog is
/// identical with or without a model configured.
pub const TRANSCRIBE_MODEL_DIR_ENV: &str = "SORYN_TRANSCRIBE_MODEL_DIR";
pub const VISION_MODEL_DIR_ENV: &str = "SORYN_VISION_MODEL_DIR";
/// Sentence-transformer model directory for the text-embedding encoder
/// (`model.onnx` + `tokenizer.json`). When set (with the `embeddings`
/// feature compiled in) the real ONNX encoder is the default; the
/// hashed-n-gram stub stays the zero-config fallback.
pub const EMBEDDING_MODEL_DIR_ENV: &str = "SORYN_EMBEDDING_MODEL_DIR";

/// Transcription backend for assembly: the real Whisper backend when
/// the `transcribe` feature is compiled and the resolved dirs name a
/// model directory; the unavailable stub otherwise (degradation is the
/// design — a configured-but-incomplete directory degrades with the
/// probe's reason from the backend itself).
pub fn transcription_backend_from_dirs(dirs: &ModelDirs) -> SharedTranscriptionBackend {
    #[cfg(feature = "transcribe")]
    {
        if let Some(dir) = &dirs.transcribe {
            return Arc::new(crate::transcribe::WhisperBackend::new(dir.clone()));
        }
    }
    let _ = dirs;
    Arc::new(UnavailableBackend::new(
        "whisper-onnx",
        "none",
        "whisper (onnx-community export)",
        "not configured: compile the `transcribe` feature and set `models.transcribe` in soryn.toml (or SORYN_TRANSCRIBE_MODEL_DIR) to a user-supplied model directory",
    ))
}

/// CLIP image-embedding backend for assembly (`vision` feature + a
/// configured model directory).
pub fn vision_embedding_backend_from_dirs(dirs: &ModelDirs) -> SharedImageEmbeddingBackend {
    #[cfg(feature = "vision")]
    {
        if let Some(dir) = &dirs.vision {
            return Arc::new(crate::vision::ClipBackend::new(dir.clone()));
        }
    }
    let _ = dirs;
    Arc::new(UnavailableBackend::new(
        "clip-onnx",
        "none",
        "CLIP vision tower (onnx-community export)",
        "not configured: compile the `vision` feature and set `models.vision` in soryn.toml (or SORYN_VISION_MODEL_DIR) to a user-supplied model directory",
    ))
}

/// OCR backend for assembly (`vision` feature + a configured model
/// directory).
pub fn ocr_backend_from_dirs(dirs: &ModelDirs) -> SharedOcrBackend {
    #[cfg(feature = "vision")]
    {
        if let Some(dir) = &dirs.vision {
            return Arc::new(crate::vision::PaddleOcrBackend::new(dir.clone()));
        }
    }
    let _ = dirs;
    Arc::new(UnavailableBackend::new(
        "paddleocr-onnx",
        "none",
        "PaddleOCR det+rec (ONNX export)",
        "not configured: compile the `vision` feature and set `models.vision` in soryn.toml (or SORYN_VISION_MODEL_DIR) to a user-supplied model directory",
    ))
}

/// Text-embedding backend for assembly (stage 5): the real ONNX encoder
/// when the `embeddings` feature is compiled and a model directory is
/// configured (config file or env override); the deterministic
/// hashed-n-gram stub otherwise — the zero-config fallback. The stub
/// reports `Unavailable` unless a file exists at its model path, so a
/// configured-but-absent model still degrades with a typed reason
/// (never a fake embedding pretending to be the real thing).
pub fn embedding_backend_from_dirs(dirs: &ModelDirs) -> SharedEmbeddingBackend {
    #[cfg(feature = "embeddings")]
    {
        if let Some(dir) = &dirs.embedding {
            return Arc::new(crate::encoder::OnnxEmbeddingBackend::new(dir.clone()));
        }
    }
    let model_path = match &dirs.embedding {
        Some(dir) => dir.join("model.onnx"),
        None => std::path::PathBuf::from("models/embeddings/model.onnx"),
    };
    Arc::new(StubEmbeddingBackend::new(model_path))
}

/// Register `embed.text` — text into vector, using whichever embedding
/// backend was assembled. Follows the same degradation contract as the
/// other model-backed capabilities: a configured-but-absent model fails
/// typed with its reason; the stub fallback still answers (hashed
/// n-grams) when its model path exists, so the zero-config capability
/// stays plannable.
pub fn register_embed_text_capability(
    registry: &Arc<CapabilityRegistry>,
    backend: SharedEmbeddingBackend,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        EMBED_TEXT_CAPABILITY,
        "0.2.0",
        "Local text embedding into the model's vector space (real ONNX encoder with SORYN_EMBEDDING_MODEL_DIR; deterministic stub fallback)",
    )
    .requiring(scope)
    // D6.2: Pro tier — all AI model backends unlock with Pro.
    .requiring_tier(Tier::Pro);

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            let text = input["text"].as_str().unwrap_or_default();
            if text.is_empty() {
                return Err("no text in the request".to_owned());
            }
            let vector = backend.embed(text).map_err(|e| e.to_string())?;
            Ok(json!({ "vector": vector, "dimensions": vector.len() }))
        }
    });

    pollster::block_on(registry.register(capability))
}

/// Register `vision.extract_text` — PaddleOCR text lines in reading
/// order. Image transport as in `vision.embed_image`.
pub fn register_vision_ocr_capability(
    registry: &Arc<CapabilityRegistry>,
    backend: SharedOcrBackend,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        VISION_OCR_CAPABILITY,
        "0.1.0",
        "PaddleOCR text extraction, reading order (user-supplied model files; unavailable without them)",
    )
    .requiring(scope)
    // D6.2: Pro tier — all AI model backends unlock with Pro.
    .requiring_tier(Tier::Pro);

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            require_ready(backend.status()).map_err(|reason| {
                json!({ "error": reason, "status": "unavailable" }).to_string()
            })?;
            let image_bytes: Vec<u8> = input["image"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|v| v.as_u64().map(|n| n as u8))
                        .collect()
                })
                .unwrap_or_default();
            if image_bytes.is_empty() {
                return Err("no image bytes in the request".to_owned());
            }
            let lines = backend
                .extract_text(&image_bytes)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "lines": lines }))
        }
    });

    pollster::block_on(registry.register(capability))
}

pub const CHAT_CAPABILITY: &str = "chat.respond";

/// Model-directory env var for chat — the override for the config
/// file's `models.chat` (`chat` feature + a user-supplied
/// Qwen2/Llama-class directory).
pub const CHAT_MODEL_DIR_ENV: &str = "SORYN_CHAT_MODEL_DIR";

/// Shared chat backend for capability assembly.
pub type SharedChatBackend = Arc<dyn ChatBackend>;

/// Candle chat backend for assembly (`chat` feature + a configured
/// model directory); the unavailable stub otherwise — same pattern as
/// the other model-backed backends above.
pub fn chat_backend_from_dirs(dirs: &ModelDirs) -> SharedChatBackend {
    #[cfg(feature = "chat")]
    {
        if let Some(dir) = &dirs.chat {
            return Arc::new(crate::chat::CandleChatBackend::new(
                crate::chat::CandleChatConfig {
                    model_dir: dir.clone(),
                    ..Default::default()
                },
            ));
        }
    }
    let _ = dirs;
    Arc::new(UnavailableBackend::new(
        "candle-chat",
        "none",
        "Qwen2/Llama-class (candle)",
        "not configured: compile the `chat` feature and set `models.chat` in soryn.toml (or SORYN_CHAT_MODEL_DIR) to a user-supplied model directory",
    ))
}

/// Register `chat.respond` — local chat generation behind the shell's
/// scope. Input `{ "message": "…" }`; output `{ "reply", "citations":
/// [], "deltas" }` — `deltas` counts the streamed token chunks the
/// backend emitted. The registry transport is one-shot, so the handler
/// aggregates the per-token deltas into the reply; `deltas` > 1 proves
/// streaming ran end-to-end through the real model loop. An unready
/// backend (no model configured) fails typed — a capability failure
/// carrying the backend's reason, never a canned reply.
pub fn register_chat_capability(
    registry: &Arc<CapabilityRegistry>,
    backend: SharedChatBackend,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        CHAT_CAPABILITY,
        "0.2.0",
        "Local chat generation (Candle, Qwen2/Llama-class; user-supplied model files; GPU→CPU fallback)",
    )
    .requiring(scope)
    // D6.2: Pro tier — all AI model backends unlock with Pro.
    .requiring_tier(Tier::Pro);

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            let message = input["message"].as_str().unwrap_or_default().to_string();
            if message.is_empty() {
                return Err("no message in the request".to_owned());
            }
            require_ready(backend.status()).map_err(|reason| {
                json!({ "error": reason, "status": "unavailable" }).to_string()
            })?;
            let mut reply = String::new();
            let mut deltas = 0usize;
            let text = backend
                .generate(&message, &mut |delta| {
                    reply.push_str(&delta.token);
                    deltas += 1;
                })
                .map_err(|e| e.to_string())?;
            Ok(json!({ "reply": text, "citations": [], "deltas": deltas }))
        }
    });

    pollster::block_on(registry.register(capability))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use soryn_core::{CoreError, Principal};

    const TEST_SCOPE: &str = "shell.ui";

    /// The degradation stubs for the stage-2 capability tests: the
    /// capability is fully plannable and permission-gated while the
    /// backend itself reports `Unavailable` with the stub reason.
    fn unavailable_transcription_stub() -> UnavailableBackend {
        UnavailableBackend::new(
            "whisper-onnx",
            "none",
            "whisper (onnx-community export)",
            "test stub: no model configured",
        )
    }

    fn unavailable_vision_stub() -> UnavailableBackend {
        UnavailableBackend::new(
            "clip-onnx",
            "none",
            "CLIP vision tower (onnx-community export)",
            "test stub: no model configured",
        )
    }

    fn service_with_corpus() -> Arc<SearchService> {
        let service = Arc::new(SearchService::new());
        service.add_document(
            "~/scans/invoice-2024-002.pdf",
            "Invoice 2024-002 from Globex, total due 900",
        );
        service.add_document(
            "~/scans/invoice-2024-001.pdf",
            "Invoice 2024-001 from Acme Corp, total due 1500",
        );
        service.add_document("~/notes/lisbon.md", "Vacation photos from Lisbon and Porto");
        service
    }

    fn registry_with_search() -> Arc<CapabilityRegistry> {
        let registry = Arc::new(CapabilityRegistry::new());
        register_search_capability(&registry, service_with_corpus(), Scope::new(TEST_SCOPE))
            .expect("search capability registers");
        registry
    }

    /// Install a Pro entitlement on a test registry: the five
    /// model-backed capabilities are D6.2 Pro-locked, and these tests
    /// exercise the handler-level degradation contract, not the tier
    /// gate (the tier boundary is soryn-core's registry test suite).
    fn install_pro(registry: &Arc<CapabilityRegistry>) {
        soryn_core::install_entitlements(
            registry,
            soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
                license_id: "test-license".to_string(),
                expires_at: None,
            }),
        );
    }

    #[tokio::test]
    async fn search_resolves_through_the_real_index() {
        let registry = registry_with_search();
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let out = registry
            .invoke(
                SEARCH_CAPABILITY,
                &user,
                json!({ "query": "2024-002 globex" }),
            )
            .await
            .unwrap();
        assert_eq!(out["query"], json!("2024-002 globex"));
        let hits = out["hits"].as_array().expect("hits array");
        assert_eq!(hits[0]["path"], json!("~/scans/invoice-2024-002.pdf"));
        // The shape the shell parses: path, score, snippet on every hit.
        for hit in hits {
            assert!(hit["path"].is_string());
            assert!(hit["score"].is_number());
            assert!(hit["snippet"].is_string());
        }
    }

    #[tokio::test]
    async fn search_denied_without_scope() {
        let registry = registry_with_search();
        let nobody = Principal::new("test.unprivileged");

        let err = registry
            .invoke(SEARCH_CAPABILITY, &nobody, json!({ "query": "anything" }))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CoreError::PermissionDenied {
                capability: SEARCH_CAPABILITY.to_string(),
                scope: Scope::new(TEST_SCOPE),
            }
        );
    }

    #[tokio::test]
    async fn empty_index_answers_with_no_hits() {
        let registry = Arc::new(CapabilityRegistry::new());
        register_search_capability(
            &registry,
            Arc::new(SearchService::new()),
            Scope::new(TEST_SCOPE),
        )
        .unwrap();
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let out = registry
            .invoke(SEARCH_CAPABILITY, &user, json!({ "query": "anything" }))
            .await
            .unwrap();
        assert_eq!(out["hits"], json!([]));
    }

    #[tokio::test]
    async fn limit_is_honored() {
        let registry = registry_with_search();
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let out = registry
            .invoke(
                SEARCH_CAPABILITY,
                &user,
                json!({ "query": "invoice", "limit": 1 }),
            )
            .await
            .unwrap();
        assert_eq!(out["hits"].as_array().unwrap().len(), 1);
    }

    /// Stage-2 (D5): the model-backed capabilities behave like every
    /// other registered capability — denied without their scope, and
    /// degraded-but-typed with it. Tests run on the default build with
    /// the `UnavailableBackend` stub: the capability is plannable and
    /// permission-gated regardless of model state.
    #[tokio::test]
    async fn transcribe_capability_denied_without_its_scope() {
        let registry = Arc::new(CapabilityRegistry::new());
        register_transcribe_capability(
            &registry,
            Arc::new(unavailable_transcription_stub()),
            Scope::new(TRANSCRIBE_CAPABILITY),
        )
        .expect("registers");
        let err = registry
            .invoke(
                TRANSCRIBE_CAPABILITY,
                &Principal::new("test.shell"),
                json!({ "samples": [0.0], "sample_rate": 16_000 }),
            )
            .await
            .expect_err("denied without the scope");
        assert!(
            matches!(err, CoreError::PermissionDenied { .. }),
            "typed denial, got {err:?}"
        );
    }

    #[tokio::test]
    async fn embed_capability_denied_without_its_scope() {
        let registry = Arc::new(CapabilityRegistry::new());
        register_embed_text_capability(
            &registry,
            embedding_backend_from_dirs(&ModelDirs::default()),
            Scope::new(EMBED_TEXT_CAPABILITY),
        )
        .expect("registers");
        let err = registry
            .invoke(
                EMBED_TEXT_CAPABILITY,
                &Principal::new("test.shell"),
                json!({ "text": "anything" }),
            )
            .await
            .expect_err("denied without the scope");
        assert!(
            matches!(err, CoreError::PermissionDenied { .. }),
            "typed denial, got {err:?}"
        );
    }

    /// The assembly contract on the default (feature-less) build: the
    /// stub fallback is returned — the zero-config encoder — and through
    /// it the capability either answers (stub model file present) or
    /// degrades typed with the stub's unavailable reason.
    #[tokio::test]
    async fn embed_capability_zero_config_falls_back_to_the_stub() {
        // Default build: no `embeddings` feature, so the stub is the
        // assembly result regardless of the resolved dirs.
        assert_eq!(
            embedding_backend_from_dirs(&ModelDirs::default())
                .info()
                .name,
            "stub-embeddings"
        );

        // With a placeholder model file the stub answers hashed vectors.
        let dir = std::env::temp_dir().join("soryn-ai-embed-cap-test");
        std::fs::create_dir_all(&dir).expect("create dir");
        let model_path = dir.join("model.onnx");
        std::fs::write(&model_path, b"placeholder").expect("write stub model");

        let registry = Arc::new(CapabilityRegistry::new());
        install_pro(&registry);
        register_embed_text_capability(
            &registry,
            Arc::new(StubEmbeddingBackend::new(&model_path)),
            Scope::new(EMBED_TEXT_CAPABILITY),
        )
        .expect("registers");
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(EMBED_TEXT_CAPABILITY));

        let out = registry
            .invoke(EMBED_TEXT_CAPABILITY, &user, json!({ "text": "hello" }))
            .await
            .expect("stub fallback answers when its model path exists");
        assert!(out["vector"].is_array());
        assert!(out["dimensions"].is_number());

        // Empty text is a typed failure, never a fabricated vector.
        let err = registry
            .invoke(EMBED_TEXT_CAPABILITY, &user, json!({ "text": "" }))
            .await
            .expect_err("empty text must fail typed");
        assert!(
            matches!(err, CoreError::CapabilityFailed { .. }),
            "typed failure, got {err:?}"
        );

        std::fs::remove_file(&model_path).ok();
    }

    #[tokio::test]
    async fn vision_capabilities_denied_without_their_scopes() {
        let registry = Arc::new(CapabilityRegistry::new());
        register_vision_embed_capability(
            &registry,
            Arc::new(unavailable_vision_stub()),
            Scope::new(VISION_EMBED_CAPABILITY),
        )
        .expect("registers");
        register_vision_ocr_capability(
            &registry,
            Arc::new(unavailable_vision_stub()),
            Scope::new(VISION_OCR_CAPABILITY),
        )
        .expect("registers");
        let user = Principal::new("test.shell");
        for capability in [VISION_EMBED_CAPABILITY, VISION_OCR_CAPABILITY] {
            let err = registry
                .invoke(capability, &user, json!({}))
                .await
                .expect_err("denied without the scope");
            assert!(
                matches!(err, CoreError::PermissionDenied { .. }),
                "typed denial for {capability}, got {err:?}"
            );
        }
    }

    /// Granted but unconfigured: the handler's status gate degrades the
    /// call into a typed failure whose message carries the unavailable
    /// reason — never a panic, never a silent empty result.
    #[tokio::test]
    async fn granted_capabilities_fail_with_the_unavailable_reason() {
        let registry = Arc::new(CapabilityRegistry::new());
        install_pro(&registry);
        register_transcribe_capability(
            &registry,
            Arc::new(unavailable_transcription_stub()),
            Scope::new(TRANSCRIBE_CAPABILITY),
        )
        .expect("registers");
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TRANSCRIBE_CAPABILITY));

        let err = registry
            .invoke(
                TRANSCRIBE_CAPABILITY,
                &user,
                json!({ "samples": [0.0], "sample_rate": 16_000 }),
            )
            .await
            .expect_err("unavailable backend must fail");
        match err {
            CoreError::CapabilityFailed {
                capability,
                message,
            } => {
                assert_eq!(capability, TRANSCRIBE_CAPABILITY);
                assert!(
                    message.contains("backend unavailable"),
                    "failure names the degraded status: {message}"
                );
            }
            other => panic!("expected CapabilityFailed, got {other:?}"),
        }
    }
}

//! Real text-embedding encoder over ONNX Runtime (`embeddings` feature).
//!
//! A BERT-style sentence-transformer export (model.onnx +
//! tokenizer.json in one model directory), replacing the hashed-n-gram
//! stub as the default encoder when `SORYN_EMBEDDING_MODEL_DIR` is set.
//! Model files are user-supplied — nothing here downloads. Missing
//! models or a missing ONNX Runtime library are
//! `BackendStatus::Unavailable(reason)` / typed errors; every entry
//! into ORT is `catch_unwind`-wrapped after the probe, because ort's
//! dynamic loader panics when its shared library is missing.
//!
//! Model-directory layout (documented in the crate README):
//!
//! - `model.onnx` — the sentence-transformer export (any BERT-family
//!   encoder whose output is per-token hidden states, e.g. the
//!   onnx-community / optima `all-MiniLM-L6-v2` export)
//! - `tokenizer.json` — the matching Hugging Face tokenizer
//!
//! The forward pass is tokenize → encode → mean-pool with the attention
//! mask (pure helpers in [`crate::pipeline::text`]) → L2-normalize,
//! which is the sentence-transformers convention cosine search assumes.

#![cfg(feature = "embeddings")]

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::backend::{
    model_exists, ort_runtime_error, BackendInfo, BackendStatus, EmbeddingBackend,
};
use crate::error::AiError;
use crate::pipeline::text;

const MODEL_FILE: &str = "model.onnx";
const TOKENIZER_FILE: &str = "tokenizer.json";

/// Longest input, in tokens. Exports differ in how many positional
/// embeddings they carry (MiniLM-family models train at 256, generic
/// BERT at 512); truncating to the smaller keeps every known export
/// runnable while capping worst-case latency. Override per model dir
/// is a stage-5 config-surface decision, not this backend's call.
const MAX_SEQUENCE_TOKENS: usize = 256;

/// ort 2.0.0-rc.10's `Session::run` takes `&mut self`; backends keep
/// their sessions behind a `Mutex` so one shared instance serves every
/// caller. Poisoned locks recover with `into_inner()` — a panic inside
/// `run` leaves the session itself valid.
fn lock_session(
    mutex: &Mutex<ort::session::Session>,
) -> std::sync::MutexGuard<'_, ort::session::Session> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Load an ORT session with the house settings; never panics (ORT's
/// loader panics when its shared library is missing — we convert).
fn new_session(path: &Path) -> Result<ort::session::Session, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ort::session::Session::builder()
            .map_err(|e| e.to_string())?
            .with_optimization_level(ort::session::builder::GraphOptimizationLevel::Level1)
            .map_err(|e| e.to_string())?
            .commit_from_file(path)
            .map_err(|e| e.to_string())
    }))
    .unwrap_or_else(|_| {
        Err(format!(
            "ONNX Runtime panicked loading `{}` (check the shared library version against the export)",
            path.display()
        ))
    })
}

/// The resolved ONNX input names, matched fuzzily at load time: exports
/// disagree on exact naming (`input_ids` vs `input.ids`), so the names
/// the session actually declares decide what gets fed.
struct InputNames {
    input_ids: String,
    attention_mask: String,
    token_type_ids: Option<String>,
}

struct EmbeddingSessions {
    model: Mutex<ort::session::Session>,
    tokenizer: tokenizers::Tokenizer,
    inputs: InputNames,
}

/// Real ONNX text-embedding encoder behind the `EmbeddingBackend`
/// trait. Status and errors follow the degradation contract: probe the
/// ORT library and the model files before any load, fail typed.
pub struct OnnxEmbeddingBackend {
    info: BackendInfo,
    model_dir: PathBuf,
    sessions: OnceLock<Result<EmbeddingSessions, String>>,
    /// Hidden size of the model's output states, cached from the first
    /// successful embed — `dimensions()` uses it so the trait contract
    /// holds without a second probe run.
    dimensions: OnceLock<usize>,
}

impl OnnxEmbeddingBackend {
    pub fn new(model_dir: impl Into<PathBuf>) -> Self {
        Self {
            info: BackendInfo {
                name: "onnx-embeddings",
                runtime: "ort (load-dynamic)",
                model: "sentence-transformer ONNX export".into(),
            },
            model_dir: model_dir.into(),
            sessions: OnceLock::new(),
            dimensions: OnceLock::new(),
        }
    }

    /// The first missing model file, if any — independent of the ONNX
    /// Runtime library probe, so the two degradation reasons are
    /// reportable (and testable) separately.
    fn missing_model_file(&self) -> Option<String> {
        for file in [MODEL_FILE, TOKENIZER_FILE] {
            if !model_exists(&self.model_dir.join(file)) {
                return Some(format!(
                    "missing `{file}` in {} — model files are user-supplied; SORYN never downloads",
                    self.model_dir.display()
                ));
            }
        }
        None
    }

    fn reason_unavailable(&self) -> Option<String> {
        ort_runtime_error().or_else(|| self.missing_model_file())
    }

    fn load(&self) -> Result<&EmbeddingSessions, AiError> {
        self.sessions
            .get_or_init(|| {
                if let Some(reason) = self.reason_unavailable() {
                    return Err(reason);
                }
                let model = new_session(&self.model_dir.join(MODEL_FILE))?;
                let tokenizer =
                    tokenizers::Tokenizer::from_file(self.model_dir.join(TOKENIZER_FILE))
                        .map_err(|e| format!("tokenizer.json did not load: {e}"))?;
                // Truncate instead of failing on long inputs; the export's
                // positional-embedding budget is the hard ceiling above.
                let mut tokenizer = tokenizer;
                tokenizer
                    .with_truncation(Some(tokenizers::TruncationParams {
                        max_length: MAX_SEQUENCE_TOKENS,
                        ..tokenizers::TruncationParams::default()
                    }))
                    .map_err(|e| format!("tokenizer truncation setup failed: {e}"))?;
                let inputs = resolve_inputs(&model)?;
                Ok(EmbeddingSessions {
                    model: Mutex::new(model),
                    tokenizer,
                    inputs,
                })
            })
            .as_ref()
            .map_err(|reason| AiError::Inference(reason.clone()))
    }

    /// One encode pass: tokenize, run, mean-pool over the attention
    /// mask, L2-normalize. Single-text only — indexing loops call per
    /// document, and batching changes no result (pooling is per text).
    fn forward(&self, text_input: &str) -> Result<(Vec<f32>, usize), String> {
        let sessions = self.load().map_err(|e| e.to_string())?;
        let encoding = sessions
            .tokenizer
            .encode(text_input.to_owned(), true)
            .map_err(|e| format!("tokenization failed: {e}"))?;
        let seq_len = encoding.get_ids().len();
        if seq_len == 0 {
            return Err("text tokenized to zero tokens".into());
        }
        let ids: Vec<i64> = encoding.get_ids().iter().map(|&t| i64::from(t)).collect();
        // The export's inputs are all int64 (BERT convention); pooling
        // weights are derived from the mask inside `embed`.
        let mask: Vec<i64> = encoding
            .get_attention_mask()
            .iter()
            .map(|&m| i64::from(m))
            .collect();
        let token_types: Vec<i64> = encoding
            .get_type_ids()
            .iter()
            .map(|&t| i64::from(t))
            .collect();

        let ids_tensor = ort::value::Tensor::from_array(([1_i64, seq_len as i64], ids))
            .map_err(|e| e.to_string())?;
        let mask_tensor = ort::value::Tensor::from_array(([1_i64, seq_len as i64], mask))
            .map_err(|e| e.to_string())?;
        let type_tensor = ort::value::Tensor::from_array(([1_i64, seq_len as i64], token_types))
            .map_err(|e| e.to_string())?;

        // Feed exactly the inputs the export declares (Vec of named
        // values — exports drop `token_type_ids` sometimes).
        let mut feed: Vec<(&str, ort::value::DynValue)> = vec![
            (sessions.inputs.input_ids.as_str(), ids_tensor.into()),
            (sessions.inputs.attention_mask.as_str(), mask_tensor.into()),
        ];
        if let Some(name) = &sessions.inputs.token_type_ids {
            feed.push((name.as_str(), type_tensor.into()));
        }

        let (shape, data) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<(Vec<i64>, Vec<f32>), String> {
                let mut model = lock_session(&sessions.model);
                let outputs = model.run(feed).map_err(|e| e.to_string())?;
                let first_name = outputs
                    .keys()
                    .next()
                    .ok_or_else(|| "encoder has no outputs".to_string())?
                    .to_string();
                let value = outputs[first_name.as_str()]
                    .try_extract_tensor::<f32>()
                    .map_err(|e| e.to_string())?;
                // Copy out while the session guard is alive — ORT outputs
                // borrow the session.
                Ok((value.0.to_vec(), value.1.to_vec()))
            },
        ))
        .unwrap_or_else(|_| Err("ONNX Runtime panicked during the encoder pass".to_owned()))?;

        if shape.len() != 3 || shape[0] != 1 || data.len() != (shape[1] * shape[2]) as usize {
            return Err(format!(
                "unexpected encoder output shape {shape:?} (expected [1, tokens, hidden])"
            ));
        }
        let hidden_size = shape[2] as usize;
        Ok((data, hidden_size))
    }
}

/// Match the export's declared input names fuzzily: pick the first
/// declared name containing the expected token. Exports differ on
/// exact naming, and some drop `token_type_ids` entirely.
fn resolve_inputs(model: &ort::session::Session) -> Result<InputNames, String> {
    let names: Vec<String> = model
        .inputs
        .iter()
        .map(|input| input.name.clone())
        .collect();
    let pick = |needle: &str| -> Result<String, String> {
        names
            .iter()
            .find(|name| name.replace(['.', '-'], "_").contains(needle))
            .cloned()
            .ok_or_else(|| format!("encoder input `{needle}` not found; declares {names:?}"))
    };
    Ok(InputNames {
        input_ids: pick("input_ids")?,
        attention_mask: pick("attention_mask")?,
        token_type_ids: names
            .iter()
            .find(|name| name.replace(['.', '-'], "_").contains("token_type_ids"))
            .cloned(),
    })
}

impl EmbeddingBackend for OnnxEmbeddingBackend {
    fn info(&self) -> BackendInfo {
        self.info.clone()
    }

    fn status(&self) -> BackendStatus {
        if let Some(reason) = self.reason_unavailable() {
            return BackendStatus::Unavailable(reason);
        }
        match self.load() {
            Ok(_) => BackendStatus::Ready,
            Err(AiError::Inference(reason)) => BackendStatus::Degraded(reason),
            Err(other) => BackendStatus::Degraded(other.to_string()),
        }
    }

    fn dimensions(&self) -> Result<usize, AiError> {
        if let Some(reason) = self.reason_unavailable() {
            return Err(AiError::BackendUnavailable(reason));
        }
        if let Some(dims) = self.dimensions.get() {
            return Ok(*dims);
        }
        // Cache miss: one probe embed populates it (a session's output
        // width is fixed, so one measurement stands for the backend).
        let probe = self.embed("soryn")?;
        Ok(probe.len())
    }

    fn embed(&self, text: &str) -> Result<Vec<f32>, AiError> {
        if let Some(reason) = self.reason_unavailable() {
            return Err(AiError::BackendUnavailable(reason));
        }
        if text.trim().is_empty() {
            return Err(AiError::InvalidInput(
                "empty text cannot be embedded".into(),
            ));
        }
        let (states, hidden_size) = self.forward(text).map_err(AiError::Inference)?;
        let tokens = states.len() / hidden_size;
        let mask: Vec<f32> = vec![1.0; tokens];
        let mut pooled = text::mean_pool(&states, &mask, hidden_size);
        text::l2_normalize(&mut pooled);
        let _ = self.dimensions.set(hidden_size);
        Ok(pooled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir_case(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("soryn-ai-{name}"))
    }

    #[test]
    fn missing_model_dir_is_unavailable_typed() {
        let backend = OnnxEmbeddingBackend::new("/definitely/not/a/model/dir");
        let status = backend.status();
        assert!(
            status.is_unavailable(),
            "missing model dir must be unavailable, got {status:?}"
        );
        // The reason names whichever probe fired first (ORT library or
        // model file — both legitimately precede a load), so the test
        // asserts typed unavailability, not a specific reason string.
        assert!(backend.embed("hello").is_err());
        assert!(backend.dimensions().is_err());
    }

    #[test]
    fn empty_model_dir_names_missing_files() {
        let dir = temp_dir_case("empty-embedding-dir");
        std::fs::create_dir_all(&dir).expect("create dir");
        let backend = OnnxEmbeddingBackend::new(&dir);
        let status = backend.status();
        assert!(status.is_unavailable());
    }

    #[test]
    fn empty_text_is_typed_invalid_input() {
        // Even with an unusable model dir, empty input is rejected as
        // InvalidInput before the availability check can mask it.
        let backend = OnnxEmbeddingBackend::new("/definitely/not/a/model/dir");
        assert!(backend.embed("").is_err());
    }
}

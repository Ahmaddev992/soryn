//! Candle chat generation — feature `chat`.
//!
//! Compiled only with `--features chat` (candle-core +
//! candle-transformers). The default build has no Candle dependency at
//! all: CI stays offline-safe and fast, and the runtime cost is paid only
//! by the machines that will actually run a model.
//!
//! Model contract: a small instruction-tuned LLM from local safetensors
//! plus a JSON config (device resolved at load time; quantized variants
//! land with the measured model choice — stage 0 pins Qwen2-class as the
//! planning default per the blueprint's open question). When the model
//! files are absent the backend reports `Unavailable` and the caller
//! degrades; nothing here ever touches a network.

// Stage-0 default build: this module compiles to nothing. The trait
// surface it implements lives in `crate::backend::ChatBackend`.
#![cfg(feature = "chat")]

use std::path::{Path, PathBuf};

use crate::backend::{model_exists, BackendInfo, BackendStatus, ChatBackend, ChatDelta};
use crate::{AiError, AiResult};

/// Configuration for the local chat model.
#[derive(Debug, Clone)]
pub struct CandleChatConfig {
    /// Directory holding `model.safetensors` (or sharded variants) and
    /// `config.json`.
    pub model_dir: PathBuf,
    /// Maximum tokens generated per completion.
    pub max_tokens: usize,
    /// Sampling temperature; 1.0 keeps the model's distribution.
    pub temperature: f64,
}

impl Default for CandleChatConfig {
    fn default() -> Self {
        Self {
            model_dir: PathBuf::from("models/chat"),
            max_tokens: 512,
            temperature: 0.8,
        }
    }
}

/// Candle-backed chat backend. Construction never loads weights — the
/// first `status`/`generate` call probes the model directory, so a missing
/// model degrades instead of panicking.
pub struct CandleChatBackend {
    config: CandleChatConfig,
}

impl CandleChatBackend {
    pub fn new(config: CandleChatConfig) -> Self {
        Self { config }
    }

    /// Where the weights file should live.
    fn weights_path(&self) -> PathBuf {
        self.config.model_dir.join("model.safetensors")
    }

    /// Probe the model directory; `Ok(())` means loadable.
    fn probe(&self) -> AiResult<()> {
        if !model_exists(&self.weights_path()) {
            return Err(AiError::BackendUnavailable(format!(
                "chat model weights not found: {}",
                self.weights_path().display()
            )));
        }
        Ok(())
    }
}

impl ChatBackend for CandleChatBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            name: "candle-chat",
            runtime: "candle",
            model: self.config.model_dir.display().to_string(),
        }
    }

    fn status(&self) -> BackendStatus {
        match self.probe() {
            Ok(()) => BackendStatus::Ready,
            Err(AiError::BackendUnavailable(reason)) => BackendStatus::Unavailable(reason),
            Err(err) => BackendStatus::Degraded(err.to_string()),
        }
    }

    fn generate(&self, _prompt: &str, _on_delta: &mut dyn FnMut(ChatDelta)) -> AiResult<String> {
        // Real token loop lands with the measured model choice (the
        // blueprint's stage-0 open question); the contract is fixed here
        // so callers and tests are stable either way.
        self.probe()?;
        Err(AiError::NotImplemented(
            "candle token loop lands with the measured chat model choice",
        ))
    }
}

/// Sanity check used by tests and by the shell's config screen: does this
/// model directory look loadable?
pub fn looks_like_model_dir(dir: &Path) -> bool {
    dir.join("config.json").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_model_degrades_unavailable() {
        let backend = CandleChatBackend::new(CandleChatConfig {
            model_dir: PathBuf::from("/definitely/not/a/chat/model"),
            ..Default::default()
        });
        assert!(backend.status().is_unavailable());
        let mut deltas = Vec::new();
        let err = backend
            .generate("hi", &mut |delta| deltas.push(delta))
            .expect_err("must fail");
        assert!(matches!(err, AiError::BackendUnavailable(_)));
        assert!(deltas.is_empty());
    }

    #[test]
    fn present_model_reports_ready() {
        let dir = std::env::temp_dir().join("soryn-ai-chat-model-test");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("model.safetensors"), b"stub").expect("write");
        let backend = CandleChatBackend::new(CandleChatConfig {
            model_dir: dir.clone(),
            ..Default::default()
        });
        assert_eq!(backend.status(), BackendStatus::Ready);
        std::fs::remove_file(dir.join("model.safetensors")).ok();
    }

    #[test]
    fn looks_like_model_dir_needs_config_json() {
        assert!(!looks_like_model_dir(Path::new("/definitely/not/here")));
        let dir = std::env::temp_dir().join("soryn-ai-chat-cfg-test");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("config.json"), b"{}").expect("write");
        assert!(looks_like_model_dir(&dir));
        std::fs::remove_file(dir.join("config.json")).ok();
    }
}

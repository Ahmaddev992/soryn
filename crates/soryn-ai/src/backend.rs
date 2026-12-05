//! Backend contracts: no SORYN feature may depend on one runtime.
//!
//! Every AI capability goes through a [`Backend`] trait so runtimes swap
//! without touching callers (blueprint: `ModelBackend` trait throughout).
//! A backend that cannot run — model file absent, runtime not compiled in,
//! hardware missing — reports `unavailable` instead of failing the caller;
//! the hybrid search path keeps working on the lexical scorer alone.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Where a backend stands, as the shell status line reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendStatus {
    /// Loaded and ready to serve.
    Ready,
    /// Loaded but operating below full capacity (e.g. degraded hardware path).
    Degraded(String),
    /// Cannot serve — reason is always reported, never swallowed.
    Unavailable(String),
}

impl BackendStatus {
    pub fn is_ready(&self) -> bool {
        matches!(self, BackendStatus::Ready)
    }

    pub fn is_unavailable(&self) -> bool {
        matches!(self, BackendStatus::Unavailable(_))
    }
}

/// Every backend identifies itself this way, for the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendInfo {
    pub name: &'static str,
    /// Which runtime family actually serves this backend ("ort", "candle", …).
    pub runtime: &'static str,
    /// Model file or identifier the backend was configured with.
    pub model: String,
}

/// A vector-embedding encoder over local model files.
pub trait EmbeddingBackend: Send + Sync {
    fn info(&self) -> BackendInfo;
    fn status(&self) -> BackendStatus;

    /// Embed one text into the model's vector space; normalized vectors
    /// when the model prescribes it. Unavailable backends return a typed
    /// error — callers fall back, they never retry blindly.
    fn embed(&self, text: &str) -> Result<Vec<f32>, super::AiError>;

    /// The vector width this backend produces, for index allocation.
    fn dimensions(&self) -> Result<usize, super::AiError>;
}

/// One chat completion delta from a streaming generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatDelta {
    pub token: String,
}

/// Cooperative cancellation flag for a chat generation (0.4 D1.4).
/// Shared between the caller that owns cancellation (the streaming
/// shell, the capability's stream handler) and the synchronous token
/// loop, which checks it before every token: flipping it ends the
/// loop after the current token, and the completion returns the
/// prefix generated so far — a cancelled completion is a prefix, not
/// an error. `Default` is the never-stop flag.
#[derive(Debug, Clone, Default)]
pub struct StopFlag(Arc<AtomicBool>);

impl StopFlag {
    /// A fresh, unset flag.
    pub fn new() -> Self {
        Self::default()
    }

    /// End the generation at its next token boundary.
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// True once [`stop`](Self::stop) has been called.
    pub fn is_stopped(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// A local chat-generation backend (Candle at stage 0).
pub trait ChatBackend: Send + Sync {
    fn info(&self) -> BackendInfo;
    fn status(&self) -> BackendStatus;

    /// Generate a completion for `prompt`, invoking `on_delta` per token.
    /// `stop` is checked before every token — flipping it ends the loop
    /// after the current token and returns the text generated so far.
    /// Streaming keeps the shell responsive; nothing here touches a network.
    fn generate(
        &self,
        prompt: &str,
        stop: &StopFlag,
        on_delta: &mut dyn FnMut(ChatDelta),
    ) -> Result<String, super::AiError>;
}

/// A local speech-to-text backend (Whisper over ONNX Runtime at stage 2).
pub trait TranscriptionBackend: Send + Sync {
    fn info(&self) -> BackendInfo;
    fn status(&self) -> BackendStatus;

    /// Transcribe mono PCM samples at `sample_rate` Hz. Unavailable
    /// backends (model files missing, runtime not loadable) return a
    /// typed error — callers degrade, they never retry blindly.
    fn transcribe(&self, samples: &[f32], sample_rate: u32) -> Result<Transcript, super::AiError>;
}

/// What a transcription produces. Kept opaque (a single text field)
/// until segment-level timestamps are needed by a caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    pub text: String,
}

/// An image-embedding backend (CLIP vision tower over ONNX Runtime).
pub trait ImageEmbeddingBackend: Send + Sync {
    fn info(&self) -> BackendInfo;
    fn status(&self) -> BackendStatus;

    /// Embed an image (encoded PNG/JPEG bytes) into the model's joint
    /// text-image space; L2-normalized when the model prescribes it.
    fn embed_image(&self, image_bytes: &[u8]) -> Result<Vec<f32>, super::AiError>;

    /// The vector width this backend produces, for index allocation.
    fn dimensions(&self) -> Result<usize, super::AiError>;
}

/// A text-extraction backend (PaddleOCR detector + recognizer over ONNX).
pub trait OcrBackend: Send + Sync {
    fn info(&self) -> BackendInfo;
    fn status(&self) -> BackendStatus;

    /// Extract text lines from an image (encoded PNG/JPEG bytes),
    /// reading order top-to-bottom, left-to-right.
    fn extract_text(&self, image_bytes: &[u8]) -> Result<Vec<String>, super::AiError>;
}

/// The always-available degradation stub: reports `Unavailable` with a
/// fixed reason and answers every call with a typed error. This is what
/// the capability registry binds when a feature is not compiled in or a
/// model is not configured — the capability still exists in the catalog
/// (it is plannable and permission-gated), it just cannot serve.
#[derive(Debug, Clone)]
pub struct UnavailableBackend {
    info: BackendInfo,
    reason: String,
}

impl UnavailableBackend {
    pub fn new(
        name: &'static str,
        runtime: &'static str,
        model: &str,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            info: BackendInfo {
                name,
                runtime,
                model: model.to_owned(),
            },
            reason: reason.into(),
        }
    }

    fn err(&self) -> super::AiError {
        super::AiError::BackendUnavailable(self.reason.clone())
    }
}

impl TranscriptionBackend for UnavailableBackend {
    fn info(&self) -> BackendInfo {
        self.info.clone()
    }
    fn status(&self) -> BackendStatus {
        BackendStatus::Unavailable(self.reason.clone())
    }
    fn transcribe(
        &self,
        _samples: &[f32],
        _sample_rate: u32,
    ) -> Result<Transcript, super::AiError> {
        Err(self.err())
    }
}

impl ImageEmbeddingBackend for UnavailableBackend {
    fn info(&self) -> BackendInfo {
        self.info.clone()
    }
    fn status(&self) -> BackendStatus {
        BackendStatus::Unavailable(self.reason.clone())
    }
    fn embed_image(&self, _image_bytes: &[u8]) -> Result<Vec<f32>, super::AiError> {
        Err(self.err())
    }
    fn dimensions(&self) -> Result<usize, super::AiError> {
        Err(self.err())
    }
}

impl OcrBackend for UnavailableBackend {
    fn info(&self) -> BackendInfo {
        self.info.clone()
    }
    fn status(&self) -> BackendStatus {
        BackendStatus::Unavailable(self.reason.clone())
    }
    fn extract_text(&self, _image_bytes: &[u8]) -> Result<Vec<String>, super::AiError> {
        Err(self.err())
    }
}

impl ChatBackend for UnavailableBackend {
    fn info(&self) -> BackendInfo {
        self.info.clone()
    }
    fn status(&self) -> BackendStatus {
        BackendStatus::Unavailable(self.reason.clone())
    }
    fn generate(
        &self,
        _prompt: &str,
        _stop: &StopFlag,
        _on_delta: &mut dyn FnMut(ChatDelta),
    ) -> Result<String, super::AiError> {
        Err(self.err())
    }
}

/// Shared helper: does a model path exist on disk?
pub(crate) fn model_exists(path: &Path) -> bool {
    path.is_file()
}

/// Best-effort, panic-free probe for the ONNX Runtime shared library
/// (`load-dynamic`): mirror the paths `ort` itself resolves, without
/// ever calling into it. The panic inside `ort`'s lazy loader (it uses
/// `expect` when the library is missing) must never surface to callers —
/// "degradation is the design" — so backends check this first and only
/// then attempt a load inside `catch_unwind`.
///
/// Known limitation, documented in the crate README: a system-path
/// install (`/usr/lib/libonnxruntime.so`) is not discovered here; point
/// `ORT_DYLIB_PATH` at the library in that case.
#[cfg(any(feature = "transcribe", feature = "vision", feature = "embeddings"))]
pub(crate) fn ort_runtime_error() -> Option<String> {
    if let Ok(configured) = std::env::var("ORT_DYLIB_PATH") {
        if !configured.is_empty() {
            return if Path::new(&configured).exists() {
                None
            } else {
                Some(format!(
                    "ORT_DYLIB_PATH is set but the ONNX Runtime library is missing: {configured}"
                ))
            };
        }
    }
    let default_name = if cfg!(target_os = "windows") {
        "onnxruntime.dll"
    } else if cfg!(any(target_os = "macos", target_os = "ios")) {
        "libonnxruntime.dylib"
    } else {
        "libonnxruntime.so"
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join(default_name).exists() {
                return None;
            }
        }
    }
    if Path::new(default_name).exists() {
        return None;
    }
    Some(format!(
        "ONNX Runtime shared library `{default_name}` not found next to the executable or in the working directory (set ORT_DYLIB_PATH)"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn status_predicates() {
        assert!(BackendStatus::Ready.is_ready());
        assert!(!BackendStatus::Degraded("slow ep".into()).is_ready());
        assert!(BackendStatus::Unavailable("no model".into()).is_unavailable());
        assert!(!BackendStatus::Ready.is_unavailable());
    }

    #[test]
    fn model_exists_rejects_directories_and_missing() {
        assert!(!model_exists(&PathBuf::from(
            "/definitely/not/a/model/file"
        )));
        assert!(!model_exists(&PathBuf::from("/")));
    }

    #[test]
    fn unavailable_backend_reports_unavailable_on_every_trait() {
        let backend = UnavailableBackend::new(
            "probe",
            "none",
            "no model configured",
            "transcription feature not compiled into this build",
        );
        assert!(TranscriptionBackend::status(&backend).is_unavailable());
        assert!(ImageEmbeddingBackend::status(&backend).is_unavailable());
        assert!(OcrBackend::status(&backend).is_unavailable());

        let transcript_err = backend
            .transcribe(&[0.0; 16], 16_000)
            .expect_err("must fail");
        assert!(matches!(
            transcript_err,
            crate::AiError::BackendUnavailable(_)
        ));
        assert!(backend.embed_image(&[0u8; 4]).is_err());
        assert!(backend.dimensions().is_err());
        assert!(backend.extract_text(&[0u8; 4]).is_err());
    }
}

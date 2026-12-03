//! Whisper transcription backend (`transcribe` feature).
//!
//! Runs the onnx-community/whisper-{tiny,base} ONNX exports through ort
//! (`load-dynamic`): the Rust pipeline produces the log-mel
//! spectrogram (`pipeline::audio`), the ONNX encoder maps it to hidden
//! states, and a greedy decoder loop emits tokens that the BPE
//! tokenizer renders as text.
//!
//! Model files are user-supplied — nothing here downloads. A missing
//! model, tokenizer, or ONNX Runtime library is
//! `BackendStatus::Unavailable(reason)` / `AiError::BackendUnavailable`;
//! a mid-inference failure is a typed `AiError::Inference`, never a
//! panic. ORT's dynamic loader panics when its shared library is
//! missing, so every entry into ORT is wrapped in `catch_unwind` after
//! the probe (`backend::ort_runtime_error`).

#![cfg(feature = "transcribe")]

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock};

use crate::backend::{
    model_exists, ort_runtime_error, BackendInfo, BackendStatus, Transcript, TranscriptionBackend,
};
use crate::error::AiError;

/// File names the model directory must contain (onnx-community export
/// layout, `tokenizer.json` included).
const ENCODER_FILE: &str = "encoder_model.onnx";
const DECODER_FILE: &str = "decoder_model.onnx";
const TOKENIZER_FILE: &str = "tokenizer.json";

/// Greedy decode stops here even if no end token appears (Whisper's
/// decoder context is 448; one clip is transcribed in one pass).
const MAX_DECODE_TOKENS: usize = 448;

/// Whisper backend over ONNX exports in `model_dir`.
pub struct WhisperBackend {
    info: BackendInfo,
    model_dir: PathBuf,
    /// Loaded sessions, created on first use so `status()` never pays
    /// for ORT and a load failure degrades instead of poisoning
    /// construction (the chat.rs lazy-probe pattern).
    sessions: OnceLock<Result<WhisperSessions, String>>,
}

struct WhisperSessions {
    encoder: Mutex<ort::session::Session>,
    decoder: Mutex<ort::session::Session>,
    tokenizer: tokenizers::Tokenizer,
}

/// ort 2.0.0-rc.10's `Session::run` takes `&mut self`; backends keep
/// their sessions behind a `Mutex` so one shared instance serves every
/// caller. Poisoned locks recover with `into_inner()` — a panic inside
/// `run` leaves the session itself valid, and cascading lock failures
/// into later calls would be a silent degradation.
fn lock_session(mutex: &Mutex<ort::session::Session>) -> MutexGuard<'_, ort::session::Session> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl WhisperBackend {
    /// Point at a user-supplied model directory. Existence is checked
    /// lazily in `status()`/`transcribe()` — construction never touches
    /// the filesystem (the chat.rs convention).
    pub fn new(model_dir: impl Into<PathBuf>) -> Self {
        Self {
            info: BackendInfo {
                name: "whisper-onnx",
                runtime: "ort (load-dynamic)",
                model: "whisper (onnx-community export)".into(),
            },
            model_dir: model_dir.into(),
            sessions: OnceLock::new(),
        }
    }

    /// The first missing model file, if any — independent of the ONNX
    /// Runtime library probe, so the two degradation reasons are
    /// reportable (and testable) separately.
    fn missing_model_file(&self) -> Option<String> {
        for file in [ENCODER_FILE, DECODER_FILE, TOKENIZER_FILE] {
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

    fn load(&self) -> &Result<WhisperSessions, String> {
        self.sessions.get_or_init(|| self.load_inner())
    }

    fn load_inner(&self) -> Result<WhisperSessions, String> {
        if let Some(reason) = self.reason_unavailable() {
            return Err(reason);
        }
        let dir = self.model_dir.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let new_session = |file: &str| -> Result<ort::session::Session, String> {
                ort::session::Session::builder()
                    .map_err(|e| e.to_string())?
                    .with_optimization_level(ort::session::builder::GraphOptimizationLevel::Level1)
                    .map_err(|e| e.to_string())?
                    .commit_from_file(dir.join(file))
                    .map_err(|e| e.to_string())
            };
            let encoder = new_session(ENCODER_FILE)?;
            let decoder = new_session(DECODER_FILE)?;
            let tokenizer = tokenizers::Tokenizer::from_file(dir.join(TOKENIZER_FILE))
                .map_err(|e| format!("tokenizer.json did not load: {e}"))?;
            Ok(WhisperSessions {
                encoder: Mutex::new(encoder),
                decoder: Mutex::new(decoder),
                tokenizer,
            })
        }));
        result.unwrap_or_else(|_| {
            Err(
                "ONNX Runtime panicked while loading the Whisper sessions (check the shared \
                 library version against the exported models)"
                    .to_owned(),
            )
        })
    }

    /// Prompt ids: SOT, language, task, no-timestamps — resolved from
    /// the tokenizer's special-token map.
    fn prompt_ids(tokenizer: &tokenizers::Tokenizer) -> Result<Vec<u32>, AiError> {
        const SPECIALS: [&str; 4] = [
            "<|startoftranscript|>",
            "<|en|>",
            "<|transcribe|>",
            "<|notimestamps|>",
        ];
        SPECIALS
            .iter()
            .map(|token| {
                tokenizer
                    .token_to_id(token)
                    .ok_or_else(|| AiError::Inference(format!("tokenizer lacks `{token}`")))
            })
            .collect()
    }
}

impl TranscriptionBackend for WhisperBackend {
    fn info(&self) -> BackendInfo {
        self.info.clone()
    }

    fn status(&self) -> BackendStatus {
        if let Some(reason) = self.reason_unavailable() {
            return BackendStatus::Unavailable(reason);
        }
        match self.load() {
            Ok(_) => BackendStatus::Ready,
            Err(reason) => BackendStatus::Degraded(reason.clone()),
        }
    }

    fn transcribe(&self, samples: &[f32], sample_rate: u32) -> Result<Transcript, AiError> {
        if let Some(reason) = self.reason_unavailable() {
            return Err(AiError::BackendUnavailable(reason));
        }
        if samples.is_empty() {
            return Err(AiError::InvalidInput("empty audio clip".into()));
        }

        let sessions = self
            .load()
            .as_ref()
            .map_err(|reason| AiError::Inference(reason.clone()))?;

        // Front end: log-mel spectrogram [1, 80, 3000] is the encoder
        // input exactly as exported.
        let mel = crate::pipeline::audio::log_mel_spectrogram(samples, sample_rate);
        let content: Vec<f32> = mel.into_iter().flatten().collect();
        let mel_shape = vec![
            1_i64,
            crate::pipeline::audio::N_MELS as i64,
            crate::pipeline::audio::N_FRAMES as i64,
        ];
        let mel_input = ort::value::Tensor::from_array((mel_shape, content))
            .map_err(|e| AiError::Inference(e.to_string()))?;

        // Encoder pass. The first output is the hidden states
        // [1, seq, hidden]; dims are read back from the returned shape.
        let encoder_output_name = {
            let encoder = lock_session(&sessions.encoder);
            encoder
                .outputs
                .first()
                .map(|output| output.name.clone())
                .ok_or_else(|| AiError::Inference("encoder has no outputs".into()))?
        };
        let (hidden_shape, hidden) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut encoder = lock_session(&sessions.encoder);
            let outputs = encoder
                .run(ort::inputs![mel_input])
                .map_err(|e| e.to_string())?;
            let value = outputs[encoder_output_name.as_str()]
                .try_extract_tensor::<f32>()
                .map_err(|e| e.to_string())?;
            // Copy out while the session guard is alive — ORT
            // outputs borrow the session.
            Ok((value.0.to_vec(), value.1.to_vec()))
        }))
        .unwrap_or_else(|_| Err("ONNX Runtime panicked during the encoder pass".into()))
        .map_err(AiError::Inference)?;
        if hidden_shape.len() != 3 || hidden_shape[0] != 1 {
            return Err(AiError::Inference(format!(
                "unexpected encoder output shape {hidden_shape:?}"
            )));
        }
        let hidden_shape = hidden_shape.to_vec();

        // Greedy decode, full sequence per step. The onnx-community
        // exports declare optional KV-cache inputs, so a plain
        // full-sequence call is accepted; exports that *require* past
        // inputs fail the step with a typed error naming the input
        // (documented limitation: KV threading lands with a verified
        // real-model run — the opt-in test is where that happens).
        let prompt_ids = Self::prompt_ids(&sessions.tokenizer)?;
        let mut tokens = prompt_ids.clone();
        let end_token = sessions
            .tokenizer
            .token_to_id("<|endoftext|>")
            .or_else(|| sessions.tokenizer.token_to_id("<|endoftranscript|>"));

        for _ in 0..MAX_DECODE_TOKENS {
            let logits = decode_step(
                &mut lock_session(&sessions.decoder),
                &tokens,
                &hidden,
                &hidden_shape,
            )?;
            let seq = tokens.len();
            let vocab = logits.len() / seq.max(1);
            let last_start = logits.len().checked_sub(vocab).ok_or_else(|| {
                AiError::Inference("decoder emitted fewer logits than tokens".into())
            })?;
            let (best, _) = logits[last_start..]
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
                .ok_or_else(|| AiError::Inference("decoder emitted no logits".into()))?;
            if Some(best as u32) == end_token {
                break;
            }
            tokens.push(best as u32);
        }

        let generated = &tokens[prompt_ids.len().min(tokens.len())..];
        let text = sessions
            .tokenizer
            .decode(generated, true)
            .map_err(|e| AiError::Inference(format!("decode failed: {e}")))?;
        Ok(Transcript { text })
    }
}

/// One decoder step: full-sequence logits (no KV threading — see the
/// call-site note in `transcribe`).
fn decode_step(
    decoder: &mut ort::session::Session,
    tokens: &[u32],
    hidden: &[f32],
    hidden_shape: &[i64],
) -> Result<Vec<f32>, AiError> {
    let ids: Vec<i64> = tokens.iter().map(|t| i64::from(*t)).collect();
    let seq_len = ids.len() as i64;
    let ids_tensor = ort::value::Tensor::from_array((vec![1_i64, seq_len], ids))
        .map_err(|e| AiError::Inference(e.to_string()))?;
    let hidden_tensor = ort::value::Tensor::from_array((hidden_shape.to_vec(), hidden.to_vec()))
        .map_err(|e| AiError::Inference(e.to_string()))?;

    let output_names: Vec<String> = decoder.outputs.iter().map(|o| o.name.clone()).collect();
    // Logits are the first output not named like a KV-cache entry;
    // data is copied out inside the closure — ORT outputs borrow the
    // session, which dies with the closure.
    let logits = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let outputs = decoder
            .run(ort::inputs![
                "input_ids" => ids_tensor,
                "encoder_hidden_states" => hidden_tensor,
            ])
            .map_err(|e| e.to_string())?;
        for name in &output_names {
            if name.starts_with("present") || name.starts_with("past") {
                continue;
            }
            let (_, data) = outputs[name.as_str()]
                .try_extract_tensor::<f32>()
                .map_err(|e| e.to_string())?;
            return Ok(data.to_vec());
        }
        Err("decoder produced no logits output".to_owned())
    }))
    .unwrap_or_else(|_| Err("ONNX Runtime panicked during a decoder step".into()))
    .map_err(AiError::Inference)?;

    Ok(logits)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fresh temp dir that does not exist — the degradation fixture.
    fn absent_model_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("soryn-whisper-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        dir
    }

    /// A missing model degrades to `Unavailable` with the reason in the
    /// status and a typed error from `transcribe` — the
    /// `missing_model_degrades_unavailable` house pattern. No download,
    /// no panic.
    #[test]
    fn missing_model_degrades_unavailable() {
        let backend = WhisperBackend::new(absent_model_dir("missing"));
        match backend.status() {
            BackendStatus::Unavailable(reason) => assert!(!reason.is_empty()),
            other => panic!("expected Unavailable, got {other:?}"),
        }
        // The model-file probe names the missing file and the supply
        // policy, independently of whether the ORT library resolves —
        // either dependency can be the first to degrade.
        let reason = backend
            .missing_model_file()
            .expect("the model files are absent");
        assert!(
            reason.contains(ENCODER_FILE),
            "reason names the missing file: {reason}"
        );
        assert!(
            reason.contains("never downloads"),
            "reason states the supply policy: {reason}"
        );
        let err = backend
            .transcribe(&[0.0; 160], 16_000)
            .expect_err("unavailable backend must fail typed");
        assert!(matches!(err, AiError::BackendUnavailable(_)));
    }

    /// A configured-but-incomplete directory names the first missing
    /// file — the probe is specific, not a blanket "not available".
    #[test]
    fn incomplete_directory_names_the_missing_file() {
        let dir = absent_model_dir("incomplete");
        std::fs::create_dir_all(&dir).expect("temp dir creates");
        std::fs::write(dir.join(TOKENIZER_FILE), "{}").expect("stub tokenizer writes");
        let backend = WhisperBackend::new(&dir);
        let reason = backend.missing_model_file().expect("the encoder is absent");
        assert!(
            reason.contains(ENCODER_FILE),
            "reason names the missing file: {reason}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Opt-in real-model round trip: feature `transcribe` plus
    /// `SORYN_TRANSCRIBE_MODEL_DIR` pointing at a user-supplied
    /// whisper ONNX directory (and `ORT_DYLIB_PATH` for the runtime).
    /// Skipped with a clear message otherwise — default CI downloads
    /// nothing.
    #[test]
    fn real_whisper_transcribes_a_sine_clip_when_opted_in() {
        let Some(dir) = std::env::var_os("SORYN_TRANSCRIBE_MODEL_DIR").map(PathBuf::from) else {
            eprintln!(
                "skipped: set SORYN_TRANSCRIBE_MODEL_DIR to a user-supplied whisper ONNX \
                 directory (with ORT_DYLIB_PATH for the runtime) to run the real-model \
                 round trip; default CI downloads nothing"
            );
            return;
        };
        let backend = WhisperBackend::new(dir);
        match backend.status() {
            BackendStatus::Ready => {}
            BackendStatus::Unavailable(reason) | BackendStatus::Degraded(reason) => {
                panic!("opt-in model directory is not usable: {reason}");
            }
        }
        // 0.5 s of a 440 Hz sine — the pipeline round trip is the point;
        // a tone is not speech, so the transcript may legitimately be
        // short or empty. A wrong wire format or tokenizer fails loudly.
        let clip: Vec<f32> = (0..8_000)
            .map(|n| (std::f32::consts::TAU * 440.0 * n as f32 / 16_000.0).sin())
            .collect();
        backend
            .transcribe(&clip, 16_000)
            .expect("real-model round trip completes");
    }
}

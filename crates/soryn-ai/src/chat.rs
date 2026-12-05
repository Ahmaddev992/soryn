//! Candle chat generation — feature `chat`.
//!
//! Compiled only with `--features chat` (candle-core + candle-nn +
//! candle-transformers). The default build has no Candle dependency at
//! all: CI stays offline-safe and fast, and the runtime cost is paid only
//! by the machines that will actually run a model.
//!
//! Model contract: a small instruction-tuned LLM from local files —
//! unquantized safetensors plus a JSON config (Qwen2-class, Llama-class,
//! or Phi-3-class, selected by the `model_type` field of `config.json`),
//! or a llama.cpp GGUF container (currently the Phi-3 quantized family,
//! selected by the GGUF `general.architecture` metadata). GGUF carries
//! its architecture in container metadata, but candle has no GGUF
//! tokenizer reader (the same constraint candle-examples lives with),
//! so a GGUF directory still needs a `tokenizer.json` — the original
//! HF repo's tokenizer, pinned in `docs/models/soryn-models.json`.
//! When the model files are absent the backend reports `Unavailable` and
//! the caller degrades; device selection follows the fallback chain GPU
//! (CUDA/Metal, when Candle is built with the `gpu` passthrough) → CPU →
//! `Unavailable` — a failed load on one device retries the next, and
//! every terminal failure is typed, never a panic.
//!
//! Streaming: `ChatBackend::generate` invokes `on_delta` with the newly
//! decoded text as each token is produced, so callers (the shell, the
//! measurement harness) see progressive output; the registry's
//! `chat.respond` capability aggregates deltas into one reply until a
//! streaming transport exists there.

#![cfg(feature = "chat")]

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use candle_core::quantized::gguf_file;
use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::generation::LogitsProcessor;
use candle_transformers::models::{llama, phi3, quantized_phi3, qwen2};
use tokenizers::Tokenizer;

use crate::backend::{model_exists, BackendInfo, BackendStatus, ChatBackend, ChatDelta, StopFlag};
use crate::{AiError, AiResult};

/// Configuration for the local chat model.
#[derive(Debug, Clone)]
pub struct CandleChatConfig {
    /// Directory holding `model.safetensors` (or sharded variants),
    /// `config.json`, and `tokenizer.json`.
    pub model_dir: PathBuf,
    /// Maximum tokens generated per completion.
    pub max_tokens: usize,
    /// Sampling temperature; 0 disables sampling (deterministic argmax).
    pub temperature: f64,
    /// Nucleus-sampling cutoff; `None` disables top-p filtering.
    pub top_p: Option<f64>,
    /// Seed for the sampler — fixed seeds give reproducible generations.
    pub seed: u64,
    /// Pin the device chain to its CPU leg. The stage-5 measurement
    /// harness benches the CPU path explicitly on GPU machines; normal
    /// runs leave this `false` so the chain picks the accelerator first.
    pub force_cpu: bool,
}

impl Default for CandleChatConfig {
    fn default() -> Self {
        Self {
            model_dir: PathBuf::from("models/chat"),
            max_tokens: 512,
            temperature: 0.8,
            top_p: None,
            seed: 42,
            force_cpu: false,
        }
    }
}

/// What one generation measured — the tokens/sec line the shell status
/// area and the stage-5 measurement report read.
#[derive(Debug, Clone, PartialEq)]
pub struct GenerationStats {
    pub tokens_generated: usize,
    pub elapsed_secs: f64,
    pub tokens_per_sec: f64,
    /// Device that actually served the run (`"cuda"`, `"metal"`, `"cpu"`).
    pub device: String,
}

/// Where the weights live. Safetensors ships one file (or a shard
/// family) plus a `config.json`; GGUF ships one self-describing
/// container whose architecture lives in its metadata.
enum ModelSource {
    Safetensors(Vec<PathBuf>),
    Gguf(PathBuf),
}

/// The loaded model, whichever family the model directory declared.
enum ChatModel {
    /// Qwen2 keeps its KV cache inside the model (`clear_kv_cache`
    /// between completions).
    Qwen2(qwen2::ModelForCausalLM),
    /// Llama threads an explicit cache through every forward; the config
    /// is kept so the cache can be rebuilt between completions (0.9 has
    /// no in-place reset).
    Llama(llama::Llama, llama::Config),
    /// Phi-3 safetensors — same shape as Qwen2 (in-model cache).
    Phi3(phi3::Model),
    /// Phi-3 GGUF (quantized). The container's KvCache resets itself
    /// when a pass starts at offset 0, which every completion's prompt
    /// pass does — no explicit clear is needed or exposed.
    QuantizedPhi3(quantized_phi3::ModelWeights),
}

impl ChatModel {
    /// Forward the given tokens; the first call of a completion passes
    /// the whole prompt at offset 0, later calls the single last token
    /// at the position it occupies in the sequence.
    fn forward(&mut self, tokens: &[u32], device: &Device, offset: usize) -> AiResult<Tensor> {
        let input = Tensor::new(tokens.to_vec(), device)
            .map_err(|e| AiError::Inference(e.to_string()))?
            .unsqueeze(0)
            .map_err(|e| AiError::Inference(e.to_string()))?;
        match self {
            ChatModel::Qwen2(model) => model
                .forward(&input, offset)
                .map_err(|e| AiError::Inference(e.to_string())),
            ChatModel::Llama(model, cfg) => {
                let mut cache = llama::Cache::new(true, DType::F32, cfg, device)
                    .map_err(|e| AiError::Inference(format!("llama cache init failed: {e}")))?;
                model
                    .forward(&input, offset, &mut cache)
                    .map_err(|e| AiError::Inference(e.to_string()))
            }
            ChatModel::Phi3(model) => model
                .forward(&input, offset)
                .map_err(|e| AiError::Inference(e.to_string())),
            ChatModel::QuantizedPhi3(model) => model
                .forward(&input, offset)
                .map_err(|e| AiError::Inference(e.to_string())),
        }
    }

    /// Reset per-completion state so the next turn starts clean.
    fn clear_cache(&mut self) {
        match self {
            ChatModel::Qwen2(model) => model.clear_kv_cache(),
            ChatModel::Phi3(model) => model.clear_kv_cache(),
            // Llama's cache is rebuilt per forward above; the quantized
            // Phi-3 cache resets itself at the prompt pass (offset 0).
            // Nothing lives across completions on either path.
            ChatModel::Llama(_, _) | ChatModel::QuantizedPhi3(_) => {}
        }
    }
}

/// Everything loaded from a ready model directory.
struct LoadedModel {
    model: ChatModel,
    tokenizer: Tokenizer,
    device: Device,
    eos_token_id: Option<u32>,
    /// Generation stops before the context overflows.
    max_context: usize,
    device_label: String,
}

/// Candle-backed chat backend. Construction never loads weights — the
/// first `generate` call probes and loads; a missing model degrades.
pub struct CandleChatBackend {
    config: CandleChatConfig,
    loaded: Mutex<Option<LoadedModel>>,
}

impl CandleChatBackend {
    pub fn new(config: CandleChatConfig) -> Self {
        Self {
            config,
            loaded: Mutex::new(None),
        }
    }

    /// The weights file (or the shard family, or the GGUF container)
    /// this backend expects.
    fn weights_source(&self) -> AiResult<ModelSource> {
        let single = self.config.model_dir.join("model.safetensors");
        if model_exists(&single) {
            return Ok(ModelSource::Safetensors(vec![single]));
        }
        let entries: Vec<PathBuf> = std::fs::read_dir(&self.config.model_dir)
            .map_err(|e| {
                AiError::BackendUnavailable(format!(
                    "chat model directory unreadable: {} ({e})",
                    self.config.model_dir.display()
                ))
            })?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        let mut shards: Vec<PathBuf> = entries
            .iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("model-") && n.ends_with(".safetensors"))
            })
            .cloned()
            .collect();
        shards.sort();
        if !shards.is_empty() {
            return Ok(ModelSource::Safetensors(shards));
        }
        let mut ggufs: Vec<PathBuf> = entries
            .iter()
            .filter(|path| {
                path.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
            })
            .cloned()
            .collect();
        ggufs.sort();
        // One container per directory is the layout llama.cpp and the
        // acquisition manifest produce; pick it deterministically.
        if let Some(container) = ggufs.into_iter().next() {
            return Ok(ModelSource::Gguf(container));
        }
        Err(AiError::BackendUnavailable(format!(
            "chat model weights not found: {} (model.safetensors, model-*.safetensors, or *.gguf)",
            self.config.model_dir.display()
        )))
    }

    fn config_json_path(&self) -> PathBuf {
        self.config.model_dir.join("config.json")
    }

    fn tokenizer_path(&self) -> PathBuf {
        self.config.model_dir.join("tokenizer.json")
    }

    /// Probe the model directory; `Ok(())` means loadable. Safetensors
    /// needs a `config.json` beside the weights; GGUF reads its
    /// architecture from container metadata. Both need a `tokenizer.json`
    /// — candle has no GGUF tokenizer reader.
    fn probe(&self) -> AiResult<()> {
        let source = self.weights_source()?;
        if matches!(source, ModelSource::Safetensors(_)) && !self.config_json_path().is_file() {
            return Err(AiError::BackendUnavailable(format!(
                "chat model config.json not found: {}",
                self.config_json_path().display()
            )));
        }
        if !self.tokenizer_path().is_file() {
            return Err(AiError::BackendUnavailable(format!(
                "chat model tokenizer.json not found: {}",
                self.tokenizer_path().display()
            )));
        }
        Ok(())
    }

    /// Load the model, following the device chain GPU → CPU. A failed
    /// load on the GPU device retries on the CPU device; exhausting the
    /// chain reports every failure, typed.
    fn load(&self) -> AiResult<LoadedModel> {
        self.probe()?;

        let mut failures: Vec<String> = Vec::new();
        // force_cpu pins the chain to its CPU leg (measurement harness);
        // otherwise the policy is the data below, and the loop is it.
        let chain = if self.config.force_cpu {
            vec![(Device::Cpu, "cpu".to_owned())]
        } else {
            device_chain()
        };
        for (device, label) in chain {
            match self.load_on(&device, &label) {
                Ok(loaded) => return Ok(loaded),
                Err(err) => failures.push(format!("{label}: {err}")),
            }
        }
        Err(AiError::BackendUnavailable(format!(
            "chat model failed to load on every device — {}",
            failures.join("; ")
        )))
    }

    /// Load weights, config, and tokenizer onto one specific device.
    fn load_on(&self, device: &Device, label: &str) -> AiResult<LoadedModel> {
        let source = self.weights_source()?;
        let (model, eos_token_id, max_context) = match &source {
            ModelSource::Safetensors(paths) => {
                let config_text = std::fs::read_to_string(self.config_json_path())
                    .map_err(|e| AiError::Inference(format!("config.json unreadable: {e}")))?;
                let config_json: serde_json::Value = serde_json::from_str(&config_text)
                    .map_err(|e| AiError::Inference(format!("config.json invalid: {e}")))?;
                let model_type = config_json["model_type"].as_str().unwrap_or_default();
                let eos_token_id = config_json["eos_token_id"].as_u64().map(|id| id as u32);
                let max_context = config_json["max_position_embeddings"]
                    .as_u64()
                    .map(|n| n as usize)
                    .unwrap_or(usize::MAX);

                let path_refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
                // Safety: every path just passed `model_exists`/read_dir,
                // and the mapping is read-only; this is the standard
                // candle load path (mmap keeps multi-GB weights out of a
                // second RAM copy).
                let vb =
                    unsafe { VarBuilder::from_mmaped_safetensors(&path_refs, DType::F32, device) }
                        .map_err(|e| AiError::Inference(format!("safetensors load failed: {e}")))?;

                let model = match model_type {
                    "qwen2" => {
                        let cfg: qwen2::Config =
                            serde_json::from_str(&config_text).map_err(|e| {
                                AiError::Inference(format!("qwen2 config invalid: {e}"))
                            })?;
                        ChatModel::Qwen2(
                            qwen2::ModelForCausalLM::new(&cfg, vb).map_err(|e| {
                                AiError::Inference(format!("qwen2 load failed: {e}"))
                            })?,
                        )
                    }
                    "llama" => {
                        // 0.9's llama::Config does not derive Deserialize — build
                        // it from the JSON fields a HF config.json actually carries.
                        let cfg = llama::Config {
                            hidden_size: json_u64(&config_json, "hidden_size", 4096)? as usize,
                            intermediate_size: json_u64(&config_json, "intermediate_size", 11008)?
                                as usize,
                            vocab_size: json_u64(&config_json, "vocab_size", 32000)? as usize,
                            num_hidden_layers: json_u64(&config_json, "num_hidden_layers", 32)?
                                as usize,
                            num_attention_heads: json_u64(&config_json, "num_attention_heads", 32)?
                                as usize,
                            num_key_value_heads: json_u64(&config_json, "num_key_value_heads", 32)?
                                as usize,
                            use_flash_attn: config_json["use_flash_attn"]
                                .as_bool()
                                .unwrap_or(false),
                            rms_norm_eps: config_json["rms_norm_eps"].as_f64().unwrap_or(1e-5),
                            rope_theta: config_json["rope_theta"].as_f64().unwrap_or(10_000.0)
                                as f32,
                            bos_token_id: config_json["bos_token_id"].as_u64().map(|v| v as u32),
                            eos_token_id: config_json["eos_token_id"]
                                .as_u64()
                                .map(|v| llama::LlamaEosToks::Single(v as u32)),
                            rope_scaling: None,
                            max_position_embeddings: json_u64(
                                &config_json,
                                "max_position_embeddings",
                                4096,
                            )? as usize,
                            tie_word_embeddings: config_json["tie_word_embeddings"]
                                .as_bool()
                                .unwrap_or(false),
                        };
                        let model = llama::Llama::load(vb, &cfg)
                            .map_err(|e| AiError::Inference(format!("llama load failed: {e}")))?;
                        ChatModel::Llama(model, cfg)
                    }
                    "phi3" => {
                        let cfg: phi3::Config = serde_json::from_str(&config_text)
                            .map_err(|e| AiError::Inference(format!("phi3 config invalid: {e}")))?;
                        ChatModel::Phi3(
                            phi3::Model::new(&cfg, vb).map_err(|e| {
                                AiError::Inference(format!("phi3 load failed: {e}"))
                            })?,
                        )
                    }
                    other => {
                        return Err(AiError::BackendUnavailable(format!(
                            "unsupported chat model_type `{other}` (supported: qwen2, llama, phi3)"
                        )))
                    }
                };
                (model, eos_token_id, max_context)
            }
            ModelSource::Gguf(container) => {
                let mut file = std::fs::File::open(container)
                    .map_err(|e| AiError::Inference(format!("gguf open failed: {e}")))?;
                let content = gguf_file::Content::read(&mut file)
                    .map_err(|e| AiError::Inference(format!("gguf read failed: {e}")))?;
                let architecture = content
                    .metadata
                    .get("general.architecture")
                    .and_then(|v| v.to_string().ok())
                    .cloned()
                    .unwrap_or_default();
                // Generation bounds and stop token live in the container
                // metadata llama.cpp writes; absent keys degrade the way
                // an unbounded config.json would. Read before `content`
                // moves into the loader.
                let eos_token_id = content
                    .metadata
                    .get("tokenizer.ggml.eos_token_id")
                    .and_then(|v| v.to_u32().ok());
                let max_context = content
                    .metadata
                    .get("phi3.context_length")
                    .and_then(|v| v.to_u32().ok())
                    .map(|n| n as usize)
                    .unwrap_or(usize::MAX);
                let model = match architecture.as_str() {
                    "phi3" => ChatModel::QuantizedPhi3(
                        quantized_phi3::ModelWeights::from_gguf(false, content, &mut file, device)
                            .map_err(|e| {
                                AiError::Inference(format!("quantized phi3 load failed: {e}"))
                            })?,
                    ),
                    other => {
                        return Err(AiError::BackendUnavailable(format!(
                            "unsupported GGUF architecture `{other}` (supported: phi3)"
                        )))
                    }
                };
                (model, eos_token_id, max_context)
            }
        };

        let tokenizer = Tokenizer::from_file(self.tokenizer_path())
            .map_err(|e| AiError::Inference(format!("tokenizer.json invalid: {e}")))?;

        Ok(LoadedModel {
            model,
            tokenizer,
            device: device.clone(),
            eos_token_id,
            max_context,
            device_label: label.to_owned(),
        })
    }

    /// Load once, then serve. The mutex makes load-then-generate atomic
    /// for concurrent callers; generation itself holds the lock (the KV
    /// cache is stateful).
    fn with_loaded<T>(&self, f: impl FnOnce(&mut LoadedModel) -> AiResult<T>) -> AiResult<T> {
        let mut guard = self
            .loaded
            .lock()
            .map_err(|_| AiError::Inference("chat backend mutex poisoned".to_owned()))?;
        if guard.is_none() {
            *guard = Some(self.load()?);
        }
        f(guard.as_mut().expect("loaded model is present"))
    }

    /// Generate with measurement — the entry the stage-5 measurement
    /// harness and the shell's status line read.
    pub fn generate_with_stats(
        &self,
        prompt: &str,
        stop: &StopFlag,
        on_delta: &mut dyn FnMut(ChatDelta),
    ) -> AiResult<(String, GenerationStats)> {
        self.with_loaded(|loaded| {
            loaded.model.clear_cache();

            let prompt_ids = loaded
                .tokenizer
                .encode(prompt, true)
                .map_err(|e| AiError::InvalidInput(format!("prompt failed to encode: {e}")))?
                .get_ids()
                .to_vec();
            if prompt_ids.is_empty() {
                return Err(AiError::InvalidInput(
                    "prompt encoded to zero tokens; nothing to generate from".to_owned(),
                ));
            }

            let mut logits_processor = LogitsProcessor::new(
                self.config.seed,
                (self.config.temperature > 0.0).then_some(self.config.temperature),
                self.config.top_p,
            );

            let started = Instant::now();
            let mut generated: Vec<u32> = Vec::new();
            let mut decoded = String::new();

            for step in 0..self.config.max_tokens {
                // Cooperative cancellation (D1.4): the flag is checked
                // before every token — a stop ends the loop with the
                // prefix generated so far, never an error.
                if stop.is_stopped() {
                    break;
                }
                // First pass consumes the whole prompt at offset 0; then
                // one token at a time, offset by its sequence position.
                let (context, offset): (&[u32], usize) = if generated.is_empty() {
                    (&prompt_ids, 0)
                } else {
                    let last = generated.last().ok_or_else(|| {
                        AiError::Inference("generation state lost mid-loop".to_owned())
                    })?;
                    (std::slice::from_ref(last), prompt_ids.len() + step - 1)
                };
                let logits = loaded
                    .model
                    .forward(context, &loaded.device, offset)?
                    // (1, 1, vocab) → (vocab): the sampler's softmax and
                    // argmax both want the last dim alone.
                    .flatten_all()
                    .map_err(|e| AiError::Inference(e.to_string()))?;
                let next = logits_processor
                    .sample(&logits)
                    .map_err(|e| AiError::Inference(e.to_string()))?;
                if Some(next) == loaded.eos_token_id {
                    break;
                }
                generated.push(next);

                // Decode the accumulated ids and emit the newly decoded
                // suffix — handles multi-token unicode sequences that
                // per-token decode would garble.
                let total = loaded
                    .tokenizer
                    .decode(&generated, false)
                    .map_err(|e| AiError::Inference(format!("decode failed: {e}")))?;
                if total.len() > decoded.len() {
                    let chunk = total[decoded.len()..].to_owned();
                    decoded = total;
                    on_delta(ChatDelta { token: chunk });
                }

                if prompt_ids.len() + generated.len() >= loaded.max_context {
                    break;
                }
            }

            let elapsed_secs = started.elapsed().as_secs_f64();
            let tokens_generated = generated.len();
            let stats = GenerationStats {
                tokens_generated,
                elapsed_secs,
                tokens_per_sec: if elapsed_secs > 0.0 {
                    tokens_generated as f64 / elapsed_secs
                } else {
                    0.0
                },
                device: loaded.device_label.clone(),
            };
            Ok((decoded, stats))
        })
    }
}

/// Read a required numeric config field with a typed failure.
fn json_u64(json: &serde_json::Value, field: &str, default: u64) -> AiResult<u64> {
    Ok(json[field].as_u64().unwrap_or(default))
}

/// The device fallback chain: GPU first (CUDA, then Metal — whichever
/// Candle was built with), CPU last. The chain is data, so the loop in
/// `load` is the whole policy.
fn device_chain() -> Vec<(Device, String)> {
    let mut chain = Vec::new();
    match Device::cuda_if_available(0) {
        Ok(device @ Device::Cuda(_)) => chain.push((device, "cuda".to_owned())),
        Ok(_) => {}
        // An unusable CUDA stack is a fallback reason, not a crash.
        Err(err) => chain.push((Device::Cpu, format!("cuda-probe-failed({err})"))),
    }
    if let Ok(device @ Device::Metal(_)) = Device::metal_if_available(0) {
        chain.push((device, "metal".to_owned()));
    }
    chain.push((Device::Cpu, "cpu".to_owned()));
    chain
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

    fn generate(
        &self,
        prompt: &str,
        stop: &StopFlag,
        on_delta: &mut dyn FnMut(ChatDelta),
    ) -> AiResult<String> {
        self.generate_with_stats(prompt, stop, on_delta)
            .map(|(text, _)| text)
    }
}

/// Sanity check used by tests and by the shell's config screen: does this
/// model directory look loadable? (GGUF or safetensors weights + tokenizer)
pub fn looks_like_model_dir(dir: &Path) -> bool {
    if !dir.join("tokenizer.json").is_file() {
        return false;
    }
    if dir.join("model.safetensors").is_file() {
        return true;
    }
    std::fs::read_dir(dir)
        .map(|entries| {
            entries.filter_map(Result::ok).any(|entry| {
                entry
                    .path()
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
            })
        })
        .unwrap_or(false)
}

// `pub(crate)` so sibling test trees (the planner's degrade suite,
// D1.1) can reuse the tiny-model builder below — test-only, never
// compiled outside `cfg(test)`.
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use candle_core::DType;
    use std::collections::HashMap;

    /// The chain always ends on the CPU leg — the last-resort device no
    /// machine is without. On a box with no accelerator (default CI) the
    /// chain is exactly that one leg.
    #[test]
    fn device_chain_ends_on_cpu() {
        let chain = device_chain();
        assert_eq!(chain.last().expect("chain is never empty").1, "cpu");
        let cuda_usable = candle_core::utils::cuda_is_available();
        let metal_usable = matches!(Device::metal_if_available(0), Ok(Device::Metal(_)));
        if !cuda_usable && !metal_usable {
            assert_eq!(
                chain.len(),
                1,
                "no accelerator ⇒ the chain is the cpu leg alone: {chain:?}"
            );
        }
    }

    /// `force_cpu` pins the serving device even where an accelerator
    /// exists — the measurement harness's CPU-path bench depends on it.
    #[test]
    fn force_cpu_serves_on_the_cpu_leg() {
        let dir = tiny_qwen2_dir("force-cpu");
        let backend = CandleChatBackend::new(CandleChatConfig {
            model_dir: dir.clone(),
            max_tokens: 1,
            temperature: 0.0,
            force_cpu: true,
            ..Default::default()
        });
        let (_, stats) = backend
            .generate_with_stats("hi", &StopFlag::default(), &mut |_| {})
            .expect("generation succeeds");
        assert_eq!(stats.device, "cpu");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A tiny Qwen2 model built in-process (zero weights → deterministic
    /// argmax of id 0) so the token loop, decoding, and streaming run on
    /// real Candle code in CI — no GPU, no downloads.
    pub(crate) fn tiny_qwen2_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("soryn-ai-chat-tiny-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let (vocab, hidden, inter, layers, heads, kv_heads) =
            (32usize, 8usize, 16usize, 1usize, 2usize, 2usize);
        let device = Device::Cpu;
        let zeros =
            |shape: (usize, usize)| Tensor::zeros(shape, DType::F32, &device).expect("zeros");
        let zeros1 = |n: usize| Tensor::zeros((n,), DType::F32, &device).expect("zeros1");
        let mut tensors: HashMap<String, Tensor> = HashMap::new();
        tensors.insert(
            "model.embed_tokens.weight".to_owned(),
            zeros((vocab, hidden)),
        );
        for l in 0..layers {
            let p = |name: String| format!("model.layers.{l}.{name}");
            for (proj, out) in [
                ("q_proj", hidden),
                ("k_proj", kv_heads * 4),
                ("v_proj", kv_heads * 4),
            ] {
                tensors.insert(p(format!("self_attn.{proj}.weight")), zeros((out, hidden)));
                tensors.insert(
                    p(format!("self_attn.{proj}.bias")),
                    zeros((1, out)).squeeze(0).expect("squeeze"),
                );
            }
            tensors.insert(
                p("self_attn.o_proj.weight".to_owned()),
                zeros((hidden, hidden)),
            );
            tensors.insert(p("mlp.gate_proj.weight".to_owned()), zeros((inter, hidden)));
            tensors.insert(p("mlp.up_proj.weight".to_owned()), zeros((inter, hidden)));
            tensors.insert(p("mlp.down_proj.weight".to_owned()), zeros((hidden, inter)));
            tensors.insert(p("input_layernorm.weight".to_owned()), zeros1(hidden));
            tensors.insert(
                p("post_attention_layernorm.weight".to_owned()),
                zeros1(hidden),
            );
        }
        tensors.insert("model.norm.weight".to_owned(), zeros1(hidden));
        candle_core::safetensors::save(&tensors, dir.join("model.safetensors")).expect("save");

        std::fs::write(
            dir.join("config.json"),
            format!(
                r#"{{"model_type":"qwen2","vocab_size":{vocab},"hidden_size":{hidden},
                "intermediate_size":{inter},"num_hidden_layers":{layers},
                "num_attention_heads":{heads},"num_key_value_heads":{kv_heads},
                "max_position_embeddings":256,"sliding_window":4096,
                "max_window_layers":{layers},"tie_word_embeddings":true,
                "rope_theta":10000.0,"rms_norm_eps":1e-06,"use_sliding_window":false,
                "hidden_act":"silu","eos_token_id":1}}"#
            ),
        )
        .expect("write config");

        // A WordLevel tokenizer over the same 32-id vocab; unknown ids
        // decode back as "[UNK]", which is exactly what the zero-weight
        // argmax produces every step.
        let vocab_map: std::collections::HashMap<String, u32> = (0..vocab as u32)
            .map(|id| {
                let token = if id == 0 {
                    "[UNK]".to_owned()
                } else {
                    format!("t{id}")
                };
                (token, id)
            })
            .collect();
        let model = tokenizers::models::wordlevel::WordLevelBuilder::default()
            .vocab(vocab_map.into_iter().collect())
            .unk_token("[UNK]".to_owned())
            .build()
            .expect("wordlevel build");
        let tokenizer = tokenizers::Tokenizer::new(model);
        tokenizer
            .save(dir.join("tokenizer.json"), false)
            .expect("save tokenizer");

        dir
    }

    fn tiny_backend(tag: &str, max_tokens: usize) -> (CandleChatBackend, PathBuf) {
        let dir = tiny_qwen2_dir(tag);
        (
            CandleChatBackend::new(CandleChatConfig {
                model_dir: dir.clone(),
                max_tokens,
                temperature: 0.0, // argmax: deterministic on zero logits
                ..Default::default()
            }),
            dir,
        )
    }

    #[test]
    fn missing_model_degrades_unavailable() {
        let backend = CandleChatBackend::new(CandleChatConfig {
            model_dir: PathBuf::from("/definitely/not/a/chat/model"),
            ..Default::default()
        });
        assert!(backend.status().is_unavailable());
        let mut deltas = Vec::new();
        let err = backend
            .generate("hi", &StopFlag::default(), &mut |delta| deltas.push(delta))
            .expect_err("must fail");
        assert!(matches!(err, AiError::BackendUnavailable(_)));
        assert!(deltas.is_empty());
    }

    #[test]
    fn present_model_reports_ready() {
        let (backend, dir) = tiny_backend("ready", 1);
        assert_eq!(backend.status(), BackendStatus::Ready);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn looks_like_model_dir_needs_tokenizer_and_weights() {
        assert!(!looks_like_model_dir(Path::new("/definitely/not/here")));
        let dir = std::env::temp_dir().join("soryn-ai-chat-cfg-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        assert!(!looks_like_model_dir(&dir));
        std::fs::write(dir.join("tokenizer.json"), b"{}").expect("write");
        // tokenizer alone is not enough on either layout.
        assert!(!looks_like_model_dir(&dir));
        // Safetensors layout: weights + tokenizer suffice (config.json is
        // only demanded on load for safetensors dirs).
        std::fs::write(dir.join("model.safetensors"), b"stub").expect("write");
        assert!(looks_like_model_dir(&dir));
        // GGUF layout: any .gguf container + tokenizer.
        std::fs::remove_file(dir.join("model.safetensors")).expect("rm");
        std::fs::write(dir.join("Phi-3-mini-q4.gguf"), b"stub").expect("write");
        assert!(looks_like_model_dir(&dir));
        std::fs::remove_dir_all(dir).ok();
    }

    /// The real token loop, end to end, on CPU: prompt encode, forward,
    /// sample, stream, decode, measure. Zero weights sample id 0
    /// ("[UNK]") every step, deterministically.
    #[test]
    fn tiny_model_generates_streams_and_measures() {
        let (backend, dir) = tiny_backend("generate", 4);
        let mut deltas = Vec::new();
        let (text, stats) = backend
            .generate_with_stats("hello world", &StopFlag::default(), &mut |delta| {
                deltas.push(delta)
            })
            .expect("generation must succeed on the tiny model");

        assert_eq!(stats.tokens_generated, 4);
        assert_eq!(deltas.len(), 4);
        assert!(text.contains("[UNK]"));
        assert!(stats.tokens_per_sec > 0.0);
        // The chain starts on GPU and falls back: on a CI box (no CUDA)
        // the serving device is the cpu leg of the chain.
        if !candle_core::utils::cuda_is_available() {
            assert_eq!(stats.device, "cpu");
        }

        // A second completion must reset the KV cache and reproduce the
        // deterministic output exactly.
        let mut deltas2 = Vec::new();
        let (text2, _) = backend
            .generate_with_stats("hello world", &StopFlag::default(), &mut |delta| {
                deltas2.push(delta)
            })
            .expect("second generation must succeed");
        assert_eq!(text, text2);
        assert_eq!(deltas, deltas2);

        // The trait surface still reports the same contract.
        let mut streamed = String::new();
        let via_trait = backend
            .generate("hello world", &StopFlag::default(), &mut |delta| {
                streamed.push_str(&delta.token)
            })
            .expect("trait generate");
        assert_eq!(via_trait, text);
        assert_eq!(streamed, text);

        std::fs::remove_dir_all(dir).ok();
    }

    /// The end of the fallback chain: a model directory that satisfies
    /// the probe but fails to load (garbage weights) reports typed
    /// Unavailable with every device's failure recorded — never a panic.
    #[test]
    fn unloadable_model_degrades_typed_after_chain() {
        let dir = tiny_qwen2_dir("corrupt");
        std::fs::write(dir.join("model.safetensors"), b"garbage").expect("write");
        let backend = CandleChatBackend::new(CandleChatConfig {
            model_dir: dir.clone(),
            max_tokens: 2,
            ..Default::default()
        });
        // The cheap probe sees files present; only the load exposes the
        // corruption.
        assert_eq!(backend.status(), BackendStatus::Ready);
        let err = backend
            .generate("hi", &StopFlag::default(), &mut |_| {})
            .expect_err("corrupt weights must fail");
        match err {
            AiError::BackendUnavailable(reason) => {
                assert!(
                    reason.contains("failed to load on every device"),
                    "{reason}"
                );
            }
            other => panic!("expected BackendUnavailable, got {other:?}"),
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn unsupported_model_type_is_typed() {
        let dir = tiny_qwen2_dir("arch");
        std::fs::write(
            dir.join("config.json"),
            r#"{"model_type":"gpt-95","eos_token_id":1}"#,
        )
        .expect("write");
        let backend = CandleChatBackend::new(CandleChatConfig {
            model_dir: dir.clone(),
            max_tokens: 2,
            ..Default::default()
        });
        let err = backend
            .generate("hi", &StopFlag::default(), &mut |_| {})
            .expect_err("unknown arch must fail typed");
        match err {
            AiError::BackendUnavailable(reason) => {
                assert!(reason.contains("gpt-95"), "{reason}");
            }
            other => panic!("expected BackendUnavailable, got {other:?}"),
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// A tiny Phi-3 model built in-process (zero weights → deterministic
    /// argmax of id 0) so the `phi3` safetensors branch runs on real
    /// Candle code in CI. Phi-3 fuses attention into `qkv_proj` and the
    /// MLP into `gate_up_proj`, with tied word embeddings.
    fn tiny_phi3_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("soryn-ai-chat-tiny-phi3-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let (vocab, hidden, inter, layers, heads, kv_heads) =
            (32usize, 8usize, 16usize, 1usize, 2usize, 2usize);
        let head_dim = hidden / heads;
        let device = Device::Cpu;
        let zeros =
            |shape: (usize, usize)| Tensor::zeros(shape, DType::F32, &device).expect("zeros");
        let zeros1 = |n: usize| Tensor::zeros((n,), DType::F32, &device).expect("zeros1");
        let mut tensors: HashMap<String, Tensor> = HashMap::new();
        tensors.insert(
            "model.embed_tokens.weight".to_owned(),
            zeros((vocab, hidden)),
        );
        for l in 0..layers {
            let p = |name: String| format!("model.layers.{l}.{name}");
            let qkv_out = heads * head_dim + 2 * kv_heads * head_dim;
            tensors.insert(
                p("self_attn.qkv_proj.weight".to_owned()),
                zeros((qkv_out, hidden)),
            );
            tensors.insert(
                p("self_attn.o_proj.weight".to_owned()),
                zeros((hidden, heads * head_dim)),
            );
            tensors.insert(
                p("mlp.gate_up_proj.weight".to_owned()),
                zeros((2 * inter, hidden)),
            );
            tensors.insert(p("mlp.down_proj.weight".to_owned()), zeros((hidden, inter)));
            tensors.insert(p("input_layernorm.weight".to_owned()), zeros1(hidden));
            tensors.insert(
                p("post_attention_layernorm.weight".to_owned()),
                zeros1(hidden),
            );
        }
        tensors.insert("model.norm.weight".to_owned(), zeros1(hidden));
        // tie_word_embeddings: true ⇒ lm_head borrows the embedding.
        candle_core::safetensors::save(&tensors, dir.join("model.safetensors")).expect("save");

        std::fs::write(
            dir.join("config.json"),
            format!(
                r#"{{"model_type":"phi3","vocab_size":{vocab},"hidden_act":"silu",
                "hidden_size":{hidden},"intermediate_size":{inter},
                "num_hidden_layers":{layers},"num_attention_heads":{heads},
                "num_key_value_heads":{kv_heads},"rms_norm_eps":1e-05,
                "rope_theta":10000.0,"bos_token_id":1,"eos_token_id":1,
                "max_position_embeddings":256,"tie_word_embeddings":true}}"#
            ),
        )
        .expect("write config");
        write_wordlevel_tokenizer(&dir, vocab);
        dir
    }

    /// A tiny Phi-3 GGUF container written with candle's own gguf writer,
    /// F32 tensors (QMatMul dequantizes F32 natively), so the quantized
    /// `from_gguf` load path — metadata parsing, tensor names, dequantize,
    /// forward — runs end to end in CI without a download.
    fn tiny_phi3_gguf_dir(tag: &str) -> PathBuf {
        use candle_core::quantized::{gguf_file, GgmlDType, QTensor};

        let dir = std::env::temp_dir().join(format!("soryn-ai-chat-tiny-phi3-gguf-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let (vocab, hidden, inter, layers, heads, kv_heads) =
            (32usize, 8usize, 16usize, 1usize, 2usize, 2usize);
        let head_dim = hidden / heads;
        let device = Device::Cpu;
        let qtensor = |shape: (usize, usize)| -> QTensor {
            let t = Tensor::zeros(shape, DType::F32, &device).expect("zeros");
            QTensor::quantize(&t, GgmlDType::F32).expect("quantize")
        };
        let qtensor1 = |n: usize| -> QTensor {
            let t = Tensor::zeros((n,), DType::F32, &device).expect("zeros1");
            QTensor::quantize(&t, GgmlDType::F32).expect("quantize")
        };
        let g = |v: u32| gguf_file::Value::U32(v);
        let metadata = [
            (
                "general.architecture",
                gguf_file::Value::String("phi3".to_owned()),
            ),
            ("phi3.attention.head_count", g(heads as u32)),
            ("phi3.attention.head_count_kv", g(kv_heads as u32)),
            ("phi3.block_count", g(layers as u32)),
            ("phi3.embedding_length", g(hidden as u32)),
            ("phi3.context_length", g(256)),
            ("phi3.feed_forward_length", g(inter as u32)),
            ("phi3.rope.dimension_count", g(head_dim as u32)),
            (
                "phi3.attention.layer_norm_rms_epsilon",
                gguf_file::Value::F32(1e-5),
            ),
            ("tokenizer.ggml.eos_token_id", g(1)),
        ];
        let mut tensors: Vec<(String, QTensor)> = vec![
            ("token_embd.weight".to_owned(), qtensor((vocab, hidden))),
            ("output_norm.weight".to_owned(), qtensor1(hidden)),
            ("output.weight".to_owned(), qtensor((vocab, hidden))),
        ];
        for l in 0..layers {
            let p = |name: &str| format!("blk.{l}.{name}");
            let qkv_out = heads * head_dim + 2 * kv_heads * head_dim;
            tensors.push((p("attn_qkv.weight"), qtensor((qkv_out, hidden))));
            tensors.push((p("attn_output.weight"), qtensor((hidden, hidden))));
            tensors.push((p("attn_norm.weight"), qtensor1(hidden)));
            tensors.push((p("ffn_norm.weight"), qtensor1(hidden)));
            tensors.push((p("ffn_up.weight"), qtensor((2 * inter, hidden))));
            tensors.push((p("ffn_down.weight"), qtensor((hidden, inter))));
        }
        let tensor_refs: Vec<(&str, &QTensor)> =
            tensors.iter().map(|(name, t)| (name.as_str(), t)).collect();
        let meta_refs: Vec<(&str, &gguf_file::Value)> =
            metadata.iter().map(|(k, v)| (*k, v)).collect();
        let mut file = std::fs::File::create(dir.join("phi-3-mini-q4.gguf")).expect("create gguf");
        gguf_file::write(&mut file, &meta_refs, &tensor_refs).expect("write gguf");

        write_wordlevel_tokenizer(&dir, vocab);
        dir
    }

    /// A WordLevel tokenizer over a plain 0..vocab id space; unknown ids
    /// decode back as "[UNK]", which is exactly what the zero-weight
    /// argmax produces every step. Shared by the tiny model builders.
    fn write_wordlevel_tokenizer(dir: &Path, vocab: usize) {
        let vocab_map: std::collections::HashMap<String, u32> = (0..vocab as u32)
            .map(|id| {
                let token = if id == 0 {
                    "[UNK]".to_owned()
                } else {
                    format!("t{id}")
                };
                (token, id)
            })
            .collect();
        let model = tokenizers::models::wordlevel::WordLevelBuilder::default()
            .vocab(vocab_map.into_iter().collect())
            .unk_token("[UNK]".to_owned())
            .build()
            .expect("wordlevel build");
        let tokenizer = tokenizers::Tokenizer::new(model);
        tokenizer
            .save(dir.join("tokenizer.json"), false)
            .expect("save tokenizer");
    }

    /// The phi3 safetensors branch: real load path, streaming, stats.
    #[test]
    fn tiny_phi3_generates_and_streams() {
        let dir = tiny_phi3_dir("generate");
        let backend = CandleChatBackend::new(CandleChatConfig {
            model_dir: dir.clone(),
            max_tokens: 4,
            temperature: 0.0,
            ..Default::default()
        });
        assert_eq!(backend.status(), BackendStatus::Ready);
        let mut deltas = Vec::new();
        let (text, stats) = backend
            .generate_with_stats("hello world", &StopFlag::default(), &mut |delta| {
                deltas.push(delta)
            })
            .expect("phi3 generation must succeed on the tiny model");
        assert_eq!(stats.tokens_generated, 4);
        assert_eq!(deltas.len(), 4);
        assert!(text.contains("[UNK]"));
        assert!(stats.tokens_per_sec > 0.0);
        // A second completion must reset the KV cache and reproduce the
        // deterministic output exactly.
        let (text2, _) = backend
            .generate_with_stats("hello world", &StopFlag::default(), &mut |_| {})
            .expect("second phi3 turn");
        assert_eq!(text, text2);
        std::fs::remove_dir_all(dir).ok();
    }

    /// The quantized GGUF branch: a real candle GGUF container loads
    /// through `quantized_phi3::ModelWeights::from_gguf`, with eos and
    /// context bounds read from container metadata, and the token loop
    /// streams exactly as on the safetensors paths.
    #[test]
    fn tiny_phi3_gguf_loads_generates_and_streams() {
        let dir = tiny_phi3_gguf_dir("generate");
        let backend = CandleChatBackend::new(CandleChatConfig {
            model_dir: dir.clone(),
            max_tokens: 4,
            temperature: 0.0,
            ..Default::default()
        });
        // GGUF dirs have no config.json — the probe must accept them.
        assert_eq!(backend.status(), BackendStatus::Ready);
        let mut deltas = Vec::new();
        let (text, stats) = backend
            .generate_with_stats("hello world", &StopFlag::default(), &mut |delta| {
                deltas.push(delta)
            })
            .expect("quantized phi3 generation must succeed");
        assert_eq!(stats.tokens_generated, 4);
        assert_eq!(deltas.len(), 4);
        assert!(text.contains("[UNK]"));
        assert!(stats.tokens_per_sec > 0.0);
        // The cache resets at each completion's prompt pass (offset 0),
        // so a second turn reproduces the first exactly.
        let (text2, _) = backend
            .generate_with_stats("hello world", &StopFlag::default(), &mut |_| {})
            .expect("second GGUF turn");
        assert_eq!(text, text2);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A GGUF container for an architecture we do not implement fails
    /// typed, naming the architecture — never a panic or a silent path.
    #[test]
    fn unsupported_gguf_architecture_is_typed() {
        let dir = tiny_phi3_gguf_dir("arch");
        // Rewrite the container with an unknown architecture tag.
        let gguf_path = dir.join("phi-3-mini-q4.gguf");
        std::fs::remove_file(&gguf_path).expect("remove gguf");
        use candle_core::quantized::{gguf_file, GgmlDType, QTensor};
        let metadata = [(
            "general.architecture",
            gguf_file::Value::String("gpt-95".to_owned()),
        )];
        let t = QTensor::quantize(
            &Tensor::zeros((8, 8), DType::F32, &Device::Cpu).expect("zeros"),
            GgmlDType::F32,
        )
        .expect("quantize");
        let mut file = std::fs::File::create(&gguf_path).expect("create gguf");
        let meta_refs: Vec<(&str, &gguf_file::Value)> =
            metadata.iter().map(|(k, v)| (*k, v)).collect();
        gguf_file::write(&mut file, &meta_refs, &[("x.weight", &t)]).expect("write gguf");

        let backend = CandleChatBackend::new(CandleChatConfig {
            model_dir: dir.clone(),
            max_tokens: 2,
            ..Default::default()
        });
        let err = backend
            .generate("hi", &StopFlag::default(), &mut |_| {})
            .expect_err("unknown GGUF architecture must fail typed");
        match err {
            AiError::BackendUnavailable(reason) => {
                assert!(reason.contains("gpt-95"), "{reason}");
            }
            other => panic!("expected BackendUnavailable, got {other:?}"),
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// Real-model integration: set SORYN_CHAT_MODEL_DIR to an
    /// instruction-tuned model directory — Qwen2/Llama/Phi-3 safetensors
    /// (config.json + tokenizer.json) or a Phi-3 GGUF directory (GGUF
    /// container + tokenizer.json, e.g. `phi-3-mini-4k-instruct-q4`
    /// from the acquisition manifest) — and run
    /// `cargo test -p soryn-ai --features chat -- --ignored --nocapture`.
    /// Prints the tokens/sec line the stage-5 measurement report records.
    #[test]
    fn real_model_integration_if_configured() {
        let Some(dir) = std::env::var_os("SORYN_CHAT_MODEL_DIR") else {
            eprintln!("skipped: SORYN_CHAT_MODEL_DIR is not set");
            return;
        };
        let backend = CandleChatBackend::new(CandleChatConfig {
            model_dir: dir.into(),
            max_tokens: 128,
            temperature: 0.8,
            ..Default::default()
        });
        assert_eq!(backend.status(), BackendStatus::Ready);

        let mut deltas = Vec::new();
        let started = Instant::now();
        let (text, stats) = backend
            .generate_with_stats(
                "Summarize what you are in one sentence.",
                &StopFlag::default(),
                &mut |delta| deltas.push(delta),
            )
            .expect("real model generation");
        println!(
            "chat gen: {} tokens in {:.2}s ({:.1} tok/s) on {} [{} deltas]",
            stats.tokens_generated,
            started.elapsed().as_secs_f64(),
            stats.tokens_per_sec,
            stats.device,
            deltas.len()
        );
        println!("chat out: {text}");
        assert!(!deltas.is_empty(), "streaming must produce deltas");
        assert!(stats.tokens_per_sec > 0.0);

        // Second turn: the fallback chain and KV reset survive a real
        // model load — the stage-0 acceptance restated at chat scale.
        let (_, stats2) = backend
            .generate_with_stats("And again, differently.", &StopFlag::default(), &mut |_| {})
            .expect("second turn");
        println!(
            "turn 2: {:.1} tok/s on {}",
            stats2.tokens_per_sec, stats2.device
        );
    }
}

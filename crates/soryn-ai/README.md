# soryn-ai

Local AI backends for SORYN: hybrid search (BM25 + embeddings), chat
generation, Whisper transcription, and vision (CLIP / OCR). Everything
here runs **fully on-device** — no cloud calls, no network at inference
time, no model downloads in the default build.

## Modules

| Module        | What it provides                                                                             |
| ------------- | -------------------------------------------------------------------------------------------- |
| `bm25`        | In-memory Okapi BM25 lexical index with incremental add/remove and scored queries             |
| `embeddings`  | `VectorIndex` (cosine similarity), the deterministic stage-0 `StubEmbeddingBackend`, and the real `OnnxEmbeddingBackend` (`embeddings` feature) |
| `backend`     | `EmbeddingBackend` / `ChatBackend` / `TranscriptionBackend` / `ImageEmbeddingBackend` / `OcrBackend` traits and the `BackendStatus` degradation contract |
| `budget`      | `EmbeddingBudget` and the `BudgetedEmbeddingBackend` wrapper (D2.5): idle-first scheduling and a rolling-hour CPU ceiling for background embedding work |
| `hybrid`      | `HybridSearch` fusing scorer outputs (reciprocal-rank or weighted) with per-scorer weights    |
| `pipeline`    | Pure pre/post-processing: log-mel spectrogram + FFT, resampling, tokenizer fixtures, CLIP preprocessing, OCR CTC decode |
| `chat`        | Candle chat generation (`chat` feature only)                                                 |
| `transcribe`  | Whisper ONNX transcription (`transcribe` feature only)                                       |
| `vision`      | CLIP image embeddings and PaddleOCR text extraction (`vision` feature only)                  |

## Feature flags

| Feature      | Pulls in                              | What it enables                                                                 |
| ------------ | ------------------------------------- | ------------------------------------------------------------------------------- |
| *(default)*  | nothing beyond `thiserror`            | BM25, `VectorIndex`, stub embedding backend, hybrid fusion, pure pipelines — offline-safe |
| `embeddings` | `ort` (ONNX Runtime), `tokenizers`     | Real ONNX embedding encoder (`SORYN_EMBEDDING_MODEL_DIR`); the stub remains the zero-config fallback   |
| `chat`       | `candle-core`, `candle-transformers`  | Candle chat generation from local safetensors; degrades if model dir absent     |
| `transcribe` | `ort`, `symphonia`, `rubato`, `tokenizers` | Whisper transcription from PCM samples (log-mel pipeline in Rust); degrades if model dir absent |
| `vision`     | `ort`, `image`                        | CLIP image embeddings + PaddleOCR text extraction; degrades if model dir absent |

### Default features (CI / offline-safe)

```sh
cargo build -p soryn-ai
cargo test -p soryn-ai
```

Zero model downloads, zero native runtime dependencies. CI runs exactly
this. The stub embedding backend is deterministic (hashed character
n-grams, FNV-1a into a fixed-width normalized vector) so tests never need
a model file or network.

### Feature-gated tests

Tests under `chat` and real-encoder paths need local model files and are
**not** part of CI. They compile and run only when you opt in:

```sh
# embeddings via ONNX Runtime — set ORT shared-library path if needed:
cargo test -p soryn-ai --features embeddings

# Candle chat — needs a local model dir (default models/chat):
cargo test -p soryn-ai --features chat

# Whisper + vision — needs a user-supplied model directory each:
cargo test -p soryn-ai --features transcribe,vision
```

Both features compile independently; a machine without the corresponding
model simply sees the backend report `BackendStatus::Unavailable` with the
reason. No test asserts a real model's output — only the degradation
paths, which run on default features in CI.

## Model configuration (soryn.toml)

Model directories live in `soryn.toml` — next to the executable or in
the working directory; `SORYN_CONFIG` points at an explicit file. The
`[models]` table maps one key per model kind; a missing file or an
absent key is the zero-config install (the backend reports
`Unavailable`), while a present-but-unparsable file is a startup error
naming the path:

```toml
[models]
chat = "models/chat"
embedding = "models/all-MiniLM-L6-v2"
transcribe = "models/whisper-base"
vision = "models/clip-vit-base"
```

| Config key   | Env override                    | Feeds capabilities                 |
| ------------ | ------------------------------- | ---------------------------------- |
| `chat`       | `SORYN_CHAT_MODEL_DIR`          | `chat.respond`                     |
| `embedding`  | `SORYN_EMBEDDING_MODEL_DIR`     | `embed.text`                       |
| `transcribe` | `SORYN_TRANSCRIBE_MODEL_DIR`    | `transcribe.audio`                 |
| `vision`     | `SORYN_VISION_MODEL_DIR`        | `vision.embed_image`, `vision.extract_text` |

The env vars override the file per kind — CI sets them instead of
writing a config file; a configured install needs no env vars.

## Transcription & vision models (stage 2)

The `transcribe` and `vision` features ride ONNX Runtime with
`load-dynamic` (same as `embeddings`): the shared library resolves at
runtime — point `ORT_DYLIB_PATH` at it when it is not next to the
executable. Model files are **user-supplied; SORYN never downloads**.
Each feature reads a model directory from the `soryn.toml` config file
(see "Model configuration" above), registered as plannable,
permission-gated registry capabilities in either case:

| Capability            | Feature      | Env var                       | Expected files in the directory |
| --------------------- | ------------ | ----------------------------- | ------------------------------- |
| `transcribe.audio`    | `transcribe` | `SORYN_TRANSCRIBE_MODEL_DIR`  | `encoder_model.onnx`, `decoder_model.onnx`, `tokenizer.json` (onnx-community/whisper-{tiny,base} ONNX export layout) |
| `vision.embed_image`  | `vision`     | `SORYN_VISION_MODEL_DIR`      | `visual.onnx` (CLIP vision-tower-only export), `visual_projection.bin` (u32 hidden, u32 embed, then hidden×embed f32) |
| `vision.extract_text` | `vision`     | `SORYN_VISION_MODEL_DIR`      | `det.onnx`, `rec.onnx`, `charset.txt` (PaddleOCR detector + recognizer export; charset's first line is the blank class) |

When the env var is unset (or a file is missing) the backend reports
`BackendStatus::Unavailable` with the first missing dependency named —
model file or ONNX Runtime library. The capabilities still appear in the
registry catalog and fail with typed errors carrying that reason; they
never panic and never fetch anything.

## Text embeddings (stage 5)

The `embeddings` feature turns on the real ONNX text-embedding encoder
(`OnnxEmbeddingBackend`, module `encoder`): tokenize with the model's
Hugging Face `tokenizer.json` (truncated to 256 tokens), run the
BERT-family export, mean-pool the token states over the attention mask,
and L2-normalize — the sentence-transformers convention cosine search
assumes. Inputs are fed by the names the export declares, so exports
with or without `token_type_ids` both run.

| Capability    | Feature      | Env var                      | Expected files in the directory |
| ------------- | ------------ | ---------------------------- | ------------------------------- |
| `embed.text`  | `embeddings` | `SORYN_EMBEDDING_MODEL_DIR`  | `model.onnx` (BERT-family sentence-transformer export, per-token hidden-state output), `tokenizer.json` (matching HF tokenizer) |

The stub (`StubEmbeddingBackend`) stays the zero-config fallback: without
the feature or the env var, `embed.text` registers against the
hashed-n-gram stub. Quality rebaseline (`tests/embedding_quality.rs`,
env-gated): on a fixed eight-topic paraphrase retrieval set the ONNX
encoder scored recall@1 1.000 / MRR 1.000 against the stub's
0.375 / 0.485 — run it with `SORYN_EMBEDDING_MODEL_DIR` + `ORT_DYLIB_PATH`:

```sh
SORYN_EMBEDDING_MODEL_DIR=/path/to/all-MiniLM-L6-v2-onnx \
ORT_DYLIB_PATH=/path/to/libonnxruntime.so \
cargo test -p soryn-ai --features embeddings --test embedding_quality -- --nocapture
```

## Chat models (stage 5)

The `chat` feature runs Candle generation over a local instruction-tuned
model directory. Two layouts work:

- **Safetensors** — `model.safetensors` (or `model-*.safetensors`
  shards), `config.json`, and `tokenizer.json`. The `model_type` field
  of `config.json` selects the architecture — `qwen2`, `llama`, or
  `phi3`; anything else fails typed with the supported list.
- **GGUF (quantized)** — one `*.gguf` container plus `tokenizer.json`
  in the same directory (candle has no GGUF tokenizer reader). The
  container's `general.architecture` metadata selects the architecture
  — currently `phi3`; anything else fails typed.

Streaming deltas feed the shell and the measurement harness; device
selection follows the fallback chain GPU → CPU → `Unavailable`.

| Capability    | Feature | Env override             | Expected files in the directory                                        |
| ------------- | ------- | ------------------------ | ---------------------------------------------------------------------- |
| `chat.respond` | `chat` | `SORYN_CHAT_MODEL_DIR`   | `model.safetensors` or `model-*.safetensors` + `config.json` + `tokenizer.json`, **or** one `*.gguf` container + `tokenizer.json` |

The recommended default — owner-confirmed Phi-3-mini-4k-instruct, 3.8B,
4-bit (~2.2 GiB GGUF) — loads through the quantized GGUF path above; the
heavier loadable-today alternative is the Qwen2-class
`Qwen/Qwen2.5-3B-Instruct` layout (~6.2 GB, two shards). Both are pinned
in the acquisition manifest, with the SHA-256-verified download command
and the Llama-class alternative documented in
[`docs/models/models.md`](../../docs/models/models.md).

## Degradation contract

Backends never panic or silently no-op when hardware or model files are
missing — they return `BackendStatus::Unavailable(reason)` and typed
`AiError`s. Hybrid search degrades: a failing scorer is skipped and its
reason surfaces in `HybridOutcome.skipped`, while the remaining side
still answers. All scorers failing is a returned error, never silence.

# SORYN models — recommended defaults, acquisition, and configuration

Stage-5 guidance for the model-dependent backends: what to use, how to
get it safely, and where to point SORYN at it. Every file a backend needs
is checksum-verified before it is installed; nothing downloads unless you
ask.

## Chat — recommended default

The confirmed default chat model (owner decision, 2026-12-03) is
**Phi-3-mini-4k-instruct, 3.8B parameters, 4-bit** — the `Q4_K_M` GGUF
export from [`microsoft/Phi-3-mini-4k-instruct-gguf`]
(https://huggingface.co/microsoft/Phi-3-mini-4k-instruct-gguf), about
**2.2 GiB** to download (2,393,231,072 bytes).

**Load-path status (read before downloading).** SORYN's `CandleChatBackend`
loads **unquantized safetensors** (`model_type` values `qwen2`, `llama`,
and `phi3` in `config.json`) **and the 4-bit GGUF export** (the phi-3
family, selected by the container's `general.architecture` metadata).
One extra file rides along: candle has no GGUF tokenizer reader, so the
directory also carries the original model repo's `tokenizer.json` —
the manifest below pins it, and `fetch_model` installs both files
side by side.

**Loadable today:** an instruction-tuned Qwen2-class model in
safetensors. The tested layout is
[`Qwen/Qwen2.5-3B-Instruct`](https://huggingface.co/Qwen/Qwen2.5-3B-Instruct)
— `model_type: "qwen2"`, about **6.2 GB** across two
`model-*.safetensors` shards plus `config.json` and `tokenizer.json`,
which is exactly the file set the backend probes for. A Llama-class
directory (`model_type: "llama"`, same file layout) works the same way.

No tokens/sec or quality numbers are published here: measured numbers
land in the stage-5 measurement report after the owner runs the D5.3
harness on the reference machine. Until then, "recommended" reflects the
confirmed model decision, not a benchmark.

## Acquire a model — SHA-256 verified, one command

Model acquisition is D5.6's verify-then-install pipeline: a
[`soryn-models.json`](soryn-models.json) manifest names each file's URL,
expected SHA-256, and destination. Digests were pinned from the
Hugging Face LFS metadata (`lfs.oid`) and the small non-LFS files
(`config.json`, `tokenizer.json`) were hashed from the resolved files —
nothing in the manifest is guessed.

The in-repo manifest (`docs/models/soryn-models.json`) pins both chat
models. To fetch, verify, and install one:

```sh
# Loadable today (~6.2 GB):
cargo run -p soryn-ai --features download --example fetch_model -- \
    --manifest docs/models/soryn-models.json \
    --model qwen2.5-3b-instruct \
    --out models/chat

# The confirmed 4-bit default (~2.2 GiB) — installs the GGUF container
# plus the tokenizer.json the load path needs:
cargo run -p soryn-ai --features download --example fetch_model -- \
    --manifest docs/models/soryn-models.json \
    --model phi-3-mini-4k-instruct-q4 \
    --out models/chat
```

What the command guarantees (all enforced in `soryn-ai::acquire`):

- Every byte is streamed to a temp file, hashed with SHA-256, and the
  digest must match the manifest pin **before** the file moves into
  place — a corrupted download fails typed (`AiError::ChecksumMismatch`
  with expected and actual digests), installs nothing, and leaves no
  partial file behind.
- Digests are validated at manifest parse time, so a typo'd pin fails
  before any byte is fetched.
- The network client (`reqwest` + rustls) is behind the non-default
  `download` feature: the shipping build never links an HTTP client and
  nothing downloads unless you run this command. That is the only
  network touch in the model pipeline.

`--manifest` can point at any manifest file — the format is data, so a
published manifest for other models (community packs, stage-7 model
packs) works with the same command.

## Point SORYN at the model — `soryn.toml` (D5.4)

Model directories live in `soryn.toml` — next to the executable or in
the working directory; `SORYN_CONFIG` points at an explicit file. The
`[models]` table maps one key per model kind:

```toml
[models]
chat = "models/chat"        # the directory fetch_model --out created
# embedding  = "models/embeddings"
# transcribe = "models/whisper"
# vision    = "models/clip"
```

Each key has an environment-variable override that wins per kind
(CI sets these instead of writing a config file):

| Config key   | Env override                 | Feeds capability                          |
| ------------ | ---------------------------- | ----------------------------------------- |
| `chat`       | `SORYN_CHAT_MODEL_DIR`       | `chat.respond`                            |
| `embedding`  | `SORYN_EMBEDDING_MODEL_DIR`  | `embed.text`                              |
| `transcribe` | `SORYN_TRANSCRIBE_MODEL_DIR` | `transcribe.audio`                        |
| `vision`     | `SORYN_VISION_MODEL_DIR`     | `vision.embed_image`, `vision.extract_text` |

A configured install needs no env vars; a missing `soryn.toml` or absent
key is the zero-config install — the backend reports `Unavailable` and
everything else keeps working. A present-but-unparsable file is a
startup error naming the path.

## Alternatives

- **Qwen-class (safetensors)** — the loadable-today default above;
  any instruction-tuned `qwen2` directory with
  `model.safetensors` (or `model-*.safetensors` shards), `config.json`,
  and `tokenizer.json` loads.
- **Llama-class (safetensors)** — same file set with
  `model_type: "llama"`; supported through the same backend.
- **Phi-class 4-bit (GGUF)** — the confirmed default: a
  `phi3`-architecture GGUF container plus `tokenizer.json` in the same
  directory (the file set the acquisition manifest installs) loads
  through the quantized backend.

Per-feature file layouts for embeddings, Whisper, and vision are
documented in [`crates/soryn-ai/README.md`]
(../../crates/soryn-ai/README.md).

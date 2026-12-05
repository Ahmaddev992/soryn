//! Stage-5 D5.3 chat measurement: tokens/sec of the Candle generation
//! loop. Two legs:
//!
//! - **cpu** — always runs: a tiny zero-weight Qwen2 model built
//!   in-process (deterministic argmax), so CI measures the real token
//!   loop with no downloads and no GPU.
//! - **gpu** — env-gated: set `SORYN_CHAT_MODEL_DIR` to a real
//!   instruction-tuned model directory and run on a CUDA/Metal machine
//!   (build with `--features chat,gpu` for the CUDA leg). The serving
//!   device is whatever the backend's fallback chain picks; the
//!   `STAGE5-MEASUREMENT` line records it.
//!
//! Run: `cargo bench -p soryn-ai --bench chat_tokens --features chat`
//! (add `--features gpu` and the model env var for the accelerator leg).

use std::collections::HashMap;
use std::hint::black_box;
use std::path::PathBuf;

use candle_core::{DType, Device, Tensor};
use criterion::{criterion_group, criterion_main, Criterion};
use soryn_ai::backend::StopFlag;
use soryn_ai::{CandleChatBackend, CandleChatConfig, ChatBackend, CHAT_MODEL_DIR_ENV};

/// The tiny zero-weight Qwen2 fixture (same shape as the chat.rs test
/// model): vocab 32, one layer, deterministic argmax of id 0. Benches
/// the token loop, not the model's quality.
fn tiny_qwen2_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("soryn-ai-chat-bench-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");

    let (vocab, hidden, inter, layers, heads, kv_heads) =
        (32usize, 8usize, 16usize, 1usize, 2usize, 2usize);
    let device = Device::Cpu;
    let zeros = |shape: (usize, usize)| Tensor::zeros(shape, DType::F32, &device).expect("zeros");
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

    // WordLevel tokenizer over the same 32-id vocab.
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

/// Tokens/sec over the tiny model: the token loop's per-step cost on
/// this machine, measured the way `generate_with_stats` reports it.
fn cpu_leg(c: &mut Criterion) {
    let dir = tiny_qwen2_dir("cpu");
    let backend = CandleChatBackend::new(CandleChatConfig {
        model_dir: dir.clone(),
        max_tokens: 32,
        temperature: 0.0, // argmax: deterministic on zero logits
        force_cpu: true,
        ..Default::default()
    });

    let mut group = c.benchmark_group("chat/cpu");
    group.throughput(criterion::Throughput::Elements(32));
    group.bench_function("generate/32_tokens", |b| {
        b.iter(|| {
            backend
                .generate_with_stats(black_box("hello world"), &StopFlag::default(), &mut |_| {})
                .expect("tiny model generates")
        })
    });
    group.finish();

    // One recorded summary line for the stage report.
    let (_, stats) = backend
        .generate_with_stats("hello world", &StopFlag::default(), &mut |_| {})
        .expect("generates");
    println!(
        "STAGE5-MEASUREMENT {{\"metric\":\"chat_tokens_per_sec\",\"device\":\"cpu\",\"model\":\"tiny-qwen2-zero-weight\",\"tokens_per_sec\":{:.1},\"tokens\":{}}}",
        stats.tokens_per_sec, stats.tokens_generated
    );

    std::fs::remove_dir_all(dir).ok();
}

/// The real-model leg on whatever device the fallback chain picks
/// (GPU first when the build has it). Env-gated like every real-model
/// test: skipped with a printed reason, never a failure.
#[cfg(feature = "chat")]
fn real_model_leg(c: &mut Criterion) {
    let Some(dir) = std::env::var_os(CHAT_MODEL_DIR_ENV) else {
        eprintln!(
            "skipped (real-model leg): set {CHAT_MODEL_DIR_ENV} to a Qwen2/Llama-class \
             model directory to measure real tokens/sec"
        );
        return;
    };
    let backend = CandleChatBackend::new(CandleChatConfig {
        model_dir: PathBuf::from(dir),
        max_tokens: 128,
        temperature: 0.8,
        ..Default::default()
    });
    if !backend.status().is_ready() {
        eprintln!(
            "skipped (real-model leg): backend not usable — {:?}",
            backend.status()
        );
        return;
    }

    let mut group = c.benchmark_group("chat/real-model");
    group.throughput(criterion::Throughput::Elements(128));
    group.bench_function("generate/128_tokens", |b| {
        b.iter(|| {
            backend
                .generate_with_stats(
                    black_box("Summarize your capabilities in two sentences."),
                    &StopFlag::default(),
                    &mut |_| {},
                )
                .expect("real model generates")
        })
    });
    group.finish();

    let (_, stats) = backend
        .generate_with_stats(
            "Summarize your capabilities in two sentences.",
            &StopFlag::default(),
            &mut |_| {},
        )
        .expect("generates");
    println!(
        "STAGE5-MEASUREMENT {{\"metric\":\"chat_tokens_per_sec\",\"device\":\"{}\",\"model\":\"SORYN_CHAT_MODEL_DIR\",\"tokens_per_sec\":{:.1},\"tokens\":{}}}",
        stats.device, stats.tokens_per_sec, stats.tokens_generated
    );
}

criterion_group!(benches, cpu_leg, real_model_leg);
criterion_main!(benches);

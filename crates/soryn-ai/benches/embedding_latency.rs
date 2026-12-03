//! Stage-5 D5.3 embedding measurement: latency of the encode path and
//! the RAM the vector index costs, on the deterministic stub (always
//! compiled) and — when a model directory is configured — the real ONNX
//! encoder (`embeddings` feature + `SORYN_EMBEDDING_MODEL_DIR`, plus
//! `ORT_DYLIB_PATH` when the runtime is not next to the binary).
//!
//! The stub leg runs everywhere (CI's measurement job records it); the
//! ONNX leg prints `skipped` without its env var, exactly like the
//! env-gated tests. Every summary line carries the `STAGE5-MEASUREMENT`
//! marker the stage report greps for.
//!
//! Run: `cargo bench -p soryn-ai --bench embedding_latency`
//! (add `--features embeddings` and the env vars for the real leg).

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};
use soryn_ai::{EmbeddingBackend, StubEmbeddingBackend, VectorIndex, EMBEDDING_MODEL_DIR_ENV};

/// Deterministic LCG — same corpus on every machine, no runtime deps.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

const VOCAB: &[&str] = &[
    "invoice",
    "budget",
    "render",
    "kernel",
    "sourdough",
    "passport",
    "espresso",
    "linker",
    "photos",
    "marketing",
    "driver",
    "vacation",
    "overdue",
    "pipeline",
    "texture",
    "roster",
    "invoice-2024-001",
    "Globex",
    "Acme",
    "Lisbon",
    "Porto",
    "segfault",
    "latency",
    "budget",
];

/// Deterministic pseudo-document: `words` words drawn by an LCG.
fn document(seed: u64, words: usize) -> String {
    let mut lcg = Lcg(seed | 1);
    (0..words)
        .map(|i| {
            let word = VOCAB[(lcg.next() as usize) % VOCAB.len()];
            if i == 0 {
                word.to_owned()
            } else {
                format!(" {word}")
            }
        })
        .collect()
}

/// Approximate heap footprint of a `VectorIndex` holding `vectors`:
/// per-document String key + Vec allocation, plus the map's node
/// overhead. An estimate — labeled as such in the report line.
fn approx_index_bytes(dims: usize, docs: usize, key_len: usize) -> usize {
    let vector_bytes = docs * dims * std::mem::size_of::<f32>();
    let vec_alloc_overhead = docs * std::mem::size_of::<Vec<f32>>();
    let key_overhead = docs * (std::mem::size_of::<String>() + key_len);
    let map_node_overhead = docs * 48; // hashbrown bucket, measured shape
    vector_bytes + vec_alloc_overhead + key_overhead + map_node_overhead
}

fn stub_leg(c: &mut Criterion) {
    // A stub "model file" so the backend reports Ready — the zero-config
    // deployment's exact state.
    let model_path = std::env::temp_dir().join("soryn-ai-bench-stub-model.onnx");
    std::fs::write(&model_path, b"bench stub").expect("write stub model");
    let backend = StubEmbeddingBackend::new(&model_path);

    let short = document(7, 12);
    let long = document(11, 120);

    let mut group = c.benchmark_group("embedding/stub");
    group.throughput(criterion::Throughput::Bytes(short.len() as u64));
    group.bench_function("embed/short_12_words", |b| {
        b.iter(|| backend.embed(black_box(&short)).expect("stub embeds"))
    });
    group.throughput(criterion::Throughput::Bytes(long.len() as u64));
    group.bench_function("embed/long_120_words", |b| {
        b.iter(|| backend.embed(black_box(&long)).expect("stub embeds"))
    });

    // Index costs at a desktop-corpus scale: add + query over 1k docs.
    let dims = backend.dimensions().expect("stub dims");
    let corpus: Vec<String> = (0..1_000).map(|i| document(i as u64, 40)).collect();
    let mut index = VectorIndex::default();
    for (i, doc) in corpus.iter().enumerate() {
        let vector = backend.embed(doc).expect("embed");
        index.add_document(format!("doc-{i}"), vector);
    }
    let query_vector = backend.embed(&short).expect("embed");

    group.bench_function("index_search/1000_docs", |b| {
        b.iter(|| index.search(black_box(&query_vector), 10))
    });

    // RAM line for the stage report (approximate, labeled).
    let bytes = approx_index_bytes(dims, 1_000, "doc-999".len());
    println!(
        "STAGE5-MEASUREMENT {{\"metric\":\"vector_index_ram\",\"backend\":\"stub-embeddings\",\"docs\":1000,\"dims\":{dims},\"approx_mib\":{:.2}}}",
        bytes as f64 / (1024.0 * 1024.0)
    );
    group.finish();
}

/// The real encoder leg — only when a model directory is configured.
#[cfg(feature = "embeddings")]
fn onnx_leg(c: &mut Criterion) {
    use soryn_ai::OnnxEmbeddingBackend;

    let Some(dir) = std::env::var_os(EMBEDDING_MODEL_DIR_ENV) else {
        eprintln!(
            "skipped (onnx leg): set {EMBEDDING_MODEL_DIR_ENV} to a sentence-transformer \
             directory (model.onnx + tokenizer.json) and --features embeddings"
        );
        return;
    };
    let backend = OnnxEmbeddingBackend::new(dir);
    if !backend.status().is_ready() {
        eprintln!(
            "skipped (onnx leg): encoder not usable — {:?}",
            backend.status()
        );
        return;
    }

    let short = document(7, 12);
    let long = document(11, 120);

    let mut group = c.benchmark_group("embedding/onnx");
    let dims = backend.dimensions().expect("dims from probe embed");

    group.throughput(criterion::Throughput::Bytes(short.len() as u64));
    group.bench_function("embed/short_12_words", |b| {
        b.iter(|| backend.embed(black_box(&short)).expect("onnx embeds"))
    });
    group.throughput(criterion::Throughput::Bytes(long.len() as u64));
    group.bench_function("embed/long_120_words", |b| {
        b.iter(|| backend.embed(black_box(&long)).expect("onnx embeds"))
    });

    // One recorded latency line per input shape, for the stage report.
    for (label, text) in [("short_12_words", &short), ("long_120_words", &long)] {
        let started = std::time::Instant::now();
        let samples = 20;
        for _ in 0..samples {
            backend.embed(text).expect("onnx embeds");
        }
        let mean_ms = started.elapsed().as_secs_f64() * 1000.0 / samples as f64;
        println!(
            "STAGE5-MEASUREMENT {{\"metric\":\"embedding_latency\",\"backend\":\"onnx-embeddings\",\"input\":\"{label}\",\"mean_ms\":{mean_ms:.2},\"dims\":{dims}}}"
        );
    }
    group.finish();
}

#[cfg(not(feature = "embeddings"))]
fn onnx_leg(_c: &mut Criterion) {
    eprintln!(
        "skipped (onnx leg): compile with --features embeddings and set \
         {EMBEDDING_MODEL_DIR_ENV}"
    );
}

criterion_group!(benches, stub_leg, onnx_leg);
criterion_main!(benches);

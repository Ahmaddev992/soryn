//! Stage-5 D5.1 acceptance: the real ONNX embedding encoder must beat
//! the hashed-n-gram stub measurably on a fixed retrieval eval set,
//! and the numbers land in the CI log (grep `STAGE5-MEASUREMENT`).
//!
//! Env-gated, like the other real-model tests: needs a user-supplied
//! model directory (`SORYN_EMBEDDING_MODEL_DIR` containing
//! `model.onnx` + `tokenizer.json`) and the ONNX Runtime shared
//! library (`ORT_DYLIB_PATH` when it is not next to the test binary).
//! Without the env var the test reports `skipped` and passes — CI's
//! default build never needs a model.
//!
//!     SORYN_EMBEDDING_MODEL_DIR=/path/to/all-MiniLM-L6-v2-onnx \
//!     ORT_DYLIB_PATH=/path/to/libonnxruntime.so \
//!     cargo test -p soryn-ai --features embeddings --test embedding_quality -- --nocapture

#![cfg(feature = "embeddings")]

use soryn_ai::embeddings::StubEmbeddingBackend;
use soryn_ai::{EmbeddingBackend, OnnxEmbeddingBackend, VectorIndex, EMBEDDING_MODEL_DIR_ENV};

/// The fixed eval set: eight single-document topics, one paraphrase
/// query each. Queries deliberately avoid the documents' keywords —
/// the exact regime where hashed character n-grams (lexical overlap
/// only) fail and sentence embeddings (meaning) succeed.
const EVAL_SET: &[(&str, &str)] = &[
    // (query, relevant document)
    (
        "which vendor still owes us money?",
        "Invoice 2024-002 from Globex is ninety days overdue and a late fee of 40 dollars was applied.",
    ),
    (
        "how much spending money does advertising have left?",
        "The marketing budget for Q3 was cut by ten percent to fund the new hire.",
    ),
    (
        "where did I store my Portugal holiday pictures?",
        "Vacation photos from Lisbon and Porto, taken last October, are backed up to the external drive.",
    ),
    (
        "when does my travel document stop being valid?",
        "Your passport expires in February, so renew it before any international trip.",
    ),
    (
        "why does my program crash with an access violation while drawing?",
        "The segfault came from dereferencing a null pointer in the render loop after the context was freed.",
    ),
    (
        "why is the executable not being produced by the compiler?",
        "The release build fails because the linker cannot find the import library for the windowing system.",
    ),
    (
        "how do I bake a homemade crusty loaf?",
        "For a rustic sourdough loaf, bulk-ferment the dough overnight and bake in a Dutch oven at 240 degrees.",
    ),
    (
        "what makes a good shot of espresso?",
        "A balanced espresso needs a 1:2 ratio of finely ground coffee to water pulled over 28 seconds.",
    ),
];

/// Recall@1 and MRR of `query` against the corpus indexed in `index`.
fn eval_index(backend: &dyn EmbeddingBackend) -> (f64, f64) {
    let mut index = VectorIndex::default();
    for (position, (_, doc)) in EVAL_SET.iter().enumerate() {
        let vector = backend.embed(doc).expect("document embeds");
        index.add_document(format!("doc-{position}"), vector);
    }

    let mut recall_at_1 = 0.0;
    let mut reciprocal_ranks = 0.0;
    for (position, (query, _)) in EVAL_SET.iter().enumerate() {
        let vector = backend.embed(query).expect("query embeds");
        let hits = index.search(&vector, EVAL_SET.len());
        let rank = hits
            .iter()
            .position(|hit| hit.doc_id == format!("doc-{position}"))
            .map(|zero_based| zero_based + 1);
        if rank == Some(1) {
            recall_at_1 += 1.0;
        }
        if let Some(rank) = rank {
            reciprocal_ranks += 1.0 / rank as f64;
        }
    }
    let count = EVAL_SET.len() as f64;
    (recall_at_1 / count, reciprocal_ranks / count)
}

/// A stub backend with an existing (fake) model path — its Ready state.
fn stub_backend() -> StubEmbeddingBackend {
    let path = std::env::temp_dir().join("soryn-ai-quality-stub-model.onnx");
    std::fs::write(&path, b"placeholder").expect("write stub model");
    StubEmbeddingBackend::new(path)
}

#[test]
fn real_encoder_beats_the_stub_on_the_retrieval_eval_set() {
    let model_dir = match std::env::var_os(EMBEDDING_MODEL_DIR_ENV) {
        Some(dir) => dir,
        None => {
            eprintln!(
                "skipped: set {EMBEDDING_MODEL_DIR_ENV} to a sentence-transformer model \
                 directory (model.onnx + tokenizer.json) to run the quality rebaseline"
            );
            return;
        }
    };
    let onnx = OnnxEmbeddingBackend::new(model_dir);
    assert!(
        onnx.status().is_ready(),
        "configured encoder must be ready: {:?}",
        onnx.status()
    );

    let (stub_recall, stub_mrr) = eval_index(&stub_backend());
    let (onnx_recall, onnx_mrr) = eval_index(&onnx);

    // The recorded numbers: one JSON line per backend for the stage
    // report to quote verbatim from the CI log.
    println!(
        "STAGE5-MEASUREMENT {{\"backend\":\"stub-embeddings\",\"recall@1\":{stub_recall:.3},\"mrr\":{stub_mrr:.3},\"eval_size\":{}}}",
        EVAL_SET.len()
    );
    println!(
        "STAGE5-MEASUREMENT {{\"backend\":\"onnx-embeddings\",\"recall@1\":{onnx_recall:.3},\"mrr\":{onnx_mrr:.3},\"eval_size\":{}}}",
        EVAL_SET.len()
    );

    assert!(
        onnx_mrr > stub_mrr,
        "real encoder must beat the stub measurably: onnx mrr {onnx_mrr:.3} vs stub mrr {stub_mrr:.3}"
    );
}

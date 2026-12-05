//! Stage-7 D7.3 performance harness: the index hot paths 0.4 touches —
//! document write, query read, structured query, and snapshot
//! persist/load — over the deterministic acceptance corpus, so 0.5
//! inherits numbers, not vibes.
//!
//! The corpus is deterministic (same LCG shape as the D5.3 benches): the
//! same document set on every machine, no runtime deps. CI's measurement
//! job records the criterion baselines for this corpus on every run
//! (`--save-baselines d7-3`), uploaded as workflow artifacts; the
//! `planner_budget` test asserts the latency side as a typed failure.
//!
//! Run: `cargo bench -p soryn-ai --bench index_hot_paths`

use std::hint::black_box;
use std::path::PathBuf;

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use soryn_ai::{DocMeta, SearchService};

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

/// The acceptance corpus vocabulary: product-shaped terms (paths,
/// invoices, notes) the way a real desktop corpus skews.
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
];

/// The corpus size the baselines are recorded against: a few years of
/// a prosumer's folders.
const CORPUS_DOCS: usize = 1_000;
const WORDS_PER_DOC: usize = 40;

/// Path-shaped doc ids (`bench/folder-N/doc-M.txt`) so the structured
/// query's `folder:` combinator has the real shape to match.
fn doc_id(i: usize) -> String {
    format!("bench/folder-{}/doc-{}.txt", i % 20, i)
}

fn document(i: usize) -> String {
    let mut lcg = Lcg((i as u64) | 1);
    (0..WORDS_PER_DOC)
        .map(|k| {
            let word = VOCAB[(lcg.next() as usize) % VOCAB.len()];
            if k == 0 {
                word.to_owned()
            } else {
                format!(" {word}")
            }
        })
        .collect()
}

/// Deterministic pseudo-embedding for `doc i` — same vector on every
/// machine. 128 dims: small enough to keep the persist bench about the
/// snapshot machinery, large enough that the vector side is real.
fn pseudo_vector(i: usize) -> Vec<f32> {
    let mut lcg = Lcg((i as u64).wrapping_mul(7919) | 1);
    (0..128)
        .map(|_| (lcg.next() % 2000) as f32 / 1000.0 - 1.0)
        .collect()
}

/// Meta with every field populated — persist and the D5.1 derived
/// indexes see the fully-shaped row, not the degenerate default.
fn doc_meta(i: usize) -> DocMeta {
    DocMeta {
        modified: Some(1_700_000_000 + (i as i64) * 60),
        size_bytes: Some(1_000 + (i as u64) * 37),
        tags: vec![VOCAB[i % VOCAB.len()].to_owned()],
    }
}

/// Build the full acceptance corpus into a fresh `SearchService`, the
/// way the shell's ingest loop assembles it (docs + meta + vectors).
fn build_corpus() -> SearchService {
    let service = SearchService::new();
    for i in 0..CORPUS_DOCS {
        service.add_document_with_meta(doc_id(i), &document(i), doc_meta(i));
        service
            .store_vector(&doc_id(i), pseudo_vector(i))
            .expect("corpus doc indexed before its vector");
    }
    service
}

fn hot_paths(c: &mut Criterion) {
    // ---- write: the incremental hot path (watch→index churn) ----
    let mut group = c.benchmark_group("index/write");
    group.throughput(Throughput::Bytes(document(0).len() as u64));

    // One add into a stable 1k-doc corpus. The churn doc is added and
    // removed each iteration so the corpus size stays exactly 1k — the
    // pair is the real watch-pipeline cost per file event.
    let service = build_corpus();
    group.bench_function("add_plus_remove/into_1k_corpus", |b| {
        b.iter(|| {
            service.add_document_with_meta(
                "bench/churn-doc.txt",
                black_box(&document(CORPUS_DOCS)),
                black_box(doc_meta(0)),
            );
            assert!(service.remove_document("bench/churn-doc.txt"));
        })
    });

    // Full rebuild: a re-index of the whole corpus (D2.4's reindex
    // surface), one document per element.
    group.throughput(Throughput::Elements(CORPUS_DOCS as u64));
    group.bench_function("full_build/1k_docs", |b| {
        b.iter(|| {
            let fresh = SearchService::new();
            for i in 0..CORPUS_DOCS {
                fresh.add_document_with_meta(doc_id(i), black_box(&document(i)), doc_meta(i));
            }
            fresh
        })
    });
    group.finish();

    // ---- read: the palette/chat query hot path ----
    let mut group = c.benchmark_group("index/read");
    let service = build_corpus();

    group.bench_function("query/3_terms_limit10_1k_docs", |b| {
        b.iter(|| service.query(black_box("invoice budget render"), 10))
    });

    // D5.1: fielded predicates must hit the derived meta index, not a
    // post-filter scan — this number is the regression tripwire for that
    // invariant.
    group.bench_function("query_structured/folder_and_tag_1k_docs", |b| {
        b.iter(|| {
            service
                .query_structured(
                    black_box("invoice AND folder:bench/folder-3 AND tag:invoice"),
                    10,
                )
                .expect("bench query parses")
        })
    });
    group.finish();

    // ---- persist: the durable index (D2.1) write and boot-load path ----
    let mut group = c.benchmark_group("index/persist");
    group.throughput(Throughput::Elements(CORPUS_DOCS as u64));

    let dir: PathBuf = std::env::temp_dir().join("soryn-ai-bench-index-persist");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let service = build_corpus();
    service.save_at(&dir).expect("save snapshot");

    group.bench_function("save/1k_docs", |b| {
        b.iter(|| service.save_at(black_box(&dir)).expect("snapshot save"))
    });

    // Boot load: what every launch pays (open_at = read file + parse +
    // rebuild both index sides + derived meta index).
    group.bench_function("load/1k_docs", |b| {
        b.iter(|| {
            let (service, load) = SearchService::open_at(black_box(&dir));
            assert!(
                matches!(load, soryn_ai::IndexLoad::Loaded(_)),
                "bench snapshot must load"
            );
            service
        })
    });

    // A correctness anchor between benches: the saved corpus round-trips
    // every doc (state-dump style check, cheap, runs once here).
    let (reloaded, _) = SearchService::open_at(&dir);
    assert_eq!(reloaded.len(), CORPUS_DOCS);
    std::fs::remove_dir_all(&dir).ok();
    group.finish();
}

criterion_group!(benches, hot_paths);
criterion_main!(benches);

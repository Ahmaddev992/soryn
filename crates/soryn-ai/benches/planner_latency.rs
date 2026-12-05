//! Stage-7 D7.3 performance harness: planner latency. Two legs:
//!
//! - **fallback** (always runs) — `FallbackPlanner::plan` and
//!   `validate_plan` over catalogs at realistic sizes; the latency
//!   budget the CI test asserts is measured here too, so the bench
//!   numbers and the budget threshold describe the same path.
//! - **llm** (feature-gated) — the full Candle planner pipeline
//!   (prompt assembly → generation → parse → catalog validation)
//!   against a scripted generator, so CI measures the planning
//!   machinery without model weights. Set `SORYN_PLANNER_MODEL_DIR`
//!   to bench the real generation loop on a provisioned machine.
//!
//! Run: `cargo bench -p soryn-ai --bench planner_latency`
//! (add `--features planner` for the llm leg).

use std::hint::black_box;

// The Arc lives in the cfg-gated llm leg only.
#[cfg(feature = "planner")]
use std::sync::Arc;

use criterion::{criterion_group, criterion_main, Criterion};
use soryn_core::{
    validate_plan, CapabilityMetadata, FallbackPlanner, Intent, Plan, PlanStep, Planner, Scope,
};

/// Catalog card of a real capability shape.
fn card(name: &str) -> CapabilityMetadata {
    CapabilityMetadata::new(name, "0.1.0", "bench card").requiring(Scope::new("test"))
}

/// A catalog of `n` capabilities named `bench.cap-N` plus one
/// `search.index_folder` the intent names, so the fallback has a
/// matching token to find.
fn catalog(n: usize) -> Vec<CapabilityMetadata> {
    let mut cards: Vec<CapabilityMetadata> =
        (0..n).map(|i| card(&format!("bench.cap-{i}"))).collect();
    cards.push(card("search.index_folder"));
    cards
}

fn bench_intent() -> Intent {
    Intent::new("please run search.index_folder")
        .with_payload(serde_json::json!({"path": "~/scans"}))
}

fn fallback_leg(c: &mut Criterion) {
    let mut group = c.benchmark_group("planner/fallback");

    // The zero-config deployment's catalog is small; a Business
    // workspace with plugins can carry hundreds of cards.
    for size in [10usize, 100] {
        let cards = catalog(size);
        let intent = bench_intent();
        group.bench_function(format!("plan/catalog_{size}_cards"), |b| {
            b.iter(|| FallbackPlanner.plan(black_box(&intent), black_box(&cards)))
        });
    }

    // Plan validation over a multi-step plan: the pre-execution gate
    // every plan (fallback and LLM alike) pays.
    let cards = catalog(100);
    let plan = Plan {
        steps: (0..5)
            .map(|i| PlanStep {
                capability: format!("bench.cap-{}", i * 17 % 100),
                input: serde_json::json!({"path": "~/scans", "step": i}),
            })
            .collect(),
    };
    group.bench_function("validate_plan/5_steps_catalog_100", |b| {
        b.iter(|| validate_plan(black_box(&plan), black_box(&cards)))
    });
    group.finish();
}

/// The scripted plan the llm leg's generator returns: valid JSON,
/// steps naming registered capabilities — the happy path of the full
/// generate → guard → parse → validate pipeline.
#[cfg(feature = "planner")]
fn scripted_model_output(catalog_size: usize) -> String {
    let steps: Vec<String> = (0..3)
        .map(|i| {
            format!(
                r#"{{"capability": "bench.cap-{}", "input": {{"path": "~/scans"}}}}"#,
                i * 17 % catalog_size
            )
        })
        .collect();
    format!(r#"{{"steps": [{}]}}"#, steps.join(","))
}

#[cfg(feature = "planner")]
fn llm_leg(c: &mut Criterion) {
    use soryn_ai::{CandlePlanner, CandlePlannerConfig};

    let mut group = c.benchmark_group("planner/llm");
    let cards = catalog(100);
    let intent = bench_intent();
    let output = scripted_model_output(100);

    // Scripted generation: the planner machinery (prompt build, timeout
    // guard, output parse, catalog validation, step input merge), not
    // the model loop. The real-model leg is env-gated below.
    let scripted = CandlePlanner::new(CandlePlannerConfig::default())
        .with_generate_override(Arc::new(move |_| Ok(output.clone())));
    group.bench_function("pipeline_scripted/catalog_100", |b| {
        b.iter(|| {
            scripted
                .plan(black_box(&intent), black_box(&cards))
                .expect("scripted plan")
        })
    });

    // Real-model leg: needs a planner model directory (the same
    // `[models]` config chat uses). Prints nothing and benches nothing
    // without it — env-gated, like the D5.3 real legs.
    if let Some(dir) = std::env::var_os("SORYN_PLANNER_MODEL_DIR") {
        let real = CandlePlanner::new(CandlePlannerConfig {
            model_dir: dir.into(),
            ..Default::default()
        });
        group.bench_function("pipeline_real_model/catalog_100", |b| {
            b.iter(|| real.plan(black_box(&intent), black_box(&cards)).ok())
        });
    } else {
        println!("planner/llm/pipeline_real_model: skipped (SORYN_PLANNER_MODEL_DIR not set)");
    }
    group.finish();
}

#[cfg(not(feature = "planner"))]
fn llm_leg(_c: &mut Criterion) {
    println!("planner/llm: skipped (build with --features planner for the llm leg)");
}

criterion_group!(benches, fallback_leg, llm_leg);
criterion_main!(benches);

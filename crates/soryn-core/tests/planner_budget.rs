//! Stage-7 D7.3: the planner latency budget, asserted as a typed
//! failure. CI's measurement benches *record* planner latency; this
//! test *enforces* it — a plan call that overruns the budget fails
//! with a typed `BudgetExceeded` error naming budget and measured, not
//! a flaky assertion lost in a panic message.
//!
//! The budget governs the deterministic planner path (what CI hardware
//! can honestly promise): `FallbackPlanner::plan` over a 100-card
//! catalog, the worst catalog size the bench records. The measured
//! path is microsecond-scale (~3 µs median); the 10 ms budget keeps
//! ~3000× headroom so cargo's parallel test/compile load on CI never
//! trips it, while any real regression (an accidental quadratic scan,
//! per-call allocation of the catalog) blows through it by orders of
//! magnitude. The local-LLM planner's generation latency is
//! model-bound and measured by the `planner_latency` bench, never
//! asserted here — a budget on model tokens would be a flake factory.
//!
//! Run: `cargo test -p soryn-core --test planner_budget`

use std::fmt;
use std::time::{Duration, Instant};

use soryn_core::{
    validate_plan, CapabilityMetadata, FallbackPlanner, Intent, Plan, PlanStep, Planner, Scope,
};

/// The typed budget failure: names the budget, the measured value, and
/// the sample count — the log line a regression needs to act on.
#[derive(Debug, Clone, PartialEq)]
struct BudgetExceeded {
    budget: Duration,
    measured: Duration,
    samples: usize,
}

impl fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "latency budget exceeded: median of {} samples measured {:?}, budget is {:?}",
            self.samples, self.measured, self.budget
        )
    }
}

impl std::error::Error for BudgetExceeded {}

/// A named latency budget over a statistic of a sample set.
struct LatencyBudget {
    budget: Duration,
}

impl LatencyBudget {
    /// Typed check: `Ok(measured)` under budget, `Err(BudgetExceeded)`
    /// over it. Never panics — the caller decides what a breach means.
    fn check(&self, measured: Duration, samples: usize) -> Result<Duration, BudgetExceeded> {
        if measured > self.budget {
            Err(BudgetExceeded {
                budget: self.budget,
                measured,
                samples,
            })
        } else {
            Ok(measured)
        }
    }
}

fn card(name: &str) -> CapabilityMetadata {
    CapabilityMetadata::new(name, "0.1.0", "budget test card").requiring(Scope::new("test"))
}

/// The bench-matched worst case: 100 cards plus the one the intent
/// names (same shape as the `planner_latency` bench's catalog_100).
fn catalog_100() -> Vec<CapabilityMetadata> {
    let mut cards: Vec<CapabilityMetadata> =
        (0..100).map(|i| card(&format!("bench.cap-{i}"))).collect();
    cards.push(card("search.index_folder"));
    cards
}

/// Median of `samples` fresh measurements, each a full `plan` call.
fn median_plan_latency(
    planner: &FallbackPlanner,
    intent: &Intent,
    cards: &[CapabilityMetadata],
    samples: usize,
) -> Duration {
    let mut durations = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = Instant::now();
        planner.plan(intent, cards).expect("intent names a card");
        durations.push(start.elapsed());
    }
    durations.sort_unstable();
    durations[durations.len() / 2]
}

#[test]
fn fallback_planning_stays_under_the_latency_budget() {
    let budget = LatencyBudget {
        budget: Duration::from_millis(10),
    };
    let cards = catalog_100();
    let intent = Intent::new("please run search.index_folder").with_payload(serde_json::json!({
        "path": "~/scans"
    }));

    // Warm the allocator/cache out of the sample set, then measure.
    let _ = median_plan_latency(&FallbackPlanner, &intent, &cards, 50);
    let measured = median_plan_latency(&FallbackPlanner, &intent, &cards, 500);

    budget
        .check(measured, 500)
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Validation is the other half of the planner's pre-execution cost —
/// every plan (fallback and LLM alike) pays it before the executor
/// runs. Same budget, same typed failure.
#[test]
fn plan_validation_stays_under_the_latency_budget() {
    let budget = LatencyBudget {
        budget: Duration::from_millis(10),
    };
    let cards = catalog_100();
    let plan = Plan {
        steps: (0..5)
            .map(|i| PlanStep {
                capability: format!("bench.cap-{}", i * 17 % 100),
                input: serde_json::json!({"path": "~/scans", "step": i}),
            })
            .collect(),
    };

    let mut durations = Vec::with_capacity(500);
    for _ in 0..500 {
        let start = Instant::now();
        validate_plan(&plan, &cards).expect("bench plan names registered capabilities");
        durations.push(start.elapsed());
    }
    durations.sort_unstable();
    let measured = durations[250];

    budget
        .check(measured, 500)
        .unwrap_or_else(|e| panic!("{e}"));
}

/// The typed failure itself: over threshold → `Err(BudgetExceeded)`
/// carrying both numbers, under threshold → `Ok`. The contract the two
/// budget assertions rely on, pinned here so a future edit cannot
/// silently turn the budget into a panic or a no-op.
#[test]
fn the_budget_check_fails_typed_over_threshold() {
    let budget = LatencyBudget {
        budget: Duration::from_millis(1),
    };

    let under = budget
        .check(Duration::from_micros(10), 1)
        .expect("well under");
    assert_eq!(under, Duration::from_micros(10));

    let over = budget
        .check(Duration::from_millis(5), 100)
        .expect_err("over budget must fail typed");
    assert_eq!(over.budget, Duration::from_millis(1));
    assert_eq!(over.measured, Duration::from_millis(5));
    assert_eq!(over.samples, 100);
    assert!(
        over.to_string().contains("measured 5ms") && over.to_string().contains("budget is 1ms"),
        "message names the measured value and the budget"
    );
}

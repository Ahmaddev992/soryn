//! Reference implementations of the three D4 pipelines (spec art_oGldoTy8):
//! usage analytics, anomaly detection, ranking.
//!
//! These are **pure functions of the request** — every timestamp a pipeline
//! reasons about arrives inside the request (`now_ms`, event/sample
//! timestamps). Nothing here reads a wall clock, so the same request yields
//! the same answer forever: the fake-clock determinism the spec requires is
//! structural, not a test setup. The in-process mock serves these exact
//! functions over `soryn.lab.v1` (default-CI contract tests), and the Julia
//! sidecar mirrors the same semantics (opt-in round-trip test).
//!
//! Floating-point note: the math is IEEE-754 f64 with a fixed operation
//! order (sum → mean → squared deviations → mean → sqrt; `powf` for the
//! recency decay). Two evaluations on one machine are bitwise identical;
//! the Julia mirror compares with a tolerance so libm differences across
//! toolchains never flake a contract.

use soryn_ipc::labpb::lab::AnomalyHit;
use soryn_ipc::labpb::lab::AnomalyRequest;
use soryn_ipc::labpb::lab::AnomalyResponse;
use soryn_ipc::labpb::lab::AnomalySample;
use soryn_ipc::labpb::lab::KindCount;
use soryn_ipc::labpb::lab::RankItem;
use soryn_ipc::labpb::lab::RankRequest;
use soryn_ipc::labpb::lab::RankResponse;
use soryn_ipc::labpb::lab::RankedHit;
use soryn_ipc::labpb::lab::UsageAnalyticsRequest;
use soryn_ipc::labpb::lab::UsageAnalyticsResponse;
use soryn_ipc::labpb::lab::UsageBucket;
use soryn_ipc::labpb::lab::UsageEvent;
use std::collections::BTreeMap;

/// Usage analytics: count events per kind, and (when `bucket_ms > 0`)
/// histogram them into `[start, start + bucket_ms)` buckets anchored at 0.
///
/// Output contract (every backend implementation must match):
/// - `counts` sorted by kind in byte order,
/// - only non-empty buckets, sorted by `start_ms`.
pub fn usage_analytics(request: UsageAnalyticsRequest) -> UsageAnalyticsResponse {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut buckets: BTreeMap<u64, u64> = BTreeMap::new();
    let bucket_ms = request.bucket_ms;
    let total = request.events.len() as u64;

    for UsageEvent { kind, timestamp_ms } in request.events {
        *counts.entry(kind).or_default() += 1;
        if bucket_ms > 0 {
            *buckets
                .entry(timestamp_ms / bucket_ms * bucket_ms)
                .or_default() += 1;
        }
    }

    UsageAnalyticsResponse {
        total,
        counts: counts
            .into_iter()
            .map(|(kind, count)| KindCount { kind, count })
            .collect(),
        buckets: buckets
            .into_iter()
            .map(|(start_ms, count)| UsageBucket { start_ms, count })
            .collect(),
    }
}

/// Anomaly detection: a rolling z-score over the baseline window.
///
/// Baseline: samples with `now_ms - window_ms < timestamp_ms <= now_ms`
/// (`window_ms == 0` means every sample at or before `now_ms`). Samples in
/// the future relative to `now_ms` never enter the baseline — the window
/// ends at the injected clock. A baseline sample with |z| >= `min_z` (z
/// against the full baseline, population statistics) is flagged.
///
/// Degenerate inputs are answers, not errors: an empty baseline or a zero
/// spread yields `stddev == 0` and no anomalies (division never happens).
pub fn detect_anomalies(request: AnomalyRequest) -> AnomalyResponse {
    let AnomalyRequest {
        samples,
        now_ms,
        window_ms,
        min_z,
    } = request;

    let baseline: Vec<(usize, &AnomalySample)> = samples
        .iter()
        .enumerate()
        .filter(|(_, sample)| {
            sample.timestamp_ms <= now_ms
                && (window_ms == 0 || sample.timestamp_ms + window_ms > now_ms)
        })
        .collect();

    let n = baseline.len() as f64;
    if baseline.is_empty() {
        return AnomalyResponse {
            mean: 0.0,
            stddev: 0.0,
            anomalies: Vec::new(),
        };
    }
    let mean = baseline.iter().map(|(_, s)| s.value).sum::<f64>() / n;
    let variance = baseline
        .iter()
        .map(|(_, s)| (s.value - mean).powi(2))
        .sum::<f64>()
        / n;
    let stddev = variance.sqrt();

    let anomalies = if stddev == 0.0 {
        Vec::new()
    } else {
        baseline
            .iter()
            .filter_map(|(index, sample)| {
                let z = (sample.value - mean) / stddev;
                if z.abs() >= min_z {
                    Some(AnomalyHit {
                        index: *index as u32,
                        value: sample.value,
                        z,
                    })
                } else {
                    None
                }
            })
            .collect()
    };

    AnomalyResponse {
        mean,
        stddev,
        anomalies,
    }
}

/// Ranking: exponential recency decay.
///
/// `score = relevance * 2^(-age / half_life_ms)` with
/// `age = now_ms.saturating_sub(updated_ms)` (an item updated after the
/// injected clock has age 0), no decay when `half_life_ms == 0`. Sort by
/// score descending, ties by id ascending (byte order) — a total order, so
/// concurrent or repeated calls cannot reorder equal scores. `limit > 0`
/// truncates.
pub fn rank(request: RankRequest) -> RankResponse {
    let RankRequest {
        items,
        now_ms,
        half_life_ms,
        limit,
    } = request;

    let mut scored: Vec<(String, f64)> = items
        .into_iter()
        .map(
            |RankItem {
                 id,
                 relevance,
                 updated_ms,
             }| {
                let age = now_ms.saturating_sub(updated_ms) as f64;
                let score = if half_life_ms == 0 {
                    relevance
                } else {
                    relevance * (2.0f64).powf(-age / half_life_ms as f64)
                };
                (id, score)
            },
        )
        .collect();

    // Sort by score descending, tie-break by id ascending: a total order.
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .expect("NaN scores are impossible: relevance comes from finite proto doubles and decay never produces NaN")
            .then_with(|| a.0.cmp(&b.0))
    });

    let hits: Vec<RankedHit> = scored
        .into_iter()
        .take(if limit == 0 {
            usize::MAX
        } else {
            limit as usize
        })
        .enumerate()
        .map(|(i, (id, score))| RankedHit {
            rank: (i + 1) as u32,
            id,
            score,
        })
        .collect();

    RankResponse { hits }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, timestamp_ms: u64) -> UsageEvent {
        UsageEvent {
            kind: kind.to_string(),
            timestamp_ms,
        }
    }

    fn sample(value: f64, timestamp_ms: u64) -> AnomalySample {
        AnomalySample {
            value,
            timestamp_ms,
        }
    }

    fn item(id: &str, relevance: f64, updated_ms: u64) -> RankItem {
        RankItem {
            id: id.to_string(),
            relevance,
            updated_ms,
        }
    }

    // ---- usage analytics ----

    #[test]
    fn analytics_counts_kinds_sorted_and_buckets_nonempty_sorted() {
        let response = usage_analytics(UsageAnalyticsRequest {
            events: vec![
                event("file.created", 1_500),
                event("search.query", 2_100),
                event("file.created", 12_000),
                event("search.query", 4_900),
                event("search.query", 100),
            ],
            bucket_ms: 10_000,
        });
        assert_eq!(response.total, 5);
        // Byte order: "file.created" < "search.query".
        assert_eq!(response.counts[0].kind, "file.created");
        assert_eq!(response.counts[0].count, 2);
        assert_eq!(response.counts[1].kind, "search.query");
        assert_eq!(response.counts[1].count, 3);
        // Buckets [0,10000) and [10000,20000); empty gaps are not reported.
        assert_eq!(response.buckets.len(), 2);
        assert_eq!(response.buckets[0].start_ms, 0);
        assert_eq!(response.buckets[0].count, 4);
        assert_eq!(response.buckets[1].start_ms, 10_000);
        assert_eq!(response.buckets[1].count, 1);
    }

    #[test]
    fn analytics_without_bucket_ms_has_no_histogram() {
        let response = usage_analytics(UsageAnalyticsRequest {
            events: vec![event("a", 1), event("a", 2)],
            bucket_ms: 0,
        });
        assert_eq!(response.total, 2);
        assert!(response.buckets.is_empty());
    }

    #[test]
    fn analytics_of_nothing_is_a_zero_answer_not_an_error() {
        let response = usage_analytics(UsageAnalyticsRequest {
            events: vec![],
            bucket_ms: 1_000,
        });
        assert_eq!(response.total, 0);
        assert!(response.counts.is_empty());
        assert!(response.buckets.is_empty());
    }

    // ---- anomaly detection ----

    #[test]
    fn anomalies_flag_only_threshold_breaches_against_the_baseline() {
        // Baseline: 10,10,10,10,30 — mean 14, population stddev 8.0,
        // z(30) = 2.0, z(10) = -0.5. With min_z 2.0, only 30 is flagged
        // (|z| >= min_z is inclusive).
        let response = detect_anomalies(AnomalyRequest {
            samples: vec![
                sample(10.0, 1),
                sample(10.0, 2),
                sample(10.0, 3),
                sample(10.0, 4),
                sample(30.0, 5),
            ],
            now_ms: 100,
            window_ms: 0,
            min_z: 2.0,
        });
        assert!((response.mean - 14.0).abs() < 1e-12);
        assert!((response.stddev - 8.0).abs() < 1e-12);
        assert_eq!(response.anomalies.len(), 1);
        assert_eq!(response.anomalies[0].index, 4);
        assert!((response.anomalies[0].z - 2.0).abs() < 1e-12);
    }

    #[test]
    fn future_samples_never_enter_the_baseline() {
        // The value 1_000.0 is stamped after the injected clock — it is not
        // an anomaly, it is not yet observable.
        let response = detect_anomalies(AnomalyRequest {
            samples: vec![sample(10.0, 1), sample(10.0, 2), sample(1_000.0, 200)],
            now_ms: 100,
            window_ms: 0,
            min_z: 2.0,
        });
        assert!((response.mean - 10.0).abs() < 1e-12);
        assert_eq!(response.stddev, 0.0);
        assert!(response.anomalies.is_empty());
    }

    #[test]
    fn window_excludes_samples_older_than_the_window() {
        // window_ms = 50 at now_ms = 100 covers (50, 100]: sample at 40 is
        // outside, sample at exactly 50 is excluded (open lower edge),
        // sample at 51 is inside.
        let response = detect_anomalies(AnomalyRequest {
            samples: vec![sample(10.0, 40), sample(10.0, 50), sample(30.0, 51)],
            now_ms: 100,
            window_ms: 50,
            min_z: 1.0,
        });
        // Baseline = {30.0} → mean 30, stddev 0, no anomalies.
        assert!((response.mean - 30.0).abs() < 1e-12);
        assert_eq!(response.stddev, 0.0);
        assert!(response.anomalies.is_empty());
    }

    #[test]
    fn zero_spread_baseline_has_no_anomalies_and_no_division() {
        let response = detect_anomalies(AnomalyRequest {
            samples: vec![sample(7.0, 1), sample(7.0, 2), sample(7.0, 3)],
            now_ms: 10,
            window_ms: 0,
            min_z: 1.0,
        });
        assert_eq!(response.mean, 7.0);
        assert_eq!(response.stddev, 0.0);
        assert!(response.anomalies.is_empty());
    }

    #[test]
    fn empty_baseline_is_a_zero_answer() {
        let response = detect_anomalies(AnomalyRequest {
            samples: vec![],
            now_ms: 10,
            window_ms: 0,
            min_z: 1.0,
        });
        assert_eq!(response.mean, 0.0);
        assert_eq!(response.stddev, 0.0);
        assert!(response.anomalies.is_empty());
    }

    /// Fake-clock determinism (spec D4 acceptance): the same scenario under
    /// the same injected clock yields identical results — asserted bitwise
    /// — and an advanced clock yields the documented different result (the
    /// future spike becomes observable and the flagged index moves).
    #[test]
    fn same_fake_clock_is_bitwise_identical_advanced_clock_differs() {
        let make = |now_ms| AnomalyRequest {
            samples: vec![
                sample(10.0, 100),
                sample(10.0, 200),
                sample(10.0, 300),
                sample(10.0, 400),
                sample(10.0, 500),
                sample(10.0, 600),
                sample(30.0, 700),
                sample(1_000.0, 5_000),
            ],
            now_ms,
            window_ms: 0,
            min_z: 2.0,
        };

        let first = detect_anomalies(make(1_000));
        let second = detect_anomalies(make(1_000));
        // Bitwise identity, not tolerance: pure function of the request.
        assert_eq!(first.mean.to_bits(), second.mean.to_bits());
        assert_eq!(first.stddev.to_bits(), second.stddev.to_bits());
        assert_eq!(first.anomalies, second.anomalies);
        // At now_ms = 1_000 the 1_000.0 spike is in the future. Baseline
        // {10×6, 30}: mean ≈ 14.29, stddev ≈ 7.14, so z(30) ≈ 2.20 ≥ 2.0 —
        // the 30.0 sample is the one flagged anomaly.
        assert_eq!(first.anomalies.len(), 1);
        assert_eq!(first.anomalies[0].index, 6);

        // Advance the clock: the spike joins the baseline {10×6, 30, 1000},
        // mean ≈ 136.25, stddev ≈ 326.5, so z(1000) ≈ 2.65 ≥ 2.0 while the
        // 30.0 sample sinks below the threshold — the documented different
        // result.
        let advanced = detect_anomalies(make(6_000));
        assert_ne!(advanced.mean, first.mean);
        assert_eq!(advanced.anomalies.len(), 1);
        assert_eq!(advanced.anomalies[0].index, 7);
        assert!((advanced.anomalies[0].value - 1_000.0).abs() < 1e-9);
    }

    // ---- ranking ----

    #[test]
    fn rank_applies_recency_decay_and_orders_descending() {
        // now_ms = 10_000, half-life 1_000 ms:
        //  future: 0.3 (updated after now → age 0, no penalty)
        //  fresh:  0.5 * 2^(-1000/1000)   = 0.25
        //  stale:  1.0 * 2^(-9000/1000)   = 0.001953125
        let response = rank(RankRequest {
            items: vec![
                item("stale", 1.0, 1_000),
                item("fresh", 0.5, 9_000),
                item("future", 0.3, 20_000),
            ],
            now_ms: 10_000,
            half_life_ms: 1_000,
            limit: 0,
        });
        let ids: Vec<&str> = response.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec!["future", "fresh", "stale"]);
        assert!((response.hits[0].score - 0.3).abs() < 1e-12);
        assert!((response.hits[2].score - 0.001953125).abs() < 1e-12);
        assert_eq!(response.hits[0].rank, 1);
        assert_eq!(response.hits[2].rank, 3);
    }

    #[test]
    fn rank_ties_break_by_id_ascending() {
        let response = rank(RankRequest {
            items: vec![item("b", 0.5, 0), item("a", 0.5, 0), item("c", 0.5, 0)],
            now_ms: 100,
            half_life_ms: 0,
            limit: 0,
        });
        let ids: Vec<&str> = response.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b", "c"]);
    }

    #[test]
    fn rank_limit_truncates_and_zero_means_all() {
        let items: Vec<RankItem> = (0..5)
            .map(|i| item(&format!("item-{i}"), i as f64 * 0.1, 0))
            .collect();
        let all = rank(RankRequest {
            items: items.clone(),
            now_ms: 0,
            half_life_ms: 0,
            limit: 0,
        });
        assert_eq!(all.hits.len(), 5);

        let truncated = rank(RankRequest {
            items,
            now_ms: 0,
            half_life_ms: 0,
            limit: 2,
        });
        assert_eq!(truncated.hits.len(), 2);
        assert_eq!(truncated.hits[0].id, "item-4");
    }

    /// Same fake clock → bitwise-identical ranking; a different half-life
    /// is the documented different result (decay changes the order).
    #[test]
    fn rank_is_bitwise_deterministic_under_one_clock() {
        let make = |half_life_ms| RankRequest {
            items: vec![item("a", 0.9, 500), item("b", 0.4, 4_000)],
            now_ms: 5_000,
            half_life_ms,
            limit: 0,
        };
        let first = rank(make(1_000));
        let second = rank(make(1_000));
        assert_eq!(first.hits, second.hits);

        // No decay: "a" (0.9) still wins, but its score differs bitwise.
        let no_decay = rank(make(0));
        assert_eq!(no_decay.hits[0].id, "a");
        assert_ne!(
            no_decay.hits[0].score.to_bits(),
            first.hits[0].score.to_bits()
        );
    }
}

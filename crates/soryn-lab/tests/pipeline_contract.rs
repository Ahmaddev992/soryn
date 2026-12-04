//! Wire contract for the D4 pipelines (spec art_oGldoTy8): the typed client
//! against the in-process mock, which serves the same reference
//! implementations the Julia sidecar mirrors. Default CI runs this
//! Julia-free (house rule); the real-Julia round-trip is the opt-in
//! `julia_roundtrip` test.

use std::time::Duration;

use soryn_ipc::labpb::lab::AnomalyRequest;
use soryn_ipc::labpb::lab::AnomalySample;
use soryn_ipc::labpb::lab::RankItem;
use soryn_ipc::labpb::lab::RankRequest;
use soryn_ipc::labpb::lab::UsageAnalyticsRequest;
use soryn_ipc::labpb::lab::UsageEvent;
use soryn_lab::mock::serve_mock;
use soryn_lab::SidecarConfig;
use soryn_lab::SidecarEndpoint;
use soryn_lab::SidecarHost;

async fn mock_client() -> (soryn_lab::LabClient, SidecarEndpoint) {
    let endpoint = serve_mock(Duration::from_millis(0)).await;
    let host = SidecarHost::new(SidecarConfig::new(endpoint.clone()));
    let client = host.connect().await.expect("mock becomes healthy");
    (client, endpoint)
}

fn event(kind: &str, timestamp_ms: u64) -> UsageEvent {
    UsageEvent {
        kind: kind.to_string(),
        timestamp_ms,
    }
}

#[tokio::test]
async fn usage_analytics_round_trips_over_the_wire() {
    let (client, endpoint) = mock_client().await;
    let response = client
        .usage_analytics(UsageAnalyticsRequest {
            events: vec![
                event("file.created", 1_500),
                event("search.query", 2_100),
                event("file.created", 12_000),
            ],
            bucket_ms: 10_000,
        })
        .await
        .expect("analytics rpc");
    assert_eq!(response.total, 3);
    assert_eq!(response.counts[0].kind, "file.created");
    assert_eq!(response.counts[0].count, 2);
    assert_eq!(response.buckets.len(), 2);
    let _ = std::fs::remove_file(match endpoint {
        SidecarEndpoint::UnixSocket(path) => path,
        SidecarEndpoint::Tcp(_) => unreachable!("mock serves on uds"),
        SidecarEndpoint::NamedPipe(_) => unreachable!("mock serves on uds"),
    });
}

/// Fake-clock determinism over the wire (spec D4 acceptance): the same
/// seeded request twice yields identical results; the advanced clock yields
/// the documented different result — the spike sample becomes observable
/// and the flagged index moves.
#[tokio::test]
async fn anomaly_detection_is_deterministic_under_one_injected_clock() {
    let (client, endpoint) = mock_client().await;
    let make = |now_ms| AnomalyRequest {
        samples: vec![
            AnomalySample {
                value: 10.0,
                timestamp_ms: 100,
            },
            AnomalySample {
                value: 10.0,
                timestamp_ms: 200,
            },
            AnomalySample {
                value: 10.0,
                timestamp_ms: 300,
            },
            AnomalySample {
                value: 10.0,
                timestamp_ms: 400,
            },
            AnomalySample {
                value: 10.0,
                timestamp_ms: 500,
            },
            AnomalySample {
                value: 10.0,
                timestamp_ms: 600,
            },
            AnomalySample {
                value: 30.0,
                timestamp_ms: 700,
            },
            AnomalySample {
                value: 1_000.0,
                timestamp_ms: 5_000,
            },
        ],
        now_ms,
        window_ms: 0,
        min_z: 2.0,
    };

    let first = client
        .detect_anomalies(make(1_000))
        .await
        .expect("first run");
    let second = client
        .detect_anomalies(make(1_000))
        .await
        .expect("second run");
    // Identical under one clock — bitwise on the summary statistics.
    assert_eq!(first.mean.to_bits(), second.mean.to_bits());
    assert_eq!(first.stddev.to_bits(), second.stddev.to_bits());
    assert_eq!(first.anomalies, second.anomalies);
    // The 1_000.0 spike is future at now_ms = 1_000; baseline {10×6, 30}
    // flags exactly the 30.0 sample (z ≈ 2.20).
    assert_eq!(first.anomalies.len(), 1);
    assert_eq!(first.anomalies[0].index, 6);

    let advanced = client
        .detect_anomalies(make(6_000))
        .await
        .expect("advanced-clock run");
    // Documented different result: the spike joins the baseline and
    // becomes the flagged sample; the 30.0 sinks below the threshold.
    assert_ne!(advanced.mean, first.mean);
    assert_eq!(advanced.anomalies.len(), 1);
    assert_eq!(advanced.anomalies[0].index, 7);
    let _ = std::fs::remove_file(match endpoint {
        SidecarEndpoint::UnixSocket(path) => path,
        SidecarEndpoint::Tcp(_) => unreachable!("mock serves on uds"),
        SidecarEndpoint::NamedPipe(_) => unreachable!("mock serves on uds"),
    });
}

#[tokio::test]
async fn ranking_round_trips_with_decay_ties_and_limit() {
    let (client, endpoint) = mock_client().await;
    let item = |id: &str, relevance: f64, updated_ms: u64| RankItem {
        id: id.to_string(),
        relevance,
        updated_ms,
    };
    let response = client
        .rank(RankRequest {
            items: vec![
                item("stale", 1.0, 1_000),
                item("fresh", 0.5, 9_000),
                item("tie-b", 0.5, 10_000),
                item("tie-a", 0.5, 10_000),
            ],
            now_ms: 10_000,
            half_life_ms: 1_000,
            limit: 3,
        })
        .await
        .expect("rank rpc");
    let ids: Vec<&str> = response.hits.iter().map(|h| h.id.as_str()).collect();
    // tie-a/tie-b (0.5, age 0, tie broken by id) > fresh (0.25) > stale
    // (0.001953125), truncated to limit 3.
    assert_eq!(ids, vec!["tie-a", "tie-b", "fresh"]);
    assert!((response.hits[2].score - 0.25).abs() < 1e-12);
    let _ = std::fs::remove_file(match endpoint {
        SidecarEndpoint::UnixSocket(path) => path,
        SidecarEndpoint::Tcp(_) => unreachable!("mock serves on uds"),
        SidecarEndpoint::NamedPipe(_) => unreachable!("mock serves on uds"),
    });
}

/// 0.3 stage-3 D3.1: the additive timing-anomalies rpc over the same wire.
/// The mock serves the same reference implementation the Julia mirror
/// mirrors, so a green run here is the parity baseline for the per-backend
/// round trips.
#[tokio::test]
async fn timing_anomalies_round_trips_over_the_wire() {
    let (client, endpoint) = mock_client().await;
    let make = |now_ms| soryn_ipc::labpb::lab::TimingAnomaliesRequest {
        events: vec![
            event("a", 1_000),
            event("a", 3_000),
            event("a", 5_000),
            event("a", 7_000),
            event("a", 40_000),
            event("b", 2_000),
            event("b", 4_000),
        ],
        now_ms,
        min_z: 1.5,
    };

    let first = client
        .timing_anomalies(make(10_000))
        .await
        .expect("first run");
    let second = client
        .timing_anomalies(make(10_000))
        .await
        .expect("second run");
    assert_eq!(first, second);
    // Kind "a": gaps {2_000, 2_000, 2_000} — zero spread, no hits, mean
    // exactly 2_000. Kind "b": one gap of 2_000, no gap sequence stats.
    assert_eq!(first.kinds.len(), 2);
    assert_eq!(first.kinds[0].kind, "a");
    assert_eq!(first.kinds[0].gap_stddev_ms.to_bits(), 0);
    assert!(first.kinds[0].hits.is_empty());
    assert_eq!(first.kinds[1].kind, "b");
    assert_eq!(first.kinds[1].gap_count, 1);

    let advanced = client
        .timing_anomalies(make(40_000))
        .await
        .expect("advanced-clock run");
    // Documented different result: the 40_000 occurrence becomes
    // observable and its 33_000 gap flags (z ≈ 1.73 ≥ 1.5), pointing at
    // request index 4.
    assert_ne!(
        advanced.kinds[0].gap_mean_ms.to_bits(),
        first.kinds[0].gap_mean_ms.to_bits()
    );
    assert_eq!(advanced.kinds[0].hits.len(), 1);
    assert_eq!(advanced.kinds[0].hits[0].gap_ms, 33_000);
    assert_eq!(advanced.kinds[0].hits[0].event_index, 4);
    let _ = std::fs::remove_file(match endpoint {
        SidecarEndpoint::UnixSocket(path) => path,
        SidecarEndpoint::Tcp(_) => unreachable!("mock serves on uds"),
        SidecarEndpoint::NamedPipe(_) => unreachable!("mock serves on uds"),
    });
}

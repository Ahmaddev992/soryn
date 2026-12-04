//! Mojo experimental backend contract test (0.3 stage-3 D3.1/D3.2,
//! `--features mojo`).
//!
//! The Mojo toolchain cannot run in CI (Linux-only, no Windows target, no
//! CI runner), so the contract is proven against the in-process mock
//! standing in for a Mojo-compiled sidecar: a `MojoLab` backend must answer
//! the pipeline rpcs — the 0.3 stage-3 timing-anomalies addition included —
//! with the same semantics as any other backend on the `soryn.lab.v1`
//! contract, and its spawn contract must name the expected binary and
//! services. Default CI never compiles this file.

#![cfg(feature = "mojo")]

use std::time::Duration;

use soryn_ipc::labpb::lab::AnomalyRequest;
use soryn_ipc::labpb::lab::AnomalySample;
use soryn_ipc::labpb::lab::RankItem;
use soryn_ipc::labpb::lab::RankRequest;
use soryn_ipc::labpb::lab::TimingAnomaliesRequest;
use soryn_ipc::labpb::lab::UsageAnalyticsRequest;
use soryn_ipc::labpb::lab::UsageEvent;
use soryn_lab::capability::LabBackend;
use soryn_lab::mock::serve_mock;
use soryn_lab::mojo::MojoLab;
use soryn_lab::SidecarConfig;
use soryn_lab::SidecarEndpoint;
use soryn_lab::SidecarHost;

async fn mojo_backend() -> (MojoLab, SidecarEndpoint) {
    let endpoint = serve_mock(Duration::from_millis(0)).await;
    let host = SidecarHost::new(SidecarConfig::new(endpoint.clone()));
    (MojoLab::new(std::sync::Arc::new(host)), endpoint)
}

#[tokio::test]
async fn mojo_backend_serves_the_three_pipelines_over_the_contract() {
    let (backend, endpoint) = mojo_backend().await;

    let analytics = backend
        .usage_analytics(UsageAnalyticsRequest {
            events: vec![
                UsageEvent {
                    kind: "a".into(),
                    timestamp_ms: 100,
                },
                UsageEvent {
                    kind: "b".into(),
                    timestamp_ms: 200,
                },
                UsageEvent {
                    kind: "a".into(),
                    timestamp_ms: 300,
                },
            ],
            bucket_ms: 0,
        })
        .await
        .expect("mock serves analytics");
    assert_eq!(analytics.total, 3);
    assert_eq!(analytics.counts.len(), 2);

    let anomalies = backend
        .detect_anomalies(AnomalyRequest {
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
            ],
            now_ms: 1_000,
            window_ms: 0,
            min_z: 2.0,
        })
        .await
        .expect("mock serves anomaly detection");
    assert_eq!(anomalies.anomalies.len(), 1);
    assert_eq!(anomalies.anomalies[0].index, 6);

    let rank = backend
        .rank(RankRequest {
            items: vec![
                RankItem {
                    id: "a".into(),
                    relevance: 0.5,
                    updated_ms: 9_000,
                },
                RankItem {
                    id: "b".into(),
                    relevance: 1.0,
                    updated_ms: 1_000,
                },
            ],
            now_ms: 10_000,
            half_life_ms: 1_000,
            limit: 0,
        })
        .await
        .expect("mock serves ranking");
    assert_eq!(rank.hits.len(), 2);
    assert_eq!(rank.hits[0].id, "a");

    // 0.3 stage-3 D3.1: the additive timing-anomalies rpc answers through
    // the same backend seam — the numerical pipeline a Mojo sidecar would
    // compute over the same event stream, same injected clock.
    let timings = backend
        .timing_anomalies(TimingAnomaliesRequest {
            events: vec![
                UsageEvent {
                    kind: "a".into(),
                    timestamp_ms: 1_000,
                },
                UsageEvent {
                    kind: "a".into(),
                    timestamp_ms: 3_000,
                },
                UsageEvent {
                    kind: "a".into(),
                    timestamp_ms: 5_000,
                },
                UsageEvent {
                    kind: "a".into(),
                    timestamp_ms: 7_000,
                },
                UsageEvent {
                    kind: "a".into(),
                    timestamp_ms: 40_000,
                },
            ],
            now_ms: 40_000,
            min_z: 1.5,
        })
        .await
        .expect("mock serves timing anomalies");
    assert_eq!(timings.kinds.len(), 1);
    assert_eq!(timings.kinds[0].kind, "a");
    assert_eq!(timings.kinds[0].gap_count, 4);
    assert_eq!(timings.kinds[0].hits.len(), 1);
    assert_eq!(timings.kinds[0].hits[0].gap_ms, 33_000);
    assert_eq!(timings.kinds[0].hits[0].event_index, 4);

    let _ = std::fs::remove_file(match endpoint {
        SidecarEndpoint::UnixSocket(path) => path,
        SidecarEndpoint::Tcp(_) => unreachable!("mock serves on uds"),
        SidecarEndpoint::NamedPipe(_) => unreachable!("mock serves on uds"),
    });
}

/// Parity across backends: the same `TimingAnomalies` request answered
/// through the Mojo-backed `LabBackend` trait object and the in-process
/// `LocalLab` must produce identical responses — the contract is the
/// reference implementation every sidecar mirrors (the stage-3 proof that
/// the seam generalizes; the real Mojo binary is owner-run evidence).
#[tokio::test]
async fn mojo_backend_parity_with_the_reference_implementation_on_timing_anomalies() {
    let (backend, endpoint) = mojo_backend().await;
    let mojo: std::sync::Arc<dyn LabBackend> = std::sync::Arc::new(backend);
    let local: std::sync::Arc<dyn LabBackend> = std::sync::Arc::new(soryn_lab::LocalLab);

    let make = || TimingAnomaliesRequest {
        events: vec![
            UsageEvent {
                kind: "a".into(),
                timestamp_ms: 1_000,
            },
            UsageEvent {
                kind: "a".into(),
                timestamp_ms: 3_000,
            },
            UsageEvent {
                kind: "a".into(),
                timestamp_ms: 5_000,
            },
            UsageEvent {
                kind: "a".into(),
                timestamp_ms: 7_000,
            },
            UsageEvent {
                kind: "a".into(),
                timestamp_ms: 40_000,
            },
            UsageEvent {
                kind: "b".into(),
                timestamp_ms: 2_000,
            },
            UsageEvent {
                kind: "b".into(),
                timestamp_ms: 4_000,
            },
        ],
        now_ms: 40_000,
        min_z: 1.5,
    };

    let mojo_answer = mojo
        .timing_anomalies(make())
        .await
        .expect("mojo-backed answer");
    let local_answer = local
        .timing_anomalies(make())
        .await
        .expect("reference answer");
    assert_eq!(mojo_answer, local_answer);
    // And the flagged gap points back through the request list.
    assert_eq!(mojo_answer.kinds[0].hits[0].gap_ms, 33_000);
    assert_eq!(mojo_answer.kinds[0].hits[0].event_index, 4);

    let _ = std::fs::remove_file(match endpoint {
        SidecarEndpoint::UnixSocket(path) => path,
        SidecarEndpoint::Tcp(_) => unreachable!("mock serves on uds"),
        SidecarEndpoint::NamedPipe(_) => unreachable!("mock serves on uds"),
    });
}

#[tokio::test]
async fn mojo_spawn_contract_matches_the_julia_sidecar_interface() {
    let (backend, endpoint) = mojo_backend().await;
    let contract = backend.spawn_contract();
    assert_eq!(contract.binary, "soryn_lab_mojo");
    assert_eq!(
        contract.services,
        &["soryn.lab.v1.Lab", "grpc.health.v1.Health"]
    );
    let _ = std::fs::remove_file(match endpoint {
        SidecarEndpoint::UnixSocket(path) => path,
        SidecarEndpoint::Tcp(_) => unreachable!("mock serves on uds"),
        SidecarEndpoint::NamedPipe(_) => unreachable!("mock serves on uds"),
    });
}

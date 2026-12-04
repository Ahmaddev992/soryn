//! Mojo real-sidecar round trip (0.3 stage-3 D3.1, opt-in, `--features mojo`).
//!
//! Skipped unless a Mojo-compiled `soryn_lab_mojo` sidecar is running and
//! `SORYN_MOJO_LAB_ENDPOINT` names it (e.g. `127.0.0.1:9002`). Run
//! instructions: `lab/mojo/README.md` ("Owner-run validation"). Default CI
//! never installs Mojo — the jobs stay Mojo-free (house rule); this test is
//! the owner-run evidence vehicle, exactly as `julia_roundtrip.rs` is for
//! the Julia sidecar.
//!
//! Contract assertions, in the house parity discipline: structure and
//! counts compare exactly (kinds in byte order, gap counts, hit indices and
//! gaps); float statistics compare with a tolerance across toolchains
//! (libm differs), except the zero-spread degenerate case which must be
//! exactly 0.0 on both sides.

#![cfg(feature = "mojo")]

use std::time::Duration;

use soryn_ipc::labpb::lab::TimingAnomaliesRequest;
use soryn_ipc::labpb::lab::UsageAnalyticsRequest;
use soryn_ipc::labpb::lab::UsageEvent;
use soryn_lab::pipelines;
use soryn_lab::Phase;
use soryn_lab::SidecarConfig;
use soryn_lab::SidecarEndpoint;
use soryn_lab::SidecarHost;

#[tokio::test]
async fn mojo_sidecar_round_trips_the_contract_including_timing_anomalies() {
    let Some(addr) = std::env::var("SORYN_MOJO_LAB_ENDPOINT").ok() else {
        eprintln!(
            "skipping: SORYN_MOJO_LAB_ENDPOINT is not set. Build and start the \
             Mojo sidecar per lab/mojo/README.md and point the variable at it \
             (e.g. 127.0.0.1:9002)."
        );
        return;
    };
    let parsed: std::net::SocketAddr = addr
        .parse()
        .expect("SORYN_MOJO_LAB_ENDPOINT parses as host:port");

    let host = SidecarHost::new(
        SidecarConfig::new(SidecarEndpoint::Tcp(parsed)).with_init_budget(Duration::from_secs(60)),
    );
    let client = host.connect().await.expect("Mojo sidecar becomes ready");
    assert_eq!(host.phase(), Phase::Ready);

    // Echo round-trip: the D1 transport probe first — a sidecar that cannot
    // echo cannot be trusted with pipelines.
    let response = client.echo("hello from tonic").await.expect("echo works");
    assert_eq!(response.payload, "hello from tonic");
    assert!(response.sequence >= 1, "sidecar assigns monotonic sequence");

    // Usage analytics smoke: exact counts, byte-order kinds.
    let analytics = client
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
        .expect("Mojo analytics rpc");
    assert_eq!(analytics.total, 3);
    assert_eq!(analytics.counts[0].kind, "a");
    assert_eq!(analytics.counts[0].count, 2);
    assert_eq!(analytics.counts[1].kind, "b");
    assert_eq!(analytics.counts[1].count, 1);

    // Timing anomalies (the stage-3 pipeline): the Mojo answer must match
    // the reference implementation — structure exactly, statistics within
    // cross-toolchain tolerance, degenerate zero spread exactly zero.
    let request = TimingAnomaliesRequest {
        events: vec![
            event("a", 1_000),
            event("a", 3_000),
            event("a", 5_000),
            event("a", 7_000),
            event("a", 40_000),
            event("b", 2_000),
            event("b", 4_000),
            event("b", 6_000),
        ],
        now_ms: 40_000,
        min_z: 1.5,
    };
    let mojo_answer = client
        .timing_anomalies(request.clone())
        .await
        .expect("Mojo timing-anomalies rpc");
    let reference = pipelines::timing_anomalies(request);

    assert_eq!(mojo_answer.kinds.len(), reference.kinds.len());
    for (mojo_kind, reference_kind) in mojo_answer.kinds.iter().zip(reference.kinds.iter()) {
        assert_eq!(mojo_kind.kind, reference_kind.kind);
        assert_eq!(mojo_kind.gap_count, reference_kind.gap_count);
        assert_eq!(mojo_kind.hits.len(), reference_kind.hits.len());
        if mojo_kind.gap_stddev_ms == 0.0 {
            // Degenerate: exact zero on both sides, no division anywhere.
            assert_eq!(reference_kind.gap_stddev_ms, 0.0);
        } else {
            assert!(
                (mojo_kind.gap_mean_ms - reference_kind.gap_mean_ms).abs()
                    < mojo_kind.gap_mean_ms.abs() * 1e-9 + 1e-6
            );
            assert!(
                (mojo_kind.gap_stddev_ms - reference_kind.gap_stddev_ms).abs()
                    < mojo_kind.gap_stddev_ms.abs() * 1e-9 + 1e-6
            );
        }
        for (mojo_hit, reference_hit) in mojo_kind.hits.iter().zip(reference_kind.hits.iter()) {
            assert_eq!(mojo_hit.event_index, reference_hit.event_index);
            assert_eq!(mojo_hit.gap_ms, reference_hit.gap_ms);
            assert!((mojo_hit.z - reference_hit.z).abs() < 1e-6);
        }
    }
    // The known scenario: kind "a" flags exactly its 33_000 gap.
    assert_eq!(mojo_answer.kinds[0].hits.len(), 1);
    assert_eq!(mojo_answer.kinds[0].hits[0].gap_ms, 33_000);
    assert_eq!(mojo_answer.kinds[0].hits[0].event_index, 4);

    // Bounded-drain shutdown under the supervised host: the sidecar
    // terminates cleanly and the host reports the final phase.
    host.shutdown().await;
    assert_eq!(host.phase(), Phase::ShutDown);
}

fn event(kind: &str, timestamp_ms: u64) -> UsageEvent {
    UsageEvent {
        kind: kind.to_string(),
        timestamp_ms,
    }
}

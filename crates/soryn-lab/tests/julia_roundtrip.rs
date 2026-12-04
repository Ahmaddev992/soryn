//! Julia gRPC interop spike (spec D1, opt-in).
//!
//! Skipped unless a Julia spike server is running and
//! `SORYN_JULIA_LAB_ENDPOINT` names it (e.g. `127.0.0.1:9001`). Run
//! instructions: `soryn/lab/julia/README.md`. Default CI never installs
//! Julia — the ubuntu job stays Julia-free (house rule).

use std::time::Duration;

use soryn_ipc::labpb::lab::UsageAnalyticsRequest;
use soryn_ipc::labpb::lab::UsageEvent;
use soryn_ipc::labpb::lab::UsageTimingsRequest;
use soryn_lab::error::LabError;
use soryn_lab::Phase;
use soryn_lab::SidecarConfig;
use soryn_lab::SidecarEndpoint;
use soryn_lab::SidecarHost;

#[tokio::test]
async fn julia_sidecar_round_trips_echo_and_typed_errors() {
    let Some(addr) = std::env::var("SORYN_JULIA_LAB_ENDPOINT").ok() else {
        eprintln!(
            "skipping: SORYN_JULIA_LAB_ENDPOINT is not set. Start the Julia spike \
             server per soryn/lab/julia/README.md and point the variable at it \
             (e.g. 127.0.0.1:9001)."
        );
        return;
    };
    let parsed: std::net::SocketAddr = addr
        .parse()
        .expect("SORYN_JULIA_LAB_ENDPOINT parses as host:port");

    let host = SidecarHost::new(
        SidecarConfig::new(SidecarEndpoint::Tcp(parsed)).with_init_budget(Duration::from_secs(60)),
    );
    let client = host.connect().await.expect("Julia sidecar becomes ready");
    assert_eq!(host.phase(), Phase::Ready);

    // Echo round-trip.
    let response = client.echo("hello from tonic").await.expect("echo works");
    assert_eq!(response.payload, "hello from tonic");
    assert!(response.sequence >= 1, "sidecar assigns monotonic sequence");

    // Typed error mapping: the Julia handler fails the call with
    // INVALID_ARGUMENT and the client maps it to a structured Rpc error.
    let error = client
        .echo_failing("bad", "INVALID_ARGUMENT")
        .await
        .expect_err("spike server fails on demand");
    assert_eq!(error.kind(), "rpc");
    match error {
        LabError::Rpc { code, .. } => assert_eq!(code, "INVALID_ARGUMENT"),
        other => panic!("expected Rpc, got {other:?}"),
    }
}

/// One real-Julia analytics call end to end (spec D4 acceptance): the tonic
/// client drives the Julia pipeline implementation over the wire and the
/// answer matches the Rust reference semantics (counts sorted by kind,
/// non-empty buckets sorted by start). Float results compare with a
/// tolerance across toolchains; counts and ordering compare exactly.
#[tokio::test]
async fn julia_sidecar_serves_one_analytics_call_end_to_end() {
    let Some(addr) = std::env::var("SORYN_JULIA_LAB_ENDPOINT").ok() else {
        eprintln!("skipping: SORYN_JULIA_LAB_ENDPOINT is not set.");
        return;
    };
    let parsed: std::net::SocketAddr = addr
        .parse()
        .expect("SORYN_JULIA_LAB_ENDPOINT parses as host:port");

    let host = SidecarHost::new(
        SidecarConfig::new(SidecarEndpoint::Tcp(parsed)).with_init_budget(Duration::from_secs(60)),
    );
    let client = host.connect().await.expect("Julia sidecar becomes ready");

    let event = |kind: &str, timestamp_ms: u64| UsageEvent {
        kind: kind.to_string(),
        timestamp_ms,
    };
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
        .expect("Julia analytics rpc");

    assert_eq!(response.total, 3);
    let kinds: Vec<&str> = response.counts.iter().map(|c| c.kind.as_str()).collect();
    assert_eq!(kinds, vec!["file.created", "search.query"]);
    assert_eq!(response.counts[0].count, 2);
    assert_eq!(response.counts[1].count, 1);
    let starts: Vec<u64> = response.buckets.iter().map(|b| b.start_ms).collect();
    assert_eq!(starts, vec![0, 10_000]);
    assert_eq!(response.buckets[0].count, 2);
    assert_eq!(response.buckets[1].count, 1);
}

/// One real-Julia usage-timing call end to end (0.3 stage-2 D2.2
/// acceptance): the tonic client drives the Julia mirror of
/// `pipelines::usage_timings` over the wire and the answer matches the Rust
/// reference semantics — slowest cadence first, counts exact, float gap
/// statistics with a toolchain tolerance. Opt-in, owner-run: needs a live
/// Julia sidecar per soryn/lab/julia/README.md.
#[tokio::test]
async fn julia_sidecar_serves_one_usage_timings_call_end_to_end() {
    let Some(addr) = std::env::var("SORYN_JULIA_LAB_ENDPOINT").ok() else {
        eprintln!("skipping: SORYN_JULIA_LAB_ENDPOINT is not set.");
        return;
    };
    let parsed: std::net::SocketAddr = addr
        .parse()
        .expect("SORYN_JULIA_LAB_ENDPOINT parses as host:port");

    let host = SidecarHost::new(
        SidecarConfig::new(SidecarEndpoint::Tcp(parsed)).with_init_budget(Duration::from_secs(60)),
    );
    let client = host.connect().await.expect("Julia sidecar becomes ready");

    let event = |kind: &str, timestamp_ms: u64| UsageEvent {
        kind: kind.to_string(),
        timestamp_ms,
    };
    let response = client
        .usage_timings(UsageTimingsRequest {
            events: vec![
                event("file.open", 1_000),
                event("file.open", 3_000),
                event("file.open", 12_000),
                event("capability.scan", 500),
                event("capability.scan", 10_500),
            ],
            now_ms: 15_000,
            limit: 0,
        })
        .await
        .expect("Julia usage-timings rpc");

    // Slowest cadence first: capability.scan (gap 10_000) before file.open
    // (gaps {2_000, 9_000}, median 5_500). Counts and ordering exact; the
    // float median compares with a tolerance across libm toolchains.
    assert_eq!(response.kinds.len(), 2);
    assert_eq!(response.kinds[0].kind, "capability.scan");
    assert_eq!(response.kinds[0].count, 2);
    assert_eq!(response.kinds[0].last_ms, 10_500);
    assert_eq!(response.kinds[0].gap_min_ms, 10_000);
    assert_eq!(response.kinds[0].gap_max_ms, 10_000);
    assert_eq!(response.kinds[1].kind, "file.open");
    assert_eq!(response.kinds[1].count, 3);
    assert_eq!(response.kinds[1].last_ms, 12_000);
    assert_eq!(response.kinds[1].gap_min_ms, 2_000);
    assert!((response.kinds[1].gap_median_ms - 5_500.0).abs() < 1e-9);
    assert!((response.kinds[1].gap_p90_ms - 9_000.0).abs() < 1e-9);
    assert_eq!(response.kinds[1].gap_max_ms, 9_000);
}

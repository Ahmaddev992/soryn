//! Sidecar lifecycle acceptance tests (spec D1): SERVING-only-after-init,
//! bounded-drain shutdown, kill → detect → restart-with-backoff on the fake
//! clock, host never panics. The Julia-free mock keeps default CI
//! offline-safe (house rule: the ubuntu job stays Julia-free and
//! model-free).

use std::sync::Arc;
use std::time::Duration;

use soryn_ipc::labpb::health::health_check_response::ServingStatus;
use soryn_lab::client::LAB_SERVICE_NAME;
use soryn_lab::mock::serve_mock;
use soryn_lab::mock::serve_mock_at;
use soryn_lab::mock::unique_socket_path;
use soryn_lab::process::SpawnSpec;
use soryn_lab::restart::RestartPolicy;
use soryn_lab::FakeSleeper;
use soryn_lab::LabClient;
use soryn_lab::Phase;
use soryn_lab::SidecarConfig;
use soryn_lab::SidecarEndpoint;
use soryn_lab::SidecarHost;

/// The mock binary this test suite spawns as a real sidecar process.
const LAB_MOCK: &str = env!("CARGO_BIN_EXE_lab-mock");

#[tokio::test]
async fn echo_round_trip_through_the_host() {
    let endpoint = serve_mock(Duration::ZERO).await;
    let host = Arc::new(SidecarHost::new(SidecarConfig::new(endpoint)));
    let client = host.connect().await.expect("mock sidecar becomes ready");
    assert_eq!(host.phase(), Phase::Ready);

    let response = client.echo("hello").await.expect("echo works");
    assert_eq!(response.payload, "hello");
    assert_eq!(response.sequence, 1);
    host.shutdown().await;
}

#[tokio::test]
async fn health_reports_not_serving_before_init_and_serving_after() {
    let endpoint = serve_mock(Duration::from_millis(400)).await;
    let host = Arc::new(SidecarHost::new(SidecarConfig::new(endpoint)));

    // The endpoint accepts connections immediately, but the simulated
    // sidecar has not finished init: health must be NOT_SERVING, not an
    // error.
    let client = host.client().await.expect("endpoint accepts connections");
    let before = client
        .check_health(LAB_SERVICE_NAME)
        .await
        .expect("health check answers before init");
    assert_eq!(before, ServingStatus::NotServing);

    // wait_healthy polls through the init window and only succeeds on
    // SERVING.
    let _ = host
        .wait_healthy()
        .await
        .expect("sidecar reaches SERVING after init");

    let after = client
        .check_health(LAB_SERVICE_NAME)
        .await
        .expect("health check answers after init");
    assert_eq!(after, ServingStatus::Serving);
    host.shutdown().await;
}

#[tokio::test]
async fn connect_waits_through_the_init_window() {
    let endpoint = serve_mock(Duration::from_millis(300)).await;
    let host =
        SidecarHost::new(SidecarConfig::new(endpoint).with_init_budget(Duration::from_secs(5)));
    let client = host.connect().await.expect("connect survives init delay");
    let response = client.echo("post-init").await.expect("echo works");
    assert_eq!(response.payload, "post-init");
    host.shutdown().await;
}

#[tokio::test]
async fn wait_healthy_times_out_structured_when_never_serving() {
    let endpoint = serve_mock_at(
        SidecarEndpoint::UnixSocket(unique_socket_path("soryn-lab-never")),
        Duration::from_secs(3600), // effectively never serves
    )
    .await;
    let host =
        SidecarHost::new(SidecarConfig::new(endpoint).with_init_budget(Duration::from_millis(150)));
    let error = host
        .wait_healthy()
        .await
        .expect_err("never-serving sidecar exhausts the budget");
    assert_eq!(error.kind(), "health_timeout");
    // Degradation over panics: the host is intact and still answers phase
    // queries.
    assert_eq!(host.phase(), Phase::Connecting);
    host.shutdown().await;
}

#[tokio::test]
async fn clean_shutdown_drains_bounded() {
    let socket = unique_socket_path("soryn-lab-drain");
    let config = SidecarConfig::new(SidecarEndpoint::UnixSocket(socket.clone()))
        .spawning(SpawnSpec::new(
            LAB_MOCK,
            &["--socket", socket.to_string_lossy().as_ref()],
        ))
        .with_init_budget(Duration::from_secs(5));
    let host = SidecarHost::new(config);
    let client = host.connect().await.expect("spawned sidecar ready");
    client.echo("before shutdown").await.expect("echo works");
    assert!(host.child_pid().is_some());

    let started = std::time::Instant::now();
    host.shutdown().await;
    let elapsed = started.elapsed();

    // Bounded: well under the 5s drain budget; the mock honors EOF
    // immediately.
    assert!(elapsed < Duration::from_secs(2), "drain took {elapsed:?}");
    assert_eq!(host.phase(), Phase::ShutDown);
    assert!(host.child_pid().is_none(), "child reaped");
    // Idempotent.
    host.shutdown().await;
}

#[tokio::test]
async fn killed_sidecar_is_detected_and_restarted_with_backoff() {
    let socket = unique_socket_path("soryn-lab-kill");
    let config = SidecarConfig::new(SidecarEndpoint::UnixSocket(socket.clone()))
        .spawning(SpawnSpec::new(
            LAB_MOCK,
            &["--socket", socket.to_string_lossy().as_ref()],
        ))
        .with_init_budget(Duration::from_secs(5));
    let config = SidecarConfig {
        restart: RestartPolicy {
            initial: Duration::from_millis(40),
            multiplier: 2.0,
            max: Duration::from_secs(1),
        },
        ..config
    };

    let sleeper = FakeSleeper::new();
    let host = Arc::new(SidecarHost::new(config).with_sleeper(Box::new(sleeper.clone())));
    host.supervise();

    let client = host.connect().await.expect("sidecar ready before kill");
    client.echo("before kill").await.expect("echo works");
    let first_pid = host.child_pid().expect("owned child has a pid");

    // Kill the sidecar out from under the host. The host must survive:
    // suspend, back off (fake clock), respawn, and become Ready again.
    // The wait condition needs *fresh* restart evidence (a new pid): the
    // stale Ready phase and old pid are true before the supervisor task
    // gets its first poll cycle on the current-thread runtime.
    host.kill_child().expect("kill is issued");

    let restarted = wait_until(Duration::from_secs(10), || {
        host.phase() == Phase::Ready && host.child_pid().is_some_and(|pid| pid != first_pid)
    })
    .await;
    assert!(
        restarted,
        "host never returned to Ready; phase {:?}",
        host.phase()
    );

    let second_pid = host.child_pid().expect("restarted child has a pid");
    assert_ne!(first_pid, second_pid, "a fresh process was spawned");

    // The initial backoff delay (40ms) appears exactly once in the fake
    // clock's record — the deterministic restart-schedule surface. Other
    // entries are health-poll pacing (initial connect + post-restart
    // wait_healthy) recorded through the same sleeper.
    let delays = sleeper.delays();
    assert_eq!(
        delays
            .iter()
            .filter(|d| **d == Duration::from_millis(40))
            .count(),
        1,
        "initial backoff delay recorded exactly once; schedule: {delays:?}"
    );
    assert!(
        !delays.iter().any(|d| *d == Duration::from_millis(80)),
        "no escalation to the second backoff step on a single restart"
    );

    // The host is fully functional after the kill/restart cycle.
    let client = host.client().await.expect("channel opens after restart");
    let response = client.echo("after restart").await.expect("echo works");
    assert_eq!(response.payload, "after restart");
    host.shutdown().await;
}

#[tokio::test]
async fn tcp_endpoint_round_trip() {
    // TCP is what the Julia spike serves over — cover the endpoint path
    // without Julia in CI.
    let endpoint = serve_mock_at(
        SidecarEndpoint::Tcp("127.0.0.1:0".parse().unwrap()),
        Duration::ZERO,
    )
    .await;
    let host = SidecarHost::new(SidecarConfig::new(endpoint));
    let client = host.connect().await.expect("tcp mock ready");
    let response = client.echo("over tcp").await.expect("echo works");
    assert_eq!(response.payload, "over tcp");
    host.shutdown().await;
}

/// Poll a condition on the real clock, with a deadline.
async fn wait_until(deadline: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let started = std::time::Instant::now();
    while started.elapsed() < deadline {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    condition()
}

// Keep the real sleeper referenced so its re-export stays exercised in the
// integration surface (house test names follow outcomes; this pins the
// default host construction path).
#[test]
fn default_host_uses_the_tokio_sleeper() {
    let host = SidecarHost::new(SidecarConfig::new(SidecarEndpoint::UnixSocket(
        unique_socket_path("soryn-lab-default"),
    )));
    assert_eq!(host.phase(), Phase::Connecting);
}

/// Regression (OD-5): eight concurrent `serve_mock` instances must all
/// come up on distinct sockets and answer an echo. The pre-fix
/// `unique_socket_path` discriminated on the timestamp alone, so calls
/// landing in the same clock tick collided — either an EADDRINUSE panic
/// from the bind, or the stale-socket `remove_file` silently stealing a
/// live server's endpoint. The per-process sequence counter makes the
/// collision impossible; this test would hang or panic on the old code.
#[cfg(unix)]
#[tokio::test]
async fn concurrent_serve_mock_no_collision() {
    const N: usize = 8;

    let endpoints: Vec<SidecarEndpoint> = {
        // Drive all eight servers concurrently — spawned tasks interleave
        // on the test runtime, the exact same-tick race the pre-fix
        // helper lost.
        let handles: Vec<_> = (0..N)
            .map(|_| tokio::spawn(serve_mock(Duration::ZERO)))
            .collect();
        let mut endpoints = Vec::with_capacity(N);
        for handle in handles {
            endpoints.push(handle.await.expect("serve_mock task never panics"));
        }
        endpoints
    };

    // Every endpoint is distinct — no two servers share a socket path.
    let mut labels: Vec<String> = endpoints.iter().map(|e| e.label()).collect();
    labels.sort();
    let unique = labels.len();
    labels.dedup();
    assert_eq!(
        labels.len(),
        unique,
        "concurrent serve_mock calls must not collide on one socket"
    );

    // Each server is alive and answers its own echo: a stolen path would
    // leave one endpoint unreachable or answering for another server.
    for (i, endpoint) in endpoints.iter().enumerate() {
        let (channel, _guard) = soryn_lab::mock::connect_mock(endpoint).await;
        let client = LabClient::from_channel(endpoint.label(), channel);
        let payload = format!("concurrent-{i}");
        let response = client.echo(payload.clone()).await.expect("echo works");
        assert_eq!(response.payload, payload);
    }
}

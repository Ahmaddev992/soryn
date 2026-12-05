//! The funnel legs of the D6.5 egress audit (crates/soryn-egress/README):
//! the real transports — the lab client's `connect_channel` and the
//! broker client's `tcp_channel_once` — under the armed guard.
//!
//! These tests live on the dialing crates' own dependency ground so the
//! guard's funnel assertions cannot pass while the transports bypass
//! it: the dial count is observed through the same `guarded_dial` the
//! production sites call. Pure-local legs (the mock's UDS arm) run
//! without a socket dial at all; the refusal legs prove the audit can
//! fail.


use std::time::Duration;

use soryn_egress::{DialDecision, EgressGuard, EgressVerdict};
use soryn_ipc::{BrokerConnection, BrokerEndpoint, BrokerError};
use soryn_lab::mock::serve_mock_at;
use soryn_lab::{SidecarConfig, SidecarEndpoint, SidecarHost};

/// The guard is one process-wide tripwire and libtest runs a binary's
/// tests in parallel threads of one process, so every armed section
/// holds this lock: armed sections serialize; a violation left by a
/// concurrent test can never leak into another's verdict. Tokio's
/// Mutex because the async tests hold the guard across awaits — the
/// armed section must span the whole dial-and-verify, and the async
/// mutex parks instead of blocking a runtime thread. The one sync
/// test (suspension) enters with `blocking_lock`.
static AUDIT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The loopback TCP mock endpoint (the Julia sidecar's documented
/// local transport). `serve_mock`'s default arm is UDS; the TCP dial
/// is the funnel's audited path, so this fixture binds `127.0.0.1:0`.
async fn loopback_mock() -> SidecarEndpoint {
    serve_mock_at(
        SidecarEndpoint::Tcp("127.0.0.1:0".parse().expect("loopback addr")),
        Duration::from_millis(0),
    )
    .await
}

/// One refused egress attempt recorded by name: the deliberate-
/// violation assertion both refusal legs and the offline fixture use.
fn assert_violation_named(verdict: EgressVerdict, host: &str, port: u16) {
    match verdict {
        EgressVerdict::Violation(event) => {
            assert_eq!(event.host, host, "the first offending host is named");
            assert_eq!(event.port, port, "the offending port is named");
        }
        EgressVerdict::Clean => panic!("expected an egress violation, the audit was clean"),
    }
}

fn tcp_endpoint(addr: &str) -> SidecarEndpoint {
    SidecarEndpoint::Tcp(addr.parse().expect("a valid socket addr"))
}

#[tokio::test]
async fn lab_sidecar_dial_over_loopback_tcp_is_clean_under_the_guard() {
    let endpoint = loopback_mock().await;
    let bound = match endpoint {
        SidecarEndpoint::Tcp(addr) => addr,
        other => panic!("the fixture binds TCP, got {other:?}"),
    };
    let _lock = AUDIT_LOCK.lock().await;
    let guard = EgressGuard::arm().expect("the audit arms");
    // The REAL dial path: connect_channel — the connector the sidecar
    // host and the mock share. The armed guard must observe the dial
    // (guarded_dial called from connect_channel) and classify it
    // local, so the channel builds.
    let channel = soryn_lab::client::connect_channel(SidecarEndpoint::Tcp(bound))
        .await
        .expect("a loopback dial passes the armed guard");
    let _ = channel; // lazy; the guarded dial is the audited act
    assert!(
        EgressGuard::dials_observed() >= 1,
        "the guarded funnel must observe the sidecar dial"
    );
    assert_eq!(guard.verdict(), EgressVerdict::Clean);
    let _ = std::fs::remove_file(match endpoint {
        SidecarEndpoint::UnixSocket(path) => path,
        _ => std::path::PathBuf::new(),
    });
}

#[tokio::test]
async fn lab_sidecar_dial_to_a_public_endpoint_is_refused_and_recorded() {
    // The deliberate violation: a sidecar endpoint off the machine.
    // connect_channel must refuse before any socket exists and the
    // guard must name the endpoint.
    let _lock = AUDIT_LOCK.lock().await;
    let guard = EgressGuard::arm().expect("the audit arms");
    let error = soryn_lab::client::connect_channel(tcp_endpoint("93.184.216.34:9001"))
        .await
        .expect_err("an egress dial is refused");
    assert!(
        format!("{error}").contains("egress audit"),
        "the refusal names the audit: {error}"
    );
    assert_violation_named(guard.verdict(), "93.184.216.34", 9001);
}

#[tokio::test]
async fn lab_sidecar_uds_transport_never_dials() {
    // Pure-local: the UDS arm builds a lazy channel without any TCP
    // dial. Under the armed guard: clean, zero dials observed.
    let endpoint = soryn_lab::mock::serve_mock(Duration::from_millis(0)).await;
    let socket = match endpoint {
        SidecarEndpoint::UnixSocket(path) => path,
        other => panic!("the default mock arm is UDS, got {other:?}"),
    };
    let _lock = AUDIT_LOCK.lock().await;
    let guard = EgressGuard::arm().expect("the audit arms");
    let channel = soryn_lab::client::connect_channel(SidecarEndpoint::UnixSocket(socket.clone()))
        .await
        .expect("the uds channel builds");
    let _ = channel;
    assert_eq!(
        EgressGuard::dials_observed(),
        0,
        "a UDS transport has no TCP dial to observe"
    );
    assert_eq!(guard.verdict(), EgressVerdict::Clean);
    let _ = std::fs::remove_file(&socket);
}

#[tokio::test]
async fn broker_dial_over_loopback_tcp_is_clean_under_the_guard() {
    // The broker client's documented local transport: loopback TCP,
    // through `tcp_channel_once` (the funnel inside connect_bounded).
    // No broker is listening — the dial still counts and classifies
    // local, then the connect fails; the audit stays clean because a
    // failed local connect is not egress.
    let _lock = AUDIT_LOCK.lock().await;
    let guard = EgressGuard::arm().expect("the audit arms");
    let error = BrokerConnection::connect_bounded(
        BrokerEndpoint::Tcp("127.0.0.1:1".to_string()),
        Duration::from_millis(200),
    )
    .await
    .expect_err("nothing listens on the closed port");
    assert!(
        matches!(
            error,
            BrokerError::ConnectTimeout { .. } | BrokerError::Connect { .. }
        ),
        "a local dial failure is a connect error, not a guard refusal: {error:?}"
    );
    assert!(
        EgressGuard::dials_observed() >= 1,
        "the guarded funnel must observe the broker dial"
    );
    assert_eq!(guard.verdict(), EgressVerdict::Clean);
}

#[tokio::test]
async fn broker_dial_to_a_public_endpoint_is_refused_and_recorded() {
    // The deliberate violation, on the broker funnel: an off-machine
    // broker endpoint is refused before the socket exists, typed.
    let _lock = AUDIT_LOCK.lock().await;
    let guard = EgressGuard::arm().expect("the audit arms");
    let error = BrokerConnection::connect_bounded(
        BrokerEndpoint::Tcp("203.0.113.7:9005".to_string()),
        Duration::from_millis(200),
    )
    .await
    .expect_err("an egress dial is refused");
    assert!(
        format!("{error}").contains("egress audit"),
        "the refusal names the audit: {error}"
    );
    // Bounded retries re-dial the same endpoint; the first violation
    // is the recorded one.
    assert_violation_named(guard.verdict(), "203.0.113.7", 9005);
}

#[tokio::test]
async fn sidecar_host_connect_over_loopback_stays_clean_end_to_end() {
    // The full SidecarHost path (connect -> health -> ready) against
    // the loopback mock, under the armed guard: the audit is clean and
    // observed the dial. This is the leg a future sidecar-spawning
    // regression would trip.
    let endpoint = loopback_mock().await;
    let host = SidecarHost::new(SidecarConfig::new(endpoint.clone()));
    let _lock = AUDIT_LOCK.lock().await;
    let guard = EgressGuard::arm().expect("the audit arms");
    let client = host
        .connect()
        .await
        .expect("the loopback mock becomes healthy under the guard");
    assert_eq!(host.phase(), soryn_lab::Phase::Ready);
    let response = client
        .echo("audit")
        .await
        .expect("one RPC round-trips under the guard");
    assert_eq!(response.payload, "audit");
    assert!(EgressGuard::dials_observed() >= 1);
    assert_eq!(guard.verdict(), EgressVerdict::Clean);
    let _ = std::fs::remove_file(match endpoint {
        SidecarEndpoint::UnixSocket(path) => path,
        _ => std::path::PathBuf::new(),
    });
}

#[test]
fn dial_decision_honors_suspension_the_fixture_seam() {
    // The offline fixture's seam, exercised against the public API:
    // under an armed guard, a suspended region's dial is unobserved
    // (Unaudited) and enforcement resumes after the closure.
    let _lock = AUDIT_LOCK.blocking_lock();
    let guard = EgressGuard::arm().expect("the audit arms");
    let inside = guard.suspend(|| soryn_egress::guarded_dial("93.184.216.34", 443));
    assert_eq!(inside, DialDecision::Unaudited);
    let after = soryn_egress::guarded_dial("93.184.216.34", 443);
    assert_eq!(after, DialDecision::Refused);
    assert_violation_named(guard.verdict(), "93.184.216.34", 443);
}

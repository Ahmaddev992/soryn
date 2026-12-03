//! Real-transport integration tests for the `soryn.broker.v1` broker
//! transport (stage-3 D2 acceptance).
//!
//! The app serves on a real UDS endpoint (the ubuntu-runnable transport;
//! the named-pipe arms are compile-gated on the msvc leg), and a real
//! `broker-mock` child process connects back by name — the broker-mock →
//! app round trip the acceptance names. The health gate, the watch-rule
//! revalidation-on-reconnect rule, and the bounded connect budget each
//! get their own named test.

use std::io::Write;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use soryn_ipc::brokerpb::broker::ConnectRequest;
use soryn_ipc::brokerpb::broker::EventBatch;
use soryn_ipc::brokerpb::broker::FileAction;
use soryn_ipc::brokerpb::broker::FileEvent;
use soryn_ipc::brokerpb::broker::WatchOutcome;
use soryn_ipc::brokerpb::broker::WatchRule;
use soryn_ipc::BrokerConnection;
use soryn_ipc::BrokerEndpoint;
use soryn_ipc::BrokerError;
use soryn_ipc::BrokerHealth;
use soryn_ipc::BrokerLogEntry;
use soryn_ipc::BrokerService;
use soryn_ipc::BrokerState;
use soryn_ipc::InMemoryWatchRules;
use soryn_ipc::BROKER_SERVICE_NAME;

const BROKER_MOCK: &str = env!("CARGO_BIN_EXE_broker-mock");

/// Serve the broker transport on a fresh UDS endpoint and return the
/// endpoint plus the shared state handle. The bind has happened
/// synchronously before this returns (the PR #19 race fix).
fn serve(rules: Arc<InMemoryWatchRules>) -> (BrokerEndpoint, Arc<BrokerState>) {
    let state = Arc::new(BrokerState::new());
    let endpoint = BrokerEndpoint::UnixSocket(soryn_ipc::unique_unix_path("soryn-broker-test"));
    soryn_ipc::serve_broker_at(
        endpoint.clone(),
        BrokerService::new(state.clone(), rules),
        BrokerHealth::new(state.clone()),
    )
    .expect("uds serving works on this platform");
    (endpoint, state)
}

fn watch(id: u64) -> WatchRule {
    WatchRule {
        watch_id: id,
        path: format!("/tmp/watch-{id}"),
        subtree: true,
    }
}

fn batch(sequence: u64, watch_id: u64) -> EventBatch {
    EventBatch {
        sequence,
        events: vec![FileEvent {
            watch_id,
            path: format!("/tmp/watch-{watch_id}/note.txt"),
            action: FileAction::Modified as i32,
            timestamp_ms: sequence,
        }],
    }
}

#[tokio::test]
async fn broker_mock_round_trips_events_to_the_app() {
    let rules = Arc::new(InMemoryWatchRules::new());
    rules.grant(1);
    rules.grant(2);
    let (endpoint, state) = serve(rules.clone());

    // Spawn the real broker-mock binary as the broker: it connects back
    // by name, revalidates, and emits synthetic events.
    let mut child = Command::new(BROKER_MOCK)
        .arg("--endpoint")
        .arg(endpoint.label())
        .arg("--watch")
        .arg("1:/tmp/watch-1")
        .arg("--watch")
        .arg("2:/tmp/watch-2")
        .arg("--batches")
        .arg("3")
        .arg("--batch-size")
        .arg("2")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("broker-mock spawns");

    // Take the child's stdin: dropping it later is the shutdown request.
    let mut stdin = child.stdin.take().expect("piped stdin");

    // Wait for the events to land in the app-side log.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let accepted = state
            .log()
            .iter()
            .filter(|e| matches!(e, BrokerLogEntry::BatchAccepted { .. }))
            .count();
        if accepted >= 3 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "broker-mock events never arrived; log: {:?}",
            state.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The revalidation handshake is recorded with the broker's identity.
    assert!(state.log().iter().any(|e| matches!(
        e,
        BrokerLogEntry::Connected { client_name } if client_name == "broker-mock"
    )));
    assert_eq!(state.accepted_watch_count(), 2);

    // Shutdown: stdin EOF → the mock exits gracefully.
    let _ = stdin.write_all(b"");
    drop(stdin);
    let _ = child.wait();
    let _ = std::fs::remove_file(match &endpoint {
        BrokerEndpoint::UnixSocket(path) => path,
        _ => unreachable!("served on uds"),
    });
}

#[tokio::test]
async fn pushes_before_init_fail_typed_and_health_reports_not_serving() {
    let rules = Arc::new(InMemoryWatchRules::new());
    rules.grant(1);
    let (endpoint, state) = serve(rules.clone());
    let mut connection = BrokerConnection::connect_bounded(endpoint, Duration::from_secs(5))
        .await
        .expect("server is already bound");

    // Health gate: NOT_SERVING before any Connect — the same shared state
    // the transport's grpc.health.v1 service reads its verdict from.
    use soryn_ipc::labpb::health::health_check_response::ServingStatus;
    assert_eq!(
        state.health_status(BROKER_SERVICE_NAME),
        ServingStatus::NotServing
    );

    // Capability-plane calls fail typed until SERVING-after-init.
    let err = connection
        .push_events(batch(1, 1))
        .await
        .expect_err("push before Connect must fail");
    assert_eq!(err.kind(), "not_initialized");
    match err {
        BrokerError::NotInitialized { message } => {
            assert!(message.contains("broker.not_initialized"), "{message}");
        }
        other => panic!("expected NotInitialized, got {other:?}"),
    }
    assert_eq!(state.log().len(), 1); // only the BatchRefused entry

    // Connect (revalidates watch 1) → SERVING-after-init, pushes flow.
    let response = connection
        .connect_watches(ConnectRequest {
            client_name: "broker-mock".to_string(),
            watches: vec![watch(1)],
        })
        .await
        .expect("connect succeeds");
    assert_eq!(response.decisions[0].outcome, WatchOutcome::Accepted as i32);
    let accepted = connection
        .push_events(batch(1, 1))
        .await
        .expect("push after Connect is accepted");
    assert_eq!(accepted, 1);
    assert_eq!(state.health_status(BROKER_SERVICE_NAME), {
        use soryn_ipc::labpb::health::health_check_response::ServingStatus;
        ServingStatus::Serving
    });
}

#[tokio::test]
async fn restarted_broker_never_resurrects_a_revoked_watch() {
    let rules = Arc::new(InMemoryWatchRules::new());
    rules.grant(1);
    rules.grant(2);
    let (endpoint, state) = serve(rules.clone());

    // First broker session: both watches accepted.
    let mut first = BrokerConnection::connect_bounded(endpoint.clone(), Duration::from_secs(5))
        .await
        .expect("connect");
    let response = first
        .connect_watches(ConnectRequest {
            client_name: "broker-session-1".to_string(),
            watches: vec![watch(1), watch(2)],
        })
        .await
        .expect("first connect");
    assert!(response
        .decisions
        .iter()
        .all(|d| d.outcome == WatchOutcome::Accepted as i32));
    first.push_events(batch(1, 2)).await.expect("watch 2 flows");

    // The rule is revoked while the broker is "down".
    rules.revoke(2);
    drop(first);

    // A restarted broker re-presents both watches on reconnect: watch 2
    // comes back Revoked, never resurrected.
    let mut second = BrokerConnection::connect_bounded(endpoint, Duration::from_secs(5))
        .await
        .expect("reconnect");
    let response = second
        .connect_watches(ConnectRequest {
            client_name: "broker-session-2".to_string(),
            watches: vec![watch(1), watch(2)],
        })
        .await
        .expect("reconnect handshake");
    let outcomes: Vec<(u64, WatchOutcome)> = response
        .decisions
        .iter()
        .map(|d| {
            (
                d.watch_id,
                WatchOutcome::try_from(d.outcome).expect("known"),
            )
        })
        .collect();
    assert_eq!(
        outcomes,
        vec![(1, WatchOutcome::Accepted), (2, WatchOutcome::Revoked)]
    );

    // Pushing the revoked watch's events fails typed, fail-closed, and
    // the refusal is in the log.
    let err = second
        .push_events(batch(2, 2))
        .await
        .expect_err("revoked watch events are refused");
    assert_eq!(err.kind(), "watch_refused");
    match err {
        BrokerError::WatchRefused { message } => {
            assert!(message.contains("watch 2"), "{message}");
        }
        other => panic!("expected WatchRefused, got {other:?}"),
    }

    // The still-granted watch keeps flowing.
    let accepted = second
        .push_events(batch(2, 1))
        .await
        .expect("watch 1 flows");
    assert_eq!(accepted, 1);

    // The log carries the typed refusal trail.
    let log = state.log();
    assert!(log
        .iter()
        .any(|e| matches!(e, BrokerLogEntry::WatchRefused { watch_id: 2 })));
    assert!(log
        .iter()
        .any(|e| matches!(e, BrokerLogEntry::BatchRefused { .. })));
    assert!(log.iter().any(|e| matches!(
        e,
        BrokerLogEntry::Revalidated { refused, .. } if refused.contains(&2)
    )));
}

#[tokio::test]
async fn connect_to_a_dead_endpoint_is_bounded() {
    let missing = BrokerEndpoint::UnixSocket(soryn_ipc::unique_unix_path("soryn-broker-absent"));
    let started = Instant::now();
    let err = BrokerConnection::connect_bounded(missing.clone(), Duration::from_millis(250))
        .await
        .expect_err("nothing listens on this endpoint");
    let elapsed = started.elapsed();

    assert_eq!(err.kind(), "connect_timeout");
    match err {
        BrokerError::ConnectTimeout {
            endpoint,
            budget_secs,
            last_error,
        } => {
            assert_eq!(endpoint, missing.label());
            assert_eq!(budget_secs, 0);
            assert!(
                !last_error.is_empty(),
                "the last connect error is preserved"
            );
        }
        other => panic!("expected ConnectTimeout, got {other:?}"),
    }
    // Bounded: the retry loop stopped at the budget, well under the test
    // timeout (a 250 ms budget plus poll slack).
    assert!(elapsed < Duration::from_secs(5), "elapsed: {elapsed:?}");
}

#[tokio::test]
async fn oversized_batch_is_refused_over_the_real_transport() {
    let rules = Arc::new(InMemoryWatchRules::new());
    rules.grant(1);
    let (endpoint, state) = serve(rules);
    let mut connection = BrokerConnection::connect_bounded(endpoint, Duration::from_secs(5))
        .await
        .expect("connect");
    connection
        .connect_watches(ConnectRequest {
            client_name: "broker-mock".to_string(),
            watches: vec![watch(1)],
        })
        .await
        .expect("connect");

    // One batch over the 4 KiB control-plane budget (the
    // MAX_CONTROL_PAYLOAD rule applied to broker events).
    let oversized = EventBatch {
        sequence: 1,
        events: vec![FileEvent {
            watch_id: 1,
            path: "x".repeat(soryn_ipc::MAX_EVENT_BATCH_BYTES),
            action: FileAction::Modified as i32,
            timestamp_ms: 0,
        }],
    };
    let err = connection
        .push_events(oversized)
        .await
        .expect_err("over-budget batch is refused");
    assert_eq!(err.kind(), "batch_rejected");
    assert!(state
        .log()
        .iter()
        .any(|e| matches!(e, BrokerLogEntry::BatchRefused { .. })));

    // And the transport still works afterwards (a refusal is not a
    // broken connection).
    let accepted = connection
        .push_events(batch(2, 1))
        .await
        .expect("small batch flows");
    assert_eq!(accepted, 1);
}

/// D4.5 acceptance: a watch-rule revocation takes effect **without a
/// broker reconnect** — the push-time live authorizer check refuses the
/// revoked watch's events from the moment of revocation, and the
/// broker-side `PollWatchUpdates` poll reports the revocation live. The
/// pre-D4.5 behavior is exactly what this test forbids: events accepted
/// until the broker's next reconnect.
#[tokio::test]
async fn a_revoked_watch_is_refused_and_reported_without_reconnect() {
    let rules = Arc::new(InMemoryWatchRules::new());
    rules.grant(1);
    rules.grant(2);
    let (endpoint, state) = serve(rules.clone());

    // One session, both watches accepted, watch 2's events flowing.
    let mut connection = BrokerConnection::connect_bounded(endpoint, Duration::from_secs(5))
        .await
        .expect("connect");
    let response = connection
        .connect_watches(ConnectRequest {
            client_name: "broker-live-update".to_string(),
            watches: vec![watch(1), watch(2)],
        })
        .await
        .expect("connect");
    assert!(response
        .decisions
        .iter()
        .all(|d| d.outcome == WatchOutcome::Accepted as i32));
    connection
        .push_events(batch(1, 2))
        .await
        .expect("watch 2 flows before revocation");

    // The host revokes watch 2 **while the broker stays connected** —
    // no reconnect, no revalidation, the exact D2 gap.
    rules.revoke(2);
    assert!(state.revoke_watch(2), "the watch had been accepted");

    // The same connection now refuses watch 2's events, typed, with the
    // refusal in the log — before any reconnect could have carried the
    // revocation.
    let err = connection
        .push_events(batch(2, 2))
        .await
        .expect_err("revoked watch events are refused live");
    assert_eq!(err.kind(), "watch_refused");
    match err {
        BrokerError::WatchRefused { message } => {
            assert!(message.contains("watch 2"), "{message}");
        }
        other => panic!("expected WatchRefused, got {other:?}"),
    }

    // The live-update poll reports the revocation on the same
    // connection: watch 2 Revoked, watch 1 still Accepted, same order.
    let updates = connection
        .poll_watch_updates(soryn_ipc::brokerpb::broker::WatchUpdateRequest {
            watch_ids: vec![1, 2],
        })
        .await
        .expect("the live poll answers on the connected transport");
    let outcomes: Vec<(u64, WatchOutcome)> = updates
        .decisions
        .iter()
        .map(|d| {
            (
                d.watch_id,
                WatchOutcome::try_from(d.outcome).expect("known"),
            )
        })
        .collect();
    assert_eq!(
        outcomes,
        vec![(1, WatchOutcome::Accepted), (2, WatchOutcome::Revoked)]
    );

    // The still-granted watch keeps flowing on the same connection, and
    // the audit trail shows the live revocation — exactly one Connect
    // in the whole log (no reconnect happened).
    let accepted = connection
        .push_events(batch(2, 1))
        .await
        .expect("watch 1 keeps flowing");
    assert_eq!(accepted, 1);
    let log = state.log();
    assert_eq!(
        log.iter()
            .filter(|e| matches!(e, BrokerLogEntry::Connected { .. }))
            .count(),
        1,
        "revocation took effect without a reconnect; log: {log:?}"
    );
    assert!(log
        .iter()
        .any(|e| matches!(e, BrokerLogEntry::WatchRevoked { watch_id: 2 })));
    assert!(log
        .iter()
        .any(|e| matches!(e, BrokerLogEntry::WatchRefused { watch_id: 2 })));
}

/// The poll never arms or re-arms the transport: the health gate stays
/// tied to Connect (the D4.5 contract note).
#[tokio::test]
async fn the_live_poll_does_not_arm_the_transport() {
    let rules = Arc::new(InMemoryWatchRules::new());
    let (endpoint, state) = serve(rules);
    let mut connection = BrokerConnection::connect_bounded(endpoint, Duration::from_secs(5))
        .await
        .expect("connect");

    // Poll before any Connect: answered (stateless verdicts), but the
    // transport stays uninitialized — pushes still fail the health gate.
    let updates = connection
        .poll_watch_updates(soryn_ipc::brokerpb::broker::WatchUpdateRequest { watch_ids: vec![7] })
        .await
        .expect("the stateless poll answers pre-Connect");
    // The poll classifies exactly as Connect does on the same
    // authorizer: InMemoryWatchRules is fail-closed — absent = revoked.
    assert_eq!(
        updates.decisions[0].outcome,
        WatchOutcome::Revoked as i32,
        "a never-granted watch fails closed, like Connect"
    );
    assert!(!state.is_initialized());
    let err = connection
        .push_events(batch(1, 7))
        .await
        .expect_err("pushes stay gated");
    assert_eq!(err.kind(), "not_initialized");
}

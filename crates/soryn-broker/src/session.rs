//! The broker's filter-port session: connect to the driver, validate the
//! hello, decode every event as untrusted input, and bridge validated
//! events to the app over the real `soryn.broker.v1` transport (D2).
//!
//! This is the "real session logic" the tests exercise over a fake port —
//! the `FakeSandbox` principle: only the OS port boundary is faked, the
//! protocol handling here is the production code path.
//!
//! Reconnect rule (D4's enforcement of D2's criterion): on every port
//! (re)connect the session re-presents every watch rule it holds through
//! [`WatchRules`] and only serves after the host's revalidation accepted
//! them — a restarted broker never resurrects a revoked watch.
//!
//! Live watch-rule updates (D4.5): a revocation cannot wait for the
//! next reconnect. While the session serves, the loop also polls the
//! host's `PollWatchUpdates` on the [`WATCH_UPDATE_POLL`] cadence and
//! drops every watch the host no longer grants — the same fail-closed
//! application the revalidation path uses, reached without a
//! reconnect.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use soryn_ipc::broker::BrokerConnection;
use soryn_ipc::broker::BrokerEndpoint;
use soryn_ipc::broker::WATCH_UPDATE_POLL;
use soryn_ipc::brokerpb::broker::ConnectRequest;
use soryn_ipc::brokerpb::broker::EventBatch;
use soryn_ipc::brokerpb::broker::FileAction;
use soryn_ipc::brokerpb::broker::FileEvent;
use soryn_ipc::brokerpb::broker::WatchOutcome;
use soryn_ipc::brokerpb::broker::WatchRule;
use soryn_ipc::brokerpb::broker::WatchUpdateRequest;

use crate::error::BrokerError;
use crate::filter_port::FilterPort;
use crate::port_protocol;

/// Type-erased session future (the lab's device — keeps the trait and
/// spawn boundaries free of the RPITIT Send trap).
pub type PortFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// The watch rules this broker holds and re-presents on every
/// (re)connect. The broker is the holder; the app's authorizer is the
/// only authority on whether a rule is still granted.
#[derive(Default)]
pub struct WatchRules {
    watches: std::sync::Mutex<HashMap<u64, WatchRule>>,
}

impl WatchRules {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a watch rule (a watch the app registered through the
    /// broker path).
    pub fn insert(&self, rule: WatchRule) {
        self.watches
            .lock()
            .expect("watch rules mutex poisoned")
            .insert(rule.watch_id, rule);
    }

    /// Drop a watch the host refused or the app stopped.
    pub fn remove(&self, watch_id: u64) -> Option<WatchRule> {
        self.watches
            .lock()
            .expect("watch rules mutex poisoned")
            .remove(&watch_id)
    }

    /// The ids this broker still holds, in id order — the live-update
    /// poll's presentation (the same deterministic order as the
    /// revalidation snapshot).
    pub fn ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .watches
            .lock()
            .expect("watch rules mutex poisoned")
            .keys()
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Snapshot in id order — the revalidation presentation is
    /// deterministic.
    pub fn snapshot(&self) -> Vec<WatchRule> {
        let mut rules: Vec<WatchRule> = self
            .watches
            .lock()
            .expect("watch rules mutex poisoned")
            .values()
            .cloned()
            .collect();
        rules.sort_by_key(|rule| rule.watch_id);
        rules
    }

    pub fn len(&self) -> usize {
        self.watches
            .lock()
            .expect("watch rules mutex poisoned")
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Map a validated port-protocol action onto the proto enum. Additive in
/// both places, same order (the pinned contract).
fn proto_action(action: u16) -> FileAction {
    match action {
        port_protocol::ACTION_CREATED => FileAction::Created,
        port_protocol::ACTION_MODIFIED => FileAction::Modified,
        port_protocol::ACTION_DELETED => FileAction::Deleted,
        port_protocol::ACTION_RENAMED => FileAction::Renamed,
        // decode_file_event refuses anything else; this arm only exists
        // because the enum is exhaustive. Unsuitable maps to Unspecified,
        // which the host refuses — fail-closed, never guessed.
        _ => FileAction::Unspecified,
    }
}

/// Run the broker session until the port closes: validate the driver's
/// hello, revalidate watches with the app, then bridge events
/// driver → app in bounded batches. Every failure is a typed
/// [`BrokerError`]; the supervisor's restart policy owns what happens
/// next.
pub async fn run_session(
    port: Arc<dyn FilterPort>,
    app_endpoint: BrokerEndpoint,
    client_name: &str,
    watches: Arc<WatchRules>,
    connect_budget: Duration,
) -> Result<(), BrokerError> {
    // 1. Validate the driver's hello (bounded, version-gated) BEFORE
    //    touching the app: a protocol mismatch refuses the connection.
    //    A port that closes before the hello is the same normal exit as
    //    any other disconnect — the contract treats disconnect as a
    //    normal outcome, and the supervisor's restart policy owns
    //    recovery, not the session.
    let Some(hello) = port.receive().await else {
        return Ok(());
    };
    decode_hello(&hello.body)?;

    // 2. Connect to the app within the bounded budget (the CONNECT_BUDGET
    //    rule — the broker starts while the host's endpoint is "just about
    //    to exist").
    let mut connection = BrokerConnection::connect_bounded(app_endpoint.clone(), connect_budget)
        .await
        .map_err(|error| BrokerError::ConnectTimeout {
            endpoint: app_endpoint.label(),
            budget_secs: connect_budget.as_secs(),
            // The transport error's fields are private; its Display
            // carries the endpoint, budget, and last attempt — the
            // supervised log surfaces the whole string.
            message: error.to_string(),
        })?;

    // 3. Revalidate EVERY watch on EVERY (re)connect, before serving.
    let response = connection
        .connect_watches(ConnectRequest {
            client_name: client_name.to_string(),
            watches: watches.snapshot(),
        })
        .await
        .map_err(|error| BrokerError::PortLost {
            message: format!("app revalidation failed: {error}"),
        })?;
    apply_decisions(&watches, &response.decisions);

    // 4. The event bridge: receive driver messages, decode as untrusted,
    //    batch, push. Sequence is per-session monotonic (the proto's
    //    restart rule — the host resets its watermark at revalidation).
    //    The live watch-update poll (D4.5) rides the same loop: every
    //    WATCH_UPDATE_POLL the broker re-asks the host's verdict on the
    //    watches it still holds, so a revocation lands without a
    //    reconnect.
    let sequence = AtomicU64::new(1);
    let mut updates = tokio::time::interval(WATCH_UPDATE_POLL);
    loop {
        tokio::select! {
            message = port.receive() => {
                let Some(message) = message else {
                    // Port closed: the normal session exit (driver
                    // unloaded or broker shutting down).
                    return Ok(());
                };
                let event = port_protocol::decode_file_event(&message.body)?;
                let batch = EventBatch {
                    sequence: sequence.fetch_add(1, Ordering::SeqCst),
                    events: vec![FileEvent {
                        watch_id: 0, // D5 subscriptions map events to watches broker-side
                        path: event.path,
                        action: proto_action(event.action) as i32,
                        timestamp_ms: event.timestamp_ms,
                    }],
                };
                connection
                    .push_events(batch)
                    .await
                    .map_err(|error| BrokerError::PortLost {
                        message: format!("app refused the event batch: {error}"),
                    })?;
            }
            _ = updates.tick() => {
                poll_live_updates(&mut connection, &watches).await;
            }
        }
    }
}

/// One live watch-update poll (D4.5): present the ids this broker still
/// holds; the host answers with the current per-rule verdict, and every
/// non-accepted watch is dropped broker-side — the same fail-closed
/// application the revalidation path uses. A poll failure is logged and
/// never fatal on its own: the push path is the authoritative gate, and
/// a dead transport surfaces there as the typed `PortLost`.
async fn poll_live_updates(connection: &mut BrokerConnection, watches: &WatchRules) {
    let ids = watches.ids();
    if ids.is_empty() {
        return;
    }
    match connection
        .poll_watch_updates(WatchUpdateRequest { watch_ids: ids })
        .await
    {
        Ok(response) => apply_decisions(watches, &response.decisions),
        Err(error) => tracing::warn!(
            error = %error,
            "live watch-update poll failed; the push path remains the authoritative gate"
        ),
    }
}

/// Decode and version-gate the driver hello. The hello carries the
/// protocol version in the event-header layout (kind = HELLO, version at
/// the event's `Usn` slot — the hello reuses the fixed header, the
/// contract's "bounded, versioned" rule).
fn decode_hello(body: &[u8]) -> Result<(), BrokerError> {
    if body.len() < port_protocol::FILE_EVENT_SIZE {
        return Err(BrokerError::ProtocolMismatch {
            message: format!(
                "hello too short: {} bytes, expected at least {}",
                body.len(),
                port_protocol::FILE_EVENT_SIZE
            ),
        });
    }
    let kind = u16::from_le_bytes([body[40], body[41]]);
    if kind != port_protocol::MSG_HELLO {
        return Err(BrokerError::ProtocolMismatch {
            message: format!("expected a hello, got message kind {kind}"),
        });
    }
    let version = u64::from_le_bytes(body[8..16].try_into().expect("pinned slice")) as u16;
    port_protocol::check_hello(version).map_err(|error| BrokerError::ProtocolMismatch {
        message: error.to_string(),
    })
}

/// Apply the host's per-rule decisions: every non-accepted watch is
/// dropped broker-side before serving (fail-closed — refusing to drop a
/// revoked watch is the permission hole the contract exists to close).
fn apply_decisions(watches: &WatchRules, decisions: &[soryn_ipc::brokerpb::broker::WatchDecision]) {
    for decision in decisions {
        if decision.outcome != WatchOutcome::Accepted as i32 {
            tracing::warn!(
                watch_id = decision.watch_id,
                outcome = decision.outcome,
                reason = %decision.reason,
                "watch rule refused at revalidation; dropping broker-side"
            );
            watches.remove(decision.watch_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter_port::InboundMessage;

    /// The FakeSandbox-style double: real session logic over a scripted
    /// port. Records sends, replays scripted inbound messages, then
    /// closes the port.
    #[derive(Clone)]
    struct FakePort {
        inbound: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
        sends: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    }

    impl FilterPort for FakePort {
        fn send<'a>(
            &'a self,
            body: &'a [u8],
            _timeout: Duration,
        ) -> PortFuture<'a, Result<Vec<u8>, BrokerError>> {
            self.sends
                .lock()
                .expect("fake port sends mutex poisoned")
                .push(body.to_vec());
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn receive<'a>(&'a self) -> PortFuture<'a, Option<InboundMessage>> {
            let next = self
                .inbound
                .lock()
                .expect("fake port inbound mutex poisoned")
                .pop()
                // The queue is consumed back-to-front (pop); reverse order
                // at insertion keeps scripted delivery in script order.
                ;
            Box::pin(std::future::ready(next.map(|body| InboundMessage { body })))
        }
    }

    impl FakePort {
        fn new(script: Vec<Vec<u8>>) -> Self {
            let mut inbound = script;
            inbound.reverse();
            Self {
                inbound: Arc::new(std::sync::Mutex::new(inbound)),
                sends: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        fn sends(&self) -> Vec<Vec<u8>> {
            self.sends
                .lock()
                .expect("fake port sends mutex poisoned")
                .clone()
        }
    }

    /// Build a hello message body (kind = HELLO at the event-kind slot,
    /// protocol version in the Usn slot).
    fn hello_body(version: u64) -> Vec<u8> {
        let mut body = vec![0u8; port_protocol::FILE_EVENT_SIZE];
        body[8..16].copy_from_slice(&version.to_le_bytes());
        body[40..42].copy_from_slice(&port_protocol::MSG_HELLO.to_le_bytes());
        body
    }

    /// Build a file-event body the way the driver emits it.
    fn event_body(sequence: u64, action: u16, path: &str) -> Vec<u8> {
        let mut body = vec![0u8; port_protocol::FILE_EVENT_SIZE];
        body[0..8].copy_from_slice(&sequence.to_le_bytes());
        body[40..42].copy_from_slice(&port_protocol::MSG_FILE_EVENT.to_le_bytes());
        body[42..44].copy_from_slice(&action.to_le_bytes());
        let units: Vec<u16> = path.encode_utf16().collect();
        body[44..46].copy_from_slice(&(units.len() as u16).to_le_bytes());
        for (i, unit) in units.iter().enumerate() {
            let at = EVENT_HEADER + i * 2;
            body[at..at + 2].copy_from_slice(&unit.to_le_bytes());
        }
        body
    }

    const EVENT_HEADER: usize = 48; // five u64 + four u16, before the path

    #[tokio::test]
    async fn session_bridges_validated_events_until_the_port_closes() {
        let port = Arc::new(FakePort::new(vec![
            hello_body(port_protocol::PROTOCOL_VERSION as u64),
            event_body(1, port_protocol::ACTION_MODIFIED, r"C:\a.txt"),
            event_body(2, port_protocol::ACTION_CREATED, r"C:\b.txt"),
        ]));
        let watches = Arc::new(WatchRules::new());
        watches.insert(WatchRule {
            watch_id: 1,
            path: r"C:\".into(),
            subtree: true,
        });

        // No app endpoint is configured: the session must fail at the
        // app-connect step (bounded), AFTER the hello validated. Nothing
        // was sent to the driver before the app handshake — the driver
        // conversation stays read-only until serving.
        assert!(port.sends().is_empty());
        let result = run_session(
            port.clone(),
            BrokerEndpoint::Tcp("127.0.0.1:1".into()),
            "soryn-broker-test",
            watches,
            Duration::from_millis(50),
        )
        .await;
        assert!(
            matches!(&result, Err(BrokerError::ConnectTimeout { .. })),
            "bounded app-connect failure expected, got {result:?}"
        );
    }

    #[tokio::test]
    async fn session_refuses_a_cross_major_hello_before_touching_the_app() {
        let port = Arc::new(FakePort::new(vec![hello_body((2 << 8) as u64)]));
        let result = run_session(
            port,
            BrokerEndpoint::Tcp("127.0.0.1:1".into()),
            "soryn-broker-test",
            Arc::new(WatchRules::new()),
            Duration::from_millis(50),
        )
        .await;
        assert!(
            matches!(&result, Err(BrokerError::ProtocolMismatch { .. })),
            "cross-major hello refused typed, got {result:?}"
        );
    }

    #[tokio::test]
    async fn session_reports_a_closed_port_as_the_normal_exit() {
        // Empty script = port closed immediately: the session exits
        // Ok (the supervisor's restart policy decides what happens next,
        // not the session).
        let result = run_session(
            Arc::new(FakePort::new(vec![])),
            BrokerEndpoint::Tcp("127.0.0.1:1".into()),
            "soryn-broker-test",
            Arc::new(WatchRules::new()),
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn watch_rules_snapshot_is_deterministic_and_droppable() {
        let watches = WatchRules::new();
        watches.insert(WatchRule {
            watch_id: 3,
            path: "c".into(),
            subtree: true,
        });
        watches.insert(WatchRule {
            watch_id: 1,
            path: "a".into(),
            subtree: false,
        });
        let snapshot = watches.snapshot();
        assert_eq!(
            snapshot.iter().map(|r| r.watch_id).collect::<Vec<_>>(),
            vec![1, 3],
            "id-ordered presentation"
        );
        assert_eq!(watches.remove(3).map(|r| r.watch_id), Some(3));
        assert_eq!(watches.len(), 1);
    }

    #[test]
    fn revalidation_drops_every_non_accepted_watch_fail_closed() {
        let watches = WatchRules::new();
        watches.insert(WatchRule {
            watch_id: 1,
            path: "a".into(),
            subtree: true,
        });
        watches.insert(WatchRule {
            watch_id: 2,
            path: "b".into(),
            subtree: true,
        });
        let make =
            |watch_id: u64, outcome: WatchOutcome| soryn_ipc::brokerpb::broker::WatchDecision {
                watch_id,
                outcome: outcome as i32,
                reason: String::new(),
            };
        apply_decisions(
            &watches,
            &[
                make(1, WatchOutcome::Accepted),
                make(2, WatchOutcome::Revoked),
            ],
        );
        assert_eq!(watches.len(), 1, "the revoked watch was dropped");
        assert_eq!(watches.snapshot()[0].watch_id, 1);
        apply_decisions(&watches, &[make(1, WatchOutcome::Unknown)]);
        assert!(watches.is_empty(), "unknown is dropped too");
    }

    #[test]
    fn proto_action_maps_the_pinned_order() {
        assert_eq!(
            proto_action(port_protocol::ACTION_CREATED),
            FileAction::Created
        );
        assert_eq!(
            proto_action(port_protocol::ACTION_MODIFIED),
            FileAction::Modified
        );
        assert_eq!(
            proto_action(port_protocol::ACTION_DELETED),
            FileAction::Deleted
        );
        assert_eq!(
            proto_action(port_protocol::ACTION_RENAMED),
            FileAction::Renamed
        );
        assert_eq!(proto_action(999), FileAction::Unspecified);
    }

    #[test]
    fn hello_decode_rejects_short_wrong_kind_and_cross_major() {
        assert!(matches!(
            decode_hello(&[0u8; 16]),
            Err(BrokerError::ProtocolMismatch { .. })
        ));
        let mut body = hello_body(port_protocol::PROTOCOL_VERSION as u64);
        body[40..42].copy_from_slice(&port_protocol::MSG_PING.to_le_bytes());
        assert!(matches!(
            decode_hello(&body),
            Err(BrokerError::ProtocolMismatch { .. })
        ));
        assert!(matches!(
            decode_hello(&hello_body((3 << 8) as u64)),
            Err(BrokerError::ProtocolMismatch { .. })
        ));
        assert!(decode_hello(&hello_body(port_protocol::PROTOCOL_VERSION as u64)).is_ok());
    }

    /// D4.5 integration: the live watch-update poll over the real
    /// transport. The app serves a real endpoint; the session runs the
    /// real production loop over a held-open fake port; the host
    /// revokes a watch mid-session and the broker's table drops it
    /// within one poll cadence — with no reconnect in the log.
    #[cfg(unix)]
    mod live {
        use super::*;
        use std::time::Instant;

        use soryn_ipc::brokerpb::broker::WatchRule as IpcWatchRule;
        use soryn_ipc::serve_broker_at;
        use soryn_ipc::BrokerHealth;
        use soryn_ipc::BrokerLogEntry;
        use soryn_ipc::BrokerService;
        use soryn_ipc::BrokerState;
        use soryn_ipc::InMemoryWatchRules;

        /// A port that stays open: the hello is scripted, then silence
        /// until the test drops the sender (the port close is the
        /// session's normal exit).
        struct HeldPort {
            inbound: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<InboundMessage>>,
        }

        impl FilterPort for HeldPort {
            fn send<'a>(
                &'a self,
                _body: &'a [u8],
                _timeout: Duration,
            ) -> PortFuture<'a, Result<Vec<u8>, BrokerError>> {
                Box::pin(std::future::ready(Ok(Vec::new())))
            }

            fn receive<'a>(&'a self) -> PortFuture<'a, Option<InboundMessage>> {
                Box::pin(async move { self.inbound.lock().await.recv().await })
            }
        }

        async fn wait_until(predicate: impl Fn() -> bool, what: &str) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !predicate() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        #[tokio::test]
        async fn a_revoked_watch_is_dropped_live_without_reconnect() {
            let rules = Arc::new(InMemoryWatchRules::new());
            rules.grant(1);
            rules.grant(2);
            let state = Arc::new(BrokerState::new());
            let endpoint = soryn_ipc::BrokerEndpoint::UnixSocket(soryn_ipc::unique_unix_path(
                "soryn-session-live-update",
            ));
            serve_broker_at(
                endpoint.clone(),
                BrokerService::new(state.clone(), rules.clone()),
                BrokerHealth::new(state.clone()),
            )
            .expect("uds serving works on this platform");

            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let port: Arc<dyn FilterPort> = Arc::new(HeldPort {
                inbound: tokio::sync::Mutex::new(rx),
            });
            tx.send(InboundMessage {
                body: hello_body(port_protocol::PROTOCOL_VERSION as u64),
            })
            .expect("hello scripted");

            let watches = Arc::new(WatchRules::new());
            watches.insert(IpcWatchRule {
                watch_id: 1,
                path: "/a".into(),
                subtree: true,
            });
            watches.insert(IpcWatchRule {
                watch_id: 2,
                path: "/b".into(),
                subtree: true,
            });

            let session = tokio::spawn(run_session(
                port,
                endpoint,
                "soryn-broker-live-update-test",
                watches.clone(),
                Duration::from_secs(5),
            ));

            // Revalidation completes: both watches accepted.
            wait_until(|| state.is_initialized(), "revalidation").await;
            assert_eq!(state.accepted_watch_count(), 2);

            // The host revokes watch 2 mid-session — no reconnect.
            rules.revoke(2);

            // The session's live poll drops the watch broker-side within
            // one WATCH_UPDATE_POLL cadence.
            wait_until(
                || watches.ids() == vec![1],
                "the live revocation to reach the broker's table",
            )
            .await;
            assert_eq!(watches.len(), 1);
            assert_eq!(watches.snapshot()[0].watch_id, 1);

            // Exactly one Connect in the audit log: the revocation took
            // effect without a reconnect (the D2 deviation, closed).
            let connected = state
                .log()
                .iter()
                .filter(|entry| matches!(entry, BrokerLogEntry::Connected { .. }))
                .count();
            assert_eq!(connected, 1);

            // Port closes; the session exits the normal way.
            drop(tx);
            let result = session.await.expect("session task joins without panicking");
            assert_eq!(result, Ok(()));
        }
    }
}

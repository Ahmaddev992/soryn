//! The app-side broker-backed event source: [`soryn_fsevents`]
//! `FileEventSource` over the D2 broker transport state.
//!
//! Accepted events flow from the serving task's [`EventSink`] into the
//! live stream the pump takes; `fs.events` replays the transport's
//! retained batches; watch start/stop go through the app's watch-rule
//! authorizer (the host is the only authority on grants). New rules are
//! recorded broker-side at the broker's next (re)connect revalidation;
//! revocations no longer wait for that boundary (D4.5): `watch_stop`
//! `revoke_watch`es the transport state (refusing the watch's batches
//! immediately) and the broker's live `PollWatchUpdates` poll drops the
//! rule from its own table without a reconnect.
//!
//! Driver absence: [`unavailable_broker_source`] wraps the typed
//! `driver.absent` reason in the `UnavailableSource` pattern — the
//! capability consumer sees a structured `fs.unavailable:` failure, and
//! the assembly falls back to the user-mode watcher.

use std::sync::Arc;

use soryn_fsevents::error::FsError;
use soryn_fsevents::event::EventBatch;
use soryn_fsevents::event::EventsQuery;
use soryn_fsevents::event::FileEvent as FsFileEvent;
use soryn_fsevents::event::WatchAck;
use soryn_fsevents::event::WatchRequest;
use soryn_fsevents::source::EventStream;
use soryn_fsevents::source::FileEventSource;
use soryn_fsevents::source::SourceFuture;
use soryn_ipc::broker::BrokerError as IpcBrokerError;
use soryn_ipc::broker::BrokerState;
use soryn_ipc::broker::EventSink;
use soryn_ipc::broker::InMemoryWatchRules;
use soryn_ipc::brokerpb::broker::EventBatch as ProtoBatch;
use soryn_ipc::brokerpb::broker::FileAction;
use soryn_ipc::brokerpb::broker::WatchDecision;
use tokio::sync::mpsc;

/// The fsevents layer's action label: the proto enum name without the
/// `FILE_ACTION_` prefix, lowercased ("created", "modified", …).
fn proto_action_label(action: i32) -> String {
    let Ok(action) = FileAction::try_from(action) else {
        return "unspecified".to_string();
    };
    match action {
        FileAction::Created => "created".to_string(),
        FileAction::Modified => "modified".to_string(),
        FileAction::Deleted => "deleted".to_string(),
        FileAction::Renamed => "renamed".to_string(),
        FileAction::Unspecified => "unspecified".to_string(),
    }
}

/// The sink the serving task feeds: accepted batches and revalidation
/// decisions flow into the app-side source's channel and watch table.
#[derive(Clone, Default)]
pub struct BrokerEventBridge {
    sender: Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<FsFileEvent>>>>,
}

impl EventSink for BrokerEventBridge {
    fn on_batch(&self, batch: &ProtoBatch) {
        let sender = self
            .sender
            .lock()
            .expect("broker bridge sender mutex poisoned")
            .clone();
        let Some(sender) = sender else {
            return; // no pump attached yet: retention in BrokerState covers replay
        };
        for event in &batch.events {
            let _ = sender.send(FsFileEvent {
                watch_id: event.watch_id,
                path: event.path.clone(),
                action: proto_action_label(event.action),
                timestamp_ms: event.timestamp_ms,
                // The broker proto carries no old-path field — a rename
                // arrives without its previous path (the driver-side
                // watcher is the source that knows it).
                previous_path: None,
            });
        }
    }

    fn on_revalidate(&self, _decisions: &[WatchDecision]) {
        // Revoked/unknown watches are already dropped broker-side and
        // logged in the broker event log; nothing to mirror here — the
        // app-side watch table is the authority the broker re-presents.
    }
}

impl BrokerEventBridge {
    /// Take the live stream for the pump (once; a second take fails
    /// typed — exactly one pump owns delivery).
    pub fn take_stream(&self) -> Result<EventStream, FsError> {
        let mut slot = self
            .sender
            .lock()
            .expect("broker bridge sender mutex poisoned");
        if slot.is_some() {
            return Err(FsError::StreamTaken);
        }
        let (sender, receiver) = mpsc::unbounded_channel();
        *slot = Some(sender);
        Ok(receiver)
    }
}

/// The driver-path source, live once the broker transport is up.
///
/// The authorizer is the concrete [`InMemoryWatchRules`] because grant
/// and revoke are host-side operations (the trait is the read-only
/// validate view the transport revalidates through): the source grants
/// watch ids it created and revokes them on stop.
pub struct BrokerBackedSource {
    state: Arc<BrokerState>,
    authorizer: Arc<InMemoryWatchRules>,
    grants: Arc<std::sync::Mutex<std::collections::HashSet<u64>>>,
    bridge: Arc<BrokerEventBridge>,
    stream_taken: Arc<std::sync::atomic::AtomicBool>,
}

impl BrokerBackedSource {
    pub fn new(
        state: Arc<BrokerState>,
        authorizer: Arc<InMemoryWatchRules>,
        bridge: Arc<BrokerEventBridge>,
    ) -> Self {
        Self {
            state,
            authorizer,
            grants: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            bridge,
            stream_taken: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// The broker event bridge — hand it to `BrokerService::with_sink`
    /// when serving the transport.
    pub fn bridge(&self) -> Arc<BrokerEventBridge> {
        Arc::clone(&self.bridge)
    }
}

impl FileEventSource for BrokerBackedSource {
    fn watch_start(&self, _request: WatchRequest) -> SourceFuture<'_, WatchAck> {
        let state = Arc::clone(&self.state);
        let authorizer = Arc::clone(&self.authorizer);
        let grants = Arc::clone(&self.grants);
        Box::pin(async move {
            // One watch id per rule; the id is the broker-side watch_id
            // the broker re-presents at its next revalidation.
            let watch_id = next_watch_id(&state);
            authorizer.grant(watch_id);
            grants
                .lock()
                .expect("grants mutex poisoned")
                .insert(watch_id);
            // One watch id per rule; the id is the broker-side watch_id
            // the broker re-presents at its next revalidation. New rules
            // still reach the broker at that revalidation presentation;
            // revocations propagate live (D4.5, see watch_stop).
            Ok(WatchAck { watch_id })
        })
    }

    fn watch_stop(&self, watch_id: u64) -> SourceFuture<'_, WatchAck> {
        let state = Arc::clone(&self.state);
        let authorizer = Arc::clone(&self.authorizer);
        let grants = Arc::clone(&self.grants);
        Box::pin(async move {
            // Only a watch this process registered is stoppable; anything
            // else is a typed NoWatch — never a silent no-op.
            if !grants
                .lock()
                .expect("grants mutex poisoned")
                .remove(&watch_id)
            {
                return Err(FsError::NoWatch { watch_id });
            }
            authorizer.revoke(watch_id);
            // Live revocation (D4.5): the transport's accepted set is
            // dropped in step, so batches carrying this watch are refused
            // from now on — no broker reconnect required. The broker's
            // own table is dropped by its live PollWatchUpdates poll.
            state.revoke_watch(watch_id);
            Ok(WatchAck { watch_id })
        })
    }

    fn events(&self, query: EventsQuery) -> SourceFuture<'_, EventBatch> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let batches = state.take_events();
            let events = batches
                .iter()
                .flat_map(|batch| batch.events.iter())
                .filter(|event| query.watch_id.is_none_or(|id| event.watch_id == id))
                .take(query.limit.unwrap_or(usize::MAX))
                .map(|event| FsFileEvent {
                    watch_id: event.watch_id,
                    path: event.path.clone(),
                    action: proto_action_label(event.action),
                    timestamp_ms: event.timestamp_ms,
                    // Same proto limitation as the live bridge above.
                    previous_path: None,
                })
                .collect();
            Ok(EventBatch { events })
        })
    }

    fn take_event_stream(&self) -> SourceFuture<'_, EventStream> {
        let bridge = Arc::clone(&self.bridge);
        let taken = Arc::clone(&self.stream_taken);
        Box::pin(async move {
            // The mpsc receiver is not Clone: the flag, swapped under
            // compare_exchange, makes the second take fail typed —
            // exactly one pump owns delivery.
            if taken.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Err(FsError::StreamTaken);
            }
            bridge.take_stream()
        })
    }
}

/// Watch ids come from the transport's accepted-watch count — monotonic
/// per app run, and the authorizer is the grant authority.
fn next_watch_id(state: &BrokerState) -> u64 {
    (state.accepted_watch_count() as u64) + 1
}

/// The typed degradation twin: a broker/driver that cannot serve
/// (connect failed with `driver.absent`) yields this source — the
/// capabilities still register and gate, every call fails typed with
/// the surfaced reason. This is what the assembly selects before
/// falling back to the user-mode watcher.
pub fn unavailable_broker_source(
    reason: &IpcBrokerError,
) -> soryn_fsevents::source::UnavailableSource {
    soryn_fsevents::source::UnavailableSource::new(format!(
        "broker/driver unavailable ({}): {reason}",
        reason.kind()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message as _;
    use soryn_ipc::broker::InMemoryWatchRules;
    use soryn_ipc::broker::WatchRuleAuthorizer as _;
    use soryn_ipc::broker::WatchValidation;

    fn source() -> (
        Arc<BrokerBackedSource>,
        Arc<BrokerState>,
        Arc<InMemoryWatchRules>,
    ) {
        let state = Arc::new(BrokerState::new());
        let authorizer = Arc::new(InMemoryWatchRules::new());
        let source = Arc::new(BrokerBackedSource::new(
            Arc::clone(&state),
            Arc::clone(&authorizer),
            Arc::new(BrokerEventBridge::default()),
        ));
        (source, state, authorizer)
    }

    #[tokio::test]
    async fn watch_start_grants_and_watch_stop_revokes_typed() {
        let (source, _state, authorizer) = source();
        let ack = source
            .watch_start(WatchRequest {
                paths: vec![r"C:\Users".into()],
            })
            .await
            .expect("watch starts");
        assert_eq!(authorizer.validate(ack.watch_id), WatchValidation::Accepted);
        source.watch_stop(ack.watch_id).await.expect("watch stops");
        assert_eq!(authorizer.validate(ack.watch_id), WatchValidation::Revoked);
        // Stopping twice is typed, not silent.
        assert!(matches!(
            source.watch_stop(ack.watch_id).await,
            Err(FsError::NoWatch { .. })
        ));
        // Stopping an id this process never registered is typed too.
        assert!(matches!(
            source.watch_stop(999).await,
            Err(FsError::NoWatch { watch_id: 999 })
        ));
    }

    #[tokio::test]
    async fn accepted_batches_flow_to_events_replay_and_the_live_stream() {
        let (source, state, authorizer) = source();
        // Simulate the serving task: a broker connected, re-presenting
        // its watch 1; the host's authorizer grants it, so revalidation
        // marks it accepted and the batch's events flow.
        authorizer.grant(1);
        state.revalidate(
            "soryn-broker-test",
            &[soryn_ipc::brokerpb::broker::WatchRule {
                watch_id: 1,
                path: r"C:\".into(),
                subtree: true,
            }],
            authorizer.as_ref(),
        );
        let batch = ProtoBatch {
            sequence: 1,
            events: vec![soryn_ipc::brokerpb::broker::FileEvent {
                watch_id: 1,
                path: r"C:\a.txt".into(),
                action: soryn_ipc::brokerpb::broker::FileAction::Modified as i32,
                timestamp_ms: 42,
            }],
        };
        state
            .accept_batch_with_sink(&batch, batch.encoded_len(), None)
            .expect("the initialized state accepts the batch");

        let replay = source.events(EventsQuery::default()).await.expect("replay");
        assert_eq!(replay.events.len(), 1);
        assert_eq!(replay.events[0].path, r"C:\a.txt");
        assert_eq!(replay.events[0].action, "modified");

        // The pump takes the live stream exactly once.
        source.take_event_stream().await.expect("first take");
        assert!(matches!(
            source.take_event_stream().await,
            Err(FsError::StreamTaken)
        ));
    }

    #[tokio::test]
    async fn unavailable_source_carries_the_driver_absent_reason() {
        let reason = IpcBrokerError::Connect {
            endpoint: r"\\.\soryn-fs".into(),
            message: "filter not found".into(),
        };
        let degraded = unavailable_broker_source(&reason);
        let error = degraded
            .watch_start(WatchRequest { paths: vec![] })
            .await
            .expect_err("degraded source fails typed");
        match error {
            FsError::Unavailable { reason } => {
                assert!(
                    reason.contains("broker/driver unavailable"),
                    "got: {reason}"
                );
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }
}

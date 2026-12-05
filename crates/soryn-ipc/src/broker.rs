//! SORYN broker transport — `soryn.broker.v1` over the app-served
//! endpoint (stage-3 D2).
//!
//! Direction: the **app serves** (UDS in tests / named pipe
//! `\\.\pipe\soryn-broker` in production); the broker connects back by
//! name. This is the plugin-helper direction: the host's endpoint is
//! bound *synchronously before any broker spawn* (the PR #19 race fix),
//! and the broker can be spawned with `bInheritHandles=FALSE` under the
//! Windows sandbox.
//!
//! Health gate: [`BrokerHealth`] reports `SERVING` only after a broker
//! [`BrokerService::connect_watches`] handshake has completed — the same
//! SERVING-only-after-init rule the lab sidecars follow.
//!
//! Sizing: event batches are control-plane messages, bounded at
//! [`MAX_EVENT_BATCH_BYTES`] (the `MAX_CONTROL_PAYLOAD` channel rule).
//! Shm-ring escalation for event bursts is deliberately deferred —
//! profiler-gated only, with FlatBuffers schema id >= 4 reserved (the
//! stage-1 rule: shm is an optimization behind the control plane).
//!
//! Security: watch rules are revalidated on **every** (re)connect, not
//! only the first. A watch revoked while the broker was down is never
//! resurrected — the revalidation answers `Revoked` for it and any event
//! batch carrying it is refused typed, fail-closed, with the refusal
//! recorded in the bounded broker event log.
//!
//! Live revocation (D4.5): a reconnect is not required for a revocation
//! to bite. The host checks the live authorizer on **every** event batch
//! (`BrokerService::push_events`), so a revoked watch's events are
//! refused from the moment of revocation; and the broker polls
//! `PollWatchUpdates` every [`WATCH_UPDATE_POLL`] while connected, so it
//! drops the watch from its own table without waiting for a reconnect.

use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use prost::Message as _;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use crate::brokerpb::broker::broker_client::BrokerClient;
use crate::brokerpb::broker::broker_server::Broker;
use crate::brokerpb::broker::broker_server::BrokerServer;
use crate::brokerpb::broker::ConnectRequest;
use crate::brokerpb::broker::ConnectResponse;
use crate::brokerpb::broker::EventBatch;
use crate::brokerpb::broker::PushEventsResponse;
use crate::brokerpb::broker::WatchDecision;
use crate::brokerpb::broker::WatchOutcome;
use crate::brokerpb::broker::WatchRule;
use crate::brokerpb::broker::WatchUpdateRequest;
use crate::brokerpb::broker::WatchUpdateResponse;

/// The service name the broker transport reports health for.
pub const BROKER_SERVICE_NAME: &str = "soryn.broker.v1.Broker";

/// The control-plane budget for one event batch (serialized), bytes —
/// the `MAX_CONTROL_PAYLOAD` channel rule applied to broker events. Bulk
/// escalation to shm rings is deferred, profiler-gated, schema id >= 4.
pub const MAX_EVENT_BATCH_BYTES: usize = 4096;

/// Bounded broker event log: refusals and acceptances survive long
/// enough to be observed, oldest entries drop first.
pub const LOG_CAPACITY: usize = 1024;

/// Bounded accepted-event retention (`take_events`): the newest events
/// the app-side source replays, oldest dropped first. Transport-level
/// retention only — the fs-event layer's query/replay is the durable
/// record.
pub const EVENT_RETENTION: usize = 256;

/// Upper bound on first-connect retries for the broker-side client. The
/// broker starts while the host's endpoint is by construction "just
/// about to exist"; a single connect attempt turns a scheduling race
/// into instant broker death the host cannot see (the CONNECT_BUDGET
/// lesson from PR #19). Retry until this budget expires, then report the
/// structured error: bounded, never an infinite hang.
pub const CONNECT_BUDGET: Duration = Duration::from_secs(10);

/// Poll cadence while the connect budget has not expired.
pub const CONNECT_POLL: Duration = Duration::from_millis(50);

/// Cadence the broker polls live watch-rule updates (D4.5) while
/// connected. Control-rate by design (the event-batch sizing rule): fast
/// enough that a host-side revocation lands well within a session, slow
/// enough never to matter next to event traffic. Tests may drive
/// the poll explicitly through the RPC; the cadence is only the
/// session loop's default.
pub const WATCH_UPDATE_POLL: Duration = Duration::from_millis(250);

// ---------------------------------------------------------------------------
// Endpoint
// ---------------------------------------------------------------------------

/// Where the app serves the broker transport. Mirrors the lab's
/// `SidecarEndpoint` (soryn-ipc cannot depend on soryn-lab — it is the
/// dependency, not the reverse).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerEndpoint {
    UnixSocket(PathBuf),
    Tcp(String),
    NamedPipe(String),
}

impl BrokerEndpoint {
    /// The label form the broker binary receives on argv.
    pub fn label(&self) -> String {
        match self {
            BrokerEndpoint::UnixSocket(path) => format!("unix:{}", path.display()),
            BrokerEndpoint::Tcp(addr) => format!("tcp:{addr}"),
            BrokerEndpoint::NamedPipe(name) => format!("pipe:{name}"),
        }
    }

    /// Inverse of [`BrokerEndpoint::label`] — the argv parsing the broker
    /// side performs (same contract as the plugin helper's
    /// `parse_endpoint`).
    pub fn parse(label: &str) -> Option<Self> {
        if let Some(path) = label.strip_prefix("unix:") {
            Some(BrokerEndpoint::UnixSocket(path.into()))
        } else if let Some(name) = label.strip_prefix("pipe:") {
            Some(BrokerEndpoint::NamedPipe(name.into()))
        } else {
            label
                .strip_prefix("tcp:")
                .map(|addr| BrokerEndpoint::Tcp(addr.to_string()))
        }
    }
}

/// A fresh, collision-free socket path under the temp dir (unix test
/// transports). The sequence counter makes collisions impossible even
/// where the clock's real granularity is coarser than a nanosecond —
/// CI VMs are exactly such places.
pub fn unique_unix_path(prefix: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is after epoch")
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "{prefix}-{}-{nanos}-{seq}.sock",
        std::process::id()
    ))
}

// ---------------------------------------------------------------------------
// Errors (house kind() discipline)
// ---------------------------------------------------------------------------

/// Structured broker-transport errors. Every variant carries a stable
/// [`BrokerError::kind`] tag — house discipline: refusals are structured
/// errors, never panics, never string-only.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrokerError {
    /// Events pushed before any broker Connect completed on this
    /// transport (the health gate).
    #[error("broker not initialized: {message}")]
    NotInitialized { message: String },

    /// The host refused the batch (over budget or a non-active watch) —
    /// fail-closed: the whole batch is refused, never partially applied.
    #[error("broker refused the event batch: {message}")]
    BatchRejected { message: String },

    /// A specific watch's events were refused (revoked or unknown at the
    /// last revalidation).
    #[error("broker watch refused: {message}")]
    WatchRefused { message: String },

    #[error("connect to {endpoint} failed: {message}")]
    Connect { endpoint: String, message: String },

    /// The bounded connect budget expired without a successful connect
    /// (the PR #19 lesson: bounded, never an infinite hang).
    #[error(
        "connect to {endpoint} never succeeded within the {budget_secs}s budget; \
         last error: {last_error}"
    )]
    ConnectTimeout {
        endpoint: String,
        budget_secs: u64,
        last_error: String,
    },

    #[error("broker rpc failed ({code}): {message}")]
    Rpc { code: String, message: String },
}

impl BrokerError {
    /// Stable error tag for host APIs and traces (house `kind()` pattern
    /// — mirrors `LabError::kind` and `StepOutcome::kind`).
    pub fn kind(&self) -> &'static str {
        match self {
            BrokerError::NotInitialized { .. } => "not_initialized",
            BrokerError::BatchRejected { .. } => "batch_rejected",
            BrokerError::WatchRefused { .. } => "watch_refused",
            BrokerError::Connect { .. } => "connect",
            BrokerError::ConnectTimeout { .. } => "connect_timeout",
            BrokerError::Rpc { .. } => "rpc",
        }
    }

    fn from_status(status: Status) -> Self {
        match status.code() {
            tonic::Code::FailedPrecondition => BrokerError::NotInitialized {
                message: status.message().to_string(),
            },
            tonic::Code::PermissionDenied => BrokerError::WatchRefused {
                message: status.message().to_string(),
            },
            tonic::Code::InvalidArgument => BrokerError::BatchRejected {
                message: status.message().to_string(),
            },
            _ => BrokerError::Rpc {
                code: status.code().to_string(),
                message: status.message().to_string(),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Watch-rule revalidation seam
// ---------------------------------------------------------------------------

/// The host's verdict on one watch rule at (re)connect time. Fail-closed:
/// anything that is not explicitly accepted refuses the watch's events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchValidation {
    /// The rule is still granted.
    Accepted,
    /// The rule existed but is no longer granted.
    Revoked,
    /// The host has no record of this watch id.
    Unknown,
}

/// The authority on watch rules — in the app this is backed by the
/// permission store's approved watch-rule grants; the transport only
/// knows the seam.
pub trait WatchRuleAuthorizer: Send + Sync + 'static {
    fn validate(&self, watch_id: u64) -> WatchValidation;
}

/// In-memory watch rules — the default authorizer for hosts (and tests)
/// that hold their grants in process. Absent = revoked (fail-closed).
#[derive(Debug, Default)]
pub struct InMemoryWatchRules {
    active: std::sync::RwLock<HashSet<u64>>,
}

impl InMemoryWatchRules {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn grant(&self, watch_id: u64) {
        self.active
            .write()
            .expect("watch-rule lock is never poisoned while held correctly")
            .insert(watch_id);
    }

    pub fn revoke(&self, watch_id: u64) {
        self.active
            .write()
            .expect("watch-rule lock is never poisoned while held correctly")
            .remove(&watch_id);
    }
}

impl WatchRuleAuthorizer for InMemoryWatchRules {
    fn validate(&self, watch_id: u64) -> WatchValidation {
        let active = self
            .active
            .read()
            .expect("watch-rule lock is never poisoned while held correctly");
        if active.contains(&watch_id) {
            WatchValidation::Accepted
        } else {
            WatchValidation::Revoked
        }
    }
}

// ---------------------------------------------------------------------------
// Broker event log + shared state
// ---------------------------------------------------------------------------

/// One recorded transport event. The log is the audit trail the
/// acceptance criteria point at ("typed refusal, event in the log").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerLogEntry {
    /// A broker completed the Connect handshake.
    Connected { client_name: String },
    /// Watch rules were revalidated on a (re)connect.
    Revalidated {
        accepted: Vec<u64>,
        refused: Vec<u64>,
    },
    /// One watch's events were refused (revoked/unknown at revalidation,
    /// or revoked live since it — the D4.5 push-time authorizer check).
    WatchRefused { watch_id: u64 },
    /// A watch was revoked live on a connected broker (D4.5): dropped
    /// from the accepted set at revocation time, not at the next
    /// reconnect.
    WatchRevoked { watch_id: u64 },
    /// A batch was accepted in full.
    BatchAccepted { sequence: u64, events: usize },
    /// A batch was refused in full (fail-closed).
    BatchRefused { reason: String },
}

/// Why [`BrokerState::accept_batch`] refused a batch.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BatchRejection {
    #[error("no broker Connect has completed on this transport")]
    NotInitialized,
    #[error("batch of {size} bytes exceeds the control-plane budget of {budget}")]
    TooLarge { size: usize, budget: usize },
    #[error("watch {watch_id} is not active (revoked or unknown at the last revalidation)")]
    WatchNotActive { watch_id: u64 },
    /// The batch's per-broker sequence went backwards or repeated — a
    /// restarted broker re-presenting stale data. The batch is refused
    /// whole (fail-closed); the host cannot know what else was lost.
    #[error("batch sequence {sequence} does not follow the broker's last sequence {last} (broker restarted or events were replayed)")]
    SequenceGoneBackwards { sequence: u64, last: u64 },
}

/// Delivered accepted events plus revalidation outcomes — the sink the
/// serving task feeds and the app-side `FileEventSource` consumes (D4):
/// accepted file events reach the fs-event layer through `take_events`,
/// and a restarted broker's revalidation (revoked/unknown watches)
/// surfaces as dropped source watches instead of silent resurrection.
pub trait EventSink: Send + Sync + 'static {
    fn on_batch(&self, batch: &EventBatch);
    fn on_revalidate(&self, decisions: &[WatchDecision]);
}

/// Shared app-side broker transport state: init gate, accepted watches,
/// the bounded event log, the last accepted sequence per broker session,
/// and retained events. Cheap to clone through an `Arc` by the
/// serving task and the health service.
#[derive(Default)]
pub struct BrokerState {
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for BrokerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self
            .inner
            .lock()
            .expect("broker state lock is never poisoned while held correctly");
        f.debug_struct("BrokerState")
            .field("initialized", &inner.initialized)
            .field("client_name", &inner.client_name)
            .field("accepted_watches", &inner.accepted_watches)
            .field("last_sequence", &inner.last_sequence)
            .field("retained_events", &inner.events.len())
            .field("log_entries", &inner.log.len())
            .finish()
    }
}

#[derive(Debug, Default)]
struct Inner {
    initialized: bool,
    client_name: Option<String>,
    accepted_watches: HashSet<u64>,
    /// Highest accepted batch sequence within the current broker
    /// session; reset on every revalidate (a new session's sequences
    /// restart from its own monotonic series — the proto's restart
    /// rule — so going backwards is only a fault inside one session).
    last_sequence: Option<u64>,
    /// Accepted events, newest at the back, capped at [`EVENT_RETENTION`].
    events: VecDeque<EventBatch>,
    log: VecDeque<BrokerLogEntry>,
}

impl BrokerState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_initialized(&self) -> bool {
        self.inner
            .lock()
            .expect("broker state lock is never poisoned while held correctly")
            .initialized
    }

    pub fn client_name(&self) -> Option<String> {
        self.inner
            .lock()
            .expect("broker state lock is never poisoned while held correctly")
            .client_name
            .clone()
    }

    pub fn accepted_watch_count(&self) -> usize {
        self.inner
            .lock()
            .expect("broker state lock is never poisoned while held correctly")
            .accepted_watches
            .len()
    }

    /// Revalidate every watch the broker presents on a (re)connect,
    /// record the outcome in the log, and arm the transport. Called on
    /// *every* Connect — a restarted broker never resurrects a watch the
    /// authorizer no longer grants.
    pub fn revalidate(
        &self,
        client_name: &str,
        watches: &[WatchRule],
        authorizer: &dyn WatchRuleAuthorizer,
    ) -> Vec<WatchDecision> {
        let decisions: Vec<WatchDecision> = watches
            .iter()
            .map(|watch| {
                let outcome = match authorizer.validate(watch.watch_id) {
                    WatchValidation::Accepted => WatchOutcome::Accepted,
                    WatchValidation::Revoked => WatchOutcome::Revoked,
                    WatchValidation::Unknown => WatchOutcome::Unknown,
                };
                let reason = match outcome {
                    WatchOutcome::Accepted => String::new(),
                    WatchOutcome::Revoked => "watch rule is no longer granted".to_string(),
                    WatchOutcome::Unknown => "no record of this watch id".to_string(),
                    WatchOutcome::Unspecified => {
                        "authorizer returned an unspecified outcome".to_string()
                    }
                };
                WatchDecision {
                    watch_id: watch.watch_id,
                    outcome: outcome as i32,
                    reason,
                }
            })
            .collect();

        let accepted: Vec<u64> = decisions
            .iter()
            .filter(|d| d.outcome == WatchOutcome::Accepted as i32)
            .map(|d| d.watch_id)
            .collect();
        let refused: Vec<u64> = decisions
            .iter()
            .filter(|d| d.outcome != WatchOutcome::Accepted as i32)
            .map(|d| d.watch_id)
            .collect();

        let mut inner = self
            .inner
            .lock()
            .expect("broker state lock is never poisoned while held correctly");
        inner.initialized = true;
        inner.client_name = Some(client_name.to_string());
        inner.accepted_watches = accepted.iter().copied().collect();
        // A new broker session starts its own monotonic sequence series
        // (the proto's restart rule); the previous session's watermark
        // must not reject the fresh series' early batches.
        inner.last_sequence = None;
        inner.record(BrokerLogEntry::Connected {
            client_name: client_name.to_string(),
        });
        inner.record(BrokerLogEntry::Revalidated {
            accepted,
            refused: refused.clone(),
        });
        for watch_id in refused {
            inner.record(BrokerLogEntry::WatchRefused { watch_id });
        }
        decisions
    }

    /// Live watch-rule revocation (D4.5): drop a watch from the accepted
    /// set **between** reconnects and record the audit entry. The
    /// authorizer stays the only grant authority; this keeps the
    /// transport's accepted set in step so batches carrying the watch
    /// are refused typed from the moment of revocation, and the
    /// broker's next `PollWatchUpdates` answer reports `Revoked`.
    /// Returns whether the watch had been accepted.
    pub fn revoke_watch(&self, watch_id: u64) -> bool {
        let mut inner = self
            .inner
            .lock()
            .expect("broker state lock is never poisoned while held correctly");
        let was_accepted = inner.accepted_watches.remove(&watch_id);
        inner.record(BrokerLogEntry::WatchRevoked { watch_id });
        was_accepted
    }

    /// Record a push-time live refusal (the D4.5 authorizer check): the
    /// same audit trail `accept_batch` writes for its own refusals.
    pub fn record_watch_refused(&self, watch_id: u64, reason: String) {
        let mut inner = self
            .inner
            .lock()
            .expect("broker state lock is never poisoned while held correctly");
        inner.record(BrokerLogEntry::WatchRefused { watch_id });
        inner.record(BrokerLogEntry::BatchRefused { reason });
    }

    /// Sequence-aware batch gate + retention: mutates state (watermark,
    /// retained events) and feeds `sink` only when the batch is accepted.
    /// Split from [`Self::accept_batch`] so the original pure gate and
    /// every existing caller stay untouched.
    pub fn accept_batch_with_sink(
        &self,
        batch: &EventBatch,
        size: usize,
        sink: Option<&dyn EventSink>,
    ) -> Result<(), BatchRejection> {
        let watch_ids: Vec<u64> = batch.events.iter().map(|e| e.watch_id).collect();
        // Sequence continuity within one broker session, checked under a
        // scoped guard: the guard must be gone before any `self.record` call
        // (record re-locks the same std mutex — re-entrant lock is deadlock).
        let stale: Option<BatchRejection> = {
            let inner = self
                .inner
                .lock()
                .expect("broker state lock is never poisoned while held correctly");
            inner.last_sequence.and_then(|last| {
                (batch.sequence <= last).then_some(BatchRejection::SequenceGoneBackwards {
                    sequence: batch.sequence,
                    last,
                })
            })
        };
        if let Some(rejection) = stale {
            self.record(BrokerLogEntry::BatchRefused {
                reason: rejection.to_string(),
            });
            return Err(rejection);
        }
        self.accept_batch(batch.sequence, &watch_ids, size)?;
        let mut inner = self
            .inner
            .lock()
            .expect("broker state lock is never poisoned while held correctly");
        inner.last_sequence = Some(batch.sequence);
        inner.events.push_back(batch.clone());
        if inner.events.len() > EVENT_RETENTION {
            inner.events.pop_front();
        }
        drop(inner);
        if let Some(sink) = sink {
            sink.on_batch(batch);
        }
        Ok(())
    }

    /// Snapshot of the retained accepted events, oldest first (bounded
    /// at [`EVENT_RETENTION`] — the transport-level replay surface the
    /// app-side `fs.events` query draws from).
    pub fn take_events(&self) -> Vec<EventBatch> {
        self.inner
            .lock()
            .expect("broker state lock is never poisoned while held correctly")
            .events
            .iter()
            .cloned()
            .collect()
    }

    /// Gate one batch against the init gate, the size budget, and the
    /// accepted watches. Fail-closed: the whole batch or nothing, and
    /// every refusal lands in the log.
    pub fn accept_batch(
        &self,
        sequence: u64,
        watch_ids: &[u64],
        size: usize,
    ) -> Result<(), BatchRejection> {
        let rejection: Option<BatchRejection> = {
            let inner = self
                .inner
                .lock()
                .expect("broker state lock is never poisoned while held correctly");
            if !inner.initialized {
                Some(BatchRejection::NotInitialized)
            } else if size > MAX_EVENT_BATCH_BYTES {
                Some(BatchRejection::TooLarge {
                    size,
                    budget: MAX_EVENT_BATCH_BYTES,
                })
            } else {
                watch_ids
                    .iter()
                    .find(|id| !inner.accepted_watches.contains(id))
                    .map(|id| BatchRejection::WatchNotActive { watch_id: *id })
            }
        };

        let outcome: Result<(), BatchRejection> = match rejection {
            None => {
                self.record(BrokerLogEntry::BatchAccepted {
                    sequence,
                    events: watch_ids.len(),
                });
                Ok(())
            }
            Some(reason) => {
                if let BatchRejection::WatchNotActive { watch_id } = &reason {
                    self.record(BrokerLogEntry::WatchRefused {
                        watch_id: *watch_id,
                    });
                }
                self.record(BrokerLogEntry::BatchRefused {
                    reason: reason.to_string(),
                });
                Err(reason)
            }
        };
        outcome
    }

    fn record(&self, entry: BrokerLogEntry) {
        self.inner
            .lock()
            .expect("broker state lock is never poisoned while held correctly")
            .record(entry);
    }

    /// Snapshot of the bounded log, oldest first.
    pub fn log(&self) -> Vec<BrokerLogEntry> {
        self.inner
            .lock()
            .expect("broker state lock is never poisoned while held correctly")
            .log
            .iter()
            .cloned()
            .collect()
    }

    /// The health verdict for `service`: `SERVING` only after a Connect
    /// handshake completed, `NOT_SERVING` before, `SERVICE_UNKNOWN` for
    /// any other service name.
    pub fn health_status(
        &self,
        service: &str,
    ) -> crate::labpb::health::health_check_response::ServingStatus {
        use crate::labpb::health::health_check_response::ServingStatus;
        if !service.is_empty() && service != BROKER_SERVICE_NAME {
            return ServingStatus::ServiceUnknown;
        }
        if self.is_initialized() {
            ServingStatus::Serving
        } else {
            ServingStatus::NotServing
        }
    }
}

impl Inner {
    fn record(&mut self, entry: BrokerLogEntry) {
        if self.log.len() >= LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(entry);
    }
}

// ---------------------------------------------------------------------------
// gRPC service (the app side)
// ---------------------------------------------------------------------------

/// The app-side `soryn.broker.v1.Broker` service: revalidates watch
/// rules on every Connect and gates every batch. An optional
/// [`EventSink`] receives accepted batches and revalidation outcomes —
/// the delivery path to the app-side fs-event source (D4).
#[derive(Clone)]
pub struct BrokerService {
    state: std::sync::Arc<BrokerState>,
    authorizer: std::sync::Arc<dyn WatchRuleAuthorizer>,
    sink: Option<std::sync::Arc<dyn EventSink>>,
}

impl std::fmt::Debug for BrokerService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerService")
            .field("state", &self.state)
            .field("authorizer", &"Arc<dyn WatchRuleAuthorizer>")
            .field("sink", &"Option<Arc<dyn EventSink>>")
            .finish()
    }
}

impl BrokerService {
    pub fn new(
        state: std::sync::Arc<BrokerState>,
        authorizer: std::sync::Arc<dyn WatchRuleAuthorizer>,
    ) -> Self {
        BrokerService {
            state,
            authorizer,
            sink: None,
        }
    }

    /// Attach the delivery sink (accepted batches + revalidation
    /// outcomes flow to the app-side source).
    pub fn with_sink(mut self, sink: std::sync::Arc<dyn EventSink>) -> Self {
        self.sink = Some(sink);
        self
    }

    fn rejection_to_status(rejection: BatchRejection) -> Status {
        match rejection {
            BatchRejection::NotInitialized => {
                Status::failed_precondition(format!("broker.not_initialized: {rejection}"))
            }
            BatchRejection::TooLarge { .. } => {
                Status::invalid_argument(format!("broker.batch_too_large: {rejection}"))
            }
            BatchRejection::WatchNotActive { .. } => {
                Status::permission_denied(format!("broker.watch_refused: {rejection}"))
            }
            BatchRejection::SequenceGoneBackwards { .. } => {
                Status::invalid_argument(format!("broker.sequence_regressed: {rejection}"))
            }
        }
    }
}

#[tonic::async_trait]
impl Broker for BrokerService {
    async fn connect_watches(
        &self,
        request: Request<ConnectRequest>,
    ) -> Result<Response<ConnectResponse>, Status> {
        let request = request.into_inner();
        let decisions = self.state.revalidate(
            &request.client_name,
            &request.watches,
            self.authorizer.as_ref(),
        );
        if let Some(sink) = self.sink.as_ref() {
            sink.on_revalidate(&decisions);
        }
        Ok(Response::new(ConnectResponse { decisions }))
    }

    async fn push_events(
        &self,
        request: Request<EventBatch>,
    ) -> Result<Response<PushEventsResponse>, Status> {
        let batch = request.into_inner();
        let size = batch.encoded_len();
        // Live revocation gate (D4.5): the authorizer is the live
        // authority on every batch, not only at revalidation — a watch
        // revoked since the broker's last Connect is refused here without
        // any reconnect (the D2 deviation, closed). Deterministic order:
        // the lowest refused id names the failure. It applies to a
        // serving transport only; an uninitialized one keeps the health
        // gate's typed `broker.not_initialized` refusal below.
        let live_refused: Vec<u64> = if self.state.is_initialized() {
            let mut ids: Vec<u64> = batch
                .events
                .iter()
                .map(|event| event.watch_id)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            ids.sort_unstable();
            ids.into_iter()
                .filter(|id| self.authorizer.validate(*id) != WatchValidation::Accepted)
                .collect()
        } else {
            Vec::new()
        };
        if let Some(watch_id) = live_refused.first() {
            let reason = format!(
                "broker.watch_refused: watch {watch_id} is not active (revoked or unknown at \
                 the last revalidation or revoked live since)"
            );
            self.state.record_watch_refused(*watch_id, reason.clone());
            return Err(Status::permission_denied(reason));
        }
        self.state
            .accept_batch_with_sink(&batch, size, self.sink.as_ref().map(|s| s.as_ref()))
            .map_err(BrokerService::rejection_to_status)?;
        let accepted = batch.events.len() as u64;
        Ok(Response::new(PushEventsResponse { accepted }))
    }

    async fn poll_watch_updates(
        &self,
        request: Request<WatchUpdateRequest>,
    ) -> Result<Response<WatchUpdateResponse>, Status> {
        let request = request.into_inner();
        // Stateless live verdict (D4.5): the authorizer is asked *now*,
        // per requested id, same order — no update history is kept, and
        // the poll never arms or re-arms the transport (the health gate
        // stays tied to Connect).
        let decisions = request
            .watch_ids
            .iter()
            .map(|watch_id| {
                let outcome = match self.authorizer.validate(*watch_id) {
                    WatchValidation::Accepted => WatchOutcome::Accepted,
                    WatchValidation::Revoked => WatchOutcome::Revoked,
                    WatchValidation::Unknown => WatchOutcome::Unknown,
                };
                let reason = match outcome {
                    WatchOutcome::Accepted => String::new(),
                    WatchOutcome::Revoked => "watch rule is no longer granted".to_string(),
                    WatchOutcome::Unknown => "no record of this watch id".to_string(),
                    WatchOutcome::Unspecified => {
                        "authorizer returned an unspecified outcome".to_string()
                    }
                };
                WatchDecision {
                    watch_id: *watch_id,
                    outcome: outcome as i32,
                    reason,
                }
            })
            .collect();
        Ok(Response::new(WatchUpdateResponse { decisions }))
    }
}

/// The transport's `grpc.health.v1` service — `SERVING` only after a
/// broker Connect completed (the health-gate acceptance criterion).
#[derive(Debug, Clone)]
pub struct BrokerHealth {
    state: std::sync::Arc<BrokerState>,
}

impl BrokerHealth {
    pub fn new(state: std::sync::Arc<BrokerState>) -> Self {
        BrokerHealth { state }
    }
}

#[tonic::async_trait]
impl crate::labpb::health::health_server::Health for BrokerHealth {
    async fn check(
        &self,
        request: Request<crate::labpb::health::HealthCheckRequest>,
    ) -> Result<Response<crate::labpb::health::HealthCheckResponse>, Status> {
        let status = self.state.health_status(&request.into_inner().service);
        Ok(Response::new(crate::labpb::health::HealthCheckResponse {
            status: status as i32,
        }))
    }

    type WatchStream = std::pin::Pin<
        Box<
            dyn tokio_stream::Stream<
                    Item = Result<crate::labpb::health::HealthCheckResponse, Status>,
                > + Send,
        >,
    >;

    async fn watch(
        &self,
        request: Request<crate::labpb::health::HealthCheckRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let status = self.state.health_status(&request.into_inner().service);
        let stream = tokio_stream::once(Ok(crate::labpb::health::HealthCheckResponse {
            status: status as i32,
        }));
        Ok(Response::new(Box::pin(stream)))
    }
}

// ---------------------------------------------------------------------------
// Serving (the host side — synchronous bind before any broker spawn)
// ---------------------------------------------------------------------------

/// Serve the broker transport on `endpoint`. The endpoint is bound
/// **synchronously before this function returns** (the PR #19 race fix:
/// a broker spawned afterwards cannot die on a first connect against an
/// endpoint that does not exist yet). The serving task keeps running on
/// the current tokio runtime.
pub fn serve_broker_at(
    endpoint: BrokerEndpoint,
    service: BrokerService,
    health: BrokerHealth,
) -> Result<(), BrokerError> {
    let router = tonic::transport::Server::builder()
        .add_service(BrokerServer::new(service))
        .add_service(crate::labpb::health::health_server::HealthServer::new(
            health,
        ));
    match endpoint {
        BrokerEndpoint::UnixSocket(path) => {
            serve_unix_socket(path, router)?;
        }
        BrokerEndpoint::Tcp(addr) => {
            serve_tcp(addr, router)?;
        }
        BrokerEndpoint::NamedPipe(name) => {
            serve_named_pipe(name, router)?;
        }
    }
    Ok(())
}

/// Bind the UDS endpoint synchronously, then spawn the serving task.
#[cfg(unix)]
fn serve_unix_socket(
    path: PathBuf,
    router: tonic::transport::server::Router,
) -> Result<(), BrokerError> {
    let _ = std::fs::remove_file(&path); // stale socket from a killed prior run
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let listener = tokio::net::UnixListener::bind(&path).map_err(|e| BrokerError::Connect {
        endpoint: format!("unix:{}", path.display()),
        message: e.to_string(),
    })?;
    let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);
    tokio::spawn(router.serve_with_incoming(incoming));
    Ok(())
}

/// Off-unix twin: a UDS endpoint cannot be served here — the structured
/// connect error, never a panic (degradation is the design).
#[cfg(not(unix))]
fn serve_unix_socket(
    path: PathBuf,
    _router: tonic::transport::server::Router,
) -> Result<(), BrokerError> {
    Err(BrokerError::Connect {
        endpoint: format!("unix:{}", path.display()),
        message: "unix domain sockets are not available on this platform".to_string(),
    })
}

/// Bind the TCP endpoint synchronously, then spawn the serving task.
fn serve_tcp(addr: String, router: tonic::transport::server::Router) -> Result<(), BrokerError> {
    // Binding synchronously requires a std TcpListener converted into the
    // tokio one — the bind must have happened before this fn returns.
    let std_listener = std::net::TcpListener::bind(&addr).map_err(|e| BrokerError::Connect {
        endpoint: format!("tcp:{addr}"),
        message: e.to_string(),
    })?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| BrokerError::Connect {
            endpoint: format!("tcp:{addr}"),
            message: e.to_string(),
        })?;
    let listener =
        tokio::net::TcpListener::from_std(std_listener).map_err(|e| BrokerError::Connect {
            endpoint: format!("tcp:{addr}"),
            message: e.to_string(),
        })?;
    tokio::spawn(
        router.serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    Ok(())
}

/// A `Connected` adapter for an accepted named pipe — tonic's server
/// transport needs `AsyncRead + AsyncWrite + Connected`, and
/// `NamedPipeServer` is only the first two (same adapter as the lab mock
/// and the plugin supervisor, each crate carrying its own copy).
#[cfg(windows)]
mod pipe_incoming {
    use std::pin::Pin;
    use std::task::Context;
    use std::task::Poll;

    pub struct PipeIncoming {
        pub server: tokio::net::windows::named_pipe::NamedPipeServer,
    }

    impl tokio::io::AsyncRead for PipeIncoming {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.server).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncWrite for PipeIncoming {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.server).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.server).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.server).poll_shutdown(cx)
        }
    }

    impl tonic::transport::server::Connected for PipeIncoming {
        type ConnectInfo = ();

        fn connect_info(&self) -> Self::ConnectInfo {}
    }
}

/// Create the first named-pipe instance synchronously, then spawn the
/// accept loop and the serving task. `\\.\pipe\soryn-broker` exists the
/// moment this function returns — a broker spawned afterwards cannot
/// lose the race (PR #19).
#[cfg(windows)]
fn serve_named_pipe(
    name: String,
    router: tonic::transport::server::Router,
) -> Result<(), BrokerError> {
    let first = tokio::net::windows::named_pipe::ServerOptions::new()
        .first_pipe_instance(true)
        .create(&name)
        .map_err(|e| BrokerError::Connect {
            endpoint: format!("pipe:{name}"),
            message: e.to_string(),
        })?;
    let (connected_tx, connected_rx) =
        tokio::sync::mpsc::channel::<std::io::Result<pipe_incoming::PipeIncoming>>(64);
    tokio::spawn(async move {
        let mut listener = first;
        loop {
            if listener.connect().await.is_err() {
                break;
            }
            let next = match tokio::net::windows::named_pipe::ServerOptions::new().create(&name) {
                Ok(next) => next,
                Err(e) => {
                    eprintln!("broker transport could not create the next pipe instance: {e}");
                    break;
                }
            };
            let connected = std::mem::replace(&mut listener, next);
            if connected_tx
                .send(Ok(pipe_incoming::PipeIncoming { server: connected }))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    tokio::spawn(
        router.serve_with_incoming(tokio_stream::wrappers::ReceiverStream::new(connected_rx)),
    );
    Ok(())
}

/// Off-Windows: a structured degradation, not a panic — the pipe
/// transport is a Windows capability.
#[cfg(not(windows))]
fn serve_named_pipe(
    name: String,
    _router: tonic::transport::server::Router,
) -> Result<(), BrokerError> {
    Err(BrokerError::Connect {
        endpoint: format!("pipe:{name}"),
        message: "named-pipe transport is a Windows capability; this platform has no \
                  named-pipe server"
            .to_string(),
    })
}

// ---------------------------------------------------------------------------
// Client (the broker side — bounded connect budget)
// ---------------------------------------------------------------------------

/// The broker-side connection to the app's transport: one connect with a
/// bounded retry budget, then typed calls. The broker process owns this;
/// `broker-mock` exercises it on every platform CI can run.
pub struct BrokerConnection {
    endpoint: BrokerEndpoint,
    client: BrokerClient<tonic::transport::Channel>,
}

impl std::fmt::Debug for BrokerConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerConnection")
            .field("endpoint", &self.endpoint.label())
            .field("client", &"BrokerClient<Channel>")
            .finish()
    }
}

impl BrokerConnection {
    /// Connect within `budget`, retrying every [`CONNECT_POLL`]. The
    /// budget is a parameter so tests assert boundedness without waiting
    /// out the production default.
    pub async fn connect_bounded(
        endpoint: BrokerEndpoint,
        budget: Duration,
    ) -> Result<Self, BrokerError> {
        let label = endpoint.label();
        let started = Instant::now();
        // The loop exits in exactly two ways: a successful connect, or a
        // failed attempt observed after the budget expired — which breaks
        // carrying that attempt's error.
        let last_error = loop {
            match channel_once(&endpoint).await {
                Ok(channel) => {
                    return Ok(BrokerConnection {
                        endpoint,
                        client: BrokerClient::new(channel),
                    });
                }
                Err(e) => {
                    if started.elapsed() >= budget {
                        break e;
                    }
                }
            }
            tokio::time::sleep(CONNECT_POLL).await;
        };
        Err(BrokerError::ConnectTimeout {
            endpoint: label,
            budget_secs: budget.as_secs(),
            last_error,
        })
    }

    /// The (re)connect handshake: present every watch rule this broker
    /// holds, receive the host's per-rule revalidation decisions. Called
    /// on *every* (re)connect, never only the first.
    pub async fn connect_watches(
        &mut self,
        request: ConnectRequest,
    ) -> Result<ConnectResponse, BrokerError> {
        self.client
            .connect_watches(request)
            .await
            .map(|response| response.into_inner())
            .map_err(BrokerError::from_status)
    }

    /// Push one bounded event batch; returns the accepted count. Batches
    /// fail closed — a refusal is the whole batch, typed.
    pub async fn push_events(&mut self, batch: EventBatch) -> Result<u64, BrokerError> {
        self.client
            .push_events(batch)
            .await
            .map(|response| response.into_inner().accepted)
            .map_err(BrokerError::from_status)
    }

    /// The live watch-update poll (D4.5): present the watch ids this
    /// broker holds, receive the host's current per-rule verdict. Called
    /// on a [`WATCH_UPDATE_POLL`] cadence while connected; a host-side
    /// revocation takes effect at the next poll, never only at the next
    /// reconnect.
    pub async fn poll_watch_updates(
        &mut self,
        request: WatchUpdateRequest,
    ) -> Result<WatchUpdateResponse, BrokerError> {
        self.client
            .poll_watch_updates(request)
            .await
            .map(|response| response.into_inner())
            .map_err(BrokerError::from_status)
    }

    pub fn endpoint_label(&self) -> String {
        self.endpoint.label()
    }
}

/// One connect attempt for the endpoint. Returns the live channel the
/// typed client rides on — the caller's budget bounds the retries.
#[cfg(unix)]
async fn channel_once(endpoint: &BrokerEndpoint) -> Result<tonic::transport::Channel, String> {
    match endpoint {
        BrokerEndpoint::UnixSocket(path) => {
            let build = tonic::transport::Endpoint::from_shared("http://soryn.broker".to_string())
                .map_err(|e| e.to_string())?;
            let path = path.clone();
            build
                .connect_with_connector(tower::service_fn(move |_: tonic::codegen::http::Uri| {
                    let path = path.clone();
                    async move {
                        tokio::net::UnixStream::connect(&path)
                            .await
                            .map(hyper_util::rt::TokioIo::new)
                    }
                }))
                .await
                .map_err(|e| e.to_string())
        }
        BrokerEndpoint::Tcp(addr) => tcp_channel_once(addr).await,
        BrokerEndpoint::NamedPipe(name) => named_pipe_channel_once(name).await,
    }
}

#[cfg(not(unix))]
async fn channel_once(endpoint: &BrokerEndpoint) -> Result<tonic::transport::Channel, String> {
    match endpoint {
        BrokerEndpoint::UnixSocket(_) => {
            Err("unix domain sockets are not available on this platform".to_string())
        }
        BrokerEndpoint::Tcp(addr) => tcp_channel_once(addr).await,
        BrokerEndpoint::NamedPipe(name) => named_pipe_channel_once(name).await,
    }
}

async fn tcp_channel_once(addr: &str) -> Result<tonic::transport::Channel, String> {
    // D6.5: the guarded dial funnel — an armed egress audit refuses
    // and records any non-local endpoint here, before the socket
    // exists. Loopback TCP (the broker's documented local transport)
    // passes.
    let parsed: std::net::SocketAddr = addr
        .parse()
        .map_err(|e| format!("broker endpoint '{addr}' does not parse: {e}"))?;
    let (host, port) = (parsed.ip().to_string(), parsed.port());
    if let soryn_egress::DialDecision::Refused = soryn_egress::guarded_dial(&host, port) {
        return Err("egress audit: non-local dial refused (D6.5)".to_string());
    }
    tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .map_err(|e| e.to_string())?
        .connect()
        .await
        .map_err(|e| e.to_string())
}

/// The named-pipe connect attempt (Windows). `ERROR_PIPE_BUSY` (232)
/// means every pipe instance is occupied: the documented response is to
/// wait and retry, bounded here so a dead server cannot wedge the
/// caller (the outer [`BrokerConnection::connect_bounded`] budget bounds
/// non-busy failures too).
#[cfg(windows)]
async fn named_pipe_channel_once(name: &str) -> Result<tonic::transport::Channel, String> {
    const ERROR_PIPE_BUSY: i32 = 232;
    let build = tonic::transport::Endpoint::from_shared("http://soryn.pipe".to_string())
        .map_err(|e| e.to_string())?;
    let name = name.to_string();
    build
        .connect_with_connector(tower::service_fn(move |_: tonic::codegen::http::Uri| {
            let name = name.clone();
            async move {
                for attempt in 0..25u32 {
                    match tokio::net::windows::named_pipe::ClientOptions::new().open(&name) {
                        Ok(client) => return Ok(hyper_util::rt::TokioIo::new(client)),
                        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                            tokio::time::sleep(Duration::from_millis(
                                20u64 * u64::from(attempt) + 20,
                            ))
                            .await;
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "named pipe stayed busy (ERROR_PIPE_BUSY)",
                ))
            }
        }))
        .await
        .map_err(|e| e.to_string())
}

/// Off-Windows: a structured degradation, not a panic.
#[cfg(not(windows))]
async fn named_pipe_channel_once(name: &str) -> Result<tonic::transport::Channel, String> {
    Err(format!(
        "named-pipe transport is a Windows capability; pipe:{name} cannot be connected here"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch(id: u64) -> WatchRule {
        WatchRule {
            watch_id: id,
            path: format!("/tmp/watch-{id}"),
            subtree: true,
        }
    }

    #[test]
    fn revalidation_decides_per_watch_and_records_refusals() {
        let state = BrokerState::new();
        let rules = InMemoryWatchRules::new();
        rules.grant(1);
        rules.grant(2);
        assert!(!state.is_initialized());

        let decisions = state.revalidate("broker-mock", &[watch(1), watch(2), watch(3)], &rules);
        let outcomes: Vec<(u64, WatchOutcome)> = decisions
            .iter()
            .map(|d| {
                (
                    d.watch_id,
                    WatchOutcome::try_from(d.outcome).expect("known outcome"),
                )
            })
            .collect();
        assert_eq!(
            outcomes,
            vec![
                (1, WatchOutcome::Accepted),
                (2, WatchOutcome::Accepted),
                (3, WatchOutcome::Revoked),
            ]
        );
        assert!(state.is_initialized());
        assert_eq!(state.client_name().as_deref(), Some("broker-mock"));
        assert_eq!(state.accepted_watch_count(), 2);

        // The refusals are in the log, typed.
        let log = state.log();
        assert!(log.contains(&BrokerLogEntry::Connected {
            client_name: "broker-mock".to_string(),
        }));
        assert!(log.contains(&BrokerLogEntry::WatchRefused { watch_id: 3 }));
    }

    #[test]
    fn reconnected_broker_never_resurrects_a_revoked_watch() {
        let state = BrokerState::new();
        let rules = InMemoryWatchRules::new();
        rules.grant(1);
        rules.grant(2);

        let first = state.revalidate("broker", &[watch(1), watch(2)], &rules);
        assert!(first
            .iter()
            .all(|d| d.outcome == WatchOutcome::Accepted as i32));

        // Revoked while the broker was "down".
        rules.revoke(2);

        // The restarted broker re-presents both watches; the host answers
        // per rule and keeps watch 2's events refused.
        let second = state.revalidate("broker", &[watch(1), watch(2)], &rules);
        let outcomes: Vec<(u64, WatchOutcome)> = second
            .iter()
            .map(|d| {
                (
                    d.watch_id,
                    WatchOutcome::try_from(d.outcome).expect("known outcome"),
                )
            })
            .collect();
        assert_eq!(
            outcomes,
            vec![(1, WatchOutcome::Accepted), (2, WatchOutcome::Revoked)]
        );

        let err = state
            .accept_batch(1, &[2], 64)
            .expect_err("a revoked watch's events are refused");
        assert_eq!(err, BatchRejection::WatchNotActive { watch_id: 2 });
        // Watch 1 still flows.
        state
            .accept_batch(2, &[1], 64)
            .expect("accepted watch flows");
    }

    #[test]
    fn batch_before_connect_is_rejected_not_initialized() {
        let state = BrokerState::new();
        let err = state
            .accept_batch(1, &[1], 16)
            .expect_err("nothing is accepted before a Connect");
        assert_eq!(err, BatchRejection::NotInitialized);
        assert!(state
            .log()
            .iter()
            .any(|e| matches!(e, BrokerLogEntry::BatchRefused { .. })));
    }

    #[test]
    fn oversized_batch_is_rejected_by_the_budget() {
        let state = BrokerState::new();
        let rules = InMemoryWatchRules::new();
        rules.grant(1);
        state.revalidate("broker", &[watch(1)], &rules);

        let err = state
            .accept_batch(1, &[1], MAX_EVENT_BATCH_BYTES + 1)
            .expect_err("over-budget batches are refused");
        assert_eq!(
            err,
            BatchRejection::TooLarge {
                size: MAX_EVENT_BATCH_BYTES + 1,
                budget: MAX_EVENT_BATCH_BYTES,
            }
        );
        assert!(state
            .log()
            .iter()
            .any(|e| matches!(e, BrokerLogEntry::BatchRefused { .. })));
    }

    #[test]
    fn accepted_batch_lands_in_the_log() {
        let state = BrokerState::new();
        let rules = InMemoryWatchRules::new();
        rules.grant(7);
        state.revalidate("broker", &[watch(7)], &rules);
        state
            .accept_batch(42, &[7, 7], 128)
            .expect("an in-budget batch over an accepted watch is accepted");
        assert!(state.log().contains(&BrokerLogEntry::BatchAccepted {
            sequence: 42,
            events: 2,
        }));
    }

    #[test]
    fn error_kinds_are_stable() {
        assert_eq!(
            BrokerError::NotInitialized {
                message: String::new()
            }
            .kind(),
            "not_initialized"
        );
        assert_eq!(
            BrokerError::BatchRejected {
                message: String::new()
            }
            .kind(),
            "batch_rejected"
        );
        assert_eq!(
            BrokerError::WatchRefused {
                message: String::new()
            }
            .kind(),
            "watch_refused"
        );
        assert_eq!(
            BrokerError::Connect {
                endpoint: String::new(),
                message: String::new(),
            }
            .kind(),
            "connect"
        );
        assert_eq!(
            BrokerError::ConnectTimeout {
                endpoint: String::new(),
                budget_secs: 10,
                last_error: String::new(),
            }
            .kind(),
            "connect_timeout"
        );
        assert_eq!(
            BrokerError::Rpc {
                code: String::new(),
                message: String::new(),
            }
            .kind(),
            "rpc"
        );
    }

    #[test]
    fn endpoint_labels_round_trip_through_parse() {
        let endpoints = vec![
            BrokerEndpoint::UnixSocket(PathBuf::from("/tmp/soryn.sock")),
            BrokerEndpoint::Tcp("127.0.0.1:9000".to_string()),
            BrokerEndpoint::NamedPipe(r"\\.\pipe\soryn-broker".to_string()),
        ];
        for endpoint in endpoints {
            let parsed = BrokerEndpoint::parse(&endpoint.label())
                .unwrap_or_else(|| panic!("label parses: {}", endpoint.label()));
            assert_eq!(parsed, endpoint);
        }
        assert!(BrokerEndpoint::parse("nonsense").is_none());
    }

    #[test]
    fn status_mapping_is_typed_by_code() {
        let err =
            BrokerError::from_status(Status::failed_precondition("broker.not_initialized: gate"));
        assert_eq!(err.kind(), "not_initialized");
        let err = BrokerError::from_status(Status::permission_denied("broker.watch_refused: w"));
        assert_eq!(err.kind(), "watch_refused");
        let err = BrokerError::from_status(Status::invalid_argument("broker.batch_too_large: b"));
        assert_eq!(err.kind(), "batch_rejected");
        let err = BrokerError::from_status(Status::internal("boom"));
        assert_eq!(err.kind(), "rpc");
    }

    #[test]
    fn health_status_follows_the_init_gate() {
        use crate::labpb::health::health_check_response::ServingStatus;
        let state = BrokerState::new();
        assert_eq!(
            state.health_status(BROKER_SERVICE_NAME),
            ServingStatus::NotServing
        );
        let rules = InMemoryWatchRules::new();
        rules.grant(1);
        state.revalidate("broker", &[watch(1)], &rules);
        assert_eq!(
            state.health_status(BROKER_SERVICE_NAME),
            ServingStatus::Serving
        );
        assert_eq!(state.health_status(""), ServingStatus::Serving);
        assert_eq!(
            state.health_status("soryn.lab.v1.Lab"),
            ServingStatus::ServiceUnknown
        );
    }
}

//! The [`FileEventSource`] backend trait and its implementations — the
//! soryn-lab `LabBackend` multi-backend pattern (spec D1, art_6H3UPnDm):
//!
//! - [`BrokerSource`] — the real driver path; the broker transport is
//!   wired by stage-3 D2/D4, so D1's placeholder fails typed.
//! - [`WatcherSource`] — the user-mode fallback; implemented by stage-3
//!   D3 (USN journal + `ReadDirectoryChangesW` hints), so D1's placeholder
//!   fails typed.
//! - [`UnavailableSource`] — the degraded stub (the default assembly):
//!   the capabilities register, plan, and gate normally, and every call
//!   fails typed with the reason — never a panic, never a silent empty
//!   result.
//! - [`ScriptedSource`] — the deterministic in-process reference backend
//!   (the `LocalLab` slot): a test host feeds synthetic events through a
//!   [`ScriptedSourceHandle`] and the real capability/pump path consumes
//!   them, so the full app-side path is exercised without Windows or a
//!   driver.
//!
//! Env assembly ([`fs_event_source_from_env`]) picks the backend:
//! `SORYN_FS_SOURCE` (`driver|watcher|off`), with `SORYN_BROKER_ENDPOINT`
//! naming the broker for the driver path. Unset means the unavailable
//! stub — the catalog is identical with or without configuration.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::error::FsError;
use crate::event::{EventBatch, EventsQuery, FileEvent, WatchAck, WatchRequest};

/// Type-erased future, the soryn-lab device: keeps the trait object-safe
/// across await points without the RPITIT Send trap.
pub type SourceFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, FsError>> + Send + 'a>>;

/// The live event stream the pump consumes. Handed out exactly once.
pub type EventStream = mpsc::UnboundedReceiver<FileEvent>;

/// One file-event backend: whatever answers the three `fs.*` calls and
/// (for a live source) hands the pump its event stream.
pub trait FileEventSource: Send + Sync + 'static {
    fn watch_start(&self, request: WatchRequest) -> SourceFuture<'_, WatchAck>;
    fn watch_stop(&self, watch_id: u64) -> SourceFuture<'_, WatchAck>;
    fn events(&self, query: EventsQuery) -> SourceFuture<'_, EventBatch>;
    /// Take the live event stream for the pump. Errors typed once taken —
    /// exactly one pump owns delivery.
    fn take_event_stream(&self) -> SourceFuture<'_, EventStream>;
}

/// The degraded stub (default assembly): every call fails typed with the
/// reason — the `UnavailableLab` pattern from soryn-lab.
pub struct UnavailableSource {
    reason: String,
}

impl UnavailableSource {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    fn unavailable<T>(&self) -> Result<T, FsError> {
        Err(FsError::Unavailable {
            reason: self.reason.clone(),
        })
    }
}

impl FileEventSource for UnavailableSource {
    fn watch_start(&self, _request: WatchRequest) -> SourceFuture<'_, WatchAck> {
        let result = self.unavailable();
        Box::pin(async move { result })
    }

    fn watch_stop(&self, _watch_id: u64) -> SourceFuture<'_, WatchAck> {
        let result = self.unavailable();
        Box::pin(async move { result })
    }

    fn events(&self, _query: EventsQuery) -> SourceFuture<'_, EventBatch> {
        let result = self.unavailable();
        Box::pin(async move { result })
    }

    fn take_event_stream(&self) -> SourceFuture<'_, EventStream> {
        let result = self.unavailable();
        Box::pin(async move { result })
    }
}

/// The driver-path backend: the app's broker connects to the minifilter's
/// communication port (D4/D5). The gRPC transport to the broker is D2/D4
/// work — until it lands, every call degrades typed with the endpoint
/// named, so an assembly that selects `SORYN_FS_SOURCE=driver` is honest
/// about why nothing flows.
pub struct BrokerSource {
    reason: String,
}

impl BrokerSource {
    /// `endpoint` comes from `SORYN_BROKER_ENDPOINT`; it may be absent —
    /// the source still constructs and fails typed on use.
    pub fn new(endpoint: Option<String>) -> Self {
        Self {
            reason: match endpoint {
                Some(endpoint) => format!(
                    "broker transport not wired until stage-3 D2/D4 (endpoint '{endpoint}')"
                ),
                None => "SORYN_FS_SOURCE=driver requires SORYN_BROKER_ENDPOINT".to_owned(),
            },
        }
    }

    fn unavailable<T>(&self) -> Result<T, FsError> {
        Err(FsError::Unavailable {
            reason: self.reason.clone(),
        })
    }
}

impl FileEventSource for BrokerSource {
    fn watch_start(&self, _request: WatchRequest) -> SourceFuture<'_, WatchAck> {
        let result = self.unavailable();
        Box::pin(async move { result })
    }

    fn watch_stop(&self, _watch_id: u64) -> SourceFuture<'_, WatchAck> {
        let result = self.unavailable();
        Box::pin(async move { result })
    }

    fn events(&self, _query: EventsQuery) -> SourceFuture<'_, EventBatch> {
        let result = self.unavailable();
        Box::pin(async move { result })
    }

    fn take_event_stream(&self) -> SourceFuture<'_, EventStream> {
        let result = self.unavailable();
        Box::pin(async move { result })
    }
}

/// The user-mode fallback backend (stage-3 D3): a USN-journal watcher
/// with `ReadDirectoryChangesW` latency hints, behind this same trait —
/// the capability consumer cannot tell which source produced an event.
/// Implemented in [`crate::watcher::runtime`]; re-exported here so the
/// backend set stays in one list.
pub use crate::watcher::runtime::WatcherSource;

/// The deterministic in-process reference backend (the `LocalLab` slot):
/// watches live in a table here, events delivered through a
/// [`ScriptedSourceHandle`] are recorded and pushed onto the stream the
/// pump takes. It backs the D1 e2e and any assembly that wants the real
/// capability/pump path with synthetic events — D2's `broker-mock` serves
/// the same contract over real transport.
pub struct ScriptedSource {
    inner: Arc<ScriptedInner>,
}

struct ScriptedInner {
    next_watch_id: AtomicU64,
    watches: Mutex<HashMap<u64, Vec<String>>>,
    events: Mutex<Vec<FileEvent>>,
    sender: Mutex<Option<mpsc::UnboundedSender<FileEvent>>>,
    receiver: Mutex<Option<EventStream>>,
}

impl ScriptedSource {
    /// Build the source and the handle a test host uses to deliver
    /// synthetic events.
    pub fn new() -> (Self, ScriptedSourceHandle) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let inner = Arc::new(ScriptedInner {
            next_watch_id: AtomicU64::new(1),
            watches: Mutex::new(HashMap::new()),
            events: Mutex::new(Vec::new()),
            sender: Mutex::new(Some(sender)),
            receiver: Mutex::new(Some(receiver)),
        });
        (
            Self {
                inner: Arc::clone(&inner),
            },
            ScriptedSourceHandle { inner },
        )
    }
}

/// The delivery side of a [`ScriptedSource`]: feed synthetic events the
/// pump will pick up. Cloneable — several producers can deliver.
#[derive(Clone)]
pub struct ScriptedSourceHandle {
    inner: Arc<ScriptedInner>,
}

impl ScriptedSourceHandle {
    /// Record and stream one synthetic event.
    pub fn deliver(&self, event: FileEvent) {
        self.inner
            .events
            .lock()
            .expect("scripted source events mutex poisoned")
            .push(event.clone());
        if let Some(sender) = self
            .inner
            .sender
            .lock()
            .expect("scripted source sender mutex poisoned")
            .as_ref()
        {
            // Unbounded channel: send fails only when the receiver was
            // dropped (pump gone) — that is a shutdown race, not an error
            // to surface to a test host.
            let _ = sender.send(event);
        }
    }
}

impl FileEventSource for ScriptedSource {
    fn watch_start(&self, request: WatchRequest) -> SourceFuture<'_, WatchAck> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let watch_id = inner.next_watch_id.fetch_add(1, Ordering::SeqCst);
            inner
                .watches
                .lock()
                .expect("scripted source watches mutex poisoned")
                .insert(watch_id, request.paths);
            Ok(WatchAck { watch_id })
        })
    }

    fn watch_stop(&self, watch_id: u64) -> SourceFuture<'_, WatchAck> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner
                .watches
                .lock()
                .expect("scripted source watches mutex poisoned")
                .remove(&watch_id)
                .ok_or(FsError::NoWatch { watch_id })?;
            Ok(WatchAck { watch_id })
        })
    }

    fn events(&self, query: EventsQuery) -> SourceFuture<'_, EventBatch> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let events = inner
                .events
                .lock()
                .expect("scripted source events mutex poisoned");
            let matched = events
                .iter()
                .filter(|event| query.watch_id.is_none_or(|id| event.watch_id == id))
                .take(query.limit.unwrap_or(usize::MAX))
                .cloned()
                .collect();
            Ok(EventBatch { events: matched })
        })
    }

    fn take_event_stream(&self) -> SourceFuture<'_, EventStream> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            // Exactly one pump owns delivery: the receiver is handed out
            // once, then the slot is empty and further takes fail typed.
            inner
                .receiver
                .lock()
                .expect("scripted source receiver mutex poisoned")
                .take()
                .ok_or(FsError::StreamTaken)
        })
    }
}

/// Env var naming the fs-event backend (`driver|watcher|off`).
pub const FS_SOURCE_ENV: &str = "SORYN_FS_SOURCE";

/// Env var naming the broker endpoint for the driver path.
pub const BROKER_ENDPOINT_ENV: &str = "SORYN_BROKER_ENDPOINT";

/// Backend for assembly, parameterized so it is testable without touching
/// process-global env state.
fn source_from_parts(fs_source: Option<&str>, endpoint: Option<&str>) -> Arc<dyn FileEventSource> {
    match fs_source {
        None => Arc::new(UnavailableSource::new(
            "no broker/driver configured: set SORYN_FS_SOURCE (driver|watcher|off)",
        )),
        Some("off") => Arc::new(UnavailableSource::new(
            "fs events disabled: SORYN_FS_SOURCE=off",
        )),
        Some("driver") => Arc::new(BrokerSource::new(endpoint.map(str::to_owned))),
        Some("watcher") => Arc::new(WatcherSource::new()),
        Some(other) => Arc::new(UnavailableSource::new(format!(
            "invalid {FS_SOURCE_ENV} '{other}' (driver|watcher|off)"
        ))),
    }
}

/// Backend for assembly: the env-selected source — unavailable stub when
/// `SORYN_FS_SOURCE` is unset (degradation is the design; the catalog is
/// identical either way).
pub fn fs_event_source_from_env() -> Arc<dyn FileEventSource> {
    source_from_parts(
        std::env::var(FS_SOURCE_ENV).ok().as_deref(),
        std::env::var(BROKER_ENDPOINT_ENV).ok().as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind_of(source: &Arc<dyn FileEventSource>) -> &'static str {
        // Every D1 backend answers a call with an FsError; the kind tag is
        // what the capabilities surface.
        futures_block(source.watch_start(WatchRequest {
            paths: vec!["/".into()],
        }))
        .expect_err("placeholder backends fail typed")
        .kind()
    }

    /// pollster is the house sync-bridge for one-off awaits in tests.
    fn futures_block<T>(future: impl std::future::Future<Output = T>) -> T {
        pollster::block_on(future)
    }

    #[test]
    fn source_selection_names_each_backend_by_reason() {
        // Unset → the stub whose reason names the cure.
        let unset = source_from_parts(None, None);
        assert_eq!(kind_of(&unset), "unavailable");
        assert!(unavailable_reason(&unset).contains("no broker/driver configured"));

        // driver without an endpoint → typed, naming the missing env var.
        let driver = source_from_parts(Some("driver"), None);
        assert_eq!(kind_of(&driver), "unavailable");
        assert!(unavailable_reason(&driver).contains("SORYN_BROKER_ENDPOINT"));

        // driver with an endpoint → typed until D2/D4 wire the transport.
        let driver_wired = source_from_parts(Some("driver"), Some("\\\\.\\pipe\\soryn-broker"));
        assert_eq!(kind_of(&driver_wired), "unavailable");
        assert!(unavailable_reason(&driver_wired).contains("not wired"));

        // watcher → the real D3 backend. Off-Windows it degrades typed
        // (the USN journal + RDCW need Windows); on Windows it serves.
        let watcher = source_from_parts(Some("watcher"), None);
        assert_eq!(kind_of(&watcher), "unavailable");
        assert!(unavailable_reason(&watcher).contains("Windows"));

        // An unknown value degrades to the stub, not a panic.
        let invalid = source_from_parts(Some("telepathy"), None);
        assert_eq!(kind_of(&invalid), "unavailable");
        assert!(unavailable_reason(&invalid).contains("telepathy"));
    }

    fn unavailable_reason(source: &Arc<dyn FileEventSource>) -> String {
        let error = futures_block(source.watch_start(WatchRequest {
            paths: vec!["/".into()],
        }))
        .expect_err("placeholder backends fail typed");
        match error {
            FsError::Unavailable { reason } => reason,
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn scripted_source_watch_round_trip_and_single_stream() {
        let (source, handle) = ScriptedSource::new();
        let source = Arc::new(source);

        let ack = source
            .watch_start(WatchRequest {
                paths: vec!["~/scans".into()],
            })
            .await
            .unwrap();
        assert_eq!(ack.watch_id, 1);

        // The stream is handed out exactly once.
        source.take_event_stream().await.unwrap();
        assert!(matches!(
            source.take_event_stream().await,
            Err(FsError::StreamTaken)
        ));

        // Stop then event: unknown id → typed NoWatch.
        source.watch_stop(ack.watch_id).await.unwrap();
        assert!(matches!(
            source.watch_stop(ack.watch_id).await,
            Err(FsError::NoWatch { .. })
        ));

        // Delivered events are recorded even with the receiver taken.
        handle.deliver(FileEvent {
            watch_id: ack.watch_id,
            path: "~/scans/invoice.pdf".into(),
            action: "modified".into(),
            timestamp_ms: 42,
            previous_path: None,
        });
        let batch = source
            .events(EventsQuery {
                watch_id: Some(ack.watch_id),
                limit: None,
            })
            .await
            .unwrap();
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].path, "~/scans/invoice.pdf");
    }
}

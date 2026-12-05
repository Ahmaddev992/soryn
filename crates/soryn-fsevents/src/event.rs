//! File-event wire types: the request/response shapes the
//! [`crate::FileEventSource`] backends answer and the pump delivers.
//!
//! Deliberately plain structs (no serde, no prost): the capabilities parse
//! them out of JSON input field by field (the soryn-lab handler convention)
//! and the eventual `soryn.broker.v1` protobufs (D2) are mapped onto them,
//! keeping this crate transport-free.

/// One file-system event. `timestamp_ms` is part of the event data — no
/// wall clock on this path (the soryn-lab determinism rule): the driver,
/// the watcher, or the test supplies it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEvent {
    /// The watch the event belongs to (the id `fs.watch_start` returned).
    pub watch_id: u64,
    /// Path of the changed file, as the source reports it.
    pub path: String,
    /// What happened — a source-defined action token (`created`,
    /// `modified`, `deleted`, `renamed`, ...).
    pub action: String,
    pub timestamp_ms: u64,
    /// For a `renamed` event: the path the file had before the rename,
    /// when the source can know it (the FRN map holds the old path
    /// until the new name is applied). `None` from sources that report
    /// only the new name — consumers use it to retire the old index
    /// document and to follow note anchors pointing at the old path.
    pub previous_path: Option<String>,
}

/// A `fs.watch_start` request to the backend: the paths to watch. The
/// reaction rule is capability-layer state (see [`crate::capability`]) —
/// the backend only owns the watch itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchRequest {
    pub paths: Vec<String>,
}

/// The backend's acknowledgement of a registered (or stopped) watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchAck {
    pub watch_id: u64,
}

/// A `fs.events` query: replay recorded events, optionally filtered by
/// watch and bounded by a limit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EventsQuery {
    pub watch_id: Option<u64>,
    pub limit: Option<usize>,
}

/// The answer to a `fs.events` query.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EventBatch {
    pub events: Vec<FileEvent>,
}

impl EventBatch {
    /// JSON shape the `fs.events` capability returns.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "events": self.events.iter()
                .map(|event| serde_json::json!({
                    "watch_id": event.watch_id,
                    "path": event.path,
                    "action": event.action,
                    "timestamp_ms": event.timestamp_ms,
                }))
                .collect::<Vec<_>>(),
        })
    }
}

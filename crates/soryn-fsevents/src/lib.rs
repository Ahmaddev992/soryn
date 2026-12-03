//! SORYN file events — watch rules, event query, and the delivery pump
//! for the shell's `fs.*` capabilities (stage-3 deliverable D1, spec
//! art_6H3UPnDm).
//!
//! One backend trait, three production implementations (the soryn-lab
//! `LabBackend` multi-backend pattern), plus a scripted reference backend:
//!
//! - [`BrokerSource`] — the driver path: the minifilter reports events to
//!   the user-mode broker, the broker to the app. The broker transport is
//!   stage-3 D2/D4; until wired it degrades typed.
//! - [`WatcherSource`] — the user-mode fallback (USN change journal +
//!   `ReadDirectoryChangesW` hints), stage-3 D3; until then it degrades
//!   typed.
//! - [`UnavailableSource`] — the degraded stub, the default assembly: the
//!   capabilities always register, plan, and gate; calls fail typed with
//!   the reason (house rule: degradation is the design).
//! - [`ScriptedSource`] — the deterministic in-process reference backend
//!   a test host feeds synthetic events through (the `LocalLab` slot).
//!
//! The event pump ([`FsEvents::run_pump`]) is a long-lived tokio task:
//! per delivery it invokes the watch's reaction capability through
//! `registry.invoke` on the watch owner's behalf — scope-checked and
//! traced exactly like a shell intent. A revoked scope turns delivery
//! into a recorded typed denial, fail-closed; the executor itself needs
//! zero changes.
//!
//! Transport-free by construction: the `soryn.broker.v1` gRPC mapping
//! lands with D2 in soryn-ipc, so this crate never grows a client.

pub mod capability;
pub mod error;
pub mod event;
pub mod pump;
pub mod source;
pub mod watcher;

pub use capability::{
    register_fs_event_capabilities, DeliveryLog, DeliveryRecord, FsEvents, ReactRule, WatchRule,
    WatchTable, EVENTS_CAPABILITY, WATCH_START_CAPABILITY, WATCH_STOP_CAPABILITY,
};
pub use error::FsError;
pub use event::{EventBatch, EventsQuery, FileEvent, WatchAck, WatchRequest};
pub use source::{
    fs_event_source_from_env, BrokerSource, FileEventSource, ScriptedSource, ScriptedSourceHandle,
    UnavailableSource, WatcherSource, BROKER_ENDPOINT_ENV, FS_SOURCE_ENV,
};

/// Crate version, reported by the shell status line.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

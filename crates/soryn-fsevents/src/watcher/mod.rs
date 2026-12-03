//! The user-mode fallback watcher (stage-3 D3): USN change journal as the
//! correctness backbone, `ReadDirectoryChangesW` as latency hints only,
//! full reconciliation — recorded — on overflow, watcher error, or
//! journal gap. Pure decision logic lives in platform-free modules;
//! the Windows API layer is compile-gated on the msvc CI leg.

pub mod checkpoint;
pub mod coalesce;
pub mod journal;
pub mod platform;
pub mod reconcile;
pub mod runtime;
pub mod scan;

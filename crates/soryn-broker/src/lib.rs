//! SORYN user-mode broker (stage-3 D4): the persistent supervised
//! sidecar holding the minifilter's filter-port connection, bridging
//! file events to the app over `soryn.broker.v1`.
//!
//! Layout:
//! - [`port_protocol`] — the pinned D5 contract mirror (pure, tested);
//! - [`filter_port`] — the filter-port client seam;
//! - [`filter_port_windows`] — the fltlib runtime (compile-gated);
//! - [`session`] — connect/hello/revalidate/bridge logic (tested);
//! - [`broker_source`] — the app-side `FileEventSource`;
//! - [`sandboxed_spawner`] — `SpawnSandbox` behind `ProcessSpawner`;
//! - [`host`] — the supervisor (SERVING gate, drain, backoff).
//!
//! The binary itself is `src/bin/soryn-broker.rs`: parse the app
//! endpoint from argv, open the driver's port, run the session.

pub mod broker_source;
pub mod error;
pub mod filter_port;
pub mod host;
pub mod port_protocol;
pub mod sandboxed_spawner;
pub mod session;

#[cfg(windows)]
pub mod filter_port_windows;

pub use error::BrokerError;
pub use host::BrokerHost;
pub use host::BrokerHostConfig;
pub use host::Phase;

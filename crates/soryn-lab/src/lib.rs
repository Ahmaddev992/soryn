//! SORYN lab host — sidecar lifecycle and client for `soryn.lab.v1`
//! (stage-2 deliverable D1, spec art_oGldoTy8).
//!
//! The lab tier is a **sidecar**: a separate process (Julia in D4; Mojo as
//! an experimental backend) serving the lab contract over gRPC. This crate
//! owns the parent side of that relationship and nothing else — analytics
//! capabilities and registry registration are D4.
//!
//! Lifecycle rules (spec D1):
//! - **SERVING-only-after-init.** The host polls `grpc.health.v1` and treats
//!   `SERVING` as the only ready signal; `NOT_SERVING`/`UNKNOWN` before the
//!   sidecar finishes init is expected, not an error.
//! - **Explicit shutdown with bounded drain.** Shutdown closes the sidecar's
//!   stdin — EOF is the drain-and-exit request — waits up to the drain
//!   budget for a clean exit, then kills. A sidecar that ignores EOF is
//!   killed, not negotiated with.
//! - **Parent-owned restart backoff behind an injectable fake clock.**
//!   Supervision detects child death, suspends with a structured error, and
//!   restarts with exponential backoff through the [`clock::Sleeper`] trait,
//!   so schedules are asserted deterministically with [`clock::FakeSleeper`].
//! - **Degradation is the design.** A sidecar that cannot be reached is a
//!   structured [`error::LabError`] with a stable `kind()` tag, never a
//!   panic (house rule, mirrors `BackendStatus::Unavailable` in soryn-ai).
//!
//! Transport: Unix domain sockets are the Unix sidecar endpoint; TCP is
//! what the Julia spike serves over (HTTP.jl backend). The Windows
//! named-pipe twin of the UDS endpoint lands with the helper-process work
//! (D3). Bulk tensors never flow here — they ride the shm rings behind the
//! `OpenChannel` grant with FlatBuffers schema ids >= 3 (one job per
//! channel, spec "The Interop Layer").

pub mod capability;
pub mod client;
pub mod clock;
pub mod endpoint;
pub mod error;
pub mod mock;
#[cfg(feature = "mojo")]
pub mod mojo;
pub mod pipelines;
pub mod process;
pub mod restart;
pub mod sidecar;

/// Type-erased future used by the sidecar connect/suspend chain. Plain
/// `async fn`s there trip the rustc#106727 "Send is not general enough"
/// auto-trait bug inside `tokio::spawn`; erasing the future type at each
/// layer makes the `Send` proof concrete. See `sidecar::SidecarHost`.
pub(crate) type LabFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

pub use capability::{
    lab_backend_from_env, register_lab_capabilities, LabBackend, LocalLab, SidecarLab,
    UnavailableLab, DETECT_ANOMALIES_CAPABILITY, LAB_ENDPOINT_ENV, RANK_CAPABILITY,
    TIMING_ANOMALIES_CAPABILITY, USAGE_ANALYTICS_CAPABILITY,
};
pub use client::{LabClient, LAB_SERVICE_NAME};
pub use clock::{FakeSleeper, Sleeper, TokioSleeper};
pub use endpoint::SidecarEndpoint;
pub use error::LabError;
pub use process::{ProcessSpawner, SidecarProcess, SpawnSpec, TokioSpawner};
pub use restart::RestartPolicy;
pub use sidecar::{Phase, SidecarConfig, SidecarHost};

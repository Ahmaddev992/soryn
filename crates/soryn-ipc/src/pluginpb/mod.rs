//! Generated protobuf and tonic code for `soryn.plugin.v1` (stage-2 D3).
//!
//! Committed so builds never require `protoc` — same rule as
//! [`crate::controlpb`] and [`crate::labpb`]. Regenerate only when
//! `proto/soryn.plugin.v1.proto` changes (tonic-prost-build 0.14 /
//! prost 0.14, authoring-time only; never part of the build).
//!
//! Field numbers are never reused; breaking changes are a new package
//! (`soryn.plugin.v2`), never a mutation of v1.
//!
//! Direction note: the *helper process* is the gRPC client of
//! [`helper_supervisor_client::HelperSupervisorClient`]; the host serves
//! [`helper_supervisor_server::HelperSupervisor`]. The helper connects by
//! name (UDS path / named pipe passed as argv[1]) — no inherited handles,
//! which is what makes the Windows `bInheritHandles=FALSE` spawn work.

/// `soryn.plugin.v1` — the plugin-helper contract: run dispatch,
/// capability-call proxying, and outcome submission.
pub mod plugin {
    include!("soryn.plugin.v1.rs");
}

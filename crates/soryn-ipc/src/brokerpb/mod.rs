//! Generated protobuf and tonic code for `soryn.broker.v1` (stage-3 D2).
//!
//! Committed so builds never require `protoc` — same rule as
//! [`crate::controlpb`], [`crate::labpb`], and [`crate::pluginpb`].
//! Regenerate only when `proto/soryn.broker.v1.proto` changes
//! (tonic-prost-build 0.14 / prost 0.14, authoring-time only; never part
//! of the build).
//!
//! Field numbers are never reused; breaking changes are a new package
//! (`soryn.broker.v2`), never a mutation of v1.
//!
//! Direction note: the *app* is the gRPC server of
//! [`broker_server::Broker`]; the broker process is the client of
//! [`broker_client::BrokerClient`]. The broker connects by name (UDS
//! path / named pipe passed as argv) — the plugin-helper direction, which
//! is what makes the Windows `bInheritHandles=FALSE` spawn work. The
//! `grpc.health.v1` types this service is health-gated with are vendored
//! once under [`crate::labpb::health`] and reused here — same canonical
//! proto, never a second vendored copy.

/// `soryn.broker.v1` — the broker contract: watch-rule (re)validation on
/// every (re)connect and bounded file-event batch delivery.
pub mod broker {
    include!("soryn.broker.v1.rs");
}

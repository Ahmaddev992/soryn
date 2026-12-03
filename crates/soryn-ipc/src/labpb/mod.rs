//! Generated protobuf and tonic code for `soryn.lab.v1` and
//! `grpc.health.v1` (vendored canonical health proto).
//!
//! Committed so builds never require `protoc` — same rule as
//! [`crate::controlpb`]. Regenerate only when
//! `proto/soryn.lab.v1.proto` (or the vendored health proto) changes:
//!
//! ```text
//! # authoring-time only; never part of the build
//! PROTOC=/path/to/protoc cargo run  # tonic-prost-build 0.14 / prost 0.14,
//!                                   # compile_protos(["soryn.lab.v1.proto",
//!                                   #  "grpc/health/v1/health.proto"],
//!                                   #  include=["proto/"], out_dir=src/labpb)
//! ```
//!
//! Field numbers are never reused; breaking changes are a new package
//! (`soryn.lab.v2`), never a mutation of v1.

/// `grpc.health.v1` — the canonical gRPC health protocol, served by every
/// lab sidecar and polled by the [`crate::controlpb`]-style host in
/// soryn-lab. SERVING is the only ready signal; NOT_SERVING/UNKNOWN before
/// sidecar init is expected.
pub mod health {
    include!("grpc.health.v1.rs");
}

/// `soryn.lab.v1` — the lab contract: control-rate analytics calls. Bulk
/// tensors ride shm with FlatBuffers schema ids >= 3, never this tier.
pub mod lab {
    include!("soryn.lab.v1.rs");
}

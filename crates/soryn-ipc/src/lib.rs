//! SORYN IPC — the interop layer itself.
//!
//! One job per channel (spec, "The Interop Layer"):
//! - **C ABI** ([`abi`]) — in-process calls between core, native kernels, and
//!   the automation host. No cross-process calls, nothing that can block.
//! - **gRPC control plane** ([`control`]) — lifecycle, capability
//!   negotiation, and the shm handshake. Bulk buffers never flow here.
//! - **Shared memory** ([`shm`]) — stage 1: one cross-process SPSC ring
//!   per channel behind the `OpenChannel` grant, with epoch/generation
//!   stamps, a producer heartbeat, and per-stream backpressure.
//!
//! The generated protobuf/tonic code is committed under [`controlpb`] so
//! builds never require `protoc`; regenerate it only when the `.proto`
//! changes (see `proto/soryn.control.v1.proto` for the versioning rules).
//! [`pluginpb`] follows the same committed-codegen rule for
//! `proto/soryn.plugin.v1.proto`, as does [`brokerpb`] for
//! `proto/soryn.broker.v1.proto` (stage-3 D2: the app↔broker control
//! plane served host-side over the module [`broker`]).

pub mod abi;
pub mod broker;
pub mod brokerpb;
pub mod control;
pub mod controlpb;
pub mod labpb;
/// `soryn.plugin.v1` — the plugin-helper contract (stage-2 D3): the
/// untrusted helper process runs plugin code and proxies every capability
/// call back to the host, which stays the only gate.
pub mod pluginpb;

pub mod shm;

pub use abi::{abi_compatible, register_call_handler, CallHandler, Channel, IpcError, ABI_VERSION};
pub use broker::{serve_broker_at, unique_unix_path};
pub use broker::{
    BatchRejection, BrokerConnection, BrokerEndpoint, BrokerError, BrokerHealth, BrokerLogEntry,
    BrokerService, BrokerState, EventSink, InMemoryWatchRules, WatchRuleAuthorizer,
    WatchValidation, BROKER_SERVICE_NAME, CONNECT_BUDGET, EVENT_RETENTION, MAX_EVENT_BATCH_BYTES,
    WATCH_UPDATE_POLL,
};
pub use control::{ControlState, PROTO_VERSION};
pub use shm::{RingConsumer, RingCore, RingPolicy, RingProducer, ShmMapping, ZeroCopyFrame};

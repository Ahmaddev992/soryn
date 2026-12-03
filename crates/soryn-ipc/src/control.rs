//! gRPC control plane (tier 2) — generated types plus the stage-0 service.
//!
//! The control plane owns lifecycle, capability negotiation, and (in stage 1)
//! the shared-memory handshake. It never carries bulk buffers. Nothing maps
//! a region without an `OpenChannel` grant — the grant shape is fixed here
//! so the contract does not change when shm lands.

use crate::abi::{IpcError, ABI_VERSION};
use crate::controlpb::{
    channel_manager_server::ChannelManager, rpc_server::Rpc, CallRequest, CallResponse,
    CloseChannelRequest, CloseChannelResponse, GetCapabilitiesRequest, GetCapabilitiesResponse,
    HandshakeRequest, HandshakeResponse, OpenChannelRequest, OpenChannelResponse,
};
use crate::shm::{
    effective_slot_size, next_generation, RingCore, RingOptions, RingPolicy, DEFAULT_SLOT_SIZE,
    RING_LAYOUT_VERSION,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tonic::{Request, Response, Status};

/// Protocol version of the `soryn.control.v1` package.
pub const PROTO_VERSION: u32 = 1;

/// What a peer must present before any channel is granted.
///
/// The handshake is the gate: a peer that cannot agree on versions gets a
/// structured refusal (`Status::failed_precondition`), not a protocol error
/// mid-stream.
#[derive(Debug, Clone)]
pub struct PeerIdentity {
    pub abi_version: u32,
    pub proto_version: u32,
    pub client_name: String,
}

/// Stage-1 control-plane state: peers that completed the handshake, and the
/// channels granted to them — each grant backed by a live shared-memory
/// ring created at open time and torn down at close.
#[derive(Debug)]
pub struct ControlState {
    peers: Mutex<HashMap<String, PeerIdentity>>,
    channels: Mutex<HashMap<String, ChannelEntry>>,
    /// Per-instance key for the keyed-hash channel-token derivation (D3
    /// hardening). Born here, dies with the process; never serialized —
    /// peers receive derived tokens in grants, never the key.
    token_key: [u8; 32],
}

/// One open channel: the grant the peer saw, plus the ring behind it.
#[derive(Debug)]
struct ChannelEntry {
    grant: ChannelGrant,
    ring: Arc<RingCore>,
}

/// A granted channel: the mapping geometry the ring was created with and
/// the token that may close it.
///
/// `mapping_size` is the logical record capacity in bytes the request asked
/// for (`min_capacity`, floored at 1); the physical region adds the 128-byte
/// ring header. `slot_size` is the stream MTU — the maximum record payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelGrant {
    pub mapping_name: String,
    pub mapping_size: u64,
    pub slot_size: u32,
    pub ring_layout_version: u32,
    pub channel_token: Vec<u8>,
}

/// Errors the control plane reports as structured gRPC statuses.
#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("handshake required before this call")]
    HandshakeRequired,
    #[error("abi version mismatch: expected <= {expected}, got {actual}")]
    VersionMismatch { expected: u32, actual: u32 },
    #[error("channel {name} is already open")]
    ChannelAlreadyOpen { name: String },
    #[error("channel {name} is not open")]
    ChannelNotOpen { name: String },
    #[error("channel token does not match the grant")]
    TokenMismatch,
    #[error("shared-memory failure: {0}")]
    Shm(IpcError),
}

impl ControlError {
    /// Map to the tonic status the contract promises.
    pub fn to_status(&self) -> Status {
        match self {
            ControlError::HandshakeRequired => Status::failed_precondition(self.to_string()),
            ControlError::VersionMismatch { .. } => Status::failed_precondition(self.to_string()),
            ControlError::ChannelAlreadyOpen { .. } => Status::already_exists(self.to_string()),
            ControlError::ChannelNotOpen { .. } => Status::not_found(self.to_string()),
            ControlError::TokenMismatch => Status::permission_denied(self.to_string()),
            // A mapping failure is a server-side fault; the grant cannot be
            // honored, and the peer retried nothing — surface it loudly.
            ControlError::Shm(_) => Status::internal(self.to_string()),
        }
    }
}

impl From<ControlError> for Status {
    fn from(e: ControlError) -> Status {
        e.to_status()
    }
}

impl ControlState {
    pub fn new() -> Self {
        Self {
            peers: Mutex::new(HashMap::new()),
            channels: Mutex::new(HashMap::new()),
            token_key: random_token_key(),
        }
    }

    /// Record a peer after a successful version exchange.
    ///
    /// Pure state transition, separated from the gRPC layer so it is
    /// testable without a transport.
    pub fn register_peer(&self, peer: PeerIdentity) -> Result<(), ControlError> {
        if peer.abi_version > ABI_VERSION {
            return Err(ControlError::VersionMismatch {
                expected: ABI_VERSION,
                actual: peer.abi_version,
            });
        }
        if peer.proto_version != PROTO_VERSION {
            return Err(ControlError::VersionMismatch {
                expected: PROTO_VERSION,
                actual: peer.proto_version,
            });
        }
        self.peers
            .lock()
            .expect("peer registry poisoned")
            .insert(peer.client_name.clone(), peer);
        Ok(())
    }

    /// Whether a peer has completed the handshake.
    pub fn peer_registered(&self, client_name: &str) -> bool {
        self.peers
            .lock()
            .expect("peer registry poisoned")
            .contains_key(client_name)
    }

    /// Issue a channel grant backed by a real shared-memory ring.
    ///
    /// The ring is created (and armed) before the grant is returned: a
    /// peer holding this grant can attach to `mapping_name` immediately.
    /// The token is derived from the channel name and a per-process
    /// counter — stage 1 keeps tokens as opaque handles, not secrets
    /// (single-user desktop process; the derivation upgrade is flagged
    /// for stage 2). Uses the stream-neutral [`RingPolicy::RejectNewest`];
    /// see [`ControlState::open_channel_with_policy`] for per-stream
    /// backpressure.
    pub fn open_channel(
        &self,
        client_name: &str,
        name: &str,
        min_capacity: u64,
    ) -> Result<ChannelGrant, ControlError> {
        self.open_channel_with_policy(client_name, name, min_capacity, RingPolicy::RejectNewest)
    }

    /// Issue a channel grant with an explicit per-stream backpressure
    /// policy, stamped into the ring header and enforced on every push.
    pub fn open_channel_with_policy(
        &self,
        client_name: &str,
        name: &str,
        min_capacity: u64,
        policy: RingPolicy,
    ) -> Result<ChannelGrant, ControlError> {
        if !self.peer_registered(client_name) {
            return Err(ControlError::HandshakeRequired);
        }
        if name.is_empty() {
            return Err(ControlError::ChannelNotOpen {
                name: name.to_owned(),
            });
        }
        let mut channels = self.channels.lock().expect("channel table poisoned");
        if channels.contains_key(name) {
            return Err(ControlError::ChannelAlreadyOpen {
                name: name.to_owned(),
            });
        }
        // Real mapping creation: the grant's geometry is the ring's,
        // including the slot size the ring can actually honor for this
        // capacity (small test-sized rings clamp the default MTU).
        let grant = ChannelGrant {
            mapping_name: format!("soryn::{name}"),
            mapping_size: min_capacity.max(1),
            slot_size: effective_slot_size(min_capacity.max(1), DEFAULT_SLOT_SIZE) as u32,
            ring_layout_version: RING_LAYOUT_VERSION,
            channel_token: self.next_token(name),
        };
        let ring = RingCore::create(
            &grant.mapping_name,
            &RingOptions {
                capacity: grant.mapping_size,
                slot_size: u64::from(grant.slot_size),
                policy,
                generation: next_generation(),
            },
        )
        .map_err(ControlError::Shm)?;
        channels.insert(
            name.to_owned(),
            ChannelEntry {
                grant: grant.clone(),
                ring,
            },
        );
        Ok(grant)
    }

    /// Release a channel grant; the token must match. Teardown drops the
    /// ring: the mapping is unmapped and the backing file removed, so the
    /// name is reusable by the next grant.
    pub fn close_channel(&self, name: &str, channel_token: &[u8]) -> Result<(), ControlError> {
        let mut channels = self.channels.lock().expect("channel table poisoned");
        match channels.get(name) {
            Some(entry) if entry.grant.channel_token == channel_token => {
                // Dropping the entry drops the ring's mapping (unmap +
                // unlink). Detached peers keep their own map of the region;
                // their stale views are rejected by generation on re-arm.
                channels.remove(name);
                Ok(())
            }
            Some(_) => Err(ControlError::TokenMismatch),
            None => Err(ControlError::ChannelNotOpen {
                name: name.to_owned(),
            }),
        }
    }

    /// The grant for an open channel, if any.
    pub fn channel(&self, name: &str) -> Option<ChannelGrant> {
        self.channels
            .lock()
            .expect("channel table poisoned")
            .get(name)
            .map(|entry| entry.grant.clone())
    }

    /// The live ring behind an open channel, if any. Peers attach through
    /// the mapping name cross-process; this is the in-process handle for
    /// the host and for tests.
    pub fn ring(&self, name: &str) -> Option<Arc<RingCore>> {
        self.channels
            .lock()
            .expect("channel table poisoned")
            .get(name)
            .map(|entry| entry.ring.clone())
    }

    /// Derive this instance's token for `name`: HMAC-SHA256 over the
    /// stage-1 `name#counter` string under the per-instance key. Kept as
    /// a method so the counter and the key always travel together.
    fn next_token(&self, name: &str) -> Vec<u8> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        derive_channel_token(&self.token_key, name, n)
    }
}

impl Default for ControlState {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-instance key material from OS entropy, without a rand dependency.
///
/// Each `RandomState::new()` draws a thread-seeded, per-instance counter-
/// bumped value; four independent draws fill the 32 bytes. This is token-
/// forgery resistance for a single-user desktop process (an untrusted
/// reader that knows the channel name and counter must not be able to
/// derive a valid token), not long-term cryptographic secret material.
fn random_token_key() -> [u8; 32] {
    use std::hash::{BuildHasher, Hasher};
    let mut key = [0u8; 32];
    for (chunk, index) in key.chunks_mut(8).zip(0u64..) {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(index);
        chunk.copy_from_slice(&hasher.finish().to_le_bytes());
    }
    key
}

/// Keyed-hash channel-token derivation (stage-2 D3 upgrade).
///
/// Stage 1 derived tokens as the plain string `name#counter` — trivially
/// predictable to any reader that knew the channel name. Tokens are now
/// HMAC-SHA256 over that same string under a per-instance random key, so
/// a process holding the name but not the key cannot forge a token. The
/// derivation is deterministic for a given key (host and peers can
/// re-derive from the same inputs); the key never leaves the issuing
/// process.
pub fn derive_channel_token(key: &[u8; 32], name: &str, counter: u64) -> Vec<u8> {
    use hmac::Mac;
    let mut mac = <hmac::Hmac<sha2::Sha256> as hmac::Mac>::new_from_slice(key)
        .expect("HMAC-SHA256 accepts any key length");
    mac.update(format!("{name}#{counter}").as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// gRPC service: version exchange and channel lifecycle.
pub struct ChannelManagerService {
    state: std::sync::Arc<ControlState>,
    server_name: String,
}

impl ChannelManagerService {
    pub fn new(state: std::sync::Arc<ControlState>, server_name: impl Into<String>) -> Self {
        ChannelManagerService {
            state,
            server_name: server_name.into(),
        }
    }
}

#[tonic::async_trait]
impl ChannelManager for ChannelManagerService {
    async fn handshake(
        &self,
        request: Request<HandshakeRequest>,
    ) -> Result<Response<HandshakeResponse>, Status> {
        let req = request.into_inner();
        let peer = PeerIdentity {
            abi_version: req.abi_version,
            proto_version: req.proto_version,
            client_name: req.client_name,
        };
        self.state.register_peer(peer)?;
        Ok(Response::new(HandshakeResponse {
            abi_version: ABI_VERSION,
            proto_version: PROTO_VERSION,
            server_name: self.server_name.clone(),
        }))
    }

    async fn open_channel(
        &self,
        request: Request<OpenChannelRequest>,
    ) -> Result<Response<OpenChannelResponse>, Status> {
        let req = request.into_inner();
        let grant = self
            .state
            .open_channel(&req.client_name, &req.name, req.min_capacity)?;
        Ok(Response::new(OpenChannelResponse {
            mapping_name: grant.mapping_name,
            mapping_size: grant.mapping_size,
            slot_size: grant.slot_size,
            ring_layout_version: grant.ring_layout_version,
            channel_token: grant.channel_token,
        }))
    }

    async fn close_channel(
        &self,
        request: Request<CloseChannelRequest>,
    ) -> Result<Response<CloseChannelResponse>, Status> {
        let req = request.into_inner();
        self.state.close_channel(&req.name, &req.channel_token)?;
        Ok(Response::new(CloseChannelResponse {}))
    }

    async fn get_capabilities(
        &self,
        _request: Request<GetCapabilitiesRequest>,
    ) -> Result<Response<GetCapabilitiesResponse>, Status> {
        Ok(Response::new(GetCapabilitiesResponse {
            // Stage-0 capability bitmask: control plane only. Bits are owned
            // by the capability registry in soryn-core once it consumes this.
            capabilities: 0,
        }))
    }
}

/// gRPC service: single request/response calls at control rate.
#[derive(Default)]
pub struct RpcService {
    state: std::sync::Arc<ControlState>,
}

impl RpcService {
    pub fn new(state: std::sync::Arc<ControlState>) -> Self {
        RpcService { state }
    }
}

#[tonic::async_trait]
impl Rpc for RpcService {
    async fn call(&self, request: Request<CallRequest>) -> Result<Response<CallResponse>, Status> {
        let req = request.into_inner();
        // Bulk data never flows here — that is the channel rule. A payload
        // over the slot size is a design bug, refused loudly.
        const MAX_CONTROL_PAYLOAD: usize = 4096;
        if req.payload.len() > MAX_CONTROL_PAYLOAD {
            return Err(Status::invalid_argument(format!(
                "payload of {} bytes exceeds the control-plane budget of {MAX_CONTROL_PAYLOAD}",
                req.payload.len()
            )));
        }
        if self.state.channel(&req.channel).is_none() {
            return Err(ControlError::ChannelNotOpen { name: req.channel }.to_status());
        }
        // Stage-0 echo: the C ABI dispatch (soryn_call) replaced kernel
        // dispatch in stage 1; this gRPC echo remains as the channel-rule
        // probe — bulk data still never rides the control plane.
        Ok(Response::new(CallResponse {
            payload: req.payload,
        }))
    }
}

impl IpcError {
    /// Bridge an ABI-layer error into the control plane's error type.
    pub fn into_control(self) -> ControlError {
        match self {
            IpcError::VersionMismatch { expected, actual } => {
                ControlError::VersionMismatch { expected, actual }
            }
            IpcError::ChannelNotOpen(name) => ControlError::ChannelNotOpen { name },
            // Ring failures are server-side shm faults, not missing channels.
            IpcError::RingFull
            | IpcError::RingTimeout
            | IpcError::StaleGeneration { .. }
            | IpcError::MappingFault(_)
            | IpcError::RingPayloadTooLarge { .. } => ControlError::Shm(self.clone()),
            other => ControlError::ChannelNotOpen {
                name: other.to_string(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(name: &str) -> PeerIdentity {
        PeerIdentity {
            abi_version: ABI_VERSION,
            proto_version: PROTO_VERSION,
            client_name: name.to_owned(),
        }
    }

    #[test]
    fn register_peer_accepts_compatible_and_rejects_newer() {
        let state = ControlState::new();
        assert!(state.register_peer(peer("client-a")).is_ok());
        assert!(state.peer_registered("client-a"));
        assert!(!state.peer_registered("client-b"));

        let newer = PeerIdentity {
            abi_version: ABI_VERSION + 1,
            proto_version: PROTO_VERSION,
            client_name: "client-c".into(),
        };
        assert!(matches!(
            state.register_peer(newer),
            Err(ControlError::VersionMismatch { .. })
        ));
    }

    #[test]
    fn open_channel_requires_handshake_first() {
        let state = ControlState::new();
        assert!(matches!(
            state.open_channel("nobody", "index.embeddings", 1024),
            Err(ControlError::HandshakeRequired)
        ));
    }

    #[test]
    fn channel_grant_round_trip_with_token() {
        let state = ControlState::new();
        state.register_peer(peer("client-a")).unwrap();
        let grant = state
            .open_channel("client-a", "index.embeddings", 1024)
            .expect("grant");
        assert_eq!(grant.mapping_name, "soryn::index.embeddings");
        assert_eq!(grant.mapping_size, 1024);
        assert!(!grant.channel_token.is_empty());

        // Wrong token is refused; right token closes.
        assert!(matches!(
            state.close_channel("index.embeddings", b"wrong"),
            Err(ControlError::TokenMismatch)
        ));
        assert!(state
            .close_channel("index.embeddings", &grant.channel_token)
            .is_ok());
        assert!(state.channel("index.embeddings").is_none());
    }

    #[test]
    fn double_open_is_rejected() {
        let state = ControlState::new();
        state.register_peer(peer("client-a")).unwrap();
        state
            .open_channel("client-a", "dup.check", 1024)
            .expect("first grant");
        assert!(matches!(
            state.open_channel("client-a", "dup.check", 1024),
            Err(ControlError::ChannelAlreadyOpen { .. })
        ));
    }

    #[test]
    fn channel_tokens_are_keyed_hash_derived() {
        let state = ControlState::new();
        state.register_peer(peer("client-a")).unwrap();
        let g1 = state
            .open_channel("client-a", "tok.one", 64)
            .expect("grant");
        let g2 = state
            .open_channel("client-a", "tok.two", 64)
            .expect("grant");

        // Distinct per channel, and 32 bytes — the HMAC-SHA256 width.
        assert_ne!(g1.channel_token, g2.channel_token);
        assert_eq!(g1.channel_token.len(), 32);

        // Not the stage-1 predictable string form.
        assert_ne!(g1.channel_token, b"tok.one#1".to_vec());
    }

    #[test]
    fn old_style_name_counter_token_is_rejected() {
        // The stage-1 derivation (`name#counter`) is no longer accepted:
        // an untrusted reader that knows the channel name cannot close a
        // channel it was never granted.
        let state = ControlState::new();
        state.register_peer(peer("client-a")).unwrap();
        let grant = state
            .open_channel("client-a", "tok.legacy", 64)
            .expect("grant");

        let legacy = b"tok.legacy#1".to_vec();
        assert_ne!(legacy, grant.channel_token);
        assert!(matches!(
            state.close_channel("tok.legacy", &legacy),
            Err(ControlError::TokenMismatch)
        ));
        assert!(state
            .close_channel("tok.legacy", &grant.channel_token)
            .is_ok());
    }

    #[test]
    fn token_derivation_is_keyed_and_deterministic() {
        let key_a = [7u8; 32];
        let key_b = [9u8; 32];
        let t1 = derive_channel_token(&key_a, "chan", 1);
        assert_eq!(
            t1,
            derive_channel_token(&key_a, "chan", 1),
            "same key, same inputs, same token"
        );
        assert_ne!(
            t1,
            derive_channel_token(&key_b, "chan", 1),
            "different keys must not collide"
        );
        assert_ne!(
            t1,
            derive_channel_token(&key_a, "chan", 2),
            "different counters must not collide"
        );
    }

    #[test]
    fn errors_map_to_the_promised_statuses() {
        assert_eq!(
            ControlError::HandshakeRequired.to_status().code(),
            tonic::Code::FailedPrecondition
        );
        assert_eq!(
            ControlError::ChannelAlreadyOpen { name: "x".into() }
                .to_status()
                .code(),
            tonic::Code::AlreadyExists
        );
        assert_eq!(
            ControlError::ChannelNotOpen { name: "x".into() }
                .to_status()
                .code(),
            tonic::Code::NotFound
        );
        assert_eq!(
            ControlError::TokenMismatch.to_status().code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            ControlError::Shm(IpcError::RingFull).to_status().code(),
            tonic::Code::Internal
        );
    }

    /// Opening a channel creates a real, attachable ring with the
    /// grant's geometry — not fabricated fields.
    #[test]
    fn open_channel_creates_an_attachable_ring() {
        let state = ControlState::new();
        state.register_peer(peer("client-a")).unwrap();
        let grant = state
            .open_channel("client-a", "ring.attach", 1024)
            .expect("grant");

        // In-process handle: the ring is live and matches the grant.
        let ring = state.ring("ring.attach").expect("ring live");
        assert_eq!(ring.capacity(), grant.mapping_size);
        assert_eq!(u64::from(grant.slot_size), ring.slot_size());
        assert_eq!(grant.ring_layout_version, RING_LAYOUT_VERSION);

        // Cross-process path: a fresh open by name validates the header.
        let attached = RingCore::open(&grant.mapping_name).expect("attach by name");
        assert_eq!(attached.capacity(), grant.mapping_size);
        assert!(attached.assert_no_pointers().is_ok());
    }

    /// Closing a channel tears the ring down: the mapping is unmapped and
    /// its backing file removed, so the name cannot be attached again and
    /// a new grant can reuse it.
    #[test]
    fn close_channel_tears_down_the_ring() {
        let state = ControlState::new();
        state.register_peer(peer("client-a")).unwrap();
        let grant = state
            .open_channel("client-a", "ring.teardown", 1024)
            .expect("grant");
        assert!(state.ring("ring.teardown").is_some());

        state
            .close_channel("ring.teardown", &grant.channel_token)
            .expect("close");

        assert!(state.ring("ring.teardown").is_none());
        // The backing file is gone: attach by name can no longer succeed.
        assert!(matches!(
            RingCore::open(&grant.mapping_name),
            Err(IpcError::ChannelNotOpen(_))
        ));

        // The name is reusable by a fresh grant.
        assert!(state
            .open_channel("client-a", "ring.teardown", 1024)
            .is_ok());
    }

    /// Backpressure policy is per stream: two channels opened with
    /// different policies carry different enforced behaviors.
    #[test]
    fn backpressure_policy_is_per_stream() {
        let state = ControlState::new();
        state.register_peer(peer("client-a")).unwrap();

        state
            .open_channel("client-a", "stream.reject", 64)
            .expect("rejecting stream");
        state
            .open_channel_with_policy(
                "client-a",
                "stream.wait",
                64,
                RingPolicy::Wait {
                    timeout: std::time::Duration::from_millis(50),
                },
            )
            .expect("waiting stream");

        let rejecting = state.ring("stream.reject").expect("ring");
        let waiting = state.ring("stream.wait").expect("ring");
        assert_eq!(rejecting.policy(), RingPolicy::RejectNewest);
        assert_eq!(
            waiting.policy(),
            RingPolicy::Wait {
                timeout: std::time::Duration::from_millis(50)
            }
        );
    }
}

//! In-process tonic server/client integration test.
//!
//! Exercises the stage-0 control-plane contract end to end: version
//! exchange (handshake), channel grant (OpenChannel), and one RPC over the
//! granted channel — the spec's control-plane handshake, on a real
//! transport, over loopback.

use soryn_ipc::abi::ABI_VERSION;
use soryn_ipc::control::{ChannelManagerService, ControlState, RpcService, PROTO_VERSION};
use soryn_ipc::controlpb::{
    channel_manager_client::ChannelManagerClient, rpc_client::RpcClient, CallRequest,
    GetCapabilitiesRequest, HandshakeRequest, OpenChannelRequest,
};
use std::sync::Arc;
use tokio::net::TcpListener;

/// Start the control-plane services on a random loopback port and return
/// the address plus a connected client pair.
async fn spawn_control_plane() -> (
    String,
    ChannelManagerClient<tonic::transport::Channel>,
    RpcClient<tonic::transport::Channel>,
) {
    let state = Arc::new(ControlState::new());
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().unwrap().to_string();

    let server_state = state.clone();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(
                soryn_ipc::controlpb::channel_manager_server::ChannelManagerServer::new(
                    ChannelManagerService::new(server_state.clone(), "soryn-test"),
                ),
            )
            .add_service(soryn_ipc::controlpb::rpc_server::RpcServer::new(
                RpcService::new(server_state),
            ))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .expect("server task");
    });

    let cm = ChannelManagerClient::connect(format!("http://{addr}"))
        .await
        .expect("connect channel manager");
    let rpc = RpcClient::connect(format!("http://{addr}"))
        .await
        .expect("connect rpc");
    (addr, cm, rpc)
}

#[tokio::test]
async fn handshake_open_channel_and_rpc_round_trip() {
    let (_addr, mut cm, mut rpc) = spawn_control_plane().await;

    // 1. Handshake: versions agree, server identifies itself.
    let response = cm
        .handshake(HandshakeRequest {
            abi_version: ABI_VERSION,
            proto_version: PROTO_VERSION,
            client_name: "integration-test".into(),
        })
        .await
        .expect("handshake")
        .into_inner();
    assert_eq!(response.abi_version, ABI_VERSION);
    assert_eq!(response.proto_version, PROTO_VERSION);
    assert_eq!(response.server_name, "soryn-test");

    // 2. OpenChannel: the grant carries the geometry and a token.
    let grant = cm
        .open_channel(OpenChannelRequest {
            client_name: "integration-test".into(),
            name: "index.embeddings".into(),
            min_capacity: 4096,
            schema_version: 1,
        })
        .await
        .expect("open channel")
        .into_inner();
    assert_eq!(grant.mapping_name, "soryn::index.embeddings");
    assert_eq!(grant.mapping_size, 4096);
    assert!(!grant.channel_token.is_empty());

    // 3. One RPC over the granted channel: control-rate echo.
    let call = rpc
        .call(CallRequest {
            channel: "index.embeddings".into(),
            payload: b"ping".to_vec(),
        })
        .await
        .expect("rpc call")
        .into_inner();
    assert_eq!(call.payload, b"ping");
}

#[tokio::test]
async fn rpc_before_handshake_is_refused_structurally() {
    let (_addr, _cm, mut rpc) = spawn_control_plane().await;
    let status = rpc
        .call(CallRequest {
            channel: "never.opened".into(),
            payload: vec![],
        })
        .await
        .expect_err("call on unknown channel must fail");
    assert_eq!(status.code(), tonic::Code::NotFound);
}

#[tokio::test]
async fn open_channel_without_handshake_fails_precondition() {
    let (_addr, mut cm, _rpc) = spawn_control_plane().await;
    let status = cm
        .open_channel(OpenChannelRequest {
            client_name: "no-handshake".into(),
            name: "index.embeddings".into(),
            min_capacity: 1024,
            schema_version: 1,
        })
        .await
        .expect_err("open without handshake must fail");
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
}

#[tokio::test]
async fn incompatible_handshake_is_refused() {
    let (_addr, mut cm, _rpc) = spawn_control_plane().await;
    let status = cm
        .handshake(HandshakeRequest {
            abi_version: ABI_VERSION + 1,
            proto_version: PROTO_VERSION,
            client_name: "time-traveler".into(),
        })
        .await
        .expect_err("newer abi must be refused");
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
}

#[tokio::test]
async fn capabilities_endpoint_reports_the_bitmask() {
    let (_addr, mut cm, _rpc) = spawn_control_plane().await;
    let response = cm
        .get_capabilities(GetCapabilitiesRequest {})
        .await
        .expect("capabilities")
        .into_inner();
    // Stage 0: control plane only; soryn-core owns the bits later.
    assert_eq!(response.capabilities, 0);
}

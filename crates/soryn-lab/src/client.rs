//! Typed client over `soryn.lab.v1` + `grpc.health.v1`. Errors map to
//! [`LabError`] with the tonic code name preserved, so typed error mapping
//! is asserted end to end (spec D1 acceptance: "echo + typed error
//! mapping").

use soryn_ipc::labpb::health::health_check_response::ServingStatus;
use soryn_ipc::labpb::health::health_client::HealthClient;
use soryn_ipc::labpb::health::HealthCheckRequest;
use soryn_ipc::labpb::lab::lab_client::LabClient as LabServiceClient;
use soryn_ipc::labpb::lab::AnomalyRequest;
use soryn_ipc::labpb::lab::AnomalyResponse;
use soryn_ipc::labpb::lab::EchoRequest;
use soryn_ipc::labpb::lab::EchoResponse;
use soryn_ipc::labpb::lab::RankRequest;
use soryn_ipc::labpb::lab::RankResponse;
use soryn_ipc::labpb::lab::UsageAnalyticsRequest;
use soryn_ipc::labpb::lab::UsageAnalyticsResponse;
use soryn_ipc::labpb::lab::UsageTimingsRequest;
use soryn_ipc::labpb::lab::UsageTimingsResponse;
use tonic::transport::Channel;
use tonic::transport::Endpoint;
use tonic::Request;
use tower::service_fn;

use crate::error::LabError;
use crate::SidecarEndpoint;

/// The service name lab sidecars report health for.
pub const LAB_SERVICE_NAME: &str = "soryn.lab.v1.Lab";

#[derive(Debug, Clone)]
pub struct LabClient {
    lab: LabServiceClient<Channel>,
    health: HealthClient<Channel>,
    endpoint: String,
}

impl LabClient {
    pub fn from_channel(endpoint: impl Into<String>, channel: Channel) -> Self {
        Self {
            lab: LabServiceClient::new(channel.clone()),
            health: HealthClient::new(channel),
            endpoint: endpoint.into(),
        }
    }

    /// Transport round-trip (D1 acceptance).
    pub async fn echo(&self, payload: impl Into<String>) -> Result<EchoResponse, LabError> {
        let request = EchoRequest {
            payload: payload.into(),
            fail_with: None,
        };
        self.lab
            .clone()
            .echo(Request::new(request))
            .await
            .map(|response| response.into_inner())
            .map_err(|status| LabError::rpc(&self.endpoint, status))
    }

    /// Echo that asks the sidecar to fail with a gRPC status code name —
    /// the typed-error mapping probe every backend implementation
    /// (including the Julia spike server) honors.
    pub async fn echo_failing(
        &self,
        payload: impl Into<String>,
        fail_with: &str,
    ) -> Result<EchoResponse, LabError> {
        let request = EchoRequest {
            payload: payload.into(),
            fail_with: Some(fail_with.to_string()),
        };
        self.lab
            .clone()
            .echo(Request::new(request))
            .await
            .map(|response| response.into_inner())
            .map_err(|status| LabError::rpc(&self.endpoint, status))
    }

    /// Usage analytics over a supplied event list (D4). The clock lives in
    /// the request — no wall clock is consulted anywhere on this path.
    pub async fn usage_analytics(
        &self,
        request: UsageAnalyticsRequest,
    ) -> Result<UsageAnalyticsResponse, LabError> {
        self.lab
            .clone()
            .usage_analytics(Request::new(request))
            .await
            .map(|response| response.into_inner())
            .map_err(|status| LabError::rpc(&self.endpoint, status))
    }

    /// Anomaly detection with the clock injected via `now_ms` (D4).
    pub async fn detect_anomalies(
        &self,
        request: AnomalyRequest,
    ) -> Result<AnomalyResponse, LabError> {
        self.lab
            .clone()
            .detect_anomalies(Request::new(request))
            .await
            .map(|response| response.into_inner())
            .map_err(|status| LabError::rpc(&self.endpoint, status))
    }

    /// Recency-weighted ranking with the clock injected via `now_ms` (D4).
    pub async fn rank(&self, request: RankRequest) -> Result<RankResponse, LabError> {
        self.lab
            .clone()
            .rank(Request::new(request))
            .await
            .map(|response| response.into_inner())
            .map_err(|status| LabError::rpc(&self.endpoint, status))
    }

    /// Usage-timing aggregation with the clock injected via `now_ms`
    /// (0.3 stage-2 D2.2).
    pub async fn usage_timings(
        &self,
        request: UsageTimingsRequest,
    ) -> Result<UsageTimingsResponse, LabError> {
        self.lab
            .clone()
            .usage_timings(Request::new(request))
            .await
            .map(|response| response.into_inner())
            .map_err(|status| LabError::rpc(&self.endpoint, status))
    }

    pub async fn check_health(&self, service: &str) -> Result<ServingStatus, LabError> {
        self.health
            .clone()
            .check(Request::new(HealthCheckRequest {
                service: service.to_string(),
            }))
            .await
            .map(|response| response.into_inner().status())
            .map_err(|status| LabError::rpc(&self.endpoint, status))
    }
}

/// Open a (lazy) transport channel to a sidecar endpoint — the shared
/// client-side connector for every consumer of the sidecar transport
/// (the mock's `connect_mock` and the plugin helper's supervisor client
/// alike). Lazy: the connection is established on first RPC, so callers
/// that poll health tolerate a not-yet-accepting server.
///
/// The named-pipe arm is a Windows capability; on other platforms it
/// degrades with a structured connect error, never a panic (house rule:
/// degradation is the design).
pub fn connect_channel(
    endpoint: SidecarEndpoint,
) -> crate::LabFuture<'static, Result<Channel, LabError>> {
    match endpoint {
        SidecarEndpoint::UnixSocket(path) => Box::pin(async move { lazy_uds_channel(path) }),
        SidecarEndpoint::Tcp(addr) => Box::pin(async move {
            // D6.5: the guarded dial funnel — an armed egress audit
            // refuses and records any non-local endpoint here, before
            // the socket exists. Loopback TCP (the Julia sidecar's
            // documented local transport) passes.
            let (host, port) = (addr.ip().to_string(), addr.port());
            if let soryn_egress::DialDecision::Refused = soryn_egress::guarded_dial(&host, port) {
                return Err(LabError::connect(
                    addr,
                    "egress audit: non-local dial refused (D6.5)",
                ));
            }
            let uri = format!("http://{addr}");
            Endpoint::from_shared(uri)
                .map_err(|e| LabError::connect(addr, e))?
                .connect()
                .await
                .map_err(|e| LabError::connect(addr, e))
        }),
        SidecarEndpoint::NamedPipe(name) => Box::pin(async move { named_pipe_channel(name) }),
    }
}

/// Build the lazy UDS channel in a plain sync fn: the connector's
/// `From<Box<dyn Error>>` obligation then checks concretely here. Inside an
/// opaque future it fails to generalize (rustc#106727-class — the eager
/// `connect_with_connector` form failed even at a `dyn` coercion).
#[cfg(unix)]
fn lazy_uds_channel(path: std::path::PathBuf) -> Result<Channel, LabError> {
    let build = Endpoint::from_shared("http://soryn.lab".to_string())
        .map_err(|e| LabError::connect("unix socket", e))?;
    Ok(
        build.connect_with_connector_lazy(service_fn(move |_: tonic::codegen::http::Uri| {
            let path = path.clone();
            async move {
                tokio::net::UnixStream::connect(&path)
                    .await
                    .map(hyper_util::rt::TokioIo::new)
            }
        })),
    )
}

/// Off-unix twin: a uds endpoint cannot be connected here — the
/// structured connect error, never a panic (degradation is the design).
#[cfg(not(unix))]
fn lazy_uds_channel(_path: std::path::PathBuf) -> Result<Channel, LabError> {
    Err(LabError::connect(
        "unix socket",
        "unix domain sockets are not available on this platform",
    ))
}

/// Lazy named-pipe channel (Windows). The helper connects back by pipe
/// name — no inherited handles (D3). `ERROR_PIPE_BUSY` (232) means every
/// pipe instance is occupied: the documented response is to wait and
/// retry, bounded here so a dead server cannot wedge the caller.
#[cfg(windows)]
fn named_pipe_channel(name: String) -> Result<Channel, LabError> {
    let build = Endpoint::from_shared("http://soryn.pipe".to_string())
        .map_err(|e| LabError::connect("named pipe", e))?;
    Ok(
        build.connect_with_connector_lazy(service_fn(move |_: tonic::codegen::http::Uri| {
            let name = name.clone();
            async move {
                const ERROR_PIPE_BUSY: i32 = 232;
                for attempt in 0..25u32 {
                    match tokio::net::windows::named_pipe::ClientOptions::new().open(&name) {
                        Ok(client) => return Ok(hyper_util::rt::TokioIo::new(client)),
                        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                            tokio::time::sleep(std::time::Duration::from_millis(
                                20u64 * u64::from(attempt) + 20,
                            ))
                            .await;
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "named pipe stayed busy (ERROR_PIPE_BUSY)",
                ))
            }
        })),
    )
}

/// Off-Windows: a structured degradation, not a panic.
#[cfg(not(windows))]
fn named_pipe_channel(name: String) -> Result<Channel, LabError> {
    Err(LabError::Connect {
        endpoint: format!("pipe:{name}"),
        message: "named-pipe transport is a Windows capability; this platform has no \
                  named-pipe connector"
            .into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::serve_mock;
    use crate::SidecarEndpoint;
    use std::time::Duration;

    #[tokio::test]
    async fn echo_round_trip_and_typed_error_mapping() {
        let endpoint = serve_mock(Duration::from_millis(0)).await;
        let (channel, _guard) = crate::mock::connect_mock(&endpoint).await;
        let client = LabClient::from_channel(endpoint.label(), channel);

        let response = client.echo("hello lab").await.expect("echo succeeds");
        assert_eq!(response.payload, "hello lab");
        assert_eq!(response.sequence, 1);

        let second = client.echo("again").await.expect("second echo");
        assert_eq!(second.sequence, 2);

        let err = client
            .echo_failing("bad", "INVALID_ARGUMENT")
            .await
            .expect_err("mock fails on demand");
        assert_eq!(err.kind(), "rpc");
        match err {
            LabError::Rpc { code, .. } => assert_eq!(code, "INVALID_ARGUMENT"),
            other => panic!("expected Rpc, got {other:?}"),
        }
        let _ = std::fs::remove_file(match endpoint {
            SidecarEndpoint::UnixSocket(path) => path,
            SidecarEndpoint::Tcp(_) | SidecarEndpoint::NamedPipe(_) => {
                unreachable!("mock serves on uds")
            }
        });
    }
}

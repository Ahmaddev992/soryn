//! In-process mock lab server — the contract-test double for every Rust
//! side. It implements the same contract the Julia spike server serves:
//! `soryn.lab.v1.Lab` echo (with the on-demand failure probe) and
//! `grpc.health.v1` health. Default CI never needs Julia: the ubuntu job
//! stays Julia-free and model-free (house rule).
//!
//! It also backs the `lab-mock` binary, which tests spawn as a real child
//! process for the kill/drain lifecycle tests.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use soryn_ipc::labpb::health::health_check_response::ServingStatus;
use soryn_ipc::labpb::health::health_server::Health;
use soryn_ipc::labpb::health::health_server::HealthServer;
use soryn_ipc::labpb::health::HealthCheckRequest;
use soryn_ipc::labpb::health::HealthCheckResponse;
use soryn_ipc::labpb::lab::lab_server::Lab;
use soryn_ipc::labpb::lab::lab_server::LabServer;
use soryn_ipc::labpb::lab::AnomalyRequest;
use soryn_ipc::labpb::lab::AnomalyResponse;
use soryn_ipc::labpb::lab::EchoRequest;
use soryn_ipc::labpb::lab::EchoResponse;
use soryn_ipc::labpb::lab::RankRequest;
use soryn_ipc::labpb::lab::RankResponse;
use soryn_ipc::labpb::lab::TimingAnomaliesRequest;
use soryn_ipc::labpb::lab::TimingAnomaliesResponse;
use soryn_ipc::labpb::lab::UsageAnalyticsRequest;
use soryn_ipc::labpb::lab::UsageAnalyticsResponse;
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio_stream::wrappers::TcpListenerStream;
#[cfg(unix)]
use tokio_stream::wrappers::UnixListenerStream as UnixIncoming;
use tonic::transport::Channel;
use tonic::transport::Server;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use crate::client::LAB_SERVICE_NAME;
use crate::endpoint::SidecarEndpoint;
use crate::error::LabError;

/// Mock lab service. Echo plus the on-demand failure probe; sequence is a
/// per-instance monotonic counter so tests can observe distinct calls.
#[derive(Debug, Default)]
pub struct MockLab {
    sequence: AtomicU64,
}

impl MockLab {
    pub fn new() -> Self {
        Self::default()
    }
}

#[tonic::async_trait]
impl Lab for MockLab {
    async fn echo(&self, request: Request<EchoRequest>) -> Result<Response<EchoResponse>, Status> {
        let request = request.into_inner();
        if let Some(fail_with) = request.fail_with {
            return Err(status_from_name(&fail_with, &request.payload));
        }
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Response::new(EchoResponse {
            payload: request.payload,
            sequence,
        }))
    }

    async fn usage_analytics(
        &self,
        request: Request<UsageAnalyticsRequest>,
    ) -> Result<Response<UsageAnalyticsResponse>, Status> {
        // The mock serves the same reference implementations the Rust
        // contract tests exercise — it is a contract double for the Julia
        // sidecar, not a different implementation.
        Ok(Response::new(crate::pipelines::usage_analytics(
            request.into_inner(),
        )))
    }

    async fn detect_anomalies(
        &self,
        request: Request<AnomalyRequest>,
    ) -> Result<Response<AnomalyResponse>, Status> {
        Ok(Response::new(crate::pipelines::detect_anomalies(
            request.into_inner(),
        )))
    }

    async fn rank(&self, request: Request<RankRequest>) -> Result<Response<RankResponse>, Status> {
        Ok(Response::new(crate::pipelines::rank(request.into_inner())))
    }

    async fn timing_anomalies(
        &self,
        request: Request<TimingAnomaliesRequest>,
    ) -> Result<Response<TimingAnomaliesResponse>, Status> {
        Ok(Response::new(crate::pipelines::timing_anomalies(
            request.into_inner(),
        )))
    }
}

/// Mock health service. Serves `SERVING` for the lab service (and the
/// empty-service wildcard), `NOT_SERVING` while the simulated init has not
/// finished, `SERVICE_UNKNOWN` for anything else. Cheap to clone, so the
/// simulated-init task and the server share state without an Arc wrapper.
#[derive(Debug, Clone)]
pub struct MockHealth {
    serving: Arc<AtomicBool>,
}

impl MockHealth {
    pub fn new(serving: bool) -> Self {
        Self {
            serving: Arc::new(AtomicBool::new(serving)),
        }
    }

    pub fn set_serving(&self, serving: bool) {
        self.serving.store(serving, Ordering::SeqCst);
    }

    fn status(&self, service: &str) -> ServingStatus {
        if !service.is_empty() && service != LAB_SERVICE_NAME {
            return ServingStatus::ServiceUnknown;
        }
        if self.serving.load(Ordering::SeqCst) {
            ServingStatus::Serving
        } else {
            ServingStatus::NotServing
        }
    }
}

#[tonic::async_trait]
impl Health for MockHealth {
    async fn check(
        &self,
        request: Request<HealthCheckRequest>,
    ) -> Result<Response<HealthCheckResponse>, Status> {
        let status = self.status(&request.into_inner().service);
        Ok(Response::new(HealthCheckResponse {
            status: status as i32,
        }))
    }

    type WatchStream = std::pin::Pin<
        Box<dyn tokio_stream::Stream<Item = Result<HealthCheckResponse, Status>> + Send>,
    >;

    async fn watch(
        &self,
        request: Request<HealthCheckRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let status = self.status(&request.into_inner().service);
        let stream = tokio_stream::once(Ok(HealthCheckResponse {
            status: status as i32,
        }));
        Ok(Response::new(Box::pin(stream)))
    }
}

/// Maps a gRPC status code name to a tonic `Status` — the same contract the
/// Julia spike server implements for the typed-error probe.
pub fn status_from_name(code_name: &str, message: &str) -> Status {
    match LabError::code_from_name(code_name) {
        Some(code) => Status::new(code, format!("mock failure: {message}")),
        None => Status::invalid_argument(format!("unknown status code name: {code_name}")),
    }
}

/// Start an in-process mock server on a fresh UDS endpoint. `init_delay`
/// keeps health at NOT_SERVING for that long (the "SERVING only after
/// init" scenario).
pub async fn serve_mock(init_delay: Duration) -> SidecarEndpoint {
    let socket = unique_socket_path("soryn-lab-mock");
    serve_mock_at(SidecarEndpoint::UnixSocket(socket), init_delay).await
}

/// Start an in-process mock server on an explicit endpoint. For TCP, port 0
/// is resolved to the bound port in the returned endpoint.
pub async fn serve_mock_at(endpoint: SidecarEndpoint, init_delay: Duration) -> SidecarEndpoint {
    let lab = MockLab::new();
    let health = MockHealth::new(false);
    let health_waiter = health.clone();
    tokio::spawn(async move {
        if !init_delay.is_zero() {
            tokio::time::sleep(init_delay).await;
        }
        health_waiter.set_serving(true);
    });

    let returned = match &endpoint {
        SidecarEndpoint::UnixSocket(path) => {
            serve_uds_mock(path, lab, health);
            endpoint
        }
        SidecarEndpoint::Tcp(addr) => {
            let listener = TcpListener::bind(*addr).await.expect("mock binds tcp");
            let bound = listener
                .local_addr()
                .expect("bound tcp listener reports its address");
            tokio::spawn(
                Server::builder()
                    .add_service(LabServer::new(lab))
                    .add_service(HealthServer::new(health))
                    .serve_with_incoming(TcpListenerStream::new(listener)),
            );
            SidecarEndpoint::Tcp(bound)
        }
        SidecarEndpoint::NamedPipe(name) => {
            serve_named_pipe_mock(name.clone(), lab, health);
            endpoint
        }
    };
    // Give the listener a beat to accept; the health poll loop tolerates a
    // not-yet-accepting socket anyway, but tests get less flaky.
    tokio::time::sleep(Duration::from_millis(20)).await;
    returned
}

/// Serve the mock lab over a unix domain socket.
#[cfg(unix)]
fn serve_uds_mock(path: &std::path::Path, lab: MockLab, health: MockHealth) {
    let _ = std::fs::remove_file(path); // stale socket from a killed prior run
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let listener = UnixListener::bind(path).expect("mock server binds its uds socket");
    let incoming = UnixIncoming::new(listener);
    tokio::spawn(
        Server::builder()
            .add_service(LabServer::new(lab))
            .add_service(HealthServer::new(health))
            .serve_with_incoming(incoming),
    );
}

/// Off-unix twin: a uds endpoint cannot be served on this platform;
/// reaching this is a programming error in test code (the pipe mock's
/// documented stance).
#[cfg(not(unix))]
fn serve_uds_mock(path: &std::path::Path, _lab: MockLab, _health: MockHealth) {
    unreachable!("uds mock endpoint served on a platform without unix sockets: {path:?}");
}

/// A `Connected` adapter for an accepted named pipe. tonic's server
/// transport accepts stream items that are `AsyncRead + AsyncWrite +
/// Connected`; `NamedPipeServer` is the first two but not the third,
/// so the mock wraps it and forwards the I/O to the pipe.
#[cfg(windows)]
mod pipe_incoming {
    use std::pin::Pin;
    use std::task::Context;
    use std::task::Poll;

    pub struct PipeIncoming {
        pub server: tokio::net::windows::named_pipe::NamedPipeServer,
    }

    impl tokio::io::AsyncRead for PipeIncoming {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.server).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncWrite for PipeIncoming {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.server).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.server).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.server).poll_shutdown(cx)
        }
    }

    impl tonic::transport::server::Connected for PipeIncoming {
        type ConnectInfo = ();

        fn connect_info(&self) -> Self::ConnectInfo {}
    }
}
#[cfg(windows)]
use pipe_incoming::PipeIncoming;

/// Serve the mock lab over a Windows named pipe (compile-tested on the
/// windows matrix). Off-Windows this is a programming error in test code
/// — a pipe endpoint cannot be served on a platform without pipes.
#[cfg(windows)]
fn serve_named_pipe_mock(name: String, lab: MockLab, health: MockHealth) {
    tokio::spawn(async move {
        let (connected_tx, connected_rx) =
            tokio::sync::mpsc::channel::<std::io::Result<PipeIncoming>>(64);
        tokio::spawn(async move {
            // First instance is created eagerly; each accepted connection
            // is followed by the next listener instance (the named-pipe
            // server idiom).
            let mut listener = tokio::net::windows::named_pipe::ServerOptions::new()
                .first_pipe_instance(true)
                .create(&name)
                .expect("mock creates its named pipe");
            loop {
                if listener.connect().await.is_err() {
                    break;
                }
                let next = tokio::net::windows::named_pipe::ServerOptions::new()
                    .create(&name)
                    .expect("mock creates its next named pipe instance");
                let connected = std::mem::replace(&mut listener, next);
                // serve_with_incoming accepts a stream of Connected
                // items: the adapter supplies Connected, the Ok lets an
                // accept fail without ending the server.
                if connected_tx
                    .send(Ok(PipeIncoming { server: connected }))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        Server::builder()
            .add_service(LabServer::new(lab))
            .add_service(HealthServer::new(health))
            .serve_with_incoming(tokio_stream::wrappers::ReceiverStream::new(connected_rx))
            .await
            .expect("mock named-pipe server runs");
    });
}

#[cfg(not(windows))]
fn serve_named_pipe_mock(name: String, _lab: MockLab, _health: MockHealth) {
    panic!(
        "mock lab server cannot serve on a named pipe off-Windows: \
         pipe:{name} is a Windows transport"
    );
}

/// Open a client channel to a mock endpoint (no health gate).
pub async fn connect_mock(endpoint: &SidecarEndpoint) -> (Channel, ()) {
    (
        open_channel(endpoint.clone())
            .await
            .expect("mock is reachable"),
        (),
    )
}

/// Owned endpoint on purpose: the returned future is `'static` and
/// type-erased, which keeps the sidecar supervision chain free of
/// lifetime-dependent Send proofs (see `crate::sidecar::SidecarHost`).
pub(crate) fn open_channel(
    endpoint: SidecarEndpoint,
) -> crate::LabFuture<'static, Result<Channel, LabError>> {
    // The transport connectors live in `crate::client` so the plugin
    // helper's supervisor client shares the exact same wiring (D3).
    crate::client::connect_channel(endpoint)
}

/// A fresh, collision-free socket path under the temp dir. The sequence
/// counter makes collisions impossible even where the clock's real
/// granularity is coarser than a nanosecond — CI VMs are exactly such
/// places (same shape as `soryn_ipc::unique_unix_path`).
pub fn unique_socket_path(prefix: &str) -> PathBuf {
    use std::sync::atomic::AtomicU64;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is after epoch")
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "{prefix}-{}-{nanos}-{seq}.sock",
        std::process::id()
    ))
}

#[cfg(test)]
mod tests {
    use super::unique_socket_path;

    /// Two consecutive calls must never collide: the timestamp alone is
    /// not a discriminator on clocks coarser than a nanosecond (CI VMs),
    /// so the per-process sequence counter has to carry the difference.
    #[test]
    fn consecutive_unique_socket_paths_are_distinct() {
        let a = unique_socket_path("soryn-lab-uniq");
        let b = unique_socket_path("soryn-lab-uniq");
        assert_ne!(a, b, "back-to-back socket paths must differ");
    }
}

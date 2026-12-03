//! `lab-mock` — a spawnable mock lab sidecar serving the same contract as
//! the Julia spike server: `soryn.lab.v1.Lab` echo + `grpc.health.v1`.
//!
//! Lifecycle contract exercised by the soryn-lab tests:
//! - health reports NOT_SERVING until `--init-delay-ms` elapses, SERVING
//!   after (SERVING-only-after-init);
//! - exiting when stdin closes (EOF is the parent's drain-and-exit
//!   request).
//!
//! Usage: `lab-mock --socket <path> [--init-delay-ms N]` or
//! `lab-mock --tcp <addr> [--init-delay-ms N]`.

use std::time::Duration;

use soryn_ipc::labpb::health::health_server::HealthServer;
use soryn_ipc::labpb::lab::lab_server::LabServer;
use soryn_lab::mock::MockHealth;
use soryn_lab::mock::MockLab;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;
#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let mut socket: Option<String> = None;
    let mut tcp: Option<String> = None;
    let mut init_delay = Duration::ZERO;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => socket = args.next(),
            "--tcp" => tcp = args.next(),
            "--init-delay-ms" => {
                init_delay = Duration::from_millis(
                    args.next().and_then(|v| v.parse().ok()).unwrap_or_default(),
                )
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }

    let health = MockHealth::new(false);
    {
        // Simulated sidecar init: health stays NOT_SERVING until ready.
        let health = health.clone();
        tokio::spawn(async move {
            if !init_delay.is_zero() {
                tokio::time::sleep(init_delay).await;
            }
            health.set_serving(true);
        });
    }

    let server = async {
        if let Some(path) = socket {
            serve_socket(&path, health).await
        } else if let Some(addr) = tcp {
            let listener = tokio::net::TcpListener::bind(&addr)
                .await
                .unwrap_or_else(|e| panic!("bind {addr}: {e}"));
            Server::builder()
                .add_service(LabServer::new(MockLab::new()))
                .add_service(HealthServer::new(health))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
        } else {
            panic!("lab-mock requires --socket <path> or --tcp <addr>");
        }
    };

    // stdin EOF = shutdown request: stop serving and exit cleanly so the
    // parent's bounded drain observes a graceful exit.
    let shutdown = async {
        use tokio::io::AsyncReadExt;
        let mut stdin = tokio::io::stdin();
        let mut sink = Vec::new();
        let _ = stdin.read_to_end(&mut sink).await;
    };

    tokio::select! {
        result = server => {
            if let Err(e) = result {
                eprintln!("lab-mock server error: {e}");
                std::process::exit(1);
            }
        }
        _ = shutdown => {}
    }
}

/// Serve the mock over a unix domain socket (unix platforms).
#[cfg(unix)]
async fn serve_socket(path: &str, health: MockHealth) -> Result<(), tonic::transport::Error> {
    use tokio_stream::wrappers::UnixListenerStream;
    let _ = std::fs::remove_file(path); // stale socket from a killed prior run
    let listener =
        tokio::net::UnixListener::bind(path).unwrap_or_else(|e| panic!("bind {path}: {e}"));
    Server::builder()
        .add_service(LabServer::new(MockLab::new()))
        .add_service(HealthServer::new(health))
        .serve_with_incoming(UnixListenerStream::new(listener))
        .await
}

/// Off-unix twin: the UDS endpoint cannot be served here — a structured
/// failure, never a silent skip (degradation is the design).
#[cfg(not(unix))]
async fn serve_socket(_path: &str, _health: MockHealth) -> Result<(), tonic::transport::Error> {
    panic!("lab-mock --socket requires a unix platform; use --tcp here")
}

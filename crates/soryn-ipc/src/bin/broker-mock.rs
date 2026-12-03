//! `broker-mock` — a spawnable mock broker exercising the real
//! `soryn.broker.v1` transport from the broker side (stage-3 D2).
//!
//! It is the broker-role contract double: connect to the app-served
//! endpoint within the bounded connect budget, present its watch rules
//! for revalidation, then emit synthetic file events in bounded batches
//! — the exact path the supervised broker (D4) will drive against the
//! app and, behind it, the minifilter.
//!
//! Usage:
//! `broker-mock --endpoint unix:<path>|tcp:<addr>|pipe:<name>
//!               [--watch <id>:<path> ...] [--batches N] [--batch-size N]
//!               [--interval-ms N]`
//!
//! Lifecycle contract exercised by the soryn-ipc tests:
//! - connecting with the bounded budget (`CONNECT_BUDGET`, the PR #19
//!   lesson) — a missing endpoint is a structured, bounded failure;
//! - re-presenting its watches on every connect (revalidation on every
//!   (re)connect);
//! - exiting when stdin closes (EOF is the parent's shutdown request).

use std::time::Duration;

use soryn_ipc::brokerpb::broker::ConnectRequest;
use soryn_ipc::brokerpb::broker::EventBatch;
use soryn_ipc::brokerpb::broker::FileAction;
use soryn_ipc::brokerpb::broker::FileEvent;
use soryn_ipc::brokerpb::broker::WatchRule;
use soryn_ipc::BrokerConnection;
use soryn_ipc::CONNECT_BUDGET;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let mut endpoint: Option<String> = None;
    let mut watches: Vec<(u64, String)> = Vec::new();
    let mut batches: u64 = 3;
    let mut batch_size: usize = 2;
    let mut interval = Duration::from_millis(20);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--endpoint" => endpoint = args.next(),
            "--watch" => {
                let spec = args.next().unwrap_or_else(|| {
                    eprintln!("--watch requires <id>:<path>");
                    std::process::exit(2);
                });
                let (id, path) = spec.split_once(':').unwrap_or_else(|| {
                    eprintln!("--watch requires <id>:<path>, got {spec}");
                    std::process::exit(2);
                });
                watches.push((
                    id.parse().unwrap_or_else(|_| {
                        eprintln!("--watch id must be an integer, got {id}");
                        std::process::exit(2);
                    }),
                    path.to_string(),
                ));
            }
            "--batches" => {
                batches = args.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| {
                    eprintln!("--batches requires an integer");
                    std::process::exit(2);
                });
            }
            "--batch-size" => {
                batch_size = args.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| {
                    eprintln!("--batch-size requires an integer");
                    std::process::exit(2);
                });
            }
            "--interval-ms" => {
                interval = Duration::from_millis(
                    args.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| {
                        eprintln!("--interval-ms requires an integer");
                        std::process::exit(2);
                    }),
                );
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }

    let Some(label) = endpoint else {
        eprintln!("broker-mock requires --endpoint unix:<path>|tcp:<addr>|pipe:<name>");
        std::process::exit(2);
    };
    let endpoint = soryn_ipc::BrokerEndpoint::parse(&label).unwrap_or_else(|| {
        eprintln!("unparseable endpoint label: {label}");
        std::process::exit(2);
    });

    // 1. Bounded connect: the endpoint may still be initializing when the
    //    broker is spawned; retry within the budget, then fail structured.
    let mut connection = match BrokerConnection::connect_bounded(endpoint, CONNECT_BUDGET).await {
        Ok(connection) => connection,
        Err(e) => {
            eprintln!("broker-mock connect failed: {e}");
            std::process::exit(1);
        }
    };

    // 2. Revalidate every watch we hold — on every connect, never only
    //    the first. Refused watches are dropped from the emit set
    //    (fail-closed: pushing a revoked watch's events is the bug the
    //    revalidation criterion exists to prevent).
    let request = ConnectRequest {
        client_name: "broker-mock".to_string(),
        watches: watches
            .iter()
            .map(|(id, path)| WatchRule {
                watch_id: *id,
                path: path.clone(),
                subtree: true,
            })
            .collect(),
    };
    let response = match connection.connect_watches(request).await {
        Ok(response) => response,
        Err(e) => {
            eprintln!("broker-mock connect_watches failed: {e}");
            std::process::exit(1);
        }
    };
    let active: Vec<u64> = response
        .decisions
        .iter()
        .filter(|d| d.outcome == soryn_ipc::brokerpb::broker::WatchOutcome::Accepted as i32)
        .map(|d| d.watch_id)
        .collect();
    eprintln!(
        "broker-mock revalidated: {:?} accepted of {} presented",
        active,
        response.decisions.len()
    );

    // 3. Emit synthetic events in bounded batches over the active watches.
    let mut sequence: u64 = 0;
    for batch_index in 0..batches {
        if active.is_empty() {
            eprintln!("broker-mock has no accepted watches; nothing to emit");
            break;
        }
        sequence += 1;
        let events: Vec<FileEvent> = (0..batch_size)
            .map(|i| {
                let watch_id = active[(batch_index as usize + i) % active.len()];
                FileEvent {
                    watch_id,
                    path: format!(
                        "/soryn-mock/watch-{watch_id}/file-{}.txt",
                        batch_index * batch_size as u64 + i as u64
                    ),
                    action: FileAction::Modified as i32,
                    timestamp_ms: batch_index * 1000 + i as u64,
                }
            })
            .collect();
        let batch = EventBatch { sequence, events };
        match connection.push_events(batch).await {
            Ok(accepted) => {
                eprintln!("broker-mock batch {sequence}: {accepted} events accepted");
            }
            Err(e) => {
                eprintln!("broker-mock batch {sequence} refused: {e}");
                std::process::exit(1);
            }
        }
        tokio::time::sleep(interval).await;
    }

    // stdin EOF = shutdown request: exit cleanly so the parent's bounded
    // drain observes a graceful exit (the lab-mock lifecycle contract).
    use tokio::io::AsyncReadExt;
    let mut stdin = tokio::io::stdin();
    let mut sink = Vec::new();
    let _ = stdin.read_to_end(&mut sink).await;
}

//! `soryn-broker` — the user-mode broker binary (stage-3 D4).
//!
//! Contract: the app serves the broker transport and passes the endpoint
//! label as argv[1] (`unix:<path>` / `pipe:<name>` / `tcp:<addr>` — the
//! plugin-helper direction, `bInheritHandles=FALSE`-spawnable); the
//! broker opens the driver's filter port and runs the session until the
//! port closes or an error is typed.
//!
//! Exit codes are the structured-error surface for a supervised child:
//! `0` normal (port closed), `2` driver absent (the app degrades to the
//! fallback source), `3` protocol mismatch (a re-baselined driver
//! protocol — restarting cannot fix it), `4` connect timeout (the app
//! endpoint never became reachable), `1` anything else. The supervisor
//! logs the code; the phase machine owns what happens next.

use std::process::ExitCode;
use std::time::Duration;

use soryn_broker::error::BrokerError;
use soryn_broker::filter_port;
use soryn_broker::session;
use soryn_broker::session::WatchRules;
use soryn_ipc::broker::BrokerEndpoint;

/// The broker's connect budget: bounded, the CONNECT_BUDGET rule (the
/// app's endpoint is "just about to exist" at spawn — bind-before-spawn
/// closes the race, the budget closes the residual).
const CONNECT_BUDGET: Duration = Duration::from_secs(10);

fn exit_code_for(error: &BrokerError) -> u8 {
    match error {
        BrokerError::DriverAbsent { .. } => 2,
        BrokerError::ProtocolMismatch { .. } => 3,
        BrokerError::ConnectTimeout { .. } => 4,
        BrokerError::PortLost { .. } => 1,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let Some(endpoint_label) = args.get(1) else {
        eprintln!(
            "usage: soryn-broker <endpoint> [filter-port-name]  \
             (endpoint: unix:<path> | pipe:<name> | tcp:<addr>)"
        );
        return ExitCode::from(1);
    };
    let Some(endpoint) = BrokerEndpoint::parse(endpoint_label) else {
        eprintln!("unparseable endpoint '{endpoint_label}'");
        return ExitCode::from(1);
    };
    let port_name = args
        .get(2)
        .cloned()
        .unwrap_or_else(|| r"\soryn-fs".to_string());

    // The filter-port connection is the broker's whole reason to exist
    // as a persistent process; connect failure is typed, and the exit
    // code carries the class (driver.absent → the app's fallback).
    let port = match filter_port::connect_driver_port(&port_name) {
        Ok(port) => std::sync::Arc::from(port),
        Err(error) => {
            eprintln!("[soryn-broker] {}: {error}", error.kind());
            return ExitCode::from(exit_code_for(&error));
        }
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("[soryn-broker] runtime: {error}");
            return ExitCode::from(1);
        }
    };
    let result = runtime.block_on(session::run_session(
        port,
        endpoint,
        "soryn-broker",
        std::sync::Arc::new(WatchRules::new()),
        CONNECT_BUDGET,
    ));
    runtime.shutdown_timeout(Duration::from_secs(1));

    match result {
        Ok(()) => {
            eprintln!("[soryn-broker] filter port closed; exiting normally");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("[soryn-broker] {}: {error}", error.kind());
            ExitCode::from(exit_code_for(&error))
        }
    }
}

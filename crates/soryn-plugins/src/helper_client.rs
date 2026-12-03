//! Helper-process side of the supervisor contract (stage-2 D3).
//!
//! The helper is the gRPC *client*: it polls [`HelperSupervisorClient::
//! wait_for_run`] for a run ticket, executes the plugin through the same
//! D2 runtime the in-process host uses (with a proxy bridge that sends
//! every capability call back to the host), and submits the outcome.
//! The helper holds no permissions of its own — `granted()` is empty by
//! construction; the host's bridge and counters are the only gate.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value as Json;
use soryn_ipc::pluginpb::plugin::helper_supervisor_client::HelperSupervisorClient;
use soryn_ipc::pluginpb::plugin::CapabilityCall;
use soryn_ipc::pluginpb::plugin::Hello;
use soryn_ipc::pluginpb::plugin::RunOutcome;
use soryn_ipc::pluginpb::plugin::RunTicket;
use soryn_lab::client::connect_channel;
use soryn_lab::SidecarEndpoint;
use tonic::transport::Channel;
use tonic::Request;

use crate::error::PluginBridgeError;
use crate::error::PluginError;
use crate::manifest::parse_manifest;
use crate::manifest::PluginManifest;
use crate::runtime::PluginBridge;
use crate::runtime::PluginRuntime;

/// Poll cadence while no run is pending. The host owns spawn/restart
/// pacing; this is just the idle heartbeat.
pub const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Upper bound on first-connect retries. At spawn time the parent's
/// listener is by construction "just about to exist" — the helper starts
/// while the host is still initializing its endpoint — so a single
/// connect attempt turns a scheduling race into instant helper death
/// the host cannot see (observed on loaded CI runners, run
/// 46942540166). Retry until this budget expires, then report the
/// structured error: bounded, never an infinite hang.
pub const CONNECT_BUDGET: Duration = Duration::from_secs(10);

/// Parse an endpoint label as the helper binary receives it on argv:
/// `unix:<path>`, `pipe:<name>`, or `tcp:<addr>`.
pub fn parse_endpoint(label: &str) -> Option<SidecarEndpoint> {
    if let Some(path) = label.strip_prefix("unix:") {
        Some(SidecarEndpoint::UnixSocket(path.into()))
    } else if let Some(name) = label.strip_prefix("pipe:") {
        Some(SidecarEndpoint::NamedPipe(name.into()))
    } else if let Some(addr) = label.strip_prefix("tcp:") {
        addr.parse().ok().map(SidecarEndpoint::Tcp)
    } else {
        None
    }
}

/// The helper's main loop: connect, poll for run tickets, run, submit,
/// repeat. Returns only on an unrecoverable transport error — the
/// structured error message is what the process exits with.
pub async fn run_session(endpoint: SidecarEndpoint, helper_version: &str) -> Result<(), String> {
    // Bounded retry on the first connect: the parent's endpoint may not
    // be accepting yet at spawn time (parent and helper start
    // concurrently). Exhausting the budget is an unrecoverable transport
    // error, same as any other connect failure.
    let started = std::time::Instant::now();
    let channel = loop {
        match connect_channel(endpoint.clone()).await {
            Ok(channel) => break channel,
            Err(e) => {
                if started.elapsed() >= CONNECT_BUDGET {
                    return Err(format!("connect to host failed: {e}"));
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        }
    };
    let mut client = HelperSupervisorClient::new(channel);
    loop {
        match client
            .wait_for_run(Request::new(Hello {
                helper_version: helper_version.to_string(),
            }))
            .await
        {
            Ok(response) => {
                let ticket = response.into_inner();
                let outcome = run_ticket(ticket, client.clone()).await;
                // A failed submit is unrecoverable: the host cannot see
                // the outcome, so retrying would loop a dead conversation.
                client
                    .submit_result(Request::new(outcome))
                    .await
                    .map_err(|status| format!("submit_result failed: {status}"))?;
            }
            Err(status) if status.code() == tonic::Code::NotFound => {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            Err(status) => return Err(format!("wait_for_run failed: {status}")),
        }
    }
}

/// Execute one run ticket through the D2 runtime on the blocking pool.
/// The Rhai runtime is synchronous CPU work; on a blocking thread its
/// capability calls may `block_on` the proxy bridge's own async gRPC.
async fn run_ticket(ticket: RunTicket, client: HelperSupervisorClient<Channel>) -> RunOutcome {
    let plugin = ticket.plugin.clone();
    let joined = tokio::task::spawn_blocking(move || {
        run_ticket_blocking(&ticket, client, tokio::runtime::Handle::current())
    })
    .await;
    match joined {
        Ok(Ok(result_json)) => RunOutcome {
            plugin,
            ok: true,
            result_json,
            ..Default::default()
        },
        Ok(Err((error_kind, error_message))) => RunOutcome {
            plugin,
            ok: false,
            result_json: String::new(),
            error_kind,
            error_message,
        },
        Err(join_error) => RunOutcome {
            plugin,
            ok: false,
            result_json: String::new(),
            error_kind: "script".into(),
            error_message: format!("helper run panicked: {join_error}"),
        },
    }
}

/// The manifest-declared scopes in the bridge-level vocabulary the D2
/// preflight checks (`plugin.fs`, `plugin.events`, `plugin.timers`).
/// The helper reports exactly what its own manifest declares — real
/// approval is still enforced host-side at every invoke.
fn declared_scopes(manifest: &PluginManifest) -> Vec<String> {
    let capabilities = &manifest.capabilities;
    let mut scopes = Vec::new();
    if !capabilities.fs_read.is_empty() {
        scopes.push("plugin.fs".to_string());
    }
    if !capabilities.events.is_empty() {
        scopes.push("plugin.events".to_string());
    }
    if capabilities.timers {
        scopes.push("plugin.timers".to_string());
    }
    scopes
}

/// Blocking half of [`run_ticket`]: parse the manifest, build the D2
/// runtime over the proxy bridge, compile, run. Returns the result JSON
/// or `(error_kind, error_message)`; a suspension rides the suspension
/// *tag* so the host can rebuild the structured reason.
fn run_ticket_blocking(
    ticket: &RunTicket,
    client: HelperSupervisorClient<Channel>,
    handle: tokio::runtime::Handle,
) -> Result<String, (String, String)> {
    let manifest = match parse_manifest(&ticket.manifest_toml) {
        Ok(manifest) => manifest,
        Err(e) => return Err((e.kind().to_string(), e.to_string())),
    };
    let bridge = ProxyBridge {
        client,
        handle,
        scopes: declared_scopes(&manifest),
    };
    let mut runtime = PluginRuntime::new(&manifest, Arc::new(bridge));
    if let Err(e) = runtime.compile(&ticket.source) {
        return Err((e.kind().to_string(), e.to_string()));
    }
    match runtime.run() {
        Ok(json) => Ok(json.to_string()),
        Err(e) => {
            let kind = e.kind().to_string();
            // Suspensions cross as their tag so the host rebuilds the
            // structured reason; other errors cross as their display.
            let message = match &e {
                PluginError::Suspended(suspension) => suspension.reason.tag(),
                _ => e.to_string(),
            };
            Err((kind, message))
        }
    }
}

// ---------------------------------------------------------------------------
// ProxyBridge — the helper-side PluginBridge
// ---------------------------------------------------------------------------

/// The helper-side bridge: forwards every capability call to the host's
/// `InvokeCapability`, which enforces the host-side quotas and delegates
/// to the real plugin bridge (→ registry). Denials stay typed across
/// the wire via `error_kind`.
struct ProxyBridge {
    client: HelperSupervisorClient<Channel>,
    handle: tokio::runtime::Handle,
    /// The manifest-declared scopes, the helper-side preflight surface.
    scopes: Vec<String>,
}

impl PluginBridge for ProxyBridge {
    /// The manifest's declared scopes — no more. Approval enforcement
    /// (which declared scopes the user actually approved) is the
    /// host's; the D2 runtime re-checks at every operation anyway.
    fn granted(&self, _plugin: &str) -> Vec<String> {
        self.scopes.clone()
    }

    fn invoke(
        &self,
        plugin: &str,
        capability: &str,
        action: &str,
        args: Json,
    ) -> Result<Json, PluginBridgeError> {
        let call = CapabilityCall {
            plugin: plugin.to_string(),
            capability: capability.to_string(),
            action: action.to_string(),
            args_json: args.to_string(),
        };
        // block_on is legal here: the Rhai runtime runs on a
        // spawn_blocking thread — there is no async context to park.
        // The client clone is bound first: the future borrows it for
        // the whole call.
        let mut client = self.client.clone();
        let response = client.invoke_capability(Request::new(call));
        let response =
            self.handle
                .block_on(response)
                .map_err(|status| PluginBridgeError::Failed {
                    capability: capability.to_string(),
                    action: action.to_string(),
                    message: format!("capability call transport failed: {status}"),
                })?;
        let result = response.into_inner();
        if result.ok {
            serde_json::from_str(&result.value_json).map_err(|e| PluginBridgeError::Failed {
                capability: capability.to_string(),
                action: action.to_string(),
                message: format!("unreadable capability result: {e}"),
            })
        } else {
            match result.error_kind.as_str() {
                "denied" => Err(PluginBridgeError::Denied {
                    capability: capability.to_string(),
                }),
                "unknown_action" => Err(PluginBridgeError::UnknownAction {
                    capability: capability.to_string(),
                    action: action.to_string(),
                }),
                _ => Err(PluginBridgeError::Failed {
                    capability: capability.to_string(),
                    action: action.to_string(),
                    message: result.error_message,
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_labels_parse_back() {
        assert_eq!(
            parse_endpoint("unix:/tmp/soryn.sock"),
            Some(SidecarEndpoint::UnixSocket("/tmp/soryn.sock".into()))
        );
        assert_eq!(
            parse_endpoint(r"pipe:\\.\pipe\soryn-helper"),
            Some(SidecarEndpoint::NamedPipe(r"\\.\pipe\soryn-helper".into()))
        );
        assert_eq!(
            parse_endpoint("tcp:127.0.0.1:9100"),
            Some(SidecarEndpoint::Tcp("127.0.0.1:9100".parse().unwrap()))
        );
        assert_eq!(parse_endpoint("/tmp/soryn.sock"), None);
        assert_eq!(parse_endpoint("tcp:not-an-addr"), None);
    }
}

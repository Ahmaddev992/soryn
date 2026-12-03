//! The helper-process host (stage-2 D3): supervises untrusted plugin
//! runs in a sandboxed helper process over the same sidecar transport
//! family the lab uses.
//!
//! Direction of the protocol (`soryn.plugin.v1`): the *helper* is the
//! gRPC client; the host serves [`HelperSupervisor`]. The helper
//! connects back by name (UDS path / named pipe passed as argv), so the
//! Windows sandbox can spawn it with `bInheritHandles=FALSE`.
//!
//! Enforcement split — the security argument of this module:
//!
//! - **Quotas span host + helper.** The helper-side runtime enforces
//!   the D2 quotas inside Rhai; the host independently counts
//!   wall-clock and capability-call budgets per run and, on breach,
//!   kills the helper and reports a structured suspension. A
//!   compromised helper cannot negotiate: kill, don't renegotiate.
//! - **The bridge stays on the host.** Every capability call crosses
//!   `InvokeCapability`, which delegates to the injected
//!   [`PluginBridge`] — the registry remains the only gate even when
//!   the plugin's code runs in another process.
//! - **The sandbox is injectable.** [`HelperHost`] takes a
//!   [`SpawnSandbox`] at construction: the Windows hardening in
//!   production, [`ProcessSandbox`] on unix, [`FakeSandbox`] in tests.
//!   The kill test therefore exercises the *real* protocol end to end.
//!
//! Spec: art_oGldoTy8, D3 acceptance; sandbox rule art_F65AXbqf,
//! "Scripting & Plugins".

use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use serde_json::Value as Json;
use soryn_ipc::pluginpb::plugin::helper_supervisor_server::HelperSupervisor;
use soryn_ipc::pluginpb::plugin::helper_supervisor_server::HelperSupervisorServer;
use soryn_ipc::pluginpb::plugin::CapabilityCall;
use soryn_ipc::pluginpb::plugin::CapabilityResult;
use soryn_ipc::pluginpb::plugin::Hello;
use soryn_ipc::pluginpb::plugin::RunAck;
use soryn_ipc::pluginpb::plugin::RunOutcome;
use soryn_ipc::pluginpb::plugin::RunTicket;
use soryn_lab::clock::Sleeper;
use soryn_lab::clock::TokioSleeper;
use soryn_lab::restart::RestartPolicy;
use soryn_lab::SidecarEndpoint;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use crate::error::PluginError;
use crate::error::Suspension;
use crate::error::SuspensionReason;
use crate::manifest::validate_manifest;
use crate::manifest::PluginManifest;
use crate::runtime::PluginBridge;
use crate::sandbox::HelperSpec;
use crate::sandbox::SandboxError;
use crate::sandbox::SandboxLimits;
use crate::sandbox::SandboxProcess;
use crate::sandbox::SpawnSandbox;

/// How often the host re-checks helper liveness and the run deadline
/// while a run is in flight. Small on purpose: the kill backstop is
/// polled, not signalled.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Hard cap for the helper job. The manifest's quota drives the
/// interpreter-level limits; this is the OS-level second line.
const DEFAULT_HELPER_MEMORY_BYTES: u64 = 512 * 1024 * 1024;
/// A helper has no business forking a process tree.
const DEFAULT_HELPER_ACTIVE_PROCESSES: u32 = 8;

/// Configuration for a [`HelperHost`].
#[derive(Debug, Clone)]
pub struct HelperConfig {
    /// Path of the helper binary (`plugin-helper`).
    pub program: String,
    /// Where the host serves the supervisor contract.
    pub endpoint: SidecarEndpoint,
    /// Upper bound on a run's wall clock, regardless of the manifest's
    /// (more generous) quota. The kill backstop.
    pub run_budget: Duration,
    /// Restart backoff schedule for a helper that died.
    pub restart: RestartPolicy,
}

impl Default for HelperConfig {
    fn default() -> Self {
        Self {
            program: "plugin-helper".into(),
            endpoint: SidecarEndpoint::Tcp("127.0.0.1:0".parse().expect("valid loopback")),
            run_budget: Duration::from_secs(10),
            restart: RestartPolicy::default(),
        }
    }
}

/// The outcome of a run, already mapped to the house error taxonomy.
type RunResult = Result<Json, PluginError>;

struct RunContext {
    max_host_calls: u32,
    host_calls_used: u32,
    deadline: Instant,
}

struct PendingRun {
    ticket: RunTicket,
    ctx: RunContext,
    outcome: oneshot::Sender<RunResult>,
}

struct ActiveRun {
    ctx: RunContext,
    outcome: oneshot::Sender<RunResult>,
    killed_for_quota: Option<SuspensionReason>,
}

/// Everything the supervisor service and the host share. One mutex:
/// every critical section is a few field updates or a kill syscall.
struct Shared {
    bridge: Arc<dyn PluginBridge>,
    inner: Mutex<HostInner>,
}

struct HostInner {
    child: Option<Box<dyn SandboxProcess>>,
    restart_attempt: u32,
    pending: Option<PendingRun>,
    active: Option<ActiveRun>,
}

/// Host side of the helper contract: serve the supervisor service,
/// spawn the sandboxed helper on demand, dispatch runs, enforce the
/// host-side quota counters, and kill/restart on breach or death.
pub struct HelperHost {
    config: HelperConfig,
    sandbox: Arc<dyn SpawnSandbox>,
    sleeper: Box<dyn Sleeper>,
    shared: Arc<Shared>,
}

impl HelperHost {
    pub fn new(
        config: HelperConfig,
        sandbox: Arc<dyn SpawnSandbox>,
        bridge: Arc<dyn PluginBridge>,
    ) -> Self {
        Self {
            config,
            sandbox,
            sleeper: Box::new(TokioSleeper),
            shared: Arc::new(Shared {
                bridge,
                inner: Mutex::new(HostInner {
                    child: None,
                    restart_attempt: 0,
                    pending: None,
                    active: None,
                }),
            }),
        }
    }

    /// Swap the sleeper (fake-clock tests of the restart backoff).
    pub fn with_sleeper(mut self, sleeper: Box<dyn Sleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    /// Serve the supervisor contract. The returned task handle is the
    /// caller's shutdown lever (abort on drop in tests; the shell owns
    /// it for the desktop lifetime). Fails with a structured error when
    /// the endpoint is unservable on this platform — degradation, never
    /// a panic.
    pub fn serve(&self) -> Result<tokio::task::JoinHandle<()>, PluginError> {
        let shared = self.shared.clone();
        match &self.config.endpoint {
            SidecarEndpoint::UnixSocket(path) => serve_uds(path, shared),
            SidecarEndpoint::Tcp(addr) => {
                // Bound synchronously, for the same serve()-must-listen
                // guarantee as serve_uds. (tokio's TcpListener::bind is
                // async; the std bind + from_std keeps serve() sync.)
                let std_listener = std::net::TcpListener::bind(addr)
                    .map_err(|e| PluginError::Helper(format!("supervisor tcp bind failed: {e}")))?;
                let listener = tokio::net::TcpListener::from_std(std_listener)
                    .map_err(|e| PluginError::Helper(format!("supervisor tcp bind failed: {e}")))?;
                let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
                Ok(tokio::spawn(async move {
                    if let Err(e) = tonic::transport::Server::builder()
                        .add_service(HelperSupervisorServer::new(SupervisorService { shared }))
                        .serve_with_incoming(incoming)
                        .await
                    {
                        tracing::error!(error = %e, "plugin supervisor server failed");
                    }
                }))
            }
            SidecarEndpoint::NamedPipe(name) => {
                let name = name.clone();
                #[cfg(windows)]
                {
                    Ok(tokio::spawn(async move {
                        serve_named_pipe_windows(name, shared).await;
                    }))
                }
                #[cfg(not(windows))]
                {
                    let _ = name;
                    Err(PluginError::Helper(
                        "named-pipe serving is a Windows capability; this platform has no \
                         named-pipe listener"
                            .into(),
                    ))
                }
            }
        }
    }

    /// Run one plugin to completion in the helper process. The manifest
    /// is re-validated *before* anything spawns: a malformed manifest is
    /// rejected locally and never reaches the sandbox.
    pub async fn run(&self, manifest: &PluginManifest, source: &str) -> RunResult {
        validate_manifest(manifest)?;

        // One run at a time — a second run before the first resolves is
        // a caller bug, surfaced, not queued silently.
        {
            let inner = self.lock();
            if inner.pending.is_some() || inner.active.is_some() {
                return Err(PluginError::Helper(
                    "another plugin run is still in flight in this helper".into(),
                ));
            }
        }

        self.ensure_helper().await?;

        // The per-run deadline is the tighter of the manifest quota and
        // the host's own cap: the helper-side budget suspends the script
        // cooperatively; this one kills. Defense in depth either way.
        let wall_budget =
            Duration::from_millis(manifest.quota.wall_clock_ms).min(self.config.run_budget);
        let (tx, mut rx) = oneshot::channel();
        {
            let mut inner = self.lock();
            inner.pending = Some(PendingRun {
                ticket: RunTicket {
                    plugin: manifest.name.clone(),
                    manifest_toml: toml::to_string(manifest)
                        .map_err(|e| PluginError::Manifest(e.to_string()))?,
                    source: source.to_string(),
                },
                ctx: RunContext {
                    max_host_calls: manifest.quota.host_calls,
                    host_calls_used: 0,
                    deadline: Instant::now() + wall_budget,
                },
                outcome: tx,
            });
        }

        let started = Instant::now();
        let outcome: RunResult = loop {
            match rx.try_recv() {
                Ok(outcome) => {
                    // A clean outcome resets the restart backoff.
                    self.lock().restart_attempt = 0;
                    break outcome;
                }
                Err(TryRecvError::Closed) => {
                    break Err(PluginError::Helper(
                        "helper dropped the outcome channel".into(),
                    ));
                }
                Err(TryRecvError::Empty) => {}
            }

            {
                let mut inner = self.lock();
                // A quota kill overrides whatever the helper might still
                // be trying to report — the structured suspension is the
                // truth (deterministic under the response-vs-abort race).
                if let Some(reason) = inner
                    .active
                    .as_ref()
                    .and_then(|active| active.killed_for_quota.clone())
                {
                    break Err(PluginError::Suspended(Suspension {
                        plugin: manifest.name.clone(),
                        reason,
                    }));
                }
                if let Some(child) = inner.child.as_mut() {
                    match child.try_wait() {
                        Ok(Some(exit)) => {
                            break Err(PluginError::Helper(format!(
                                "helper exited unexpectedly (code {exit})"
                            )));
                        }
                        Ok(None) => {}
                        Err(e) => {
                            break Err(PluginError::Helper(format!(
                                "helper liveness probe failed: {e}"
                            )));
                        }
                    }
                }
            }

            if started.elapsed() >= wall_budget {
                self.kill_child();
                break Err(PluginError::Suspended(Suspension {
                    plugin: manifest.name.clone(),
                    reason: SuspensionReason::WallClock,
                }));
            }

            tokio::time::sleep(POLL_INTERVAL).await;
        };

        // Whatever happened, the run is over: drop any leftovers so the
        // next run starts clean.
        {
            let mut inner = self.lock();
            inner.pending = None;
            if let Some(active) = inner.active.take() {
                // Dropping the sender closes the channel; nothing is
                // silently swallowed — the outcome was either delivered
                // or superseded above.
                drop(active.outcome);
            }
        }
        outcome
    }

    /// Kill the current helper, if any. The caller-facing hard stop.
    pub fn kill_child(&self) {
        let mut inner = self.lock();
        if let Some(child) = inner.child.as_mut() {
            let _ = child.kill(); // a failed kill surfaces via try_wait later
        }
    }

    /// Respawn if the helper is absent or dead. Restart backoff applies
    /// only to *replacements* of a dead helper — a fresh host spawns
    /// immediately (spec: parent-owned backoff, D1 semantics).
    async fn ensure_helper(&self) -> Result<(), PluginError> {
        let replace_dead_child = {
            let mut inner = self.lock();
            match inner.child.as_mut() {
                None => false,
                Some(child) => child
                    .try_wait()
                    .map_err(|e| PluginError::Helper(e.to_string()))?
                    .is_some(),
            }
        };
        if replace_dead_child {
            let attempt = {
                let mut inner = self.lock();
                inner.restart_attempt += 1;
                inner.restart_attempt
            };
            let delay = self.config.restart.delay(attempt);
            if !delay.is_zero() {
                self.sleeper.sleep(delay).await;
            }
        }
        let needs_spawn = {
            let mut inner = self.lock();
            match inner.child.as_mut() {
                None => true,
                Some(child) => child
                    .try_wait()
                    .map_err(|e| PluginError::Helper(e.to_string()))?
                    .is_some(),
            }
        };
        if needs_spawn {
            let endpoint_label = self.config.endpoint.label();
            let spec = HelperSpec::new(self.config.program.clone(), &[endpoint_label]);
            let limits = SandboxLimits {
                memory_bytes: Some(DEFAULT_HELPER_MEMORY_BYTES),
                active_processes: Some(DEFAULT_HELPER_ACTIVE_PROCESSES),
                wall_clock_ms: Some(self.config.run_budget.as_millis() as u64),
            };
            let child = self
                .sandbox
                .spawn(&spec, &limits)
                .map_err(|e| PluginError::Helper(e.to_string()))?;
            self.lock().child = Some(child);
        }
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HostInner> {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

// ---------------------------------------------------------------------------
// The supervisor service (host side of soryn.plugin.v1)
// ---------------------------------------------------------------------------

struct SupervisorService {
    shared: Arc<Shared>,
}

fn lock_shared(shared: &Shared) -> std::sync::MutexGuard<'_, HostInner> {
    shared
        .inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn quota_capability_result(reason: SuspensionReason) -> CapabilityResult {
    // The helper's session is being killed either way; this response is
    // best-effort diagnostics for a helper that might still read it.
    CapabilityResult {
        ok: false,
        value_json: String::new(),
        error_kind: reason.kind().to_string(),
        error_message: reason.tag(),
    }
}

#[tonic::async_trait]
impl HelperSupervisor for SupervisorService {
    async fn wait_for_run(&self, request: Request<Hello>) -> Result<Response<RunTicket>, Status> {
        let hello = request.into_inner();
        tracing::debug!(helper_version = %hello.helper_version, "helper connected");
        let mut inner = lock_shared(&self.shared);
        match inner.pending.take() {
            Some(pending) => {
                inner.active = Some(ActiveRun {
                    ctx: pending.ctx,
                    outcome: pending.outcome,
                    killed_for_quota: None,
                });
                Ok(Response::new(pending.ticket))
            }
            None => Err(Status::not_found("no run pending")),
        }
    }

    async fn invoke_capability(
        &self,
        request: Request<CapabilityCall>,
    ) -> Result<Response<CapabilityResult>, Status> {
        let call = request.into_inner();
        let mut inner = lock_shared(&self.shared);

        let Some(active) = inner.active.as_mut() else {
            return Err(Status::failed_precondition("no active run"));
        };

        // Deadline first: a script parked inside a host call still
        // respects the wall-clock budget (the soryn-automation house
        // pattern, ported across the process boundary).
        if Instant::now() >= active.ctx.deadline {
            active.killed_for_quota = Some(SuspensionReason::WallClock);
            if let Some(child) = inner.child.as_mut() {
                let _ = child.kill();
            }
            return Ok(Response::new(quota_capability_result(
                SuspensionReason::WallClock,
            )));
        }

        active.ctx.host_calls_used += 1;
        if active.ctx.host_calls_used > active.ctx.max_host_calls {
            active.killed_for_quota = Some(SuspensionReason::HostCallBudget);
            if let Some(child) = inner.child.as_mut() {
                let _ = child.kill();
            }
            return Ok(Response::new(quota_capability_result(
                SuspensionReason::HostCallBudget,
            )));
        }

        let args: Json = serde_json::from_str(&call.args_json).unwrap_or(Json::Null);
        let result = self
            .shared
            .bridge
            .invoke(&call.plugin, &call.capability, &call.action, args);
        // The lock is released before mapping: the bridge call may be a
        // full registry invoke; holding the host mutex through it would
        // serialize every capability call behind this one.
        drop(inner);

        Ok(Response::new(match result {
            Ok(json) => CapabilityResult {
                ok: true,
                value_json: json.to_string(),
                ..Default::default()
            },
            Err(e) => CapabilityResult {
                ok: false,
                value_json: String::new(),
                error_kind: e.kind().to_string(),
                error_message: e.to_string(),
            },
        }))
    }

    async fn submit_result(
        &self,
        request: Request<RunOutcome>,
    ) -> Result<Response<RunAck>, Status> {
        let outcome = request.into_inner();
        let mut inner = lock_shared(&self.shared);
        let Some(active) = inner.active.take() else {
            return Err(Status::failed_precondition("no active run"));
        };
        // A quota kill overrides whatever the helper managed to report:
        // the suspension is the truth (deterministic under the
        // response-vs-abort race between the kill and this submit).
        let plugin = outcome.plugin.clone();
        let mapped = match active.killed_for_quota {
            Some(reason) => Err(PluginError::Suspended(Suspension { plugin, reason })),
            None => map_run_outcome(outcome),
        };
        let _ = active.outcome.send(mapped);
        Ok(Response::new(RunAck {}))
    }
}

/// Pure: a helper-reported outcome → the house error taxonomy. The
/// suspension tag round-trips through `error_message`; an unparseable
/// suspension surfaces as a script error naming the tag, never silently
/// reclassified.
fn map_run_outcome(outcome: RunOutcome) -> RunResult {
    if outcome.ok {
        return serde_json::from_str(&outcome.result_json).map_err(|e| {
            PluginError::Script(format!("helper reported an unreadable result: {e}"))
        });
    }
    match outcome.error_kind.as_str() {
        "compile" => Err(PluginError::Compile(outcome.error_message)),
        "script" => Err(PluginError::Script(outcome.error_message)),
        "suspended" => match SuspensionReason::from_tag(&outcome.error_message) {
            Some(reason) => Err(PluginError::Suspended(Suspension {
                plugin: outcome.plugin,
                reason,
            })),
            None => Err(PluginError::Script(format!(
                "helper reported a suspension with an unknown tag: {}",
                outcome.error_message
            ))),
        },
        other => Err(PluginError::Script(format!(
            "helper reported {other}: {}",
            outcome.error_message
        ))),
    }
}

// ---------------------------------------------------------------------------
// FakeSandbox — the kill test's process double, running the real protocol
// ---------------------------------------------------------------------------

/// Test double for [`SpawnSandbox`]: "spawns" the *real* helper session
/// in-process over the real transport. `kill()` aborts the session task
/// and reports the unix SIGKILL convention (negative code) — the kill
/// test therefore exercises the actual protocol, not a mock of it.
///
/// Not a security boundary: it is the contract double for everything
/// above the [`SpawnSandbox`] seam.
pub struct FakeSandbox {
    endpoint_label: String,
    state: Mutex<Vec<Arc<FakeProcState>>>,
    next_pid: AtomicU32,
}

struct FakeProcState {
    exit: Mutex<Option<i32>>,
    task: Mutex<Option<tokio::task::JoinHandle<Result<(), String>>>>,
}

pub struct FakeProcess {
    pid: u32,
    state: Arc<FakeProcState>,
}

impl FakeSandbox {
    /// `endpoint_label` is the supervisor endpoint the in-process
    /// sessions connect to (e.g. `unix:/tmp/soryn-test.sock`).
    pub fn in_process(endpoint_label: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            endpoint_label: endpoint_label.into(),
            state: Mutex::new(Vec::new()),
            next_pid: AtomicU32::new(4_000_000),
        })
    }

    /// How many spawns happened — the restart assertion's counter.
    pub fn spawn_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Kill the i-th spawned helper (index in spawn order).
    pub fn kill_spawned(&self, index: usize) -> Result<(), SandboxError> {
        let processes = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = processes.get(index).ok_or_else(|| SandboxError::Probe {
            message: format!("no spawned helper at index {index}"),
        })?;
        let mut exit = state
            .exit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if exit.is_none() {
            if let Some(task) = state
                .task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                task.abort();
            }
            *exit = Some(-137); // 128 + SIGKILL, the unix kill convention
        }
        Ok(())
    }
}

impl SpawnSandbox for FakeSandbox {
    fn spawn(
        &self,
        _spec: &HelperSpec,
        _limits: &SandboxLimits,
    ) -> Result<Box<dyn SandboxProcess>, SandboxError> {
        let endpoint =
            super::helper_client::parse_endpoint(&self.endpoint_label).ok_or_else(|| {
                SandboxError::Spawn {
                    program: "<fake>".into(),
                    message: format!("unparseable endpoint {}", self.endpoint_label),
                }
            })?;
        let task = tokio::spawn(super::helper_client::run_session(endpoint, "fake-helper"));
        let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
        let state = Arc::new(FakeProcState {
            exit: Mutex::new(None),
            task: Mutex::new(Some(task)),
        });
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(state.clone());
        Ok(Box::new(FakeProcess { pid, state }))
    }
}

impl SandboxProcess for FakeProcess {
    fn id(&self) -> Option<u32> {
        Some(self.pid)
    }

    fn try_wait(&mut self) -> Result<Option<i32>, SandboxError> {
        Ok(*self
            .state
            .exit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    fn kill(&mut self) -> Result<(), SandboxError> {
        let mut exit = self
            .state
            .exit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if exit.is_none() {
            if let Some(task) = self
                .state
                .task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                task.abort();
            }
            *exit = Some(-137);
        }
        Ok(())
    }
}

// Windows named-pipe serving for the supervisor (compile-tested on the
// windows matrix; same idiom as the lab mock).
#[cfg(windows)]
async fn serve_named_pipe_windows(name: String, shared: Arc<Shared>) {
    let (connected_tx, connected_rx) =
        tokio::sync::mpsc::channel::<std::io::Result<PipeIncoming>>(64);
    tokio::spawn(async move {
        let mut listener = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .expect("supervisor creates its named pipe");
        loop {
            if listener.connect().await.is_err() {
                break;
            }
            let next = tokio::net::windows::named_pipe::ServerOptions::new()
                .create(&name)
                .expect("supervisor creates its next pipe instance");
            let connected = std::mem::replace(&mut listener, next);
            if connected_tx
                .send(Ok(PipeIncoming { server: connected }))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    if let Err(e) = tonic::transport::Server::builder()
        .add_service(HelperSupervisorServer::new(SupervisorService { shared }))
        .serve_with_incoming(tokio_stream::wrappers::ReceiverStream::new(connected_rx))
        .await
    {
        tracing::error!(error = %e, "plugin supervisor named-pipe server failed");
    }
}

/// Serve the supervisor over a unix domain socket (unix platforms).
///
/// The socket is bound *synchronously, before the serving task is
/// spawned*: serve() must not return until the endpoint exists, or a
/// helper spawned by ensure_helper() can race the listener and die on
/// its first connect (observed on loaded CI runners: zero bridge
/// invocations, run 46942540166). tonic serves an already-bound
/// listener through serve_with_incoming.
#[cfg(unix)]
fn serve_uds(
    path: &std::path::Path,
    shared: Arc<Shared>,
) -> Result<tokio::task::JoinHandle<()>, PluginError> {
    let _ = std::fs::remove_file(path); // stale socket from a killed prior run
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let listener = tokio::net::UnixListener::bind(path).map_err(|e| {
        PluginError::Helper(format!(
            "plugin supervisor failed to bind its uds socket: {e}"
        ))
    })?;
    let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);
    Ok(tokio::spawn(async move {
        if let Err(e) = tonic::transport::Server::builder()
            .add_service(HelperSupervisorServer::new(SupervisorService { shared }))
            .serve_with_incoming(incoming)
            .await
        {
            tracing::error!(error = %e, "plugin supervisor server failed");
        }
    }))
}

/// Off-unix twin: a uds endpoint cannot be served here — the structured
/// error, never a panic (degradation is the design).
#[cfg(not(unix))]
fn serve_uds(
    path: &std::path::Path,
    _shared: Arc<Shared>,
) -> Result<tokio::task::JoinHandle<()>, PluginError> {
    Err(PluginError::Helper(format!(
        "unix domain socket endpoint is unservable on this platform: {}",
        path.display()
    )))
}

/// A `Connected` adapter for an accepted named pipe — same as the lab
/// mock's: tonic's server transport requires AsyncRead + AsyncWrite +
/// Connected; the pipe is the first two, the adapter supplies the third.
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

#[cfg(test)]
mod tests;

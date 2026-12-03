//! The sidecar host: spawn, connect, SERVING-gated readiness, explicit
//! bounded-drain shutdown, and parent-owned restart with backoff behind an
//! injectable sleeper (spec D1 acceptance).
//!
//! Supervision covers **owned** processes (a `SpawnSpec` was configured).
//! An externally started sidecar (`spawn: None`) is connected to and
//! health-checked, but its lifetime is not the host's to manage.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use tonic::transport::Channel;

use crate::client::LabClient;
use crate::clock::Sleeper;
use crate::clock::TokioSleeper;
use crate::endpoint::SidecarEndpoint;
use crate::error::LabError;
use crate::process::ProcessSpawner;
use crate::process::SidecarProcess;
use crate::process::SpawnSpec;
use crate::process::TokioSpawner;
use crate::restart::RestartPolicy;
use crate::LabFuture;
use soryn_ipc::labpb::health::health_check_response::ServingStatus;

/// Lifecycle phase, surfaced for callers and tests. Transitions:
/// `Connecting -> Ready` on the first SERVING health answer; `Ready ->
/// Suspended` when supervision detects child death; any -> `ShutDown` on
/// [`SidecarHost::shutdown`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Connecting,
    Ready,
    Suspended { message: String },
    ShutDown,
}

#[derive(Debug, Clone)]
pub struct SidecarConfig {
    pub endpoint: SidecarEndpoint,
    /// When set, the host owns the sidecar process: spawns it, supervises
    /// it, restarts it with backoff. `None` connects to an already-running
    /// sidecar (tests, or an externally managed service).
    pub spawn: Option<SpawnSpec>,
    /// Time to first SERVING health answer.
    pub init_budget: Duration,
    /// Health service name the host checks (the lab contract by default;
    /// the broker host checks the `soryn.broker.v1` contract instead).
    pub service_name: &'static str,
    /// Health poll interval between attempts.
    pub poll_interval: Duration,
    /// Bounded drain on shutdown: wait this long for a clean exit after the
    /// stdin EOF request, then kill.
    pub drain_budget: Duration,
    pub restart: RestartPolicy,
}

impl SidecarConfig {
    pub fn new(endpoint: SidecarEndpoint) -> Self {
        Self {
            endpoint,
            spawn: None,
            init_budget: Duration::from_secs(10),
            service_name: crate::client::LAB_SERVICE_NAME,
            poll_interval: Duration::from_millis(100),
            drain_budget: Duration::from_secs(5),
            restart: RestartPolicy::default(),
        }
    }

    pub fn spawning(mut self, spawn: SpawnSpec) -> Self {
        self.spawn = Some(spawn);
        self
    }

    pub fn with_init_budget(mut self, budget: Duration) -> Self {
        self.init_budget = budget;
        self
    }
}

struct HostInner {
    phase: Phase,
    child: Option<Box<dyn SidecarProcess>>,
    restart_attempt: u32,
}

/// The lab sidecar host: owns the child process (when spawned), the phase
/// state machine, and the health-gated client connection. The clock is
/// type-erased ([`Box<dyn Sleeper>`]) so the supervisor task's `Send` proof
/// stays concrete — the fake clock is a test-only concern.
pub struct SidecarHost {
    config: SidecarConfig,
    spawner: Arc<dyn ProcessSpawner>,
    sleeper: Box<dyn Sleeper>,
    // std mutex: guards are never held across awaits; poisoning recovery
    // keeps diagnostics flowing (house convention).
    inner: Mutex<HostInner>,
    supervise_started: AtomicBool,
}

impl SidecarHost {
    pub fn new(config: SidecarConfig) -> Self {
        Self::with_spawner(config, Arc::new(TokioSpawner))
    }

    /// Spawns with an explicit [`ProcessSpawner`] (tests inject a fake).
    pub fn with_spawner(config: SidecarConfig, spawner: Arc<dyn ProcessSpawner>) -> Self {
        Self {
            config,
            spawner,
            sleeper: Box::new(TokioSleeper),
            inner: Mutex::new(HostInner {
                phase: Phase::Connecting,
                child: None,
                restart_attempt: 0,
            }),
            supervise_started: AtomicBool::new(false),
        }
    }

    /// Swap in a fake clock (test seam). Sleepers are shared state —
    /// construct the host with it rather than swapping after supervision
    /// started.
    pub fn with_sleeper(mut self, sleeper: Box<dyn Sleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    pub fn config(&self) -> &SidecarConfig {
        &self.config
    }

    pub fn phase(&self) -> Phase {
        self.lock().phase.clone()
    }

    /// Owned child's pid, while believed alive.
    pub fn child_pid(&self) -> Option<u32> {
        let inner = self.lock();
        inner.child.as_ref().and_then(|c| c.id())
    }

    /// Spawn the sidecar if configured and the previous child is gone.
    /// Holds the lock across spawn: spawning is synchronous and fast, and
    /// serializing prevents two callers both replacing a dead child.
    pub fn ensure_spawned(&self) -> Result<(), LabError> {
        let Some(spec) = self.config.spawn.clone() else {
            return Ok(());
        };
        let mut inner = self.lock();
        let needs_spawn = match inner.child.as_mut() {
            None => true,
            Some(child) => child.try_wait()?.is_some(),
        };
        if needs_spawn {
            let child = self.spawner.spawn(&spec)?;
            inner.child = Some(child);
        }
        Ok(())
    }

    /// Open a channel to the endpoint with no health gate — the probe
    /// surface for "NOT_SERVING before init" assertions.
    ///
    /// Chained methods below return boxed `dyn` futures rather than plain
    /// `async fn`s on purpose: the supervision task's `tokio::spawn` Send
    /// check trips the rustc#106727 "Send is not general enough"
    /// auto-trait bug when nested opaque futures borrow `SidecarHost` —
    /// erasing the future type at each layer makes the proof concrete.
    pub fn client(&self) -> LabFuture<'_, Result<LabClient, LabError>> {
        Box::pin(async move {
            let channel = self.open_channel().await?;
            Ok(LabClient::from_channel(
                self.config.endpoint.label(),
                channel,
            ))
        })
    }

    /// Poll connect + health until SERVING or the init budget expires.
    /// Does not change the phase — [`SidecarHost::connect`] does.
    pub fn wait_healthy(&self) -> LabFuture<'_, Result<LabClient, LabError>> {
        Box::pin(async move {
            let started = Instant::now();
            loop {
                match self.try_connect_and_check().await {
                    Ok(client) => return Ok(client),
                    Err(error) => {
                        if started.elapsed() >= self.config.init_budget {
                            return Err(LabError::HealthTimeout {
                                endpoint: self.config.endpoint.label(),
                                message: error.to_string(),
                            });
                        }
                        self.sleeper.sleep(self.config.poll_interval).await;
                        tokio::task::yield_now().await;
                    }
                }
            }
        })
    }

    /// Spawn (if configured), wait for SERVING, mark Ready, return the
    /// client. The one-call entry for callers that do not supervise.
    pub fn connect(&self) -> LabFuture<'_, Result<LabClient, LabError>> {
        Box::pin(async move {
            if self.phase() == Phase::ShutDown {
                return Err(LabError::Shutdown);
            }
            self.ensure_spawned()?;
            let client = self.wait_healthy().await?;
            self.lock().phase = Phase::Ready;
            Ok(client)
        })
    }

    /// Explicit shutdown: stdin EOF (drain-and-exit request), bounded wait
    /// for a clean exit, kill on breach. Idempotent; owned children only —
    /// an external sidecar's lifetime is not ours.
    pub fn shutdown(&self) -> LabFuture<'_, ()> {
        Box::pin(async move {
            self.lock().phase = Phase::ShutDown;
            if let Some(child) = self.lock().child.as_mut() {
                // Failure to send EOF is not fatal: the bounded drain still
                // runs and the kill backstops it.
                let _ = child.request_shutdown();
            }
            let started = Instant::now();
            loop {
                let exited = {
                    let mut inner = self.lock();
                    match inner.child.as_mut() {
                        Some(child) => child.try_wait().ok().flatten().is_some(),
                        None => true,
                    }
                };
                if exited {
                    break;
                }
                if started.elapsed() >= self.config.drain_budget {
                    if let Some(child) = self.lock().child.as_mut() {
                        let _ = child.kill();
                    }
                    break;
                }
                self.sleeper.sleep(self.config.poll_interval).await;
                tokio::task::yield_now().await;
            }
            self.lock().child = None;
        })
    }

    /// Kill the owned child now. Supervision detects the death and restarts
    /// with backoff; this is also the hard backstop quota enforcement will
    /// use in D3.
    pub fn kill_child(&self) -> Result<(), LabError> {
        let mut inner = self.lock();
        match inner.child.as_mut() {
            Some(child) => child.kill(),
            None => Ok(()),
        }
    }

    /// Start the supervision loop (once per host): detect owned-child
    /// death, suspend with a structured error, restart with backoff through
    /// the injected sleeper. Never panics — every failure mode is a phase
    /// transition.
    pub fn supervise(self: &Arc<Self>) {
        if self.supervise_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let this = Arc::clone(self);
        // Boxed to `dyn Future + Send` before spawning: the composed task
        // future contains nested async-fn futures borrowing `SidecarHost`,
        // and `tokio::spawn`'s auto-trait check on the opaque generator hits
        // the rustc#106727 "Send is not general enough" bug. Forcing the
        // Send proof here — a sync fn with concrete lifetimes — resolves it.
        let task: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
            Box::pin(async move {
                loop {
                    if this.phase() == Phase::ShutDown {
                        return;
                    }
                    let dead = {
                        let mut inner = this.lock();
                        match inner.child.as_mut() {
                            Some(child) => child.try_wait().ok().flatten(),
                            // Externally managed sidecars are not supervised.
                            None => None,
                        }
                    };
                    if let Some(exit_code) = dead {
                        // Owned Arc, not a reference: async fns with `&Arc<Self>`
                        // receivers hit the rustc#106727-class "Send is not
                        // general enough" auto-trait bug inside tokio::spawn.
                        Arc::clone(&this).suspend_and_restart(exit_code).await;
                    }
                    this.sleeper.sleep(this.config.poll_interval).await;
                    tokio::task::yield_now().await;
                }
            });
        tokio::spawn(task);
    }

    async fn suspend_and_restart(self: Arc<Self>, exit_code: i32) {
        let mut message = format!("sidecar exited (code {exit_code})");
        self.lock().phase = Phase::Suspended {
            message: message.clone(),
        };
        loop {
            if self.phase() == Phase::ShutDown {
                return;
            }
            let attempt = {
                let mut inner = self.lock();
                inner.restart_attempt += 1;
                inner.restart_attempt
            };
            self.sleeper.sleep(self.config.restart.delay(attempt)).await;
            tokio::task::yield_now().await;
            if self.phase() == Phase::ShutDown {
                return;
            }
            match self.connect().await {
                Ok(_) => {
                    self.lock().restart_attempt = 0;
                    return;
                }
                Err(error) => {
                    message = format!("restart attempt {attempt} failed: {error}");
                    self.lock().phase = Phase::Suspended {
                        message: message.clone(),
                    };
                }
            }
        }
    }

    fn open_channel(&self) -> LabFuture<'_, Result<Channel, LabError>> {
        // Owned endpoint clone: the mock's connect future is then 'static,
        // so no borrow of `SidecarHost` reaches the transport layer. The
        // mock returns an already-erased future — no opaque nesting here.
        crate::mock::open_channel(self.config.endpoint.clone())
    }

    fn try_connect_and_check(&self) -> LabFuture<'_, Result<LabClient, LabError>> {
        Box::pin(async move {
            let client = self.client().await?;
            match client.check_health(self.config.service_name).await? {
                ServingStatus::Serving => Ok(client),
                // The endpoint serves gRPC but has no contract for the
                // service we probe: an endpoint/contract mismatch, not a
                // slow init — distinct kind, never retried as NOT_SERVING.
                ServingStatus::ServiceUnknown => Err(LabError::ServiceUnknown {
                    endpoint: self.config.endpoint.label(),
                }),
                status => Err(LabError::NotServing {
                    endpoint: self.config.endpoint.label(),
                    status: status.as_str_name().to_string(),
                }),
            }
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HostInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

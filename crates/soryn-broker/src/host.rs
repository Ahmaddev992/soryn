//! The broker supervisor — the app-side host for the persistent sidecar
//! (the locked decision: the broker is long-lived because it holds the
//! filter-port connection and watch-rule state).
//!
//! Lifecycle mirrors `SidecarHost`/`HelperHost` (soryn-lab / soryn-plugins):
//! spawn through the [`crate::sandboxed_spawner::SandboxedSpawner`] (the
//! `WindowsSandbox` hardening in production), gate readiness on the
//! broker transport's SERVING-after-Connect health, shut down with a
//! bounded drain, and restart dead children with [`soryn_lab::RestartPolicy`]
//! backoff behind the injected [`soryn_lab::Sleeper`] — the fake clock
//! makes the restart schedule deterministic in tests.
//!
//! Driver absence is not a host failure: when the broker cannot open the
//! filter port it exits typed (`driver.absent`), the host observes the
//! exit, and the app's assembly selects the fallback source — the
//! degradation the capability layer surfaces, never a broken feature.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use soryn_ipc::broker::BROKER_SERVICE_NAME;
use soryn_ipc::labpb::health::health_check_response::ServingStatus;
use soryn_lab::process::ProcessSpawner;
use soryn_lab::process::SidecarProcess;
use soryn_lab::process::SpawnSpec;
use soryn_lab::RestartPolicy;
use soryn_lab::Sleeper;
use soryn_lab::TokioSleeper;

/// Host phases (the lab's state machine, narrowed to the broker's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// Spawned (or spawning); the broker has not completed its Connect
    /// handshake against the app yet.
    Connecting,
    /// The broker revalidated its watches against the app (SERVING).
    Ready,
    /// The child died; restarting with backoff. The message carries the
    /// structured reason.
    Suspended { message: String },
    /// Explicitly shut down; no further supervision.
    ShutDown,
}

#[derive(Debug, Clone)]
pub struct BrokerHostConfig {
    /// What to spawn: the broker binary plus its argv (the app-endpoint
    /// label is the first argument — connect-back-by-name).
    pub spawn: SpawnSpec,
    /// Time to first SERVING answer from the broker transport.
    pub init_budget: Duration,
    /// Health poll interval between readiness checks.
    pub poll_interval: Duration,
    /// Bounded drain on shutdown: wait this long for a clean exit, then
    /// kill.
    pub drain_budget: Duration,
    pub restart: RestartPolicy,
}

impl BrokerHostConfig {
    pub fn new(spawn: SpawnSpec) -> Self {
        Self {
            spawn,
            init_budget: Duration::from_secs(10),
            poll_interval: Duration::from_millis(100),
            drain_budget: Duration::from_secs(5),
            restart: RestartPolicy::default(),
        }
    }
}

struct HostInner {
    phase: Phase,
    child: Option<Box<dyn SidecarProcess>>,
    restart_attempt: u32,
}

/// The broker supervisor. `readiness` is the app-side broker transport
/// state — SERVING only after the broker's Connect (watch revalidation)
/// completed, so "Ready" here means watch rules were revalidated, not
/// merely that a process exists.
pub struct BrokerHost {
    config: BrokerHostConfig,
    spawner: Arc<dyn ProcessSpawner>,
    sleeper: Box<dyn Sleeper>,
    readiness: Arc<soryn_ipc::broker::BrokerState>,
    inner: Mutex<HostInner>,
    supervise_started: AtomicBool,
}

impl BrokerHost {
    pub fn new(
        config: BrokerHostConfig,
        spawner: Arc<dyn ProcessSpawner>,
        readiness: Arc<soryn_ipc::broker::BrokerState>,
    ) -> Self {
        Self {
            config,
            spawner,
            sleeper: Box::new(TokioSleeper),
            readiness,
            inner: Mutex::new(HostInner {
                phase: Phase::Connecting,
                child: None,
                restart_attempt: 0,
            }),
            supervise_started: AtomicBool::new(false),
        }
    }

    /// Swap in a fake clock (test seam) — construct before supervising.
    pub fn with_sleeper(mut self, sleeper: Box<dyn Sleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    pub fn phase(&self) -> Phase {
        self.lock().phase.clone()
    }

    /// Owned child's pid, while believed alive.
    pub fn child_pid(&self) -> Option<u32> {
        self.lock().child.as_ref().and_then(|child| child.id())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HostInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Spawn the broker if the previous child is gone. Holds the lock
    /// across spawn: synchronous and fast, and it serializes two callers
    /// both replacing a dead child.
    pub fn ensure_spawned(&self) -> Result<(), soryn_lab::LabError> {
        let mut inner = self.lock();
        let needs_spawn = match inner.child.as_mut() {
            None => true,
            Some(child) => child.try_wait()?.is_some(),
        };
        if needs_spawn {
            let child = self.spawner.spawn(&self.config.spawn)?;
            inner.child = Some(child);
        }
        Ok(())
    }

    /// Wait until the broker transport reports SERVING (the broker's
    /// Connect handshake — watch revalidation — completed) or the init
    /// budget expires. Does not change the phase; [`Self::connect`] does.
    pub fn wait_ready(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            loop {
                if self.readiness.health_status(BROKER_SERVICE_NAME) == ServingStatus::Serving {
                    return Ok(());
                }
                if started.elapsed() >= self.config.init_budget {
                    return Err(format!(
                        "broker did not reach SERVING within {}s (watch revalidation \
                         never completed)",
                        self.config.init_budget.as_secs()
                    ));
                }
                self.sleeper.sleep(self.config.poll_interval).await;
                tokio::task::yield_now().await;
            }
        })
    }

    /// Spawn (if needed), wait for SERVING, mark Ready. The one-call
    /// entry for assembly.
    pub fn connect(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            if self.phase() == Phase::ShutDown {
                return Err("broker host is shut down".to_string());
            }
            self.ensure_spawned()
                .map_err(|error| format!("broker spawn failed: {error}"))?;
            self.wait_ready().await?;
            self.lock().phase = Phase::Ready;
            Ok(())
        })
    }

    /// Explicit shutdown: request drain (no stdin under the sandbox —
    /// the request is a no-op and the bounded drain elapses), wait
    /// within the drain budget, kill on breach. Idempotent.
    pub fn shutdown(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.lock().phase = Phase::ShutDown;
            let started = Instant::now();
            loop {
                let exited = {
                    let mut inner = self.lock();
                    match inner.child.as_mut() {
                        Some(child) => {
                            let _ = child.request_shutdown();
                            child.try_wait().ok().flatten().is_some()
                        }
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

    /// Kill the owned child now; supervision restarts it with backoff.
    pub fn kill_child(&self) -> Result<(), soryn_lab::LabError> {
        let mut inner = self.lock();
        match inner.child.as_mut() {
            Some(child) => child.kill(),
            None => Ok(()),
        }
    }

    /// Start the supervision loop (once per host): detect child death,
    /// suspend with the structured reason, restart with backoff through
    /// the injected sleeper. Driver-absent exits suspend too — the host
    /// keeps retrying (a driver may load later) while the app serves
    /// from the fallback source; the suspension message carries the
    /// typed reason either way.
    pub fn supervise(self: &Arc<Self>) {
        if self.supervise_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let this = Arc::clone(self);
        // Boxed to `dyn Future + Send` before spawning (the rustc#106727
        // "Send is not general enough" workaround, as in SidecarHost).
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
                            None => None,
                        }
                    };
                    if let Some(exit_code) = dead {
                        Arc::clone(&this).suspend_and_restart(exit_code).await;
                    }
                    this.sleeper.sleep(this.config.poll_interval).await;
                    tokio::task::yield_now().await;
                }
            });
        tokio::spawn(task);
    }

    /// The exit-code vocabulary the broker binary documents (see
    /// `src/bin/soryn-broker.rs`): the supervisor surfaces the class, so
    /// the app's assembly can name the degradation (`driver.absent` →
    /// select the fallback source) instead of echoing a bare code.
    fn exit_class(exit_code: i32) -> &'static str {
        match exit_code {
            2 => "driver.absent (selecting the fallback source)",
            3 => "protocol.mismatch (a re-baselined driver protocol)",
            4 => "connect.timeout (the app endpoint never became reachable)",
            _ => "broker exited",
        }
    }

    async fn suspend_and_restart(self: Arc<Self>, exit_code: i32) {
        let mut message = format!("{} (code {exit_code})", Self::exit_class(exit_code));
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
                Ok(()) => {
                    self.lock().restart_attempt = 0;
                    return;
                }
                Err(error) => {
                    message = format!("restart attempt {attempt} failed: {error}");
                    self.lock().phase = Phase::Suspended { message };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soryn_lab::FakeSleeper;
    use soryn_plugins::HelperSpec;
    use soryn_plugins::SandboxError;
    use soryn_plugins::SandboxLimits;
    use soryn_plugins::SandboxProcess;
    use soryn_plugins::SpawnSandbox;
    use std::sync::atomic::AtomicU32;

    /// A fake sandbox whose children are killable counters — the
    /// FakeSandbox principle: the host's real supervision logic over a
    /// fake process boundary.
    #[derive(Default)]
    struct CountingSandbox {
        alive: Mutex<Vec<Arc<CountingProc>>>,
        spawns: AtomicU32,
    }

    struct CountingProc {
        exit: Mutex<Option<i32>>,
    }

    impl SpawnSandbox for CountingSandbox {
        fn spawn(
            &self,
            _spec: &HelperSpec,
            _limits: &SandboxLimits,
        ) -> Result<Box<dyn SandboxProcess>, SandboxError> {
            self.spawns.fetch_add(1, Ordering::SeqCst);
            let proc = Arc::new(CountingProc {
                exit: Mutex::new(None),
            });
            self.alive
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(Arc::clone(&proc));
            Ok(Box::new(CountingHandle { proc }))
        }
    }

    struct CountingHandle {
        proc: Arc<CountingProc>,
    }

    impl SandboxProcess for CountingHandle {
        fn id(&self) -> Option<u32> {
            Some(7)
        }
        fn try_wait(&mut self) -> Result<Option<i32>, SandboxError> {
            Ok(*self
                .proc
                .exit
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()))
        }
        fn kill(&mut self) -> Result<(), SandboxError> {
            *self
                .proc
                .exit
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(-137);
            Ok(())
        }
    }

    impl CountingSandbox {
        fn kill_first(&self) {
            if let Some(proc) = self
                .alive
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .first()
            {
                *proc
                    .exit
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(-137);
            }
        }
    }

    fn fake_process_spawner(sandbox: Arc<CountingSandbox>) -> Arc<dyn ProcessSpawner> {
        // Reuse the production adapter: SpawnSandbox behind
        // ProcessSpawner — the adapter is itself under test here.
        Arc::new(crate::sandboxed_spawner::SandboxedSpawner::new(
            sandbox,
            SandboxLimits {
                memory_bytes: None,
                active_processes: Some(1),
                wall_clock_ms: None,
            },
        ))
    }

    fn host_config() -> BrokerHostConfig {
        BrokerHostConfig {
            spawn: SpawnSpec::new("soryn-broker", &["tcp:127.0.0.1:1"]),
            init_budget: Duration::from_millis(150),
            poll_interval: Duration::from_millis(10),
            drain_budget: Duration::from_millis(50),
            restart: RestartPolicy {
                initial: Duration::from_millis(25),
                multiplier: 2.0,
                max: Duration::from_millis(100),
            },
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connect_times_out_typed_when_the_broker_never_revalidates() {
        let sandbox = Arc::new(CountingSandbox::default());
        let host = BrokerHost::new(
            host_config(),
            fake_process_spawner(sandbox.clone()),
            Arc::new(soryn_ipc::broker::BrokerState::new()),
        );
        // The fake child never connects to an app: the init budget
        // expires and the failure is a structured message, not a panic.
        let error = host.connect().await.expect_err("no serving broker exists");
        assert!(error.contains("SERVING"), "got: {error}");
        assert_eq!(host.phase(), Phase::Connecting);
        assert_eq!(sandbox.spawns.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connect_serves_once_the_transport_reports_serving() {
        let sandbox = Arc::new(CountingSandbox::default());
        let readiness = Arc::new(soryn_ipc::broker::BrokerState::new());
        let host = BrokerHost::new(
            host_config(),
            fake_process_spawner(sandbox),
            Arc::clone(&readiness),
        );
        // Simulate a broker having completed its Connect handshake.
        readiness.revalidate(
            "soryn-broker-test",
            &[],
            &soryn_ipc::broker::InMemoryWatchRules::new(),
        );
        host.connect()
            .await
            .expect("serving transport makes the host Ready");
        assert_eq!(host.phase(), Phase::Ready);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn killed_broker_is_suspended_then_restarted_with_backoff() {
        let sandbox = Arc::new(CountingSandbox::default());
        let sleeper = FakeSleeper::new();
        let readiness = Arc::new(soryn_ipc::broker::BrokerState::new());
        let host = Arc::new(
            BrokerHost::new(
                host_config(),
                fake_process_spawner(sandbox.clone()),
                Arc::clone(&readiness),
            )
            .with_sleeper(Box::new(sleeper.clone())),
        );
        host.supervise();
        host.ensure_spawned().expect("first spawn");

        sandbox.kill_first();
        // The supervision loop notices the death and schedules restarts;
        // each restart fails (no serving broker), so the backoff grows.
        // The host also polls at poll_interval (10 ms) between checks —
        // filter those out and assert the backoff sequence itself.
        let is_backoff = |delay: &Duration| *delay >= Duration::from_millis(25);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let count = sleeper.delays().iter().filter(|d| is_backoff(d)).count();
            if count >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let backoff: Vec<Duration> = sleeper.delays().into_iter().filter(is_backoff).collect();
        assert!(
            backoff.len() >= 3,
            "expected the backoff schedule to advance, got {backoff:?}"
        );
        assert_eq!(
            backoff[0],
            Duration::from_millis(25),
            "first restart waits the policy's initial delay"
        );
        assert_eq!(backoff[1], Duration::from_millis(50), "then doubles");
        assert_eq!(backoff[2], Duration::from_millis(100), "then caps at max");
        assert!(
            matches!(host.phase(), Phase::Suspended { .. }),
            "suspended with a structured message between restarts"
        );
        assert_eq!(
            sandbox.spawns.load(Ordering::SeqCst),
            2,
            "one restart spawn"
        );

        // The recovery completes: a broker reconnects and revalidates its
        // watches — the host returns to Ready with the attempt counter
        // reset (the kill test's full arc: killed mid-stream → structured
        // suspension → restart → revalidated → Ready).
        readiness.revalidate(
            "soryn-broker-test",
            &[],
            &soryn_ipc::broker::InMemoryWatchRules::new(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && host.phase() != Phase::Ready {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            host.phase(),
            Phase::Ready,
            "restart succeeded and revalidated"
        );
        // Spawn #1 was the killed child; the restart path spawned #2 (a
        // live child is not re-spawned — ensure_spawned is idempotent).
        assert_eq!(sandbox.spawns.load(Ordering::SeqCst), 2, "restart spawned");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_stops_supervision_and_reaches_shut_down() {
        let sandbox = Arc::new(CountingSandbox::default());
        let host = Arc::new(BrokerHost::new(
            host_config(),
            fake_process_spawner(sandbox.clone()),
            Arc::new(soryn_ipc::broker::BrokerState::new()),
        ));
        host.supervise();
        host.ensure_spawned().expect("spawn");
        host.shutdown().await;
        assert_eq!(host.phase(), Phase::ShutDown);
        // Idempotent.
        host.shutdown().await;
        assert_eq!(host.phase(), Phase::ShutDown);
    }
}

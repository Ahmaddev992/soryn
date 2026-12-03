//! The `SandboxedSpawner` adapter: [`soryn_plugins::SpawnSandbox`] behind
//! [`soryn_lab::ProcessSpawner`], so the broker's `SidecarHost`
//! supervision spawns the broker through the plugin sandbox — the
//! restricted-token → job-object → protected-DACL → suspended-spawn →
//! assign → resume hardening on Windows (`WindowsSandbox` verbatim,
//! `bInheritHandles=FALSE`, pipe name as argv), and the plain
//! [`soryn_plugins::ProcessSandbox`] in tests/unix — through the same
//! `SpawnSpec` seam the lab supervises.
//!
//! The spawn contract is the plugin helper's: program + argv. The broker
//! binary receives its app-endpoint label as the first argument and
//! connects back by name (the app serves; bind-before-spawn closes the
//! PR #19 race).

use soryn_lab::LabError;
use soryn_lab::ProcessSpawner;
use soryn_lab::SidecarProcess;
use soryn_lab::SpawnSpec;
use soryn_plugins::HelperSpec;
use soryn_plugins::SandboxLimits;
use soryn_plugins::SandboxProcess;
use soryn_plugins::SpawnSandbox;

/// Adapt a sandbox into a lab [`ProcessSpawner`]. `limits` ride the
/// broker's spawn envelope (memory cap, process cap) and are enforced by
/// the sandbox implementation, not the adapter.
pub struct SandboxedSpawner {
    sandbox: std::sync::Arc<dyn SpawnSandbox>,
    limits: SandboxLimits,
}

impl SandboxedSpawner {
    pub fn new(sandbox: std::sync::Arc<dyn SpawnSandbox>, limits: SandboxLimits) -> Self {
        Self { sandbox, limits }
    }
}

impl ProcessSpawner for SandboxedSpawner {
    fn spawn(&self, spec: &SpawnSpec) -> Result<Box<dyn SidecarProcess>, LabError> {
        let helper = HelperSpec::new(spec.program.clone(), &spec.args);
        let process =
            self.sandbox
                .spawn(&helper, &self.limits)
                .map_err(|error| LabError::Spawn {
                    command: spec.program.clone(),
                    message: error.to_string(),
                })?;
        Ok(Box::new(SandboxedProcess { process }))
    }
}

/// [`SandboxProcess`] behind [`SidecarProcess`]. The sandbox seam has no
/// stdin-drain shutdown request — a sandboxed broker is killed hard (the
/// job object's `KILL_ON_JOB_CLOSE` is the backstop); the lab's drain
/// budget still bounds the wait for exit.
struct SandboxedProcess {
    process: Box<dyn SandboxProcess>,
}

impl SidecarProcess for SandboxedProcess {
    fn id(&self) -> Option<u32> {
        self.process.id()
    }

    fn try_wait(&mut self) -> Result<Option<i32>, LabError> {
        self.process
            .try_wait()
            .map_err(|error| LabError::ChildDied {
                message: format!("broker liveness probe failed: {error}"),
            })
    }

    fn request_shutdown(&mut self) -> Result<(), LabError> {
        // No stdin to close under the sandbox contract; the supervised
        // shutdown path treats EOF-request failure as non-fatal and
        // bounds the drain, so the honest mapping is "no-op, let the
        // drain elapse, then kill". No error is invented.
        Ok(())
    }

    fn kill(&mut self) -> Result<(), LabError> {
        self.process.kill().map_err(|error| LabError::ChildDied {
            message: format!("broker kill failed: {error}"),
        })
    }
}

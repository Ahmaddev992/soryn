//! The sandbox spawn seam (stage-2 D3): how untrusted plugin helpers are
//! launched.
//!
//! The trait exists so that everything above it — the helper host, the
//! tests — never touches platform process-hardening directly. Rhai's own
//! limits are not a security boundary (spec, "The sandbox rule"): the
//! helper process is. Two implementations:
//!
//! - [`WindowsSandbox`] (`cfg(windows)`): restricted token
//!   (`CreateRestrictedToken` with `DISABLE_MAX_PRIVILEGE`), a Job Object
//!   with `KILL_ON_JOB_CLOSE` and memory/active-process limits assigned
//!   *before* the first resume, a DACL that lets only the user (and
//!   SYSTEM) touch the child, and `bInheritHandles=FALSE` — the helper
//!   connects back to the host by name (UDS path / named pipe), so no
//!   handle is ever inherited. Order is broker → runner → child:
//!   token, then job, then DACL, then spawn suspended, assign to the
//!   job, and only then resume.
//! - [`ProcessSandbox`] (default): a plain spawn. This is the path the
//!   unix test environment uses — the OS hardening there is the OS's
//!   own (the product targets Windows; this path exists so the protocol
//!   and supervision logic are runnable and testable everywhere, and
//!   degrades with a structured error, never a panic).
//!
//! Tests use [`FakeSandbox`], which runs the *real* helper session
//! logic in-process over the real transport — the kill test exercises
//! the actual protocol, not a mock of it.
//!
//! # CI coverage (what ubuntu can and cannot exercise)
//!
//! The ubuntu job exercises everything platform-independent: the
//! `SpawnSandbox` contract through [`FakeSandbox`] (real session logic,
//! real transport), the unix [`ProcessSandbox`] spawn/kill path (a real
//! process really is killed and really is observed dead), quota
//! suspension, restart backoff, and every structured error. It cannot
//! exercise the Windows hardening itself — `CreateRestrictedToken` with
//! `DISABLE_MAX_PRIVILEGE`, the Job Object memory/active-process caps
//! (kernel-side enforcement), and the protected DACL are Windows
//! semantics with no ubuntu equivalent. Those are compile-tested on the
//! `windows msvc` CI leg (`cargo check -p soryn-plugins` against the
//! msvc host target); their runtime behavior is verified on real
//! Windows hardware, not in CI.

use std::sync::Mutex;

/// Hard limits handed to the platform sandbox. `None` means "platform
/// default / no cap" — the quotas that matter for runaway code are the
/// host-side counters and the kill backstop; these are the OS-level
/// second line of defense.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SandboxLimits {
    /// Commit charge cap for the whole job, in bytes.
    pub memory_bytes: Option<u64>,
    /// Maximum processes the job may contain (helper plus any children
    /// it tries to spawn).
    pub active_processes: Option<u32>,
    /// Wall-clock budget is enforced by the host; carried here so the
    /// spawner can log the intended envelope. Not an OS control.
    pub wall_clock_ms: Option<u64>,
}

/// What to launch. The helper binary receives its endpoint as the first
/// argument and connects back to the host by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperSpec {
    pub program: String,
    pub args: Vec<String>,
}

impl HelperSpec {
    pub fn new(program: impl Into<String>, args: &[String]) -> Self {
        Self {
            program: program.into(),
            args: args.to_vec(),
        }
    }
}

/// Why a sandbox operation failed. Stable `kind()` tags per house
/// discipline — structured errors, never panics.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SandboxError {
    #[error("failed to spawn helper process '{program}': {message}")]
    Spawn { program: String, message: String },
    #[error("sandbox limits rejected: {message}")]
    Limits { message: String },
    #[error("platform hardening failed: {message}")]
    Platform { message: String },
    #[error("liveness probe failed: {message}")]
    Probe { message: String },
}

impl SandboxError {
    /// Stable machine-readable kind for the plan strip and tests.
    pub fn kind(&self) -> &'static str {
        match self {
            SandboxError::Spawn { .. } => "spawn",
            SandboxError::Limits { .. } => "limits",
            SandboxError::Platform { .. } => "platform",
            SandboxError::Probe { .. } => "probe",
        }
    }
}

/// A sandboxed helper process. Synchronous liveness and kill: callable
/// from sync supervision code under a held lock (the sidecar convention
/// from D1).
pub trait SandboxProcess: Send {
    /// OS process id, while (believed) alive.
    fn id(&self) -> Option<u32>;

    /// `Some(exit_code)` once the process has exited. A killed process
    /// reports the platform's convention (negative signal on Unix, the
    /// exit code on Windows).
    fn try_wait(&mut self) -> Result<Option<i32>, SandboxError>;

    /// Hard kill. The backstop for quota breaches and lost helpers —
    /// kill, don't negotiate.
    fn kill(&mut self) -> Result<(), SandboxError>;
}

/// Creates sandboxed helper processes.
pub trait SpawnSandbox: Send + Sync + 'static {
    fn spawn(
        &self,
        spec: &HelperSpec,
        limits: &SandboxLimits,
    ) -> Result<Box<dyn SandboxProcess>, SandboxError>;
}

/// Plain spawn: the test/default path. On Windows production builds the
/// orchestrator injects [`WindowsSandbox`] instead — the choice is made
/// at construction, so every caller above this trait is identical.
#[derive(Debug, Default)]
pub struct ProcessSandbox;

impl SpawnSandbox for ProcessSandbox {
    fn spawn(
        &self,
        spec: &HelperSpec,
        _limits: &SandboxLimits,
    ) -> Result<Box<dyn SandboxProcess>, SandboxError> {
        let child = std::process::Command::new(&spec.program)
            .args(&spec.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| SandboxError::Spawn {
                program: spec.program.clone(),
                message: e.to_string(),
            })?;
        Ok(Box::new(PlainProcess {
            child: Mutex::new(child),
        }))
    }
}

struct PlainProcess {
    // Sync trait methods over a std Child; a std mutex, not tokio's.
    child: Mutex<std::process::Child>,
}

/// The observed exit code. A signal-killed process has no `code()` on
/// unix — report the negative `128 + signal` convention so a killed
/// helper is always distinguishable from a still-running one.
#[cfg(unix)]
fn observed_exit_code(status: std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|signal| -(128 + signal)))
}

#[cfg(not(unix))]
fn observed_exit_code(status: std::process::ExitStatus) -> Option<i32> {
    status.code()
}

impl SandboxProcess for PlainProcess {
    fn id(&self) -> Option<u32> {
        Some(
            self.child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .id(),
        )
    }

    fn try_wait(&mut self) -> Result<Option<i32>, SandboxError> {
        self.child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .try_wait()
            .map(|status| status.and_then(observed_exit_code))
            .map_err(|e| SandboxError::Probe {
                message: e.to_string(),
            })
    }

    fn kill(&mut self) -> Result<(), SandboxError> {
        self.child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .kill()
            .map_err(|e| SandboxError::Probe {
                message: format!("kill failed: {e}"),
            })
    }
}

#[cfg(windows)]
pub mod windows;

#[cfg(test)]
mod tests {
    use super::*;

    /// The plain spawn is real where the tests run: spawn, id, kill, and
    /// the exit is observable. (On unix this proves the kill path the
    /// job-object test documents as not-runnable in CI; see the README.)
    #[test]
    #[cfg(unix)]
    fn plain_process_kill_is_observable() {
        let sandbox = ProcessSandbox;
        let spec = HelperSpec::new("sleep", &[String::from("30")]);
        let mut process = sandbox
            .spawn(&spec, &SandboxLimits::default())
            .expect("spawn");
        assert!(process.id().is_some());
        assert_eq!(process.try_wait().expect("probe"), None, "still running");
        process.kill().expect("kill");
        // Give the kernel a beat to reap the SIGKILL.
        for _ in 0..50 {
            if process.try_wait().expect("probe").is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("process did not exit within 500ms of kill");
    }

    #[test]
    fn missing_program_is_a_structured_spawn_error() {
        let sandbox = ProcessSandbox;
        let spec = HelperSpec::new("definitely-not-a-real-binary-4b91f2", &[]);
        let err = sandbox
            .spawn(&spec, &SandboxLimits::default())
            .err()
            .expect("missing binary must fail the spawn");
        assert_eq!(err.kind(), "spawn");
    }

    #[test]
    fn sandbox_error_kinds_are_distinct() {
        let errors = [
            SandboxError::Spawn {
                program: "p".into(),
                message: "m".into(),
            },
            SandboxError::Limits {
                message: "m".into(),
            },
            SandboxError::Platform {
                message: "m".into(),
            },
            SandboxError::Probe {
                message: "m".into(),
            },
        ];
        let kinds: Vec<_> = errors.iter().map(|e| e.kind()).collect();
        assert_eq!(
            kinds.len(),
            kinds.iter().collect::<std::collections::HashSet<_>>().len()
        );
    }
}

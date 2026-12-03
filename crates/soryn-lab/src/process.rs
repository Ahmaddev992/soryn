//! Sidecar process traits. The spawn seam is a trait so tests can fake it
//! and the helper-process work (D3) can slot a restricted-token spawner in
//! without touching this crate's callers (spec: "SpawnSandbox trait so
//! tests fake it" — the same shape a stage early).

use std::process::Stdio;
use std::sync::Mutex;
use tokio::process::Child;
use tokio::process::Command;

use crate::error::LabError;

/// How to launch a sidecar process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
}

impl SpawnSpec {
    pub fn new(program: impl Into<String>, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|a| (*a).to_string()).collect(),
        }
    }
}

/// A spawned sidecar process. All methods are synchronous: liveness probes
/// (`try_wait`) and termination never await, so they are callable from
/// sync supervision code under a held lock.
pub trait SidecarProcess: Send {
    /// OS process id, while the process is (believed) alive.
    fn id(&self) -> Option<u32>;

    /// `Some(exit_code)` once the sidecar has exited. On Unix, a
    /// signal-killed sidecar reports the negative signal convention (`-1`
    /// when no code exists).
    fn try_wait(&mut self) -> Result<Option<i32>, LabError>;

    /// Explicit shutdown request: close the sidecar's stdin. EOF is the
    /// drain-and-exit signal — a well-behaved sidecar finishes in-flight
    /// work and exits; the host bounds the wait and kills on breach.
    fn request_shutdown(&mut self) -> Result<(), LabError>;

    fn kill(&mut self) -> Result<(), LabError>;
}

/// Creates sidecar processes.
pub trait ProcessSpawner: Send + Sync + 'static {
    fn spawn(&self, spec: &SpawnSpec) -> Result<Box<dyn SidecarProcess>, LabError>;
}

/// Default spawner: tokio processes with stdin piped (the EOF shutdown
/// signal) and stdio output discarded — the sidecar's logs are its own.
#[derive(Debug, Default)]
pub struct TokioSpawner;

impl ProcessSpawner for TokioSpawner {
    fn spawn(&self, spec: &SpawnSpec) -> Result<Box<dyn SidecarProcess>, LabError> {
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = command.spawn().map_err(|e| LabError::Spawn {
            command: spec.program.clone(),
            message: e.to_string(),
        })?;
        Ok(Box::new(TokioProcess {
            child: Mutex::new(child),
        }))
    }
}

struct TokioProcess {
    // Sync trait methods over an async-native Child: `try_wait` and `kill`
    // are tokio's non-async entry points, so a std mutex (not an async one)
    // is correct here.
    child: Mutex<Child>,
}

impl SidecarProcess for TokioProcess {
    fn id(&self) -> Option<u32> {
        self.child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .id()
    }

    fn try_wait(&mut self) -> Result<Option<i32>, LabError> {
        let status = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .try_wait()
            .map_err(|e| LabError::ChildDied {
                message: format!("liveness probe failed: {e}"),
            })?;
        Ok(status.map(|s| s.code().unwrap_or(-1)))
    }

    fn request_shutdown(&mut self) -> Result<(), LabError> {
        // Dropping the stdin handle closes the pipe; the child sees EOF.
        let _ = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stdin
            .take();
        Ok(())
    }

    fn kill(&mut self) -> Result<(), LabError> {
        self.child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .start_kill()
            .map_err(|e| LabError::ChildDied {
                message: format!("kill failed: {e}"),
            })
    }
}

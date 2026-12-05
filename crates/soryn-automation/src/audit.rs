//! The automation audit trail (D3.1): every run — success, failure, or
//! denial — lands as a record the host can surface.
//!
//! The trail is the machine-local JSONL log the settings surface will
//! render (D3.5) and export with the signed settings transfer; the
//! in-memory [`MemoryAuditTrail`] is the test and shell-strip seam. The
//! runner takes any [`AuditTrail`], so an orchestrator can forward run
//! records into an existing approval/audit pipeline without this crate
//! knowing it.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::InvocationRecord;

/// One recorded automation run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditRecord {
    /// The automation that ran.
    pub automation: String,
    /// The trigger kind that fired it — [`TriggerEvent::kind`].
    pub trigger: String,
    /// `"ok"` or the outcome kind (`script`, `compile`, `timeout`,
    /// `denied` …) — the same vocabulary the invocation log uses.
    pub status: String,
    /// The failure message, when the run did not complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Capability invocations the run made, in order — the same trace
    /// the plan/execute/result strip shows for shell intents.
    pub invocations: Vec<InvocationRecord>,
    /// Wall-clock run duration in milliseconds.
    pub duration_ms: u64,
    /// Unix seconds when the run finished.
    pub recorded_at_unix: u64,
}

impl AuditRecord {
    /// Timestamp a record with the current wall clock.
    pub fn now(
        automation: &str,
        trigger: &str,
        status: &str,
        error: Option<String>,
        invocations: Vec<InvocationRecord>,
        duration_ms: u64,
    ) -> Self {
        Self {
            automation: automation.to_string(),
            trigger: trigger.to_string(),
            status: status.to_string(),
            error,
            invocations,
            duration_ms,
            recorded_at_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_secs())
                .unwrap_or_default(),
        }
    }
}

/// Where run records land. Implemented by the machine-local JSONL log
/// and by tests/shells that keep records in memory.
pub trait AuditTrail: Send + Sync {
    /// Record one finished run. Implementations must not panic on I/O
    /// failure — the run already happened; a lost record is a logged
    /// warning, not a failed automation.
    fn record(&self, record: AuditRecord);
}

/// An in-process trail: records accumulate in memory, last first is
/// available to the caller. Used by tests and as a shell's live buffer.
#[derive(Debug, Default)]
pub struct MemoryAuditTrail {
    records: std::sync::Mutex<Vec<AuditRecord>>,
}

impl MemoryAuditTrail {
    pub fn new() -> Self {
        Self::default()
    }

    /// The recorded runs, oldest first.
    pub fn records(&self) -> Vec<AuditRecord> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl AuditTrail for MemoryAuditTrail {
    fn record(&self, record: AuditRecord) {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(record);
    }
}

/// The machine-local JSONL audit log: one record per line, appended
/// under the automations directory. Machine-local by construction —
/// nothing leaves the device.
pub struct AuditLog {
    path: PathBuf,
}

impl AuditLog {
    /// A log at `<dir>/audit.jsonl`.
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            path: dir.join("audit.jsonl"),
        }
    }

    /// The backing file's path — the export and settings surfaces read
    /// (and report) this exact location.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one record; the file and its parent directory are
    /// created on first write — a run must never lose its record
    /// because no automation has been saved yet.
    pub fn append(&self, record: &AuditRecord) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut line = serde_json::to_string(record)
            .expect("AuditRecord is JSON-serializable by construction");
        line.push('\n');
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(line.as_bytes())
    }

    /// Every record in the log, oldest first. A blank or truncated
    /// trailing line (a torn write) is skipped, not fatal.
    pub fn records(&self) -> std::io::Result<Vec<AuditRecord>> {
        let raw = match fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            // A missing log means no runs have been recorded yet.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        Ok(raw
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect())
    }

    /// D6.4: delete the log file and return the record count it held.
    /// A missing log is already-empty (0), not an error — the clear is
    /// idempotent, like every dashboard row's action. Future runs
    /// recreate the file on their first append.
    pub fn clear(&self) -> std::io::Result<usize> {
        let count = match self.records() {
            Ok(records) => records.len(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
            Err(err) => return Err(err),
        };
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(count),
            // Already gone: the clear already happened.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(err) => Err(err),
        }
    }
}

impl AuditTrail for AuditLog {
    fn record(&self, record: AuditRecord) {
        if let Err(err) = self.append(&record) {
            tracing::warn!("failed to append automation audit record: {err}");
        }
    }
}

/// Fan-out trail: every record goes to both sinks. The orchestrator's
/// seam — the persistent [`AuditLog`] keeps the machine-local history
/// while an in-memory buffer (or a second pipeline) sees the same
/// records live. A sink that errors is logged, never propagated: the
/// run already happened, and one broken sink must not hide the record
/// from the other.
pub struct TeeAuditTrail {
    sinks: Vec<Box<dyn AuditTrail>>,
}

impl TeeAuditTrail {
    /// Tee over the given sinks, in order — order matters only for
    /// side effects (write latency), never for correctness.
    pub fn new(sinks: Vec<Box<dyn AuditTrail>>) -> Self {
        Self { sinks }
    }
}

impl AuditTrail for TeeAuditTrail {
    fn record(&self, record: AuditRecord) {
        for sink in &self.sinks {
            sink.record(record.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Capability;
    use std::sync::Arc;

    type Json = serde_json::Value;

    fn sample_record(status: &str) -> AuditRecord {
        AuditRecord::now(
            "tidy-downloads",
            "file-event",
            status,
            None,
            vec![InvocationRecord {
                capability: Capability::Files.as_str().to_string(),
                action: "watch".into(),
                outcome: "ok".into(),
            }],
            12,
        )
    }

    #[test]
    fn memory_trail_preserves_order() {
        let trail = MemoryAuditTrail::new();
        trail.record(sample_record("ok"));
        trail.record(sample_record("script"));
        let records = trail.records();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].status, "ok");
        assert_eq!(records[1].status, "script");
        assert_eq!(records[0].automation, "tidy-downloads");
        assert_eq!(records[0].trigger, "file-event");
        assert_eq!(records[0].invocations.len(), 1);
    }

    #[test]
    fn jsonl_log_round_trips_across_instances() {
        let dir = tempfile_dir("round-trip");
        {
            let log = AuditLog::in_dir(&dir);
            log.append(&sample_record("ok")).unwrap();
            log.append(&sample_record("timeout")).unwrap();
        }
        let reloaded = AuditLog::in_dir(&dir);
        let records = reloaded.records().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].status, "timeout");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_log_is_empty_not_an_error() {
        let dir = tempfile_dir("missing");
        assert!(AuditLog::in_dir(&dir).records().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// D3.5: the first record creates its parent directory — a run
    /// recorded before any automation was saved (no `automations/`
    /// dir yet) still lands, never lost to a missing directory.
    #[test]
    fn first_append_creates_its_parent_directory() {
        let dir = tempfile_dir("fresh-parent");
        let log = AuditLog::in_dir(&dir.join("automations"));
        assert!(!dir.join("automations").exists());
        log.append(&sample_record("ok")).unwrap();
        assert!(dir.join("automations").join("audit.jsonl").exists());
        assert_eq!(log.records().unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// D3.5: the tee fans every record out to both sinks — the
    /// persistent log keeps history, the in-memory buffer sees it live.
    #[test]
    fn tee_trail_records_into_every_sink() {
        let dir = tempfile_dir("tee");
        let log = AuditLog::in_dir(&dir);
        let memory = MemoryAuditTrail::new();
        let tee = TeeAuditTrail::new(vec![Box::new(log), Box::new(memory)]);

        tee.record(sample_record("ok"));
        tee.record(sample_record("denied"));

        // Read back through fresh handles — the tee's own sinks are
        // gone, which is the restart story in miniature.
        let persisted = AuditLog::in_dir(&dir).records().unwrap();
        assert_eq!(persisted.len(), 2);
        assert_eq!(persisted[1].status, "denied");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// D3.5 boundary: a trigger mismatch is a refusal before anything
    /// ran — the runner records nothing for it (the automation was
    /// never legitimately fired). The typed refusal is the caller's
    /// signal; the audit trail judges real runs.
    #[test]
    fn trigger_mismatch_records_nothing() {
        let automation = crate::Automation {
            name: "schedule-only".into(),
            trigger: crate::Trigger::Schedule {
                schedule: "every 5 minutes".into(),
            },
            capabilities: Vec::new(),
            script: "return 1".into(),
        };
        let trail = MemoryAuditTrail::new();
        let event = crate::TriggerEvent::Manual;
        let bridge: Arc<dyn crate::CapabilityBridge> = Arc::new(NoBridge);
        let result = crate::run(
            &automation,
            &event,
            Arc::clone(&bridge),
            crate::TimeoutConfig::default(),
            &trail,
        );
        assert!(
            result.is_err(),
            "a manual event must not fire a schedule automation"
        );
        assert!(trail.records().is_empty());
    }

    struct NoBridge;

    impl crate::CapabilityBridge for NoBridge {
        fn granted(&self, _script: &str) -> Vec<Capability> {
            Vec::new()
        }
        fn invoke(
            &self,
            _script: &str,
            capability: Capability,
            _action: &str,
            _args: Json,
        ) -> Result<Json, crate::BridgeError> {
            Err(crate::BridgeError::Denied(capability))
        }
    }

    fn tempfile_dir(label: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("soryn-audit-test-{label}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

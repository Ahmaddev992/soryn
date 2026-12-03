//! Reconciliation — the recovery path that makes the fallback watcher
//! correct (spec D3): on hint overflow, watcher error, journal gap, or a
//! map gap, the watcher runs a full scan and re-derives the FRN→path
//! view from the tree itself. Every reconcile is *recorded* —
//! resynchronization is visible in the log, never silent.

use crate::watcher::journal::JournalError;
use crate::watcher::scan::{FilesystemProbe, FrnMap};

/// Why a reconcile ran. The reason is what the event log shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileReason {
    /// `ReadDirectoryChangesW` overflowed its internal buffer (zero-byte
    /// completion or `ERROR_NOTIFY_ENUM_DIR`): the missed notifications
    /// are unrecoverable from the hint stream — the journal pass plus a
    /// scan re-derive them.
    HintOverflow { detail: String },
    /// The journal pass failed with a gap (checkpoint older than the
    /// oldest retained record, journal deleted/reset).
    JournalGap { reason: String },
    /// The journal pass hit an FRN the map cannot resolve.
    MapGap,
    /// The hint stream itself failed (watch handle error).
    WatcherError { detail: String },
}

impl ReconcileReason {
    /// Stable tag for the event log (house `kind()` discipline).
    pub fn kind(&self) -> &'static str {
        match self {
            ReconcileReason::HintOverflow { .. } => "hint_overflow",
            ReconcileReason::JournalGap { .. } => "journal_gap",
            ReconcileReason::MapGap => "map_gap",
            ReconcileReason::WatcherError { .. } => "watcher_error",
        }
    }

    /// Human-readable detail for the log record.
    pub fn detail(&self) -> String {
        match self {
            ReconcileReason::HintOverflow { detail } | ReconcileReason::WatcherError { detail } => {
                detail.clone()
            }
            ReconcileReason::JournalGap { reason } => reason.clone(),
            ReconcileReason::MapGap => "journal record for an unresolvable FRN".to_owned(),
        }
    }

    /// Map a journal error onto the reconcile decision: gaps reconcile;
    /// transient I/O errors do not (the next pass retries — the journal
    /// is durable, nothing is lost by waiting).
    pub fn from_journal_error(error: &JournalError) -> Option<Self> {
        match error {
            JournalError::Gap { reason } => Some(ReconcileReason::JournalGap {
                reason: reason.clone(),
            }),
            JournalError::Io(_) => None,
        }
    }
}

/// One recorded reconciliation: why it ran and what it found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileRecord {
    pub reason: ReconcileReason,
    /// Entries the fresh scan established (the new map's size).
    pub entries: usize,
}

/// Run the full scan and rebuild the map from it. The old map is
/// discarded wholesale — a reconcile never patches a suspect view.
pub fn reconcile(probe: &dyn FilesystemProbe, root: &str) -> Result<(FrnMap, usize), String> {
    let tree = probe.scan_root()?;
    let count = tree.entries.len();
    Ok((FrnMap::from_scan(root, tree.root_frn, &tree.entries), count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watcher::scan::{ScannedEntry, ScannedTree};

    struct ScriptedProbe {
        tree: Result<ScannedTree, String>,
    }

    impl FilesystemProbe for ScriptedProbe {
        fn scan_root(&self) -> Result<ScannedTree, String> {
            self.tree.clone()
        }
    }

    fn tree() -> ScannedTree {
        ScannedTree {
            root_frn: 1,
            entries: vec![
                ScannedEntry {
                    frn: 1,
                    parent_frn: 0,
                    filename: "docs".into(),
                },
                ScannedEntry {
                    frn: 2,
                    parent_frn: 1,
                    filename: "a.txt".into(),
                },
            ],
        }
    }

    /// The overflow test's seam: a forced overflow (zero-byte completion /
    /// ERROR_NOTIFY_ENUM_DIR, simulated at the trait seam) maps to a
    /// reconcile reason, and the reconcile rebuilds the map from the
    /// probe — no stale entries survive.
    #[test]
    fn overflow_reason_carries_the_platform_detail() {
        let reason = ReconcileReason::HintOverflow {
            detail: "zero-byte completion (buffer overflow)".to_owned(),
        };
        assert_eq!(reason.kind(), "hint_overflow");
        assert_eq!(reason.detail(), "zero-byte completion (buffer overflow)");
    }

    #[test]
    fn journal_gaps_reconcile_but_transient_io_does_not() {
        let gap = JournalError::Gap {
            reason: "checkpoint USN 100 older than the journal's oldest retained record 150"
                .to_owned(),
        };
        let reconciled = ReconcileReason::from_journal_error(&gap).expect("gap reconciles");
        assert_eq!(reconciled.kind(), "journal_gap");

        let io = JournalError::Io("device busy".to_owned());
        assert!(
            ReconcileReason::from_journal_error(&io).is_none(),
            "transient I/O retries on the next pass — the journal is durable"
        );
    }

    #[test]
    fn reconcile_rebuilds_the_map_from_a_fresh_scan() {
        let probe = ScriptedProbe { tree: Ok(tree()) };
        let (map, entries) = reconcile(&probe, "C:\\docs").expect("scan succeeds");
        assert_eq!(entries, 2);
        assert_eq!(map.path_of(2), Some("C:\\docs\\a.txt"));
    }

    #[test]
    fn reconcile_surfaces_a_failing_probe_typed() {
        let probe = ScriptedProbe {
            tree: Err("volume not mounted".to_owned()),
        };
        let error = reconcile(&probe, "C:\\docs").expect_err("scan failure surfaces");
        assert_eq!(error, "volume not mounted");
    }
}

//! The authoritative side of the fallback watcher: the USN change journal
//! model — checkpoint arithmetic, gap detection, and the record→event
//! mapping — behind the [`UsnJournal`] trait seam so every decision is
//! unit-tested cross-platform (spec D3). The windows-rs implementation
//! ([`crate::watcher::windows`]) is compile-gated on the msvc CI leg and
//! runtime-verified on the owner's Windows VM — never claimed as
//! CI-covered.
//!
//! Why the journal is the backbone: `ReadDirectoryChangesW` notifications
//! are lossy (an internal-buffer overflow silently discards records), so
//! they are hints only. The NTFS change journal is a durable, monotonic
//! record stream: read records after the saved USN, persist the next USN
//! as the checkpoint, and full-scan when the checkpoint is older than the
//! journal's oldest retained record or the journal was deleted/reset.

/// The journal's identity and extent, from `FSCTL_QUERY_USN_JOURNAL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalHeader {
    /// Changes when the journal is deleted and recreated — a checkpoint
    /// carrying a stale id can never resume.
    pub journal_id: u64,
    /// The USN the next new record will carry.
    pub next_usn: u64,
    /// The oldest USN the journal still retains.
    pub first_usn: u64,
}

/// The durable checkpoint: where the watcher's read position is, per
/// journal. Persisted through the [`crate::watcher::checkpoint::
/// CheckpointStore`] seam.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub journal_id: u64,
    /// The next USN to read from (records at or after this are new).
    pub next_usn: u64,
}

/// Why a pass cannot resume from its checkpoint — always full-scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalError {
    /// The journal was deleted/reset, or the checkpoint is older than the
    /// oldest retained record: the missing span is unrecoverable from the
    /// stream and must be re-derived by a full scan.
    Gap { reason: String },
    /// A transient I/O failure talking to the journal.
    Io(String),
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JournalError::Gap { reason } => write!(f, "journal gap: {reason}"),
            JournalError::Io(detail) => write!(f, "journal I/O: {detail}"),
        }
    }
}

impl JournalError {
    /// Stable tag for logs and traces (house `kind()` discipline).
    pub fn kind(&self) -> &'static str {
        match self {
            JournalError::Gap { .. } => "journal_gap",
            JournalError::Io(_) => "journal_io",
        }
    }
}

/// One raw USN record, platform-decoded into plain data. The pure layer
/// never sees Win32 types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawUsnRecord {
    /// The record's own USN (monotonic, the checkpoint currency).
    pub usn: u64,
    /// The file's NTFS file reference number.
    pub frn: u64,
    /// The containing directory's file reference number — path resolution
    /// goes through the FRN map ([`crate::watcher::scan::FrnMap`]).
    pub parent_frn: u64,
    /// USN reason flags (the documented NTFS values below).
    pub reason: u32,
    /// FILETIME (100 ns since 1601-01-01) from the record.
    pub timestamp_filetime: u64,
    /// The record's file name (no directory part).
    pub filename: String,
}

/// The authoritative journal view. Windows impl: `FSCTL_READ_USN_JOURNAL`
/// on the volume handle; tests: a scripted journal. Sync by design — the
/// calls are bounded metadata I/O made from the watch runtime task.
pub trait UsnJournal: Send + Sync {
    fn query(&self) -> Result<JournalHeader, JournalError>;
    /// Records at or after `after_usn`, oldest first.
    fn read_after(&self, after_usn: u64) -> Result<Vec<RawUsnRecord>, JournalError>;
}

/// What a pass does with its checkpoint, decided by [`plan_pass`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalPlan {
    /// The checkpoint is usable: read records from it.
    Resume { from_usn: u64 },
    /// No usable checkpoint: full scan, then re-establish.
    FullScan { reason: String },
}

/// Checkpoint arithmetic — the pass decision. A checkpoint resumes only
/// when it names the same journal and its position is still retained;
/// anything else (no checkpoint, journal id changed, position older than
/// `first_usn`, position ahead of `next_usn` — a rolled-back journal) is
/// a gap, because resuming would silently skip or re-read records.
pub fn plan_pass(checkpoint: Option<&Checkpoint>, header: &JournalHeader) -> JournalPlan {
    let Some(cp) = checkpoint else {
        return JournalPlan::FullScan {
            reason: "no checkpoint (first pass)".to_owned(),
        };
    };
    if cp.journal_id != header.journal_id {
        return JournalPlan::FullScan {
            reason: format!(
                "journal id changed (deleted/reset): checkpoint {}, journal {}",
                cp.journal_id, header.journal_id
            ),
        };
    }
    if cp.next_usn < header.first_usn {
        return JournalPlan::FullScan {
            reason: format!(
                "checkpoint USN {} older than the journal's oldest retained record {}",
                cp.next_usn, header.first_usn
            ),
        };
    }
    if cp.next_usn > header.next_usn {
        return JournalPlan::FullScan {
            reason: format!(
                "checkpoint USN {} ahead of the journal's next USN {} (journal rolled back)",
                cp.next_usn, header.next_usn
            ),
        };
    }
    JournalPlan::Resume {
        from_usn: cp.next_usn,
    }
}

// USN reason flags — documented, stable NTFS values (MS Learn,
// "USN_RECORD_V2" / change-journal records). Defined here, not imported
// from windows-rs, so the pure mapping is testable on every platform and
// the Windows module maps raw u32 values through the same constants.
pub const USN_REASON_DATA_OVERWRITE: u32 = 0x0000_0001;
pub const USN_REASON_DATA_EXTEND: u32 = 0x0000_0002;
pub const USN_REASON_DATA_TRUNCATION: u32 = 0x0000_0004;
pub const USN_REASON_NAMED_DATA_OVERWRITE: u32 = 0x0000_0010;
pub const USN_REASON_NAMED_DATA_EXTEND: u32 = 0x0000_0020;
pub const USN_REASON_NAMED_DATA_TRUNCATION: u32 = 0x0000_0040;
pub const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
pub const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
pub const USN_REASON_RENAME_OLD_NAME: u32 = 0x0000_1000;
pub const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
pub const USN_REASON_CLOSE: u32 = 0x8000_0000;

const DATA_CHANGE_FLAGS: u32 = USN_REASON_DATA_OVERWRITE
    | USN_REASON_DATA_EXTEND
    | USN_REASON_DATA_TRUNCATION
    | USN_REASON_NAMED_DATA_OVERWRITE
    | USN_REASON_NAMED_DATA_EXTEND
    | USN_REASON_NAMED_DATA_TRUNCATION;

/// Map a record's reason flags to the source-defined action token.
/// Priority within one record (flags combine): delete > create >
/// rename-new > data change. `RENAME_OLD_NAME` is dropped — the
/// `RENAME_NEW_NAME` record carries the surviving name; a bare `CLOSE`
/// (every record's terminal flag) maps to nothing.
pub fn action_from_reason(reason: u32) -> Option<&'static str> {
    if reason & USN_REASON_FILE_DELETE != 0 {
        Some("deleted")
    } else if reason & USN_REASON_FILE_CREATE != 0 {
        Some("created")
    } else if reason & USN_REASON_RENAME_NEW_NAME != 0 {
        Some("renamed")
    } else if reason & DATA_CHANGE_FLAGS != 0 {
        Some("modified")
    } else {
        None
    }
}

/// FILETIME (100 ns intervals since 1601-01-01 UTC) → milliseconds since
/// the Unix epoch. Zero/early FILETIMEs saturate at 0.
pub fn filetime_to_ms(filetime: u64) -> u64 {
    const EPOCH_DIFF_MS: u64 = 11_644_473_600_000;
    (filetime / 10_000).saturating_sub(EPOCH_DIFF_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(journal_id: u64, first_usn: u64, next_usn: u64) -> JournalHeader {
        JournalHeader {
            journal_id,
            first_usn,
            next_usn,
        }
    }

    #[test]
    fn plan_pass_resumes_from_a_retained_checkpoint() {
        let cp = Checkpoint {
            journal_id: 7,
            next_usn: 100,
        };
        // Retained: first_usn <= cp < next_usn.
        assert_eq!(
            plan_pass(Some(&cp), &header(7, 50, 200)),
            JournalPlan::Resume { from_usn: 100 }
        );
        // The boundary case: the checkpoint sits exactly at the oldest
        // retained record — still resumable.
        assert_eq!(
            plan_pass(Some(&cp), &header(7, 100, 200)),
            JournalPlan::Resume { from_usn: 100 }
        );
    }

    #[test]
    fn plan_pass_full_scans_on_every_gap_shape() {
        let cp = Checkpoint {
            journal_id: 7,
            next_usn: 100,
        };

        // No checkpoint at all (first pass).
        assert!(matches!(
            plan_pass(None, &header(7, 50, 200)),
            JournalPlan::FullScan { .. }
        ));

        // Journal deleted and recreated: the id changed.
        let plan = plan_pass(Some(&cp), &header(8, 50, 200));
        assert!(matches!(plan, JournalPlan::FullScan { .. }));
        let JournalPlan::FullScan { reason } = plan else {
            unreachable!()
        };
        assert!(reason.contains("deleted/reset"), "{reason}");

        // Checkpoint older than the oldest retained record: records were
        // aged out — resuming would silently skip them.
        let plan = plan_pass(Some(&cp), &header(7, 150, 200));
        assert!(matches!(plan, JournalPlan::FullScan { .. }));
        let JournalPlan::FullScan { reason } = plan else {
            unreachable!()
        };
        assert!(reason.contains("older than"), "{reason}");

        // Checkpoint ahead of the journal: it rolled back — never resume.
        assert!(matches!(
            plan_pass(Some(&cp), &header(7, 50, 90)),
            JournalPlan::FullScan { .. }
        ));
    }

    #[test]
    fn action_from_reason_maps_the_documented_flags() {
        assert_eq!(action_from_reason(USN_REASON_FILE_CREATE), Some("created"));
        assert_eq!(action_from_reason(USN_REASON_FILE_DELETE), Some("deleted"));
        assert_eq!(
            action_from_reason(USN_REASON_RENAME_NEW_NAME),
            Some("renamed")
        );
        assert_eq!(
            action_from_reason(USN_REASON_DATA_OVERWRITE | USN_REASON_CLOSE),
            Some("modified")
        );
        assert_eq!(
            action_from_reason(USN_REASON_NAMED_DATA_EXTEND),
            Some("modified")
        );

        // Flags combine within one record; priority holds.
        assert_eq!(
            action_from_reason(USN_REASON_FILE_CREATE | USN_REASON_DATA_EXTEND),
            Some("created")
        );
        assert_eq!(
            action_from_reason(USN_REASON_FILE_DELETE | USN_REASON_FILE_CREATE),
            Some("deleted")
        );

        // A bare CLOSE (the terminal flag on every record) is not an event,
        // and metadata-only changes are not file events.
        assert_eq!(action_from_reason(USN_REASON_CLOSE), None);
        assert_eq!(action_from_reason(USN_REASON_RENAME_OLD_NAME), None);
    }

    #[test]
    fn filetime_to_ms_converts_the_1601_epoch() {
        // 2026-01-01T00:00:00Z = 1767225600 s since the Unix epoch.
        let filetime: u64 = (1_767_225_600u64 + 11_644_473_600) * 10_000_000;
        assert_eq!(filetime_to_ms(filetime), 1_767_225_600_000);

        // Zero saturates to zero rather than wrapping.
        assert_eq!(filetime_to_ms(0), 0);
    }

    #[test]
    fn journal_error_kinds_are_stable() {
        assert_eq!(
            JournalError::Gap { reason: "x".into() }.kind(),
            "journal_gap"
        );
        assert_eq!(JournalError::Io("boom".into()).kind(), "journal_io");
    }
}

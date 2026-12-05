//! Event coalescing — the pure core of the fallback watcher's output side
//! (spec D3). Two feeds converge here:
//!
//! - **Authoritative journal records** (USN): always emitted, in USN
//!   order. These are the events.
//! - **Latency hints** (`ReadDirectoryChangesW`): never authoritative.
//!   A hint may only *accelerate* delivery of what the journal reports;
//!   it can never create, modify, or reorder the authoritative stream —
//!   duplicated or reordered hints are idempotent.
//!
//! [`apply_records`] is the single journal→events mapping: it folds raw
//! USN records into the [`FrnMap`] (so creates/deletes/renames keep the
//! FRN→path view current) and emits the events. It is a pure function of
//! (records, map) — unit-tested cross-platform.

use std::collections::HashSet;

use crate::event::FileEvent;
use crate::watcher::journal::{action_from_reason, filetime_to_ms, RawUsnRecord};
use crate::watcher::scan::FrnMap;

/// What one journal pass produced.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PassResult {
    pub events: Vec<FileEvent>,
    /// True when the pass hit a map gap — an FRN the map cannot resolve
    /// (a file created under a parent the scan never saw). The caller
    /// full-scans; nothing is silently dropped, the scan re-derives the
    /// change.
    pub needs_reconcile: bool,
}

/// Fold journal records into the map and emit events, in USN order.
/// Records without an event-bearing reason (bare `CLOSE`, metadata-only
/// changes) advance the view without emitting.
pub fn apply_records(watch_id: u64, records: &[RawUsnRecord], map: &mut FrnMap) -> PassResult {
    let mut result = PassResult::default();
    for record in records {
        // The old path of a rename, captured before the FRN map is
        // updated and carried on the emitted event.
        let mut previous_path: Option<String> = None;
        let Some(action) = action_from_reason(record.reason) else {
            continue;
        };
        // Maintain the FRN map first: the emitted event's path comes from
        // it, and later records may resolve through this one.
        let path = match action {
            "created" | "renamed" => {
                // A rename over an FRN the map already holds: the old
                // path is about to be replaced — capture it so the event
                // can carry it (the ingest retires the old document and
                // follows note anchors; D5.3).
                let previous = if action == "renamed" {
                    map.path_of(record.frn).map(str::to_owned)
                } else {
                    None
                };
                previous_path = previous;
                map.insert(record.frn, record.parent_frn, &record.filename)
            }
            "deleted" => {
                let path = map.path_of(record.frn).map(str::to_owned);
                map.remove(record.frn);
                path
            }
            _ => map.path_of(record.frn).map(str::to_owned),
        };
        let Some(path) = path else {
            // The map cannot fabricate a path for this change — flag the
            // gap; the full scan re-derives it. Later records still apply
            // (they may be independent), and the scan supersedes them.
            result.needs_reconcile = true;
            continue;
        };
        result.events.push(FileEvent {
            watch_id,
            path,
            action: action.to_owned(),
            timestamp_ms: filetime_to_ms(record.timestamp_filetime),
            previous_path: previous_path.take(),
        });
    }
    result
}

/// A latency hint as the platform layer reports it: a path plus an
/// action token, straight from `ReadDirectoryChangesW` (no FRN — the
/// notification buffer carries names, not reference numbers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    pub path: String,
    pub action: String,
}

/// The hint gate's decision. `pending` is the set of paths the journal
/// has emitted but the consumer has not yet seen delivered; `delivered`
/// is what the journal already emitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HintDecision {
    /// The journal's event for this path is still in flight — deliver it
    /// now (the hint did its latency job).
    DeliverPending,
    /// Nothing authoritative is pending for this path — the hint is a
    /// wake-up only: run a journal pass and let the journal decide what
    /// actually happened. The hint never fabricates the event.
    WakeOnly,
    /// The journal already delivered this path's event — drop the hint,
    /// whatever its action token claims.
    Duplicate,
}

pub fn decide_hint(
    hint: &Hint,
    pending: &HashSet<String>,
    delivered: &HashSet<String>,
) -> HintDecision {
    if delivered.contains(&hint.path) {
        return HintDecision::Duplicate;
    }
    if pending.contains(&hint.path) {
        return HintDecision::DeliverPending;
    }
    HintDecision::WakeOnly
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watcher::journal::{
        USN_REASON_CLOSE, USN_REASON_DATA_OVERWRITE, USN_REASON_FILE_CREATE,
        USN_REASON_FILE_DELETE, USN_REASON_RENAME_NEW_NAME,
    };
    use crate::watcher::scan::ScannedEntry;

    fn record(usn: u64, frn: u64, parent: u64, reason: u32, name: &str) -> RawUsnRecord {
        RawUsnRecord {
            usn,
            frn,
            parent_frn: parent,
            reason,
            timestamp_filetime: 0,
            filename: name.to_owned(),
        }
    }

    fn scanned_map() -> FrnMap {
        let entries = vec![
            ScannedEntry {
                frn: 1,
                parent_frn: 0,
                filename: "docs".into(),
            },
            ScannedEntry {
                frn: 2,
                parent_frn: 1,
                filename: "src".into(),
            },
        ];
        FrnMap::from_scan("C:\\docs", 1, &entries)
    }

    /// The hint/authority separation test, journal side: the pass is a
    /// pure function of (records, map) — replaying or reordering *hints*
    /// cannot touch it, and replaying the same records yields the same
    /// events (idempotent at the mapping level).
    #[test]
    fn apply_records_is_a_pure_function_of_records_and_map() {
        let build = || {
            let mut map = scanned_map();
            let records = vec![
                record(
                    100,
                    5,
                    2,
                    USN_REASON_FILE_CREATE | USN_REASON_CLOSE,
                    "a.txt",
                ),
                record(
                    101,
                    6,
                    2,
                    USN_REASON_DATA_OVERWRITE | USN_REASON_CLOSE,
                    "b.txt",
                ),
            ];
            // b.txt's FRN is unknown to the map — but a.txt's create
            // resolves; b.txt flags the gap.
            let first = apply_records(1, &records, &mut map);
            (map, first)
        };
        let (map1, first) = build();
        let (map2, second) = build();
        assert_eq!(first, second);
        assert_eq!(map1.path_of(5), map2.path_of(5));
        assert_eq!(first.events.len(), 1);
        assert_eq!(first.events[0].path, "C:\\docs\\src\\a.txt");
        assert_eq!(first.events[0].action, "created");
        assert!(first.needs_reconcile, "unknown FRN 6 flags the gap");
    }

    #[test]
    fn apply_records_maintains_the_map_across_create_modify_delete_rename() {
        let mut map = scanned_map();

        // Create → modify → rename → delete, one pass.
        let records = vec![
            record(
                100,
                5,
                2,
                USN_REASON_FILE_CREATE | USN_REASON_CLOSE,
                "a.txt",
            ),
            record(
                101,
                5,
                2,
                USN_REASON_DATA_OVERWRITE | USN_REASON_CLOSE,
                "a.txt",
            ),
            record(
                102,
                5,
                2,
                USN_REASON_RENAME_NEW_NAME | USN_REASON_CLOSE,
                "b.txt",
            ),
            record(
                103,
                5,
                2,
                USN_REASON_FILE_DELETE | USN_REASON_CLOSE,
                "b.txt",
            ),
        ];
        let result = apply_records(1, &records, &mut map);
        assert!(!result.needs_reconcile);
        let paths_actions: Vec<(String, String)> = result
            .events
            .iter()
            .map(|event| (event.path.clone(), event.action.clone()))
            .collect();
        assert_eq!(
            paths_actions,
            vec![
                ("C:\\docs\\src\\a.txt".into(), "created".into()),
                ("C:\\docs\\src\\a.txt".into(), "modified".into()),
                ("C:\\docs\\src\\b.txt".into(), "renamed".into()),
                ("C:\\docs\\src\\b.txt".into(), "deleted".into()),
            ]
        );
        // The delete dropped the FRN: the map is current.
        assert_eq!(map.path_of(5), None);
    }

    #[test]
    fn apply_records_skips_reasonless_records_without_stalling_the_checkpoint() {
        let mut map = scanned_map();
        let records = vec![
            record(100, 9, 2, USN_REASON_CLOSE, "ignored.txt"),
            record(
                101,
                5,
                2,
                USN_REASON_FILE_CREATE | USN_REASON_CLOSE,
                "a.txt",
            ),
        ];
        let result = apply_records(1, &records, &mut map);
        // The bare CLOSE emitted nothing; the create after it still fired.
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].path, "C:\\docs\\src\\a.txt");
    }

    // The hint/authority separation test, hint side: duplicated or
    // reordered hints never corrupt the authoritative journal view —
    // decide_hint is a pure function of the sets, and a hint's action
    // token is never trusted.
    #[test]
    fn hints_never_fabricate_and_duplicates_are_dropped() {
        let pending: HashSet<String> = ["C:\\docs\\a.txt".to_owned()].into();
        let delivered: HashSet<String> = ["C:\\docs\\b.txt".to_owned()].into();

        // Pending path: the hint accelerates the journal's event.
        assert_eq!(
            decide_hint(
                &Hint {
                    path: "C:\\docs\\a.txt".into(),
                    action: "modified".into(),
                },
                &pending,
                &delivered
            ),
            HintDecision::DeliverPending
        );

        // Already-delivered path: duplicate — dropped, whatever its action
        // claims (a hint's action token is never authoritative).
        assert_eq!(
            decide_hint(
                &Hint {
                    path: "C:\\docs\\b.txt".into(),
                    action: "deleted".into(),
                },
                &pending,
                &delivered
            ),
            HintDecision::Duplicate
        );

        // Unknown path: wake-only — the journal decides what happened.
        assert_eq!(
            decide_hint(
                &Hint {
                    path: "C:\\docs\\new.txt".into(),
                    action: "created".into(),
                },
                &pending,
                &delivered
            ),
            HintDecision::WakeOnly
        );

        // Reordered/duplicated hints: the decision is a pure function of
        // the sets — replaying the same hint changes nothing.
        let hint = Hint {
            path: "C:\\docs\\a.txt".into(),
            action: "modified".into(),
        };
        assert_eq!(
            decide_hint(&hint, &pending, &delivered),
            decide_hint(&hint, &pending, &delivered)
        );
    }
}

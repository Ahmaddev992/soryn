//! The reconciliation scanner — the correctness side of the fallback
//! watcher (spec D3). The USN journal is authoritative but *relative*: it
//! names changes by file reference number (FRN), and a full scan is what
//! turns FRNs into real paths. Every journal gap, hint overflow, or
//! watcher error lands here; the scan result is recorded so
//! resynchronization is visible in the event log, never silent.
//!
//! The scan itself is a pure fold over a [`FilesystemProbe`] — the trait
//! that abstracts "list the directory tree" — so the reconcile decision
//! and the diff against the FRN map are unit-tested cross-platform. The
//! Windows implementation walks `FindFirstFile`-style enumeration; tests
//! script the probe.

use std::collections::HashMap;

/// A file entry the probe reports: FRN, parent FRN, and the file name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedEntry {
    pub frn: u64,
    pub parent_frn: u64,
    pub filename: String,
}

/// The filesystem view a scan folds over. Windows impl: bounded tree
/// enumeration under the watch root; tests: a scripted tree.
pub trait FilesystemProbe: Send + Sync {
    /// All entries under the watch root (files and directories),
    /// including the root entry itself. Bounded by the implementation.
    fn scan_root(&self) -> Result<ScannedTree, String>;
}

/// A full-scan result: the root's own FRN plus every entry under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedTree {
    pub root_frn: u64,
    pub entries: Vec<ScannedEntry>,
}

/// Guards the recursive path resolution against a corrupt scan (an NTFS
/// parent cycle would otherwise recurse forever). Deeper real trees are
/// resolved iteratively by the probe's own enumeration order.
const MAX_TREE_DEPTH: usize = 512;

/// The FRN → path map the watcher maintains: seeded by a full scan,
/// updated by journal records. Journal records name files by FRN; this
/// map is how they become paths.
#[derive(Debug, Default, Clone)]
pub struct FrnMap {
    frn_to_path: HashMap<u64, String>,
}

impl FrnMap {
    /// Build the map from a full scan. `root` is the watch root path;
    /// entries' paths are joined under it. Entries may arrive in any
    /// order — resolution is memoized over the entry set, so a child
    /// listed before its parent still resolves.
    pub fn from_scan(root: &str, root_frn: u64, entries: &[ScannedEntry]) -> Self {
        let by_frn: HashMap<u64, &ScannedEntry> =
            entries.iter().map(|entry| (entry.frn, entry)).collect();
        let mut resolved: HashMap<u64, Option<String>> = HashMap::new();
        for entry in entries {
            resolve_path(entry.frn, root, root_frn, &by_frn, &mut resolved, 0);
        }
        let frn_to_path = resolved
            .into_iter()
            .filter_map(|(frn, path)| path.map(|path| (frn, path)))
            .collect();
        Self { frn_to_path }
    }

    /// Resolve an FRN to a path, if the map knows it.
    pub fn path_of(&self, frn: u64) -> Option<&str> {
        self.frn_to_path.get(&frn).map(String::as_str)
    }

    /// Record a new/renamed file: FRN → path under its resolved parent.
    /// Returns the path assigned, or `None` when the parent is unknown
    /// (the caller full-scans — an unknown parent is a map gap).
    pub fn insert(&mut self, frn: u64, parent_frn: u64, filename: &str) -> Option<String> {
        let parent_path = self.path_of(parent_frn)?.to_owned();
        let path = join_path(&parent_path, filename);
        self.frn_to_path.insert(frn, path.clone());
        Some(path)
    }

    /// A rename moved `frn`: re-path it under the new parent/name.
    pub fn rename(&mut self, frn: u64, parent_frn: u64, filename: &str) -> Option<String> {
        self.insert(frn, parent_frn, filename)
    }

    /// A delete: drop the FRN and every path below it (a deleted
    /// directory takes its subtree's entries with it).
    pub fn remove(&mut self, frn: u64) -> Vec<String> {
        let mut removed = Vec::new();
        if let Some(path) = self.frn_to_path.remove(&frn) {
            removed.push(path.clone());
            let below: Vec<u64> = self
                .frn_to_path
                .iter()
                .filter(|(_, p)| path_is_below(p, &path))
                .map(|(frn, _)| *frn)
                .collect();
            for below_frn in below {
                if let Some(below_path) = self.frn_to_path.remove(&below_frn) {
                    removed.push(below_path);
                }
            }
        }
        removed
    }

    pub fn len(&self) -> usize {
        self.frn_to_path.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frn_to_path.is_empty()
    }
}

/// Memoized path resolution over the scan set: the root maps to itself;
/// anything else joins its parent's resolved path. Unresolvable entries
/// (parent outside the scan, depth overrun) yield `None` — the map never
/// fabricates a path.
fn resolve_path(
    frn: u64,
    root: &str,
    root_frn: u64,
    by_frn: &HashMap<u64, &ScannedEntry>,
    resolved: &mut HashMap<u64, Option<String>>,
    depth: usize,
) -> Option<String> {
    if let Some(cached) = resolved.get(&frn) {
        return cached.clone();
    }
    let path = if frn == root_frn {
        Some(root.to_owned())
    } else if depth > MAX_TREE_DEPTH {
        None
    } else {
        by_frn
            .get(&frn)
            .and_then(|entry| {
                resolve_path(
                    entry.parent_frn,
                    root,
                    root_frn,
                    by_frn,
                    resolved,
                    depth + 1,
                )
            })
            .map(|parent| join_path(&parent, &by_frn[&frn].filename))
    };
    resolved.insert(frn, path.clone());
    path
}

/// Join `filename` under `dir`. The map's paths are Windows paths by
/// construction (the watcher lives on Windows); the capability layer's
/// `covers` accepts both separators.
fn join_path(dir: &str, filename: &str) -> String {
    if dir.ends_with('\\') || dir.ends_with('/') {
        format!("{dir}{filename}")
    } else {
        format!("{dir}\\{filename}")
    }
}

/// True when `path` is strictly below `dir` (separator-bounded).
fn path_is_below(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('\\') || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(frn: u64, parent: u64, name: &str) -> ScannedEntry {
        ScannedEntry {
            frn,
            parent_frn: parent,
            filename: name.to_owned(),
        }
    }

    #[test]
    fn frn_map_builds_paths_from_a_scan_in_any_order() {
        // Root (frn 1) with nested dirs/files, deliberately out of order:
        // the grandchild appears before its parent resolves.
        let entries = vec![
            entry(1, 0, "docs"),
            entry(3, 2, "report.txt"),
            entry(2, 1, "2026"),
        ];
        let map = FrnMap::from_scan("C:\\docs", 1, &entries);
        assert_eq!(map.path_of(1), Some("C:\\docs"));
        assert_eq!(map.path_of(2), Some("C:\\docs\\2026"));
        assert_eq!(map.path_of(3), Some("C:\\docs\\2026\\report.txt"));
        assert_eq!(map.path_of(99), None);
    }

    #[test]
    fn frn_map_insert_rename_remove_maintain_the_tree() {
        let entries = vec![entry(1, 0, "docs"), entry(2, 1, "src")];
        let mut map = FrnMap::from_scan("C:\\docs", 1, &entries);

        // Create under a known parent.
        let path = map.insert(5, 2, "main.rs").expect("parent known");
        assert_eq!(path, "C:\\docs\\src\\main.rs");

        // Rename: same FRN, new name — the old path is gone.
        let path = map.rename(5, 2, "lib.rs").expect("parent known");
        assert_eq!(path, "C:\\docs\\src\\lib.rs");

        // Delete a directory: the subtree goes with it.
        let removed = map.remove(2);
        assert!(removed.contains(&"C:\\docs\\src".to_owned()));
        assert!(removed.contains(&"C:\\docs\\src\\lib.rs".to_owned()));
        assert_eq!(map.path_of(5), None);
    }

    #[test]
    fn frn_map_insert_with_an_unknown_parent_reports_the_gap() {
        let entries = vec![entry(1, 0, "docs")];
        let mut map = FrnMap::from_scan("C:\\docs", 1, &entries);
        // Parent FRN 42 was never scanned — the map cannot fabricate a
        // path; the caller full-scans.
        assert_eq!(map.insert(7, 42, "orphan.txt"), None);
    }

    #[test]
    fn frn_map_drop_leaves_unresolvable_entries_out() {
        // An entry whose parent is outside the scan (deleted mid-scan)
        // resolves to nothing — it must not appear as an empty path.
        let entries = vec![entry(1, 0, "docs"), entry(9, 77, "ghost.txt")];
        let map = FrnMap::from_scan("C:\\docs", 1, &entries);
        assert_eq!(map.path_of(9), None);
        assert_eq!(map.len(), 1);
    }
}

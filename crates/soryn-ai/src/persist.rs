//! On-disk index persistence (D2.1): the search index's canonical state
//! as a versioned, atomically written snapshot in the data directory.
//!
//! Format: one JSON document (serde is already a workspace dependency;
//! the index is metadata-scale, not a blob of content). A snapshot holds
//! the *canonical* state only — per-document term frequencies, metadata,
//! and stored embedding vectors. Postings, total length, and everything
//! else are pure functions of that state, so a reload reconstructs the
//! exact index instead of trusting a serialized cache of derived values.
//!
//! Atomicity: write-to-temp → `sync_all` → rename over the target in the
//! same directory. A crash mid-write leaves either the old snapshot or
//! the new one, never a half-written file under the real name.
//!
//! Degradation: a corrupt, truncated, or unrecognized-version snapshot
//! degrades typed — [`IndexLoad::Rebuilt`] names the reason, the
//! in-memory index starts empty, and the caller (the boot path) tells
//! the user and re-indexes from source paths. Nothing is swallowed.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::bm25::Bm25Index;
use crate::error::{AiError, AiResult};

/// Current snapshot format version. Bump on any format change; older
/// versions migrate or rebuild with a logged reason (see
/// [`IndexSnapshot::load_from`]). Version 2 (D5.1) adds per-doc
/// `size_bytes` and `tags`; version-1 snapshots load unchanged with
/// those fields defaulted — the reader accepts both.
pub const INDEX_SNAPSHOT_VERSION: u32 = 2;

/// The oldest snapshot version this build reads.
pub const OLDEST_READABLE_VERSION: u32 = 1;

/// Snapshot file name, directly under the resolved data directory.
pub const SNAPSHOT_FILE: &str = "index.json";

/// One document's canonical index state, as persisted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedDoc {
    pub doc_id: String,
    /// `(term, frequency)` pairs — sorted by the writer, order-insensitive
    /// to the reader (a HashMap consumes them).
    pub term_freqs: Vec<(String, u32)>,
    /// Total token count (Σ frequencies). The loader cross-checks it
    /// against the list; a mismatch means corruption, typed.
    pub length: u32,
    /// Stored embedding vector, when the doc was embedded at index time.
    /// Empty when absent (a doc can be lexically indexed without an
    /// embedding yet).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vector: Vec<f32>,
    /// File modification date (unix seconds), when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<i64>,
    /// File size in bytes, when recorded (D5.1 `size:` predicates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// User-assigned tags, normalized (D5.1 `tag:` predicates).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Versioned index snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexSnapshot {
    pub version: u32,
    /// Index parameters in force when the snapshot was written — a
    /// snapshot taken under different BM25 parameters must not silently
    /// blend into an index built with others.
    pub k1: f64,
    pub b: f64,
    pub docs: Vec<PersistedDoc>,
}

impl IndexSnapshot {
    /// Capture the current state of both index sides.
    ///
    /// `vectors` maps doc id → stored embedding for docs that have one;
    /// docs absent from it persist without a vector.
    pub fn from_state(
        index: &Bm25Index,
        meta: &std::collections::HashMap<String, crate::capability::DocMeta>,
        vectors: &std::collections::HashMap<String, Vec<f32>>,
    ) -> Self {
        let entries = index.entries();
        let docs = entries
            .into_iter()
            .map(|(doc_id, term_freqs, length)| {
                let recorded_meta = meta.get(&doc_id).cloned().unwrap_or_default();
                PersistedDoc {
                    vector: vectors.get(&doc_id).cloned().unwrap_or_default(),
                    modified: recorded_meta.modified,
                    size_bytes: recorded_meta.size_bytes,
                    tags: recorded_meta.tags,
                    doc_id,
                    term_freqs,
                    length,
                }
            })
            .collect();
        Self {
            version: INDEX_SNAPSHOT_VERSION,
            k1: index.params().0,
            b: index.params().1,
            docs,
        }
    }

    /// Serialize to pretty JSON (diffable, golden-test friendly).
    pub fn to_json(&self) -> AiResult<Vec<u8>> {
        serde_json::to_vec_pretty(self)
            .map_err(|e| AiError::InvalidInput(format!("snapshot serialize failed: {e}")))
    }

    /// Parse a snapshot from bytes. Typed on any failure — parse errors
    /// carry serde's message so the log names what was wrong.
    pub fn from_json(bytes: &[u8]) -> AiResult<Self> {
        serde_json::from_slice(bytes)
            .map_err(|e| AiError::InvalidInput(format!("snapshot parse failed: {e}")))
    }

    /// Load a snapshot file and reconstruct both index sides.
    ///
    /// Returns the outcome the caller reports to the user:
    /// - `Loaded` — snapshot parsed and rebuilt.
    /// - `Rebuilt(reason)` — the file is absent, corrupt, or an unknown
    ///   version; the reason is for the log/notification surface. An
    ///   unknown version with parseable JSON also reports the *found*
    ///   version, so the log can say "written by a newer SORYN".
    fn load_from_path(path: &Path) -> IndexLoad {
        if !path.exists() {
            // Fresh install: the normal zero-snapshot state.
            return IndexLoad::Absent;
        }
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) => {
                return IndexLoad::Rebuilt {
                    reason: format!("snapshot unreadable ({}): {err}", path.display()),
                    found_version: None,
                }
            }
        };
        let snapshot = match Self::from_json(&bytes) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                return IndexLoad::Rebuilt {
                    reason: format!("snapshot corrupt ({}): {err}", path.display()),
                    found_version: None,
                }
            }
        };
        if !(OLDEST_READABLE_VERSION..=INDEX_SNAPSHOT_VERSION).contains(&snapshot.version) {
            return IndexLoad::Rebuilt {
                reason: format!(
                    "snapshot version {} but this build reads {}–{} — rebuilding from source paths",
                    snapshot.version, OLDEST_READABLE_VERSION, INDEX_SNAPSHOT_VERSION
                ),
                found_version: Some(snapshot.version),
            };
        }
        match Self::restore(snapshot) {
            Ok(loaded) => loaded,
            Err(err) => IndexLoad::Rebuilt {
                reason: format!("snapshot rejected: {err}"),
                found_version: Some(INDEX_SNAPSHOT_VERSION),
            },
        }
    }

    /// Reconstruct both index sides from a parsed snapshot. Internal
    /// consistency (per-doc length vs Σ frequencies, params present) is
    /// enforced here so corrupt data is rejected typed, never half-loaded.
    fn restore(self) -> AiResult<IndexLoad> {
        let params = (self.k1, self.b);
        let docs = self.docs;
        let mut entries = Vec::with_capacity(docs.len());
        let mut vectors = std::collections::HashMap::new();
        let mut meta = std::collections::HashMap::new();
        for doc in docs {
            if !doc.vector.is_empty() {
                vectors.insert(doc.doc_id.clone(), doc.vector);
            }
            // Every doc gets its meta row — a v1 snapshot defaults the
            // v2 fields (size/tags), so the derived indexes (D5.1) see
            // one row per doc regardless of format version.
            meta.insert(
                doc.doc_id.clone(),
                crate::capability::DocMeta {
                    modified: doc.modified,
                    size_bytes: doc.size_bytes,
                    tags: doc.tags,
                },
            );
            entries.push((doc.doc_id, doc.term_freqs, doc.length));
        }
        let index = Bm25Index::from_entries(entries)?;
        Ok(IndexLoad::Loaded(IndexState {
            index,
            vectors,
            meta,
            k1: params.0,
            b: params.1,
        }))
    }
}

/// Reconstructed index sides, on a successful load.
#[derive(Debug, Clone)]
pub struct IndexState {
    pub index: Bm25Index,
    pub vectors: std::collections::HashMap<String, Vec<f32>>,
    pub meta: std::collections::HashMap<String, crate::capability::DocMeta>,
    pub k1: f64,
    pub b: f64,
}

/// What a snapshot load did — the honest outcome the boot path reports.
#[derive(Debug)]
pub enum IndexLoad {
    /// Snapshot present, parsed, and reconstructed.
    Loaded(IndexState),
    /// No snapshot file: a fresh index, not an error.
    Absent,
    /// Snapshot present but unusable; the index starts empty and the
    /// caller re-indexes from source paths. `found_version` is set when
    /// the JSON parsed but the version was unknown.
    Rebuilt {
        reason: String,
        found_version: Option<u32>,
    },
}

/// Write a snapshot atomically: temp file in the same directory,
/// sync, rename over the target. A reader never sees a partial file
/// under the real name; a crash leaves the previous snapshot intact.
pub fn write_snapshot_atomic(path: &Path, snapshot: &IndexSnapshot) -> AiResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| AiError::Io(format!("{}: {e}", parent.display())))?;
    }
    let bytes = snapshot.to_json()?;
    let temp = temp_sibling(path);
    {
        use std::io::Write as _;
        let mut file =
            fs::File::create(&temp).map_err(|e| AiError::Io(format!("{}: {e}", temp.display())))?;
        file.write_all(&bytes)
            .map_err(|e| AiError::Io(format!("{}: {e}", temp.display())))?;
        // Flush to disk before the rename: the rename is atomic, but the
        // bytes it publishes must already be durable.
        file.sync_all()
            .map_err(|e| AiError::Io(format!("{}: {e}", temp.display())))?;
    }
    fs::rename(&temp, path).map_err(|e| AiError::Io(format!("{}: {e}", path.display())))?;
    Ok(())
}

/// `${SNAPSHOT_FILE}.tmp-<pid>-<nanos>` in the same directory — unique
/// enough for concurrent writers in one machine, and never the real name.
fn temp_sibling(path: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    path.with_extension(format!(
        "{}.tmp-{}-{}",
        path.extension().and_then(|e| e.to_str()).unwrap_or(""),
        std::process::id(),
        nanos
    ))
}

/// Resolve the snapshot path for a data directory.
pub fn snapshot_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SNAPSHOT_FILE)
}

/// Boot-time load for a data directory: the outcome plus the reason
/// logged for any rebuild. The typed error never escapes here — a bad
/// snapshot is a degraded start, not a failed launch.
pub fn load_snapshot(data_dir: &Path) -> IndexLoad {
    let path = snapshot_path(data_dir);
    let outcome = IndexSnapshot::load_from_path(&path);
    if let IndexLoad::Rebuilt {
        reason,
        found_version,
    } = &outcome
    {
        warn!(
            reason = %reason,
            found_version = ?found_version,
            path = %path.display(),
            "index snapshot unusable — starting empty and rebuilding from source paths"
        );
    }
    outcome
}

/// Delete a snapshot, when the user clears the index (the privacy
/// dashboard's clear action, D6.4). Absent file: already gone, fine.
pub fn delete_snapshot(data_dir: &Path) -> AiResult<()> {
    let path = snapshot_path(data_dir);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(AiError::Io(format!("{}: {err}", path.display()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bm25::ScoredMatch;
    use crate::capability::DocMeta;

    fn sample_index() -> Bm25Index {
        let mut index = Bm25Index::new();
        index.add_document("a", "invoice total due invoice amount");
        index.add_document("b", "vacation photos from lisbon");
        index.add_document("c", "total vacation budget");
        index
    }

    fn sample_vectors() -> std::collections::HashMap<String, Vec<f32>> {
        std::collections::HashMap::from([
            ("a".to_owned(), vec![0.1, 0.2, 0.3]),
            ("b".to_owned(), vec![-0.4, 0.0, 0.9]),
        ])
    }

    fn sample_meta() -> std::collections::HashMap<String, DocMeta> {
        std::collections::HashMap::from([(
            "a".to_owned(),
            DocMeta {
                modified: Some(1_700_000_000),
                size_bytes: Some(2048),
                tags: vec!["invoice".to_owned()],
            },
        )])
    }

    /// AC (1) support: the reconstructed index ranks and scores
    /// identically to the original — the restart contract.
    #[test]
    fn snapshot_roundtrip_preserves_search_exactly() {
        let index = sample_index();
        let snapshot = IndexSnapshot::from_state(&index, &sample_meta(), &sample_vectors());
        let loaded = match IndexSnapshot::restore(snapshot).expect("restore") {
            IndexLoad::Loaded(state) => state,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(loaded.index.len(), 3);
        for query in ["invoice vacation total", "lisbon", "missing term"] {
            let original = index.search_with_terms(query, 10);
            let restored: Vec<ScoredMatch> = loaded
                .index
                .search_with_terms(query, 10)
                .into_iter()
                .collect();
            assert_eq!(original, restored, "query `{query}` must rank identically");
        }
    }

    /// A snapshot round-trips through real file bytes and the loaded
    /// state answers queries identically.
    #[test]
    fn snapshot_file_roundtrip_is_exact() {
        let dir = std::env::temp_dir().join(format!("soryn-idx-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = sample_index();
        let snapshot = IndexSnapshot::from_state(&index, &sample_meta(), &sample_vectors());
        write_snapshot_atomic(&snapshot_path(&dir), &snapshot).expect("write");

        let loaded = load_snapshot(&dir);
        match loaded {
            IndexLoad::Loaded(state) => {
                let hits = state.index.search_with_terms("invoice", 10);
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].doc_id, "a");
                // Vectors and meta survive too.
                assert_eq!(state.vectors.get("a").unwrap(), &vec![0.1, 0.2, 0.3]);
                assert_eq!(state.meta.get("a").unwrap().modified, Some(1_700_000_000));
            }
            other => panic!("expected Loaded, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// AC (2) fault injection: a truncated file degrades typed — the
    /// outcome is `Rebuilt` with a reason, never a panic or silent empty.
    #[test]
    fn truncated_snapshot_degrades_typed_with_reason() {
        let dir = std::env::temp_dir().join(format!("soryn-idx-trunc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let full = IndexSnapshot::from_state(&sample_index(), &sample_meta(), &sample_vectors())
            .to_json()
            .expect("serialize");
        let truncated = &full[..full.len() / 2];
        std::fs::write(snapshot_path(&dir), truncated).expect("write truncated");

        match load_snapshot(&dir) {
            IndexLoad::Rebuilt { reason, .. } => {
                assert!(reason.contains("corrupt"), "reason: {reason}");
            }
            other => panic!("expected Rebuilt, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// AC (3): a snapshot claiming a different version is rejected with
    /// the found version surfaced in the reason.
    #[test]
    fn unknown_version_rebuilds_with_logged_reason() {
        let dir = std::env::temp_dir().join(format!("soryn-idx-ver-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut snapshot =
            IndexSnapshot::from_state(&sample_index(), &sample_meta(), &sample_vectors());
        snapshot.version = 999;
        write_snapshot_atomic(&snapshot_path(&dir), &snapshot).expect("write");

        match load_snapshot(&dir) {
            IndexLoad::Rebuilt {
                reason,
                found_version,
            } => {
                assert_eq!(found_version, Some(999));
                assert!(reason.contains("999"), "reason names the version: {reason}");
            }
            other => panic!("expected Rebuilt, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An internally inconsistent entry (length ≠ Σ frequencies) is
    /// rejected typed — corrupt data never half-loads.
    #[test]
    fn inconsistent_entries_are_rejected_typed() {
        let entries = vec![(
            "a".to_owned(),
            vec![("invoice".to_owned(), 2u32)],
            5u32, // length claims 5 tokens; frequencies sum to 2
        )];
        let err = Bm25Index::from_entries(entries).expect_err("inconsistent entry rejected");
        assert!(err.to_string().contains("inconsistent"));
    }

    /// D5.1 migration: a version-1 snapshot (no `size_bytes`/`tags`)
    /// loads with those fields defaulted — search and structured
    /// predicates behave, nothing forces a rebuild.
    #[test]
    fn version1_snapshot_loads_with_v2_fields_defaulted() {
        let dir = std::env::temp_dir().join(format!("soryn-idx-v1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let snapshot =
            IndexSnapshot::from_state(&sample_index(), &sample_meta(), &sample_vectors());
        let bytes = snapshot.to_json().expect("serialize");
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        value["version"] = serde_json::json!(1);
        // A genuine v1 file predates the v2 fields: strip them per doc.
        for doc in value["docs"].as_array_mut().expect("docs array") {
            doc.as_object_mut()
                .expect("doc object")
                .remove("size_bytes");
            doc.as_object_mut().expect("doc object").remove("tags");
        }
        std::fs::write(snapshot_path(&dir), value.to_string()).expect("write v1");

        match load_snapshot(&dir) {
            IndexLoad::Loaded(state) => {
                assert_eq!(state.index.len(), 3);
                // v1 carried no size/tags — they load as defaults.
                assert_eq!(state.meta.get("a").unwrap().size_bytes, None);
                assert!(state.meta.get("a").unwrap().tags.is_empty());
                assert_eq!(state.meta.get("a").unwrap().modified, Some(1_700_000_000));
                // A doc the v1 sample had no meta for still gets a row.
                assert_eq!(state.meta.get("b").unwrap(), &DocMeta::default());
            }
            other => panic!("expected Loaded, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Absence is the fresh-install state: `Absent`, not an error.
    #[test]
    fn absent_snapshot_is_a_fresh_index_not_an_error() {
        let dir = std::env::temp_dir().join(format!("soryn-idx-abs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(load_snapshot(&dir), IndexLoad::Absent));
    }

    /// Atomicity contract: a write leaves a valid snapshot at the real
    /// path and no temp file behind on success.
    #[test]
    fn atomic_write_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!("soryn-idx-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = snapshot_path(&dir);
        let snapshot =
            IndexSnapshot::from_state(&sample_index(), &sample_meta(), &sample_vectors());
        write_snapshot_atomic(&path, &snapshot).expect("write");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        // And the file parses back.
        let bytes = std::fs::read(&path).expect("read back");
        assert!(IndexSnapshot::from_json(&bytes).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The same logical index serializes to identical bytes — the
    /// golden-diff property that makes snapshot drift visible.
    #[test]
    fn snapshot_serialization_is_deterministic() {
        let build = || {
            let mut index = Bm25Index::new();
            index.add_document("z", "beta alpha beta");
            index.add_document("a", "gamma");
            IndexSnapshot::from_state(&index, &Default::default(), &Default::default())
                .to_json()
                .expect("serialize")
        };
        assert_eq!(build(), build());
    }

    /// Deleting a snapshot that does not exist is a no-op success.
    #[test]
    fn delete_of_absent_snapshot_is_a_noop() {
        let dir = std::env::temp_dir().join(format!("soryn-idx-del-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        delete_snapshot(&dir).expect("absent delete is fine");
    }
}

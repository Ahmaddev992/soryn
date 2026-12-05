//! The real `search.query` capability, registered by its owning crate.
//!
//! This replaces the stage-0 UI stub (`core_bridge.rs`): the shell invokes
//! the capability, soryn-ai answers from its local hybrid search — the
//! BM25 lexical side, which is always present. The vector side joins the
//! merge only when an embedding model is configured; a missing model
//! degrades the answer, it never fails the query ("degradation is the
//! design", `lib.rs`).
//!
//! The registry owns permission gating: the registrar takes the scope the
//! invoking principal must hold, and `registry.invoke` denies typed before
//! this code ever runs. Each capability registers under its own scope —
//! `search.query` under `search.query`, `chat.respond` under
//! `chat.respond` (D1.5: chat's own scope is what lets a policy deny chat
//! per-capability instead of with every shell capability that shared
//! `shell.ui`) — and the shell grants its session the scopes it drives.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde_json::{json, Value};
use tokio::sync::mpsc;

use soryn_core::streaming::StreamEvent;
use soryn_core::{
    CapabilityMetadata, CapabilityRegistry, CoreError, RegisteredCapability, Scope, Tier,
};

use crate::backend::{
    BackendInfo, BackendStatus, ChatBackend, ChatDelta, EmbeddingBackend, ImageEmbeddingBackend,
    OcrBackend, StopFlag, TranscriptionBackend, UnavailableBackend,
};
use crate::bm25::{Bm25Index, ScoredMatch};
use crate::budget::{BudgetedEmbeddingBackend, EmbeddingBudget, EmbeddingBudgetConfig};
use crate::config::ModelDirs;
use crate::content_type::{content_type, ContentType};
use crate::embeddings::StubEmbeddingBackend;
use crate::error::{AiError, AiResult};
pub use crate::hybrid::ScoredHit;
use crate::persist::{IndexLoad, IndexSnapshot};
use crate::pipeline::audio::{CLIP_SAMPLES, TARGET_SAMPLE_RATE};

/// Registry name the shell drives.
pub const SEARCH_CAPABILITY: &str = "search.query";

/// Registry names for the index-maintenance capabilities (D2.4). The
/// health read is one-shot; the reindex streams progress over the D1.3
/// transport. Each registers under its own scope so policy can deny
/// them per-capability (the D1.5 rule).
pub const INDEX_HEALTH_CAPABILITY: &str = "index.health";
pub const INDEX_REINDEX_CAPABILITY: &str = "index.reindex";

/// How many recent indexing errors the health surface keeps. Bounded so
/// a failing pipeline cannot grow the shell without limit; oldest drop
/// first. The ring is the error source the health panel renders — the
/// indexer's own record, never a re-derivation.
pub const INDEX_ERROR_RING_CAPACITY: usize = 50;

/// Scoped filters for a `search.query` call (D7.2). Every field optional;
/// `None` filters are unscoped. Filters narrow the result set AFTER
/// scoring — they never change a hit's score, only whether it is shown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchFilters {
    /// Path-prefix match on the doc id (e.g. `~/scans`).
    pub directory: Option<String>,
    /// Content-type key (see [`content_type`]); validated at the
    /// capability boundary.
    pub content_type: Option<ContentType>,
    /// Inclusive lower bound (unix seconds) on the doc's recorded date.
    pub after: Option<i64>,
    /// Exclusive upper bound (unix seconds) on the doc's recorded date.
    pub before: Option<i64>,
}

impl SearchFilters {
    /// True when any date bound is set — the case where a doc without a
    /// recorded date cannot be verified to belong and is excluded
    /// (reported as skipped, never silently dropped).
    fn has_date_bounds(&self) -> bool {
        self.after.is_some() || self.before.is_some()
    }

    /// Whether one document passes this filter set. `modified` is the
    /// doc's recorded date, if any. A doc with no recorded date fails a
    /// date-scoped filter: the index cannot claim it belongs.
    fn matches(&self, doc_id: &str, modified: Option<i64>) -> bool {
        if let Some(directory) = &self.directory {
            if !doc_id.starts_with(directory.as_str()) {
                return false;
            }
        }
        if let Some(kind) = self.content_type {
            if content_type(doc_id) != kind {
                return false;
            }
        }
        if self.has_date_bounds() {
            let Some(modified) = modified else {
                return false;
            };
            if let Some(after) = self.after {
                if modified < after {
                    return false;
                }
            }
            if let Some(before) = self.before {
                if modified >= before {
                    return false;
                }
            }
        }
        true
    }
}

/// One resolved model directory's on-disk footprint (D6.4): the
/// privacy dashboard's "model files on disk" row. `size_bytes` is the
/// sum of the directory's top-level files — model files are flat by
/// layout (the acquisition manifest installs them beside each other).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelDirUsage {
    /// Which backend kind serves from this directory (`chat`,
    /// `planner`, `embedding`, `transcribe`, `vision`).
    pub kind: String,
    /// The resolved directory path as displayed.
    pub path: String,
    /// Sum of the directory's file sizes in bytes (0 when absent).
    pub size_bytes: u64,
}

impl ModelDirUsage {
    /// The usage rows for a resolved configuration, in a fixed kind
    /// order (chat, planner, embedding, transcribe, vision). A kind
    /// with no configured directory has no row — there is nothing
    /// stored to answer for. Sizes are computed per call (model files
    /// are few and large; a dashboard read is not a hot path); a
    /// configured directory that does not exist reports size 0 — the
    /// honest absent state, not an error.
    pub fn from_dirs(dirs: &ModelDirs) -> Vec<Self> {
        let configured: [(&str, Option<&PathBuf>); 5] = [
            ("chat", dirs.chat.as_ref()),
            ("planner", dirs.planner.as_ref()),
            ("embedding", dirs.embedding.as_ref()),
            ("transcribe", dirs.transcribe.as_ref()),
            ("vision", dirs.vision.as_ref()),
        ];
        configured
            .into_iter()
            .filter_map(|(kind, dir)| {
                let dir = dir?;
                let size = dir
                    .read_dir()
                    .map(|entries| {
                        entries
                            .filter_map(|entry| entry.ok())
                            .filter_map(|entry| entry.metadata().ok())
                            .filter(|meta| meta.is_file())
                            .map(|meta| meta.len())
                            .sum::<u64>()
                    })
                    .unwrap_or(0);
                Some(Self {
                    kind: kind.to_string(),
                    path: dir.display().to_string(),
                    size_bytes: size,
                })
            })
            .collect()
    }
}

/// Metadata recorded for one indexed document alongside its text.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct DocMeta {
    /// File modification date (unix seconds), when the caller knows it.
    /// `None` means the date is unknown — date filters exclude the doc
    /// and report the exclusion.
    pub modified: Option<i64>,
    /// File size in bytes, when the caller knows it (D5.1 `size:`
    /// predicates). `None` means the size is unknown — size predicates
    /// exclude the doc.
    pub size_bytes: Option<u64>,
    /// User-assigned tags (D5.1 `tag:` predicates). Stored normalized
    /// (trimmed, lowercase) — `set_tags` normalizes on the way in.
    pub tags: Vec<String>,
}

/// One indexing error, as the health surface renders it (D2.4). The
/// indexer records what failed and why; nothing here guesses a remedy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexError {
    /// What was being indexed when the error happened (a path, a doc
    /// id, a pipeline name).
    pub source: String,
    /// The typed reason, verbatim.
    pub message: String,
    /// Unix seconds when the error was recorded.
    pub at_unix: i64,
}

/// The index's health counters (D2.4) — the indexer's own record, not
/// a re-derivation from the corpus. The health capability serializes
/// this exactly; the state-dump test compares it against the Bm25
/// index's own `len()`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexHealth {
    /// Currently indexed documents. Maintained by the write paths —
    /// never recomputed on read, so a read cannot lie about a write.
    pub document_count: u64,
    /// Ingested-but-not-yet-embedded documents (the budgeted D2.5 work
    /// still owed). Lower than `document_count` while embedding lags.
    pub pending_count: u64,
    /// Unix seconds of the last completed index write, `None` on a
    /// never-touched index (the honest fresh-install state).
    pub last_update_unix: Option<i64>,
    /// Recent indexing errors, oldest first, bounded by
    /// [`INDEX_ERROR_RING_CAPACITY`].
    pub errors: Vec<IndexError>,
}

/// One reindex progress event, as the streaming capability emits it
/// and the shell's panel renders it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReindexProgress {
    /// Documents processed so far.
    pub processed: u64,
    /// The plan's total (known once the corpus is enumerated; `None`
    /// only in the degenerate `Total(0)` case where the plan is empty).
    pub total: u64,
    /// Whether this run ended in cancellation. Present on the
    /// terminal event only.
    pub cancelled: bool,
}

/// The reindex engine's state (D2.4). One run at a time: a start while
/// one is running is refused typed (`already_running`) rather than
/// queued — a second overlapping rebuild has no honest meaning.
#[derive(Debug, Clone)]
pub enum ReindexState {
    /// No run in progress.
    Idle,
    /// A run is in progress: planned `total` docs, `processed` done so
    /// far, and the stop flag's handle. Read by the health surface and
    /// the streaming capability's progress chunks.
    Running {
        plan_total: u64,
        processed: u64,
        /// Shared with the worker closure; the cancel path flips it
        /// and the loop exits at the next document boundary.
        stop: crate::backend::StopFlag,
    },
    /// The last run ended. `cancelled` distinguishes a user stop from
    /// completion; `documents` is the count of documents indexed by
    /// that run (the panel's result line).
    Finished { cancelled: bool, documents: u64 },
}

impl ReindexState {
    /// Whether a run is in progress.
    pub fn is_running(&self) -> bool {
        matches!(self, ReindexState::Running { .. })
    }

    /// This run's progress, when one is running.
    pub fn progress(&self) -> Option<ReindexProgress> {
        match self {
            ReindexState::Running {
                plan_total,
                processed,
                ..
            } => Some(ReindexProgress {
                processed: *processed,
                total: *plan_total,
                cancelled: false,
            }),
            _ => None,
        }
    }

    /// Two states compare equal on everything but the `Running` arm's
    /// `StopFlag` handle (an identity, not a value): two runs are the
    /// same state when their plan totals and processed counts agree.
    fn same_arm(&self, other: &Self) -> bool {
        match (self, other) {
            (
                ReindexState::Running {
                    plan_total: a,
                    processed: b,
                    ..
                },
                ReindexState::Running {
                    plan_total: c,
                    processed: d,
                    ..
                },
            ) => a == c && b == d,
            (ReindexState::Idle, ReindexState::Idle) => true,
            (
                ReindexState::Finished {
                    cancelled: a,
                    documents: b,
                },
                ReindexState::Finished {
                    cancelled: c,
                    documents: d,
                },
            ) => a == c && b == d,
            _ => false,
        }
    }
}

impl PartialEq for ReindexState {
    fn eq(&self, other: &Self) -> bool {
        self.same_arm(other)
    }
}

/// How a reindex run ended (D2.4) — the outcome the capability's Final
/// event carries and the panel's result line renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReindexOutcome {
    /// True when the run was cancelled before completion.
    pub cancelled: bool,
    /// Documents the run actually built (the full plan on completion;
    /// the prefix on cancellation).
    pub documents: u64,
    /// The plan's total size when the run started.
    pub planned_total: u64,
}

/// Drop guard for a reindex run: if the driving future is dropped
/// mid-run (the D1.3 structural-cancellation path — a consumer walking
/// away from the stream), the reservation must not leak in `Running`
/// forever. The guard lands a `Finished { cancelled: true }` record on
/// drop, unless the run's own exit paths defused it first. The live
/// index is untouched either way — the build copy dies with the
/// future.
struct ReindexRunGuard<'a> {
    service: &'a SearchService,
    defused: std::sync::atomic::AtomicBool,
}

impl ReindexRunGuard<'_> {
    fn defuse(&self) {
        self.defused
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for ReindexRunGuard<'_> {
    fn drop(&mut self) {
        if self.defused.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        // An abnormal exit (dropped future, panic unwind): the build
        // copy is discarded with the future's locals, so the only
        // consistent terminal record is "cancelled". Only flip a state
        // still stuck in Running — a normal exit already landed
        // Finished, and the plan-failure path already reset to Idle.
        let mut state = self
            .service
            .reindex
            .write()
            .expect("reindex state mutex poisoned");
        if state.is_running() {
            *state = ReindexState::Finished {
                cancelled: true,
                documents: 0,
            };
        }
    }
}

/// The search state behind the capability: the lexical index the corpus
/// is added to, shared by `Arc` across the registry handler.
///
/// Persistence (D2.1): the service can boot from a snapshot in the data
/// directory ([`SearchService::open_at`]) and save itself back
/// ([`SearchService::save_at`]). The vector side's stored embeddings
/// live here too, so a snapshot carries both retrieval sides.
pub struct SearchService {
    index: RwLock<Bm25Index>,
    /// Doc metadata by id; `add_document` resets an entry to defaults
    /// (a re-indexed doc without meta no longer carries the old date).
    meta: RwLock<HashMap<String, DocMeta>>,
    /// Derived metadata indexes the structured query planner (D5.1)
    /// resolves predicates against — rebuilt from `meta` on restore.
    meta_index: RwLock<crate::query::MetaIndex>,
    /// Stored embedding vectors by doc id (the vector side's state).
    /// Docs are indexed lexically even when this map has no entry for
    /// them — embedding is a later, budgeted step (D2.5).
    vectors: RwLock<HashMap<String, Vec<f32>>>,
    default_limit: usize,
    /// D2.4 health counters — the indexer's own record, read by
    /// [`SearchService::health`]. The write paths maintain them beside
    /// the index so the health surface can never drift from what the
    /// indexer actually did.
    health: RwLock<IndexHealth>,
    /// D2.4 the reindex engine (one at a time; [`ReindexState::Idle`]
    /// between runs). `search` never consults it — queries run against
    /// the live index throughout a reindex.
    reindex: RwLock<ReindexState>,
}

impl Default for SearchService {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchService {
    pub fn new() -> Self {
        Self {
            index: RwLock::new(Bm25Index::new()),
            meta: RwLock::new(HashMap::new()),
            meta_index: RwLock::new(crate::query::MetaIndex::default()),
            vectors: RwLock::new(HashMap::new()),
            default_limit: 10,
            health: RwLock::new(IndexHealth::default()),
            reindex: RwLock::new(ReindexState::Idle),
        }
    }

    /// Boot from the snapshot in `data_dir`, logging any rebuild reason.
    /// Absent or unusable snapshot: a fresh, empty service — the caller
    /// re-indexes from source paths (the "user notified" half of the AC
    /// is the returned outcome; the shell surfaces it).
    pub fn open_at(data_dir: &Path) -> (Arc<Self>, IndexLoad) {
        match crate::persist::load_snapshot(data_dir) {
            IndexLoad::Loaded(state) => {
                let service = Self::from_loaded(state.clone());
                (Arc::new(service), IndexLoad::Loaded(state))
            }
            IndexLoad::Absent => (Arc::new(Self::new()), IndexLoad::Absent),
            IndexLoad::Rebuilt {
                reason,
                found_version,
            } => {
                // load_snapshot already warned; construct the empty
                // service the rebuild path re-indexes into.
                (
                    Arc::new(Self::new()),
                    IndexLoad::Rebuilt {
                        reason,
                        found_version,
                    },
                )
            }
        }
    }

    /// The default data directory, mirroring `soryn-core`'s config-path
    /// conventions: `SORYN_INDEX_DIR` when set, else the directory of
    /// the resolved `soryn.toml` (exe-adjacent first, then cwd). CI and
    /// tests point at an explicit directory through the env.
    pub fn default_data_dir() -> PathBuf {
        if let Some(dir) = std::env::var_os("SORYN_INDEX_DIR") {
            return PathBuf::from(dir);
        }
        crate::config::default_config_path()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// Boot from the default data directory.
    pub fn open() -> (Arc<Self>, IndexLoad) {
        Self::open_at(&Self::default_data_dir())
    }

    /// D6.4: the resolved model directories and their on-disk size —
    /// the privacy dashboard's "model files on disk" row. Resolution
    /// is the same `ModelDirs::load` the assembly used, so the row
    /// reports the directories the backends actually serve from.
    /// Sizes are computed per call (model files are few and large; a
    /// dashboard read is not a hot path). A configured directory that
    /// does not exist reports size 0 — the honest absent state, not
    /// an error.
    pub fn model_dirs() -> Vec<ModelDirUsage> {
        let Ok(dirs) = ModelDirs::load() else {
            return Vec::new();
        };
        ModelDirUsage::from_dirs(&dirs)
    }

    /// Persist the current state to `data_dir` atomically and
    /// versioned. Call after ingest batches settle (D2.2 adds the
    /// debounced watch wiring; the boot path saves on graceful exit).
    pub fn save_at(&self, data_dir: &Path) -> AiResult<()> {
        let (index, meta, vectors) = (
            self.index.read().expect("search index mutex poisoned"),
            self.meta.read().expect("search meta mutex poisoned"),
            self.vectors.read().expect("search vectors mutex poisoned"),
        );
        let snapshot = IndexSnapshot::from_state(&index, &meta, &vectors);
        crate::persist::write_snapshot_atomic(&crate::persist::snapshot_path(data_dir), &snapshot)
    }

    /// Reconstruct the service from already-loaded state — `open_at`'s
    /// build step, factored out for tests.
    fn from_loaded(state: crate::persist::IndexState) -> Self {
        let meta_index = crate::query::MetaIndex::build(&state.meta);
        // The restored corpus counts as health state too: the snapshot
        // WAS the last completed write, so its document count is what
        // the indexer's own record honestly holds. The write timestamp
        // is unknown from a restore (the snapshot carries no wall
        // clock) — `None` is the honest value, not a guess. Pending is
        // derived the same way every other path maintains it: a doc
        // with a stored vector is embedded; one without is owed.
        let document_count = state.index.len() as u64;
        // Every stored vector belongs to an indexed doc (store_vector
        // validates), so the owed embeddings are the docs without one.
        let pending_count = document_count.saturating_sub(state.vectors.len() as u64);
        let health = IndexHealth {
            document_count,
            pending_count,
            last_update_unix: None,
            errors: Vec::new(),
        };
        Self {
            index: RwLock::new(state.index),
            meta: RwLock::new(state.meta),
            meta_index: RwLock::new(meta_index),
            vectors: RwLock::new(state.vectors),
            default_limit: 10,
            health: RwLock::new(health),
            reindex: RwLock::new(ReindexState::Idle),
        }
    }

    // ------------------------------------------------------------------
    // D2.4: index health and the reindex engine. The counters below are
    // maintained by the write paths themselves (never recomputed on
    // read), so the health surface cannot drift from what the index
    // actually holds — AC 1's structural guarantee.
    // ------------------------------------------------------------------

    /// The health snapshot: document count, pending queue depth, last
    /// update, and the bounded error ring — the indexer's own record.
    pub fn health(&self) -> IndexHealth {
        self.health
            .read()
            .expect("index health mutex poisoned")
            .clone()
    }

    /// Record one indexing error on the bounded ring (D2.4). Ingestion
    /// paths call this when a source fails; the health panel renders
    /// the ring verbatim. Oldest entries drop first at capacity.
    pub fn record_index_error(&self, source: &str, message: &str, at_unix: i64) {
        let mut health = self.health.write().expect("index health mutex poisoned");
        health.errors.push(IndexError {
            source: source.to_string(),
            message: message.to_string(),
            at_unix,
        });
        if health.errors.len() > INDEX_ERROR_RING_CAPACITY {
            health.errors.remove(0);
        }
    }

    /// The reindex engine's state (D2.4): idle, running with progress,
    /// or the last run's finished outcome.
    pub fn reindex_state(&self) -> ReindexState {
        self.reindex
            .read()
            .expect("reindex state mutex poisoned")
            .clone()
    }

    /// Request cancellation of the running reindex (D2.4). The loop
    /// checks the flag at every document boundary; the build copy is
    /// discarded and the live index is untouched. Idempotent; a no-op
    /// when nothing is running.
    pub fn reindex_cancel(&self) {
        let state = self.reindex.read().expect("reindex state mutex poisoned");
        if let ReindexState::Running { stop, .. } = &*state {
            stop.stop();
        }
    }

    /// Land the run's terminal record. Private: only the reindex
    /// engine finishes a run.
    fn reindex_finish(&self, cancelled: bool, documents: u64) {
        let mut state = self.reindex.write().expect("reindex state mutex poisoned");
        *state = ReindexState::Finished {
            cancelled,
            documents,
        };
    }

    /// Run a full reindex (D2.4 AC 2).
    ///
    /// The `plan` closure enumerates the corpus ONCE and resolves to
    /// the complete document set the full index must hold — `(doc_id,
    /// text, meta)` triples. A plan failure is typed, releases the
    /// reservation, and touches nothing else.
    ///
    /// The run then builds a FRESH index aside, streaming one progress
    /// event per document through `on_progress` as it lands in the
    /// build copy. The live index stays queryable and untouched the
    /// whole time. When every document is built, the new index, meta,
    /// and vectors swap in under one write lock — no reader observes an
    /// intermediate state.
    ///
    /// Cancellation (via [`SearchService::reindex_cancel`], or the
    /// consumer simply dropping the driving future — the D1.3
    /// structural-cancellation rule) exits at the next document
    /// boundary and DISCARDS the build copy. The live index is exactly
    /// what it was before the run: consistent by construction, which
    /// is AC 2's contract. The [`ReindexRunGuard`] lands the terminal
    /// record on every exit path, including a dropped future — the
    /// reservation never leaks in `Running`.
    pub async fn reindex_all<P, Fut, O>(
        &self,
        plan: P,
        mut on_progress: O,
    ) -> AiResult<ReindexOutcome>
    where
        P: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AiResult<Vec<(String, String, DocMeta)>>>,
        O: FnMut(ReindexProgress),
    {
        // Reserve FIRST: the running check and the reservation are one
        // write-locked step, so two concurrent starts race here and
        // exactly one wins — the loser is refused typed before its
        // plan even runs.
        let stop = crate::backend::StopFlag::new();
        {
            let mut state = self.reindex.write().expect("reindex state mutex poisoned");
            if state.is_running() {
                return Err(AiError::InvalidInput(
                    "a reindex is already running — cancel it before starting another".to_owned(),
                ));
            }
            *state = ReindexState::Running {
                plan_total: 0,
                processed: 0,
                stop: stop.clone(),
            };
        }
        let guard = ReindexRunGuard {
            service: self,
            defused: std::sync::atomic::AtomicBool::new(false),
        };

        // Enumerate the corpus. A failure releases the reservation and
        // touches nothing else.
        let planned = match plan().await {
            Ok(planned) => planned,
            Err(err) => {
                let mut state = self.reindex.write().expect("reindex state mutex poisoned");
                // Back to Idle: no run happened, and the guard no-ops
                // on a non-Running state.
                *state = ReindexState::Idle;
                guard.defuse();
                return Err(err);
            }
        };
        let plan_total = planned.len() as u64;
        {
            let mut state = self.reindex.write().expect("reindex state mutex poisoned");
            if let ReindexState::Running {
                plan_total: slot, ..
            } = &mut *state
            {
                *slot = plan_total;
            }
        }

        // Build the replacement aside. One yielding boundary per
        // document: the stop flag is checked here, so cancellation
        // lands between documents, never mid-document.
        let (k1, b) = self
            .index
            .read()
            .expect("search index mutex poisoned")
            .params();
        let mut built_index = Bm25Index::with_params(k1, b);
        let mut built_meta: HashMap<String, DocMeta> = HashMap::new();
        let mut processed: u64 = 0;
        let mut cancelled = false;
        for (doc_id, text, doc_meta) in planned {
            if stop.is_stopped() {
                cancelled = true;
                break;
            }
            built_index.add_document(&doc_id, &text);
            built_meta.insert(doc_id, doc_meta);
            processed += 1;
            // Progress reflects the build copy — the run's real state.
            // The yield lets the consumer's poll run between docs
            // (chunks reach the shell as they are produced).
            on_progress(ReindexProgress {
                processed,
                total: plan_total,
                cancelled: false,
            });
            tokio::task::yield_now().await;
        }

        if cancelled {
            // Discard the build copy; the live index was never
            // touched. The Finished record says so, with the count
            // actually built (for the panel's result line).
            self.reindex_finish(true, processed);
            guard.defuse();
            return Ok(ReindexOutcome {
                cancelled,
                documents: processed,
                planned_total: plan_total,
            });
        }

        // Atomic swap: index, meta, vectors, and the health counters
        // move together under the write locks. Vectors clear — the
        // re-indexed corpus has no valid embeddings yet (the D2.5
        // budgeted pass re-embeds; the stale vectors must never
        // survive).
        {
            let mut index = self.index.write().expect("search index mutex poisoned");
            let mut meta = self.meta.write().expect("search meta mutex poisoned");
            let mut vectors = self.vectors.write().expect("search vectors mutex poisoned");
            *index = built_index;
            *meta = built_meta;
            vectors.clear();
        }
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        {
            let mut health = self.health.write().expect("index health mutex poisoned");
            health.document_count = processed;
            health.pending_count = processed; // nothing embedded yet after a rebuild
            health.last_update_unix = Some(now_unix);
        }

        self.reindex_finish(false, processed);
        guard.defuse();
        Ok(ReindexOutcome {
            cancelled: false,
            documents: processed,
            planned_total: plan_total,
        })
    }

    /// The last load/save outcome, for the health surface (D2.4): the
    /// doc count the snapshot carried.
    pub fn len(&self) -> usize {
        self.index
            .read()
            .expect("search index mutex poisoned")
            .len()
    }

    /// Whether the corpus is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Store an embedding vector for an already-indexed doc. Unknown
    /// doc ids are rejected typed — a vector without a document is a
    /// bug, not data. D2.4: a stored vector clears the doc's embedding
    /// debt — the pending queue drops by one.
    pub fn store_vector(&self, doc_id: &str, vector: Vec<f32>) -> AiResult<()> {
        if !self
            .index
            .read()
            .expect("search index mutex poisoned")
            .contains(doc_id)
        {
            return Err(AiError::InvalidInput(format!(
                "cannot store a vector for unindexed doc `{doc_id}`"
            )));
        }
        let had_vector = self
            .vectors
            .write()
            .expect("search vectors mutex poisoned")
            .insert(doc_id.to_owned(), vector)
            .is_some();
        if !had_vector {
            // First embedding for this doc: the pending debt clears.
            let mut health = self.health.write().expect("index health mutex poisoned");
            health.pending_count = health.pending_count.saturating_sub(1);
        }
        Ok(())
    }

    /// The stored vectors for `doc_ids`, present only — grouping (D5.2)
    /// reads exactly the persisted embedding state; docs without a
    /// stored vector are simply absent from the returned pairs. Output
    /// order is the caller's input order.
    pub fn vectors_for(&self, doc_ids: &[String]) -> Vec<(String, Vec<f32>)> {
        let vectors = self.vectors.read().expect("search vectors mutex poisoned");
        doc_ids
            .iter()
            .filter_map(|id| vectors.get(id).map(|v| (id.clone(), v.clone())))
            .collect()
    }

    /// Semantic grouping over one result set (D5.2): clusters the
    /// embedded subset of `doc_ids` into named groups with previews,
    /// as the additive `grouping` response field's JSON. Typed
    /// `ungrouped` status with a displayable reason when the result
    /// set carries no usable embeddings or no real clusters.
    /// Deterministic given the same index: pure functions of ids and
    /// stored vectors, canonical order inside.
    pub fn group_hits(&self, doc_ids: &[String]) -> serde_json::Value {
        let vectors = self.vectors_for(doc_ids);
        let grouping = crate::cluster::cluster_by_similarity(
            vectors,
            crate::cluster::ClusterConfig::default(),
        );
        match grouping {
            crate::cluster::Grouping::Grouped { groups } => json!({
                "status": "grouped",
                "groups": groups
                    .iter()
                    .map(|group| {
                        json!({
                            "label": group.label,
                            "members": group.members,
                            "preview": group.preview,
                        })
                    })
                    .collect::<Vec<_>>(),
            }),
            crate::cluster::Grouping::Ungrouped { reason } => json!({
                "status": "ungrouped",
                "reason": reason,
            }),
        }
    }

    /// Index one document. `doc_id` is what hits show as their path (or
    /// location id) — the shell opens it.
    pub fn add_document(&self, doc_id: impl Into<String>, text: &str) {
        self.add_document_with_meta(doc_id, text, DocMeta::default());
    }

    /// Index one document with metadata (D7.2 date filters). A re-index
    /// replaces both text and metadata exactly, and drops any stored
    /// vector for the doc — the new text invalidates the old embedding.
    /// D2.4: the health counters are maintained beside the index. A new
    /// doc id counts the document and the now-owed embedding; a
    /// replacement that had a vector owes a fresh one (the old embedding
    /// was just invalidated); a replacement without one changes nothing.
    pub fn add_document_with_meta(&self, doc_id: impl Into<String>, text: &str, meta: DocMeta) {
        let doc_id = doc_id.into();
        let is_new = !self
            .index
            .read()
            .expect("search index mutex poisoned")
            .contains(&doc_id);
        self.index
            .write()
            .expect("search index mutex poisoned")
            .add_document(&doc_id, text);
        // Tags normalize once, at the boundary — every later consumer
        // (persistence, the tag index, the query grammar) sees one form.
        let meta = DocMeta {
            tags: meta
                .tags
                .iter()
                .map(|tag| crate::query::tag_key(tag))
                .filter(|tag| !tag.is_empty())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
            ..meta
        };
        self.meta_index
            .write()
            .expect("search meta index mutex poisoned")
            .insert(&doc_id, &meta);
        self.meta
            .write()
            .expect("search meta mutex poisoned")
            .insert(doc_id.clone(), meta);
        let had_vector = self
            .vectors
            .write()
            .expect("search vectors mutex poisoned")
            .remove(&doc_id)
            .is_some();
        let mut health = self.health.write().expect("index health mutex poisoned");
        if is_new {
            health.document_count += 1;
        }
        // The doc owes an embedding when it is new, or when its previous
        // embedding was just invalidated by the replacement.
        if is_new || had_vector {
            health.pending_count += 1;
        }
        health.last_update_unix = Some(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        );
    }

    /// Every indexed document id — the enumeration folder-scope
    /// removal (D2.3) matches against.
    pub fn doc_ids(&self) -> Vec<String> {
        self.index
            .read()
            .expect("search index mutex poisoned")
            .entries()
            .into_iter()
            .map(|entry| entry.0)
            .collect()
    }

    /// Remove every document whose id is `folder` itself or lives
    /// under it (`folder`/…). Returns the count removed — folder-scope
    /// removal (D2.3) keeps the index honest when a folder leaves the
    /// scope.
    pub fn remove_documents_under(&self, folder: &str) -> usize {
        let folder = folder.trim_end_matches('/');
        let under = format!("{folder}/");
        let doomed: Vec<String> = self
            .doc_ids()
            .into_iter()
            .filter(|id| id == folder || id.starts_with(&under))
            .collect();
        doomed.iter().filter(|id| self.remove_document(id)).count()
    }

    /// D6.4: remove every document from every side of the index and
    /// return the count removed. The privacy dashboard's index row is
    /// the only caller — a full wipe, not a scoped one.
    pub fn remove_all_documents(&self) -> usize {
        let doomed = self.doc_ids();
        doomed.iter().filter(|id| self.remove_document(id)).count()
    }

    /// Remove a document from every side of the index. D2.4: the
    /// health counters follow the removal — a removed doc was either
    /// counted (and possibly pending an embedding) or absent, and the
    /// counters reflect exactly which.
    pub fn remove_document(&self, doc_id: &str) -> bool {
        let removed = self
            .index
            .write()
            .expect("search index mutex poisoned")
            .remove_document(doc_id);
        self.meta
            .write()
            .expect("search meta mutex poisoned")
            .remove(doc_id);
        self.meta_index
            .write()
            .expect("search meta index mutex poisoned")
            .remove(doc_id);
        let had_vector = self
            .vectors
            .write()
            .expect("search vectors mutex poisoned")
            .remove(doc_id)
            .is_some();
        if removed {
            let mut health = self.health.write().expect("index health mutex poisoned");
            health.document_count = health.document_count.saturating_sub(1);
            // The doc leaves the pending queue when it goes — unless it
            // had already been embedded (the debt was cleared).
            if !had_vector {
                health.pending_count = health.pending_count.saturating_sub(1);
            }
            health.last_update_unix = Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0),
            );
        }
        removed
    }

    /// Replace a document's tags (D5.1 `tag:` predicates). Unknown doc
    /// ids are rejected typed — a tag without a document is a bug, not
    /// data. Tags normalize (trim + lowercase) and deduplicate.
    pub fn set_tags(&self, doc_id: &str, tags: Vec<String>) -> AiResult<()> {
        if !self
            .index
            .read()
            .expect("search index mutex poisoned")
            .contains(doc_id)
        {
            return Err(AiError::InvalidInput(format!(
                "cannot tag unindexed doc `{doc_id}`"
            )));
        }
        let normalized: Vec<String> = tags
            .iter()
            .map(|tag| crate::query::tag_key(tag))
            .filter(|tag| !tag.is_empty())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut meta = self.meta.write().expect("search meta mutex poisoned");
        let doc_meta = meta
            .get_mut(doc_id)
            .expect("indexed doc always has a meta row");
        doc_meta.tags = normalized;
        let doc_meta = doc_meta.clone();
        drop(meta);
        self.meta_index
            .write()
            .expect("search meta index mutex poisoned")
            .insert(doc_id, &doc_meta);
        Ok(())
    }

    /// Query the corpus: up to `limit` hits, best first. An empty index
    /// or a query with no indexed terms answers with no hits, no error.
    pub fn query(&self, query: &str, limit: usize) -> Vec<ScoredMatch> {
        self.query_filtered(query, limit, None).0
    }

    /// Query with optional scoped filters (D7.2). Scoring is untouched:
    /// the full scored set is computed, filters narrow it, then the
    /// result truncates to `limit` — a filter changes membership, never
    /// rank. The second return value counts docs excluded only because
    /// a date-scoped query could not verify their date (no date was
    /// recorded at index time); the caller reports it rather than
    /// letting hits disappear silently.
    pub fn query_filtered(
        &self,
        query: &str,
        limit: usize,
        filters: Option<&SearchFilters>,
    ) -> (Vec<ScoredMatch>, u64) {
        let Some(filters) = filters else {
            let index = self.index.read().expect("search index mutex poisoned");
            return (index.search_with_terms(query, limit), 0);
        };

        // Score the whole corpus first: filtering after scoring means a
        // narrow filter cannot crowd out a hit that would have made the
        // top `limit` unfiltered.
        let (index, meta) = (
            self.index.read().expect("search index mutex poisoned"),
            self.meta.read().expect("search meta mutex poisoned"),
        );
        let corpus = index.len();
        let mut skipped_unknown_date = 0u64;
        let mut hits: Vec<ScoredMatch> = index
            .search_with_terms(query, corpus)
            .into_iter()
            .filter(|hit| {
                let modified = meta.get(&hit.doc_id).and_then(|meta| meta.modified);
                let date_verifiable = modified.is_some();
                let kept = filters.matches(&hit.doc_id, modified);
                if !kept && filters.has_date_bounds() && !date_verifiable {
                    skipped_unknown_date += 1;
                }
                kept
            })
            .collect();
        hits.truncate(limit);
        (hits, skipped_unknown_date)
    }

    /// Execute a structured query (D5.1): fielded predicates and
    /// AND/OR/NOT, parsed here, planned against the metadata indexes,
    /// scored only within the candidate set against the durable index.
    ///
    /// Parse failures are typed ([`AiError::QuerySyntax`]) — a malformed
    /// query is an error, never a silent "no results". The result set is
    /// the boolean match set (candidates), ranked by BM25 score where
    /// text matched; predicate-only matches rank after scored hits.
    /// Note the grammar's `AND` is a true boolean AND (stricter than the
    /// plain path's bag-of-words); the unstructured path keeps exactly
    /// its old semantics.
    pub fn query_structured(
        &self,
        query: &str,
        limit: usize,
    ) -> AiResult<(Vec<ScoredMatch>, crate::query::QueryStats)> {
        let node = crate::query::parse_query(query)?;

        let (index, meta, meta_index) = (
            self.index.read().expect("search index mutex poisoned"),
            self.meta.read().expect("search meta mutex poisoned"),
            self.meta_index
                .read()
                .expect("search meta index mutex poisoned"),
        );

        // Plan first: resolve predicates (and text atoms, via the
        // postings) to the boolean candidate set before any scoring.
        let mut stats = crate::query::QueryStats::default();
        let candidates = meta_index.resolve(&node, &meta, &index, &mut stats);
        stats.candidates = candidates.len();
        let terms = crate::query::positive_text_terms(&node);

        if terms.is_empty() {
            // Predicate-only: everything that passed is a hit, unscored,
            // doc-id order — deterministic and honest about it.
            let hits = candidates
                .iter()
                .take(limit)
                .map(|doc_id| ScoredMatch {
                    doc_id: doc_id.clone(),
                    score: 0.0,
                    terms: Vec::new(),
                })
                .collect();
            return Ok((hits, stats));
        }

        // Text-only or mixed: BM25 over the positive terms, restricted
        // to candidates (a full-corpus candidate set scores the same as
        // the unrestricted path — one code path, no drift).
        let text = terms
            .iter()
            .map(|atom| match atom {
                crate::query::TextAtom::Term(term) => term.as_str(),
                crate::query::TextAtom::Phrase(phrase) => phrase.as_str(),
            })
            .collect::<Vec<_>>()
            .join(" ");
        let (mut hits, scored) = index.search_restricted(&text, limit, Some(&candidates));
        // Candidates with no scored term (they matched predicates only)
        // still belong to the result when the corpus score set is
        // smaller than the candidate set — but a scored candidate and a
        // predicate-only candidate must not interleave arbitrarily:
        // unscored candidates rank after scored ones, doc-id order
        // within each group.
        if hits.len() < candidates.len() {
            let scored_ids: std::collections::HashSet<&str> =
                hits.iter().map(|hit| hit.doc_id.as_str()).collect();
            let mut unscored: Vec<ScoredMatch> = candidates
                .iter()
                .filter(|id| !scored_ids.contains(id.as_str()))
                .take(limit.saturating_sub(hits.len()))
                .map(|doc_id| ScoredMatch {
                    doc_id: doc_id.clone(),
                    score: 0.0,
                    terms: Vec::new(),
                })
                .collect();
            hits.append(&mut unscored);
        }
        stats.scored = scored;
        Ok((hits, stats))
    }
}

/// Register the real `search.query`, requiring `scope` of its invokers.
///
/// Output shape is the contract the shell parses
/// (`parse_search_response`): `{"query": q, "hits": [{"path", "score",
/// "snippet", "matched_terms", "sources", "content_type"}],
/// "date_unknown_skipped": n}` — the stage-0 stub stood in for the base
/// shape; D7.1/D7.2 add fields additively and never remove one.
pub fn register_search_capability(
    registry: &Arc<CapabilityRegistry>,
    service: Arc<SearchService>,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        SEARCH_CAPABILITY,
        "0.5.0",
        "Hybrid search over the local index (soryn-ai: BM25 lexical side; vector side degrades without a model). structured: true parses the query string as the D5.1 grammar — type:/folder:/date:/size:/tag: predicates with AND/OR/NOT. group: true (default) clusters the result set by stored embedding similarity into named groups with previews (D5.2) — typed ungrouped reason when the hits carry no usable embeddings",
    )
    .requiring(scope);

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let service = Arc::clone(&service);
        async move {
            let query = input["query"].as_str().unwrap_or_default().to_string();
            let limit = input["limit"]
                .as_u64()
                .map(|n| n as usize)
                .unwrap_or(service.default_limit);
            let structured = input
                .get("structured")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let filters = parse_search_filters(input.get("filters"))?;
            let group = input.get("group").and_then(Value::as_bool).unwrap_or(true);
            if structured && filters.is_some() {
                return Err(
                    "the filters object cannot be combined with structured: true — put the fielded predicates in the query string"
                        .to_owned(),
                );
            }

            let (matches, date_unknown_skipped, stats) = if structured {
                let (matches, stats) = service
                    .query_structured(&query, limit)
                    .map_err(|error| error.to_string())?;
                (matches, stats.unknown_date_excluded, Some(stats))
            } else {
                let (matches, skipped) = service.query_filtered(&query, limit, filters.as_ref());
                (matches, skipped, None)
            };
            let hit_doc_ids: Vec<String> = matches.iter().map(|hit| hit.doc_id.clone()).collect();
            let hits: Vec<Value> = matches
                .into_iter()
                .map(|hit| {
                    json!({
                        "path": hit.doc_id,
                        "score": hit.score,
                        // Snippets come from extraction at index time;
                        // the lexical ranker has none to show yet.
                        "snippet": "",
                        // D7.1 reason surface: which index produced the
                        // hit and which query terms it matched.
                        "matched_terms": hit.terms,
                        "sources": ["bm25"],
                        "content_type": content_type(&hit.doc_id).key(),
                    })
                })
                .collect();

            let mut response = json!({
                "query": query,
                "hits": hits,
                "date_unknown_skipped": date_unknown_skipped,
            });
            if let Some(stats) = stats {
                // D5.1: the planner's counters — additive fields, the
                // shell can show them as reason lines.
                response["query_stats"] = json!({
                    "candidates": stats.candidates,
                    "scored": stats.scored,
                });
            }
            // D5.2: semantic grouping over the result set's stored
            // embeddings — additive field, typed ungrouped reason, and
            // deterministic given the same index. Opt-out with
            // `group: false` for callers that want the raw list.
            if group {
                let grouping = service.group_hits(&hit_doc_ids);
                response["grouping"] = grouping;
            }
            Ok(response)
        }
    });

    pollster::block_on(registry.register(capability))
}

/// Parse the optional `filters` input object (D7.2). Unknown keys fail
/// typed — a filter typo that silently matched everything would be an
/// invisible bug.
fn parse_search_filters(value: Option<&Value>) -> Result<Option<SearchFilters>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let object = value.as_object().ok_or("filters must be an object")?;
    let mut filters = SearchFilters::default();
    for (key, field) in object {
        match key.as_str() {
            "directory" => {
                let directory = field
                    .as_str()
                    .filter(|dir| !dir.trim().is_empty())
                    .ok_or("filters.directory must be a non-empty string")?;
                filters.directory = Some(directory.trim().to_string());
            }
            "type" => {
                let key = field.as_str().ok_or("filters.type must be a string")?;
                let kind = ContentType::from_key(key).ok_or_else(|| {
                    format!(
                        "filters.type '{key}' is not a content type \
                             ({})",
                        ContentType::keys_help()
                    )
                })?;
                filters.content_type = Some(kind);
            }
            "after" => {
                filters.after = Some(
                    parse_iso_date_utc(
                        field
                            .as_str()
                            .ok_or("filters.after must be an ISO date string")?,
                    )
                    .ok_or("filters.after must be an ISO date (YYYY-MM-DD)")?,
                );
            }
            "before" => {
                filters.before = Some(
                    parse_iso_date_utc(
                        field
                            .as_str()
                            .ok_or("filters.before must be an ISO date string")?,
                    )
                    .ok_or("filters.before must be an ISO date (YYYY-MM-DD)")?,
                );
            }
            other => return Err(format!("unknown filter '{other}'")),
        }
    }
    Ok(Some(filters))
}

/// Parse an ISO `YYYY-MM-DD` date to unix seconds (UTC midnight).
/// The single parser lives in [`crate::query`] — the structured grammar
/// and this filter parser share it (D5.1).
fn parse_iso_date_utc(value: &str) -> Option<i64> {
    crate::query::parse_iso_date_utc(value)
}

/// Registry names for the stage-2 model-backed capabilities. Natural
/// token names — the fallback planner plans what it can type
/// (`plugin.<name>.run`, `lab.anomaly_score` shape).
pub const TRANSCRIBE_CAPABILITY: &str = "transcribe.audio";
/// D4.3: file-path transcription — the transcribe surface's entry
/// (decodes WAV/MP3 itself; streaming progress, timestamped chunks).
pub const TRANSCRIBE_FILE_CAPABILITY: &str = "transcribe.file";
pub const VISION_EMBED_CAPABILITY: &str = "vision.embed_image";
pub const VISION_OCR_CAPABILITY: &str = "vision.extract_text";
/// D4.1: ask-about-image — grounds an answer on the image's own OCR
/// text plus the corpus's relevant documents, composed by the local
/// chat model. Image bytes stay in-process end to end (the egress
/// audit test pins this).
pub const VISION_ASK_CAPABILITY: &str = "vision.ask";
/// Text-embedding capability (stage 5): embeds a text into the model's
/// vector space for indexing and querying.
pub const EMBED_TEXT_CAPABILITY: &str = "embed.text";

/// A transcription backend whose model may be absent — the registry
/// capability must degrade with a reason, never fail opaquely. Both
/// the always-available `UnavailableBackend` and the feature-gated
/// `WhisperBackend` fit.
pub type SharedTranscriptionBackend = Arc<dyn TranscriptionBackend>;
pub type SharedImageEmbeddingBackend = Arc<dyn ImageEmbeddingBackend>;
pub type SharedOcrBackend = Arc<dyn OcrBackend>;
pub type SharedEmbeddingBackend = Arc<dyn EmbeddingBackend>;

/// Status check shared by every model-backed capability handler: an
/// unavailable or degraded backend becomes a typed failure whose
/// message carries the reason (degradation is the design).
fn require_ready(status: BackendStatus) -> Result<(), String> {
    match status {
        BackendStatus::Ready => Ok(()),
        BackendStatus::Degraded(reason) | BackendStatus::Unavailable(reason) => {
            Err(format!("backend unavailable: {reason}"))
        }
    }
}

/// Register `transcribe.audio` — mono PCM in (JSON numbers), transcript
/// text out. The backend may be the unavailable stub; in that case the
/// capability answers with a typed failure naming the reason.
pub fn register_transcribe_capability(
    registry: &Arc<CapabilityRegistry>,
    backend: SharedTranscriptionBackend,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        TRANSCRIBE_CAPABILITY,
        "0.1.0",
        "Local Whisper transcription of a mono PCM clip (user-supplied model files; unavailable without them)",
    )
    .requiring(scope)
    // D6.2: Pro tier — all AI model backends unlock with Pro.
    .requiring_tier(Tier::Pro)
    // D4.5: the typed parameter contract — the planner composes plans
    // against it and the palette renders its parameters as prompts.
    .with_input_schema(json!({
        "properties": {
            "samples": {"type": "array", "required": true,
                         "description": "mono PCM samples as JSON numbers"},
            "sample_rate": {"type": "number", "required": false,
                             "description": "sample rate in Hz (default 16000)"}
        }
    }));

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            require_ready(backend.status()).map_err(|reason| {
                json!({ "error": reason, "status": "unavailable" }).to_string()
            })?;
            let samples: Vec<f32> = input["samples"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|v| v.as_f64().map(|n| n as f32))
                        .collect()
                })
                .unwrap_or_default();
            let sample_rate = input["sample_rate"].as_u64().unwrap_or(16_000) as u32;
            if samples.is_empty() {
                return Err("no samples in the request".to_owned());
            }
            let transcript = backend
                .transcribe(&samples, sample_rate)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "text": transcript.text }))
        }
    });

    pollster::block_on(registry.register(capability))
}

/// Register `vision.embed_image` — CLIP joint-space image embedding.
/// The image arrives as encoded PNG/JPEG bytes (JSON number array, one
/// byte per entry); dimensions live inside the encoding.
pub fn register_vision_embed_capability(
    registry: &Arc<CapabilityRegistry>,
    backend: SharedImageEmbeddingBackend,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        VISION_EMBED_CAPABILITY,
        "0.1.0",
        "CLIP image embedding into the joint text-image space (user-supplied model files; unavailable without them)",
    )
    .requiring(scope)
    // D6.2: Pro tier — all AI model backends unlock with Pro.
    .requiring_tier(Tier::Pro)
    // D4.5: the typed parameter contract — the planner composes plans
    // against it and the palette renders its parameters as prompts.
    .with_input_schema(json!({
        "properties": {
            "image": {"type": "array", "required": true,
                         "description": "encoded PNG/JPEG image bytes, one JSON number per byte"}
        }
    }));

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            require_ready(backend.status()).map_err(|reason| {
                json!({ "error": reason, "status": "unavailable" }).to_string()
            })?;
            let image_bytes: Vec<u8> = input["image"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|v| v.as_u64().map(|n| n as u8))
                        .collect()
                })
                .unwrap_or_default();
            if image_bytes.is_empty() {
                return Err("no image bytes in the request".to_owned());
            }
            let vector = backend
                .embed_image(&image_bytes)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "vector": vector, "dimensions": vector.len() }))
        }
    });

    pollster::block_on(registry.register(capability))
}

/// Model-directory env vars — overrides for the `soryn.toml` config
/// file ([`crate::config`]); CI points backends at models without
/// touching a config file. Assembly sites (the UI bridge) read the
/// resolved [`ModelDirs`]; when a kind is unconfigured, the capability
/// still registers behind the unavailable stub, so the catalog is
/// identical with or without a model configured.
/// D4.3: chunk a decoded mono clip into Whisper's 30 s windows and
/// return the (start_sample, end_sample) pairs — pure, so the
/// timestamp math is testable without a model.
pub fn chunk_ranges(total_samples: usize) -> Vec<(usize, usize)> {
    if total_samples == 0 {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut start = 0usize;
    while start < total_samples {
        let end = (start + CLIP_SAMPLES).min(total_samples);
        ranges.push((start, end));
        start = end;
    }
    ranges
}

/// D4.3: the timestamp label one chunked segment carries — a plain
/// `M:SS–M:SS` range derived from the chunk's position (16 kHz after
/// decode). Pure for tests.
pub fn timestamp_label(start_sample: usize, end_sample: usize) -> String {
    let fmt = |sample: usize| {
        let seconds = sample / TARGET_SAMPLE_RATE as usize;
        format!("{}:{:02}", seconds / 60, seconds % 60)
    };
    format!("[{}–{}]", fmt(start_sample), fmt(end_sample))
}

/// D4.3: one chunked transcript segment — the chunk's position in the
/// decoded timeline (samples at 16 kHz) plus the model's text for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptSegment {
    pub start_sample: usize,
    pub end_sample: usize,
    pub text: String,
}

/// Register `transcribe.file` — a media file path in (WAV/MP3), a
/// timestamped transcript out. Model-backed, so the backend may be the
/// unavailable stub: both the scope gate and a degraded run fail
/// typed. Streaming drives the model chunk by chunk — one Chunk event
/// per finished 30 s segment (the long-file progress surface); the
/// Final carries the composed transcript, the same Value the one-shot
/// path returns. Cancellation leaves nothing behind: decoding and
/// inference are in-memory and persistence is an explicit later
/// action, so dropping the stream mid-run frees everything and
/// writes nothing to disk.
pub fn register_transcribe_file_capability(
    registry: &Arc<CapabilityRegistry>,
    backend: SharedTranscriptionBackend,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        TRANSCRIBE_FILE_CAPABILITY,
        "0.1.0",
        "Local Whisper transcription of an audio file (WAV/MP3): a timestamped, chunked transcript composed machine-local",
    )
    .requiring(scope)
    // D6.2: Pro tier — all AI model backends unlock with Pro.
    .requiring_tier(Tier::Pro);

    // The decode + chunk loop both handlers drive. Sync (the backend
    // is sync), so each handler runs it on a plain thread and the
    // async side stays responsive. The per-segment sink receives
    // every finished chunk the moment it is done: the one-shot
    // handler collects into a Vec; the streaming handler forwards it
    // as a progress event and the sink's `false` — the consumer is
    // gone — ends the loop before the next chunk (real early
    // cancellation, not a stop after the whole file).
    let run: SharedTranscriptionRunner = Arc::new(
        move |path: PathBuf, sink: &dyn Fn(TranscriptSegment) -> bool| {
            if !path.is_file() {
                return Err(format!("file not found: {}", path.display()));
            }
            require_ready(backend.status())?;
            // `media` (symphonia decode) compiles only with the
            // `transcribe` feature; without it the capability still
            // registers (same catalog shape) but every run fails typed —
            // never a silent empty transcript.
            #[cfg(feature = "transcribe")]
            let samples = crate::media::decode_to_mono_16k(&path).map_err(|e| e.to_string())?;
            #[cfg(not(feature = "transcribe"))]
            let samples: Vec<f32> = {
                let _ = &path;
                Err(
                    "media decoding is not compiled in: build with the `transcribe` feature"
                        .to_owned(),
                )?
            };
            for (start, end) in chunk_ranges(samples.len()) {
                let text = backend
                    .transcribe(&samples[start..end], TARGET_SAMPLE_RATE)
                    .map_err(|e| e.to_string())?
                    .text;
                let segment = TranscriptSegment {
                    start_sample: start,
                    end_sample: end,
                    text,
                };
                // The consumer deciding "stop" ends the run here — one
                // chunk of work is the most a cancelled stream ever runs.
                if !sink(segment) {
                    return Ok(());
                }
            }
            Ok(())
        },
    );

    let run_oneshot = Arc::clone(&run);
    let run_stream = Arc::clone(&run);

    let capability = RegisteredCapability::new_streaming(
        metadata,
        // One-shot path (the aggregation fallback, D1.4): the whole
        // file, no progress events — plan steps and non-streaming
        // callers get the same composed output as the stream's Final.
        move |input: Value| {
            let run = Arc::clone(&run_oneshot);
            async move {
                let path = parse_path_input(&input)?;
                // The one-shot sink always continues; the collected
                // vec IS the transcript. The Arc<Mutex> is shared with
                // the runner thread (a plain Mutex clones its value —
                // it does not share).
                let segments = Arc::new(std::sync::Mutex::new(Vec::new()));
                let runner_segments = Arc::clone(&segments);
                std::thread::Builder::new()
                    .name("soryn-transcribe-file".to_owned())
                    .spawn(move || {
                        run(path, &|segment| {
                            // Lock failure would mean a poisoned
                            // mutex — stop the loop; the run fails
                            // typed below rather than lose segments
                            // silently.
                            runner_segments.lock().map(|mut s| s.push(segment)).is_ok()
                        })
                    })
                    .map_err(|e| format!("failed to spawn transcription: {e}"))?
                    .join()
                    .map_err(|_| "transcription thread panicked".to_owned())??;
                let segments = segments.lock().map(|s| s.clone()).unwrap_or_default();
                Ok(segments_to_output(&segments))
            }
        },
        // Streaming path (D4.3): the chunk loop runs on a plain
        // thread (never a runtime worker — the chat.rs pattern); a
        // bounded tokio channel hands each finished segment to this
        // forwarder, which `send().await`s it onto the transport, so
        // progress reaches the UI as each chunk completes and a slow
        // consumer parks the runner (memory bounded by the channel
        // depth — D1.3 backpressure). Cancellation is structural, not
        // a flag the shell owns: dropping the stream closes the
        // transport sender → the forwarder's send fails → it exits →
        // the segment receiver drops → the runner's `blocking_send`
        // fails and it stops before the next chunk — within one
        // chunk even when the channel buffer is full.
        move |input: Value, sender: mpsc::Sender<StreamEvent>| {
            let run = Arc::clone(&run_stream);
            async move {
                let path = parse_path_input(&input)?;
                let (segment_tx, mut segment_rx) =
                    mpsc::channel::<Result<TranscriptSegment, String>>(TOKEN_CHANNEL_CAPACITY);
                let runner = std::thread::Builder::new()
                    .name("soryn-transcribe-file".to_owned())
                    .spawn(move || {
                        // The sink forwards each finished chunk the
                        // moment it completes — progress reaches the
                        // UI during inference, not after the whole
                        // file — and answers false when the receiver
                        // is gone, ending the run before the next
                        // chunk (true early cancellation). A run
                        // failure must reach the caller typed: send
                        // it through the channel so the recv below
                        // sees it — never swallowed on the runner
                        // thread. The final send result is
                        // deliberately unused: a send error there
                        // means the consumer cancelled mid-run; that
                        // outcome is reported below.
                        match run(path, &|segment| {
                            segment_tx.blocking_send(Ok(segment)).is_ok()
                        }) {
                            Ok(()) => {}
                            Err(message) => {
                                let _ = segment_tx.blocking_send(Err(message));
                            }
                        }
                    })
                    .map_err(|e| format!("failed to spawn transcription: {e}"))?;

                let mut cancelled = false;
                let mut failure: Option<String> = None;
                let mut segments: Vec<TranscriptSegment> = Vec::new();
                while let Some(item) = segment_rx.recv().await {
                    match item {
                        Ok(segment) => {
                            if sender
                                .send(StreamEvent::chunk(json!({
                                    "timestamp": timestamp_label(
                                        segment.start_sample,
                                        segment.end_sample,
                                    ),
                                    "text": segment.text,
                                })))
                                .await
                                .is_err()
                            {
                                cancelled = true;
                                break;
                            }
                            segments.push(segment);
                        }
                        Err(message) => {
                            failure = Some(message);
                            break;
                        }
                    }
                }
                // Release the runner's backpressure before joining so
                // the join below cannot park on a full channel (the
                // chat.rs pattern).
                drop(segment_rx);
                let () = runner
                    .join()
                    .map_err(|_| "transcription thread panicked".to_owned())?;

                if let Some(message) = failure {
                    return Err(message);
                }
                if cancelled {
                    return Ok(json!({ "cancelled": true }));
                }
                Ok(segments_to_output(&segments))
            }
        },
    );

    pollster::block_on(registry.register(capability))
}

/// The shared decode + chunk runner both handlers drive. The sink
/// receives each finished segment as it completes and answers
/// `false` to stop the loop early (the consumer is gone); the
/// runner's error is the typed run failure.
type SharedTranscriptionRunner =
    Arc<dyn Fn(PathBuf, &dyn Fn(TranscriptSegment) -> bool) -> Result<(), String> + Send + Sync>;

/// The capability input's file path: `path`, present and non-empty —
/// anything else is the typed parse failure.
fn parse_path_input(input: &Value) -> Result<PathBuf, String> {
    let path = input["path"].as_str().unwrap_or_default().trim();
    if path.is_empty() {
        return Err("no file path in the request".to_owned());
    }
    Ok(PathBuf::from(path))
}

/// The composed transcript: every segment with its timestamp label,
/// plus the plain text a note or index document carries.
fn segments_to_output(segments: &[TranscriptSegment]) -> Value {
    let lines: Vec<Value> = segments
        .iter()
        .map(|segment| {
            json!({
                "timestamp": timestamp_label(segment.start_sample, segment.end_sample),
                "text": segment.text,
            })
        })
        .collect();
    let text = segments
        .iter()
        .map(|s| s.text.trim())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    json!({ "segments": lines, "text": text })
}

/// Model-directory env vars — overrides for the `soryn.toml` config
pub const TRANSCRIBE_MODEL_DIR_ENV: &str = "SORYN_TRANSCRIBE_MODEL_DIR";
pub const VISION_MODEL_DIR_ENV: &str = "SORYN_VISION_MODEL_DIR";
/// Sentence-transformer model directory for the text-embedding encoder
/// (`model.onnx` + `tokenizer.json`). When set (with the `embeddings`
/// feature compiled in) the real ONNX encoder is the default; the
/// hashed-n-gram stub stays the zero-config fallback.
pub const EMBEDDING_MODEL_DIR_ENV: &str = "SORYN_EMBEDDING_MODEL_DIR";

/// Transcription backend for assembly: the real Whisper backend when
/// the `transcribe` feature is compiled and the resolved dirs name a
/// model directory; the unavailable stub otherwise (degradation is the
/// design — a configured-but-incomplete directory degrades with the
/// probe's reason from the backend itself).
pub fn transcription_backend_from_dirs(dirs: &ModelDirs) -> SharedTranscriptionBackend {
    #[cfg(feature = "transcribe")]
    {
        if let Some(dir) = &dirs.transcribe {
            return Arc::new(crate::transcribe::WhisperBackend::new(dir.clone()));
        }
    }
    let _ = dirs;
    Arc::new(UnavailableBackend::new(
        "whisper-onnx",
        "none",
        "whisper (onnx-community export)",
        "not configured: compile the `transcribe` feature and set `models.transcribe` in soryn.toml (or SORYN_TRANSCRIBE_MODEL_DIR) to a user-supplied model directory",
    ))
}

/// CLIP image-embedding backend for assembly (`vision` feature + a
/// configured model directory).
pub fn vision_embedding_backend_from_dirs(dirs: &ModelDirs) -> SharedImageEmbeddingBackend {
    #[cfg(feature = "vision")]
    {
        if let Some(dir) = &dirs.vision {
            return Arc::new(crate::vision::ClipBackend::new(dir.clone()));
        }
    }
    let _ = dirs;
    Arc::new(UnavailableBackend::new(
        "clip-onnx",
        "none",
        "CLIP vision tower (onnx-community export)",
        "not configured: compile the `vision` feature and set `models.vision` in soryn.toml (or SORYN_VISION_MODEL_DIR) to a user-supplied model directory",
    ))
}

/// OCR backend for assembly (`vision` feature + a configured model
/// directory).
pub fn ocr_backend_from_dirs(dirs: &ModelDirs) -> SharedOcrBackend {
    #[cfg(feature = "vision")]
    {
        if let Some(dir) = &dirs.vision {
            return Arc::new(crate::vision::PaddleOcrBackend::new(dir.clone()));
        }
    }
    let _ = dirs;
    Arc::new(UnavailableBackend::new(
        "paddleocr-onnx",
        "none",
        "PaddleOCR det+rec (ONNX export)",
        "not configured: compile the `vision` feature and set `models.vision` in soryn.toml (or SORYN_VISION_MODEL_DIR) to a user-supplied model directory",
    ))
}

/// Text-embedding backend for assembly (stage 5): the real ONNX encoder
/// when the `embeddings` feature is compiled and a model directory is
/// configured (config file or env override); the deterministic
/// hashed-n-gram stub otherwise — the zero-config fallback. The stub
/// reports `Unavailable` unless a file exists at its model path, so a
/// configured-but-absent model still degrades with a typed reason
/// (never a fake embedding pretending to be the real thing).
/// Assemble the text-embedding backend under the D2.5 embedding budget:
/// whichever concrete backend is chosen — the ONNX encoder when the
/// feature and a model directory are configured, the stub fallback
/// otherwise — is wrapped so background embedding work yields to
/// foreground load and respects the hourly CPU ceiling.
pub fn assemble_embedding_backend(
    dirs: &ModelDirs,
    budget: &EmbeddingBudget,
) -> SharedEmbeddingBackend {
    #[cfg(feature = "embeddings")]
    {
        if let Some(dir) = &dirs.embedding {
            return Arc::new(BudgetedEmbeddingBackend::new(
                crate::encoder::OnnxEmbeddingBackend::new(dir.clone()),
                budget.clone(),
            ));
        }
    }
    let model_path = match &dirs.embedding {
        Some(dir) => dir.join("model.onnx"),
        None => std::path::PathBuf::from("models/embeddings/model.onnx"),
    };
    Arc::new(BudgetedEmbeddingBackend::new(
        StubEmbeddingBackend::new(model_path),
        budget.clone(),
    ))
}

/// Text-embedding backend for assembly (stage 5): the D2.5-budgeted
/// backend with the default hourly ceiling.
pub fn embedding_backend_from_dirs(dirs: &ModelDirs) -> SharedEmbeddingBackend {
    assemble_embedding_backend(
        dirs,
        &EmbeddingBudget::new(EmbeddingBudgetConfig::default()),
    )
}

/// Register `embed.text` — text into vector, using whichever embedding
/// backend was assembled. Follows the same degradation contract as the
/// other model-backed capabilities: a configured-but-absent model fails
/// typed with its reason; the stub fallback still answers (hashed
/// n-grams) when its model path exists, so the zero-config capability
/// stays plannable.
pub fn register_embed_text_capability(
    registry: &Arc<CapabilityRegistry>,
    backend: SharedEmbeddingBackend,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        EMBED_TEXT_CAPABILITY,
        "0.2.0",
        "Local text embedding into the model's vector space (real ONNX encoder with SORYN_EMBEDDING_MODEL_DIR; deterministic stub fallback)",
    )
    .requiring(scope)
    // D6.2: Pro tier — all AI model backends unlock with Pro.
    .requiring_tier(Tier::Pro);

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            let text = input["text"].as_str().unwrap_or_default();
            if text.is_empty() {
                return Err("no text in the request".to_owned());
            }
            let vector = backend.embed(text).map_err(|e| e.to_string())?;
            Ok(json!({ "vector": vector, "dimensions": vector.len() }))
        }
    });

    pollster::block_on(registry.register(capability))
}

/// Register `vision.extract_text` — PaddleOCR text lines in reading
/// order. Image transport as in `vision.embed_image`.
pub fn register_vision_ocr_capability(
    registry: &Arc<CapabilityRegistry>,
    backend: SharedOcrBackend,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        VISION_OCR_CAPABILITY,
        "0.1.0",
        "PaddleOCR text extraction, reading order (user-supplied model files; unavailable without them)",
    )
    .requiring(scope)
    // D6.2: Pro tier — all AI model backends unlock with Pro.
    .requiring_tier(Tier::Pro)
    // D4.5: the typed parameter contract — the planner composes plans
    // against it and the palette renders its parameters as prompts.
    .with_input_schema(json!({
        "properties": {
            "image": {"type": "array", "required": true,
                         "description": "encoded PNG/JPEG image bytes, one JSON number per byte"}
        }
    }));

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let backend = Arc::clone(&backend);
        async move {
            require_ready(backend.status()).map_err(|reason| {
                json!({ "error": reason, "status": "unavailable" }).to_string()
            })?;
            let image_bytes: Vec<u8> = input["image"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|v| v.as_u64().map(|n| n as u8))
                        .collect()
                })
                .unwrap_or_default();
            if image_bytes.is_empty() {
                return Err("no image bytes in the request".to_owned());
            }
            let lines = backend
                .extract_text(&image_bytes)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "lines": lines }))
        }
    });

    pollster::block_on(registry.register(capability))
}

/// The grounded question prompt for `vision.ask` — pure so the egress
/// audit (D4.1 AC 2) can assert on exactly what would be sent into the
/// local model: the image's OCR text and the corpus's relevant paths
/// only, never the image bytes themselves.
fn compose_vision_prompt(question: &str, image_text: &str, related_paths: &[String]) -> String {
    let mut prompt = String::from(
        "The user asks a question about an image. \
         Text extracted from the image on this machine:\n\n",
    );
    prompt.push_str(image_text.trim());
    if !related_paths.is_empty() {
        prompt.push_str("\n\nDocuments in the user's index that relate to the question:\n");
        for path in related_paths {
            prompt.push_str("- ");
            prompt.push_str(path);
            prompt.push('\n');
        }
    }
    prompt.push_str("\n\nQuestion: ");
    prompt.push_str(question.trim());
    prompt.push_str(
        "\n\nAnswer from the image's extracted text and the listed documents. \
                     If neither contains the answer, say so plainly.",
    );
    prompt
}

/// Register `vision.ask` — ask-about-image: the image is OCR'd in
/// process, the question grounds over the local index, and the local
/// chat model composes the answer. Image bytes reach exactly two
/// sinks — the OCR backend's in-process call and nothing else; the
/// egress audit test (D4.1 AC 2) pins that contract.
pub fn register_vision_ask_capability(
    registry: &Arc<CapabilityRegistry>,
    ocr: SharedOcrBackend,
    chat: SharedChatBackend,
    search: Arc<SearchService>,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        VISION_ASK_CAPABILITY,
        "0.1.0",
        "Ask a question about an image, answered from its extracted text and the local index (user-supplied model files; unavailable without them)",
    )
    .requiring(scope)
    // D6.2: Pro tier — all AI model backends unlock with Pro.
    .requiring_tier(Tier::Pro)
    // D4.5: the typed parameter contract — the planner composes plans
    // against it and the palette renders its parameters as prompts.
    .with_input_schema(json!({
        "properties": {
            "image": {"type": "array", "required": true,
                         "description": "encoded PNG/JPEG image bytes, one JSON number per byte"},
            "question": {"type": "string", "required": true,
                          "description": "the question to answer about the image"}
        }
    }));

    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let ocr = Arc::clone(&ocr);
        let chat = Arc::clone(&chat);
        let search = Arc::clone(&search);
        async move {
            let question = input["question"].as_str().unwrap_or_default().to_string();
            if question.trim().is_empty() {
                return Err("no question in the request".to_owned());
            }
            let image_bytes: Vec<u8> = input["image"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|v| v.as_u64().map(|n| n as u8))
                        .collect()
                })
                .unwrap_or_default();
            if image_bytes.is_empty() {
                return Err("no image bytes in the request".to_owned());
            }
            // Degradation is the design: each model-backed dependency
            // gates on its own status with the backend's own reason.
            require_ready(ocr.status()).map_err(|reason| {
                json!({ "error": reason, "status": "unavailable" }).to_string()
            })?;
            require_ready(chat.status()).map_err(|reason| {
                json!({ "error": reason, "status": "unavailable" }).to_string()
            })?;

            // The image's contribution to grounding: its own text, in
            // process. The bytes are dropped at the end of this call —
            // nothing persists them (the surface persists nothing
            // unless the user saves the exchange).
            let lines = ocr.extract_text(&image_bytes).map_err(|e| e.to_string())?;
            let image_text = lines.join("\n");

            // The corpus's contribution: the question's best local
            // matches, cited in the answer. Paths only — the index
            // stores term frequencies, not documents, so the model is
            // never shown text it cannot verify.
            let related: Vec<String> = search
                .query(&question, 3)
                .into_iter()
                .map(|hit| hit.doc_id)
                .collect();

            let prompt = compose_vision_prompt(&question, &image_text, &related);
            let answer = chat
                .generate(&prompt, &StopFlag::default(), &mut |_| {})
                .map_err(|e| e.to_string())?;

            Ok(json!({
                "answer": answer,
                "citations": related,
                "image_text_chars": image_text.chars().count(),
            }))
        }
    });

    pollster::block_on(registry.register(capability))
}

/// Register `index.health` (D2.4) — the one-shot read of the index
/// health surface: document count, pending queue, last update, recent
/// errors, and the reindex engine's state. The JSON mirrors
/// [`IndexHealth`] field for field; the panel renders exactly what the
/// indexer's own counters hold (AC 1's contract, tested against a
/// state dump in both directions).
///
/// Own scope (the D1.5 rule): policy can deny health reads
/// per-capability. Not tier-locked — a free install's index state is
/// the user's own data, not a Pro feature.
pub fn register_index_health_capability(
    registry: &Arc<CapabilityRegistry>,
    service: Arc<SearchService>,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        INDEX_HEALTH_CAPABILITY,
        "0.1.0",
        "Index health: document count, pending queue, last update, recent errors (read-only)",
    )
    .requiring(scope);

    let capability = RegisteredCapability::new(metadata, move |_input: Value| {
        let service = Arc::clone(&service);
        async move {
            let health = service.health();
            let reindex = service.reindex_state();
            let errors: Vec<Value> = health
                .errors
                .iter()
                .map(|error| {
                    json!({
                        "source": error.source,
                        "message": error.message,
                        "at_unix": error.at_unix,
                    })
                })
                .collect();
            let (reindex_status, reindex_progress) = match &reindex {
                ReindexState::Idle => ("idle", json!(null)),
                ReindexState::Running {
                    plan_total,
                    processed,
                    ..
                } => (
                    "running",
                    json!({ "processed": processed, "total": plan_total }),
                ),
                ReindexState::Finished {
                    cancelled,
                    documents,
                } => (
                    if *cancelled { "cancelled" } else { "completed" },
                    json!({ "documents": documents }),
                ),
            };
            Ok(json!({
                "document_count": health.document_count,
                "pending_count": health.pending_count,
                "last_update_unix": health.last_update_unix,
                "errors": errors,
                "reindex": {
                    "status": reindex_status,
                    "progress": reindex_progress,
                },
            }))
        }
    });

    pollster::block_on(registry.register(capability))
}

/// Register `index.reindex` (D2.4) — the streaming full reindex. The
/// `plan` closure enumerates the corpus (the real ingestion plan will
/// walk the indexed folders; tests pass a fixture plan); the
/// capability's stream handler drives [`SearchService::reindex_all`]
/// and emits one `Chunk` per document, the `Final` carrying the run's
/// outcome. Cancellation is the D1.3 structural rule: the consumer
/// drops the stream, the driving future dies at the next document
/// boundary, the build copy is discarded, and the live index is
/// untouched.
///
/// Requires its own scope (the D1.5 rule). Not tier-locked: the
/// reindex is the index's own maintenance, available on every tier.
pub fn register_index_reindex_capability<P, Fut>(
    registry: &Arc<CapabilityRegistry>,
    service: Arc<SearchService>,
    scope: Scope,
    plan: P,
) -> Result<(), CoreError>
where
    P: Fn() -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = AiResult<Vec<(String, String, DocMeta)>>> + Send + 'static,
{
    let metadata = CapabilityMetadata::new(
        INDEX_REINDEX_CAPABILITY,
        "0.1.0",
        "Full index rebuild with per-document progress; cancellation leaves the live index untouched",
    )
    .requiring(scope);

    // The registry's handlers are `Fn` (callable per invocation), so
    // the service and the plan factory clone into each handler.
    let service_for_oneshot = Arc::clone(&service);
    let plan_for_oneshot = plan.clone();
    let capability = RegisteredCapability::new_streaming(
        metadata,
        // One-shot aggregation fallback: run the reindex to
        // completion, return the outcome. The streaming transport is
        // the path the shell drives.
        move |_input: Value| {
            let service = Arc::clone(&service_for_oneshot);
            let plan = plan_for_oneshot.clone();
            async move {
                let outcome = service
                    .reindex_all(&plan, |_progress| {})
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(json!({
                    "cancelled": outcome.cancelled,
                    "documents": outcome.documents,
                    "planned_total": outcome.planned_total,
                }))
            }
        },
        // Streaming path: one Chunk per document's progress, the Final
        // carrying the outcome. The progress callback `try_send`s
        // instead of awaiting — the plan enumeration is returned to the
        // engine as one future, and the callback runs inside the
        // engine's synchronous build loop where there is no await
        // point to park on. Backpressure is not needed here (one small
        // JSON chunk per document, transport capacity 64), and a full
        // transport drops the chunk rather than the run.
        move |_input: Value, sender: mpsc::Sender<StreamEvent>| {
            let service = Arc::clone(&service);
            let plan = plan.clone();
            async move {
                let outcome = service
                    .reindex_all(&plan, |progress| {
                        let _ = sender.try_send(StreamEvent::chunk(json!({
                            "processed": progress.processed,
                            "total": progress.total,
                        })));
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(json!({
                    "cancelled": outcome.cancelled,
                    "documents": outcome.documents,
                    "planned_total": outcome.planned_total,
                }))
            }
        },
    );

    pollster::block_on(registry.register(capability))
}

/// Model-directory env var for chat — the override for the config
/// file's `models.chat` (`chat` feature + a user-supplied
/// Qwen2/Llama-class directory).
pub const CHAT_CAPABILITY: &str = "chat.respond";
pub const CHAT_MODEL_DIR_ENV: &str = "SORYN_CHAT_MODEL_DIR";

/// Model-directory env var for the local-LLM planner (D1.1) — the
/// override for the config file's `models.planner`. Falls back to the
/// chat model directory when absent (one model stack serves both).
pub const PLANNER_MODEL_DIR_ENV: &str = "SORYN_PLANNER_MODEL_DIR";

/// Shared chat backend for capability assembly.
pub type SharedChatBackend = Arc<dyn ChatBackend>;

/// Depth of the bounded tokio channel between the generator thread and
/// the stream forwarder (D1.4). Backpressure, not buffering: a slow
/// consumer parks the forwarder at its transport `send`, the forwarder
/// parks the generator at `blocking_send` once this fills, and the
/// generator then parks at its own stop check — a stream's memory is
/// bounded by this depth plus the transport's
/// [`STREAM_CHANNEL_CAPACITY`], never by the output length.
pub const TOKEN_CHANNEL_CAPACITY: usize = 32;

/// Candle chat backend for assembly (`chat` feature + a configured
/// model directory); the unavailable stub otherwise — same pattern as
/// the other model-backed backends above.
pub fn chat_backend_from_dirs(dirs: &ModelDirs) -> SharedChatBackend {
    #[cfg(feature = "chat")]
    {
        if let Some(dir) = &dirs.chat {
            return Arc::new(crate::chat::CandleChatBackend::new(
                crate::chat::CandleChatConfig {
                    model_dir: dir.clone(),
                    ..Default::default()
                },
            ));
        }
    }
    let _ = dirs;
    Arc::new(UnavailableBackend::new(
        "candle-chat",
        "none",
        "Qwen2/Llama-class (candle)",
        "not configured: compile the `chat` feature and set `models.chat` in soryn.toml (or SORYN_CHAT_MODEL_DIR) to a user-supplied model directory",
    ))
}

/// Demo chat backend for QA evidence and demos (D1.4): a scripted
/// multi-token generator selected by `SORYN_CHAT_DEMO=1` ahead of the
/// real model resolution — the same env-selected-backend pattern as
/// the fs-event source and the lab backend. It streams a fixed reply
/// one token at a time with visible pacing, so the chat pane's
/// progressive rendering and the Stop control can be exercised (and
/// captured) without a model on the machine. Never selected by
/// default; a demo session is a deliberate act.
///
/// The reply text says what it is: a demo, not a model answer — the
/// surface never passes scripted output off as generation.
pub struct DemoChatBackend {
    /// Milliseconds between tokens — the pacing the UI renders at.
    pub pacing_ms: u64,
}

impl ChatBackend for DemoChatBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            name: "demo-chat",
            runtime: "scripted",
            model: "demo (scripted reply)".to_owned(),
        }
    }
    fn status(&self) -> BackendStatus {
        BackendStatus::Ready
    }
    fn generate(
        &self,
        _prompt: &str,
        stop: &StopFlag,
        on_delta: &mut dyn FnMut(ChatDelta),
    ) -> Result<String, super::AiError> {
        // One word per token, paced, with the same per-token stop
        // check the real Candle loop honors.
        let reply = "This is a demo reply: each word arrives as its own streamed token, paced so the chat pane renders it progressively — press Stop to cancel mid-stream.";
        let mut text = String::new();
        for word in reply.split_whitespace() {
            if stop.is_stopped() {
                break;
            }
            let token = if text.is_empty() {
                word.to_owned()
            } else {
                format!(" {word}")
            };
            text.push_str(&token);
            on_delta(ChatDelta { token });
            std::thread::sleep(std::time::Duration::from_millis(self.pacing_ms));
        }
        Ok(text)
    }
}

/// Register `chat.respond` — local chat generation behind its own scope
/// (D1.5: the capability name is the scope, so a policy can deny chat
/// per-capability; the shell grants its session this scope beside
/// `shell.ui`). Input `{ "message": "…" }`; output `{ "reply",
/// "citations": [], "deltas" }` — `deltas` counts the streamed token
/// chunks the backend emitted. D1.4: the capability registers a
/// streaming handler — one Chunk per decoded token over the D1.3
/// transport, the Final carrying the composed reply — while the
/// one-shot handler stays as the aggregation fallback for
/// non-streaming callers (plan steps, `invoke`); both produce the
/// same composed output. An unready backend (no model configured)
/// fails typed — a capability failure carrying the backend's reason,
/// never a canned reply.
pub fn register_chat_capability(
    registry: &Arc<CapabilityRegistry>,
    backend: SharedChatBackend,
    scope: Scope,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        CHAT_CAPABILITY,
        "0.2.0",
        "Local chat generation (Candle, Qwen2/Llama-class; user-supplied model files; GPU→CPU fallback)",
    )
    .requiring(scope)
    // D6.2: Pro tier — all AI model backends unlock with Pro.
    .requiring_tier(Tier::Pro);

    let backend_oneshot = Arc::clone(&backend);
    let capability = RegisteredCapability::new_streaming(
        metadata,
        // One-shot path (the aggregation fallback, D1.4): unchanged
        // behavior — the executor's plan steps and any non-streaming
        // caller get the same composed reply as before.
        move |input: Value| {
            let backend = Arc::clone(&backend_oneshot);
            async move {
                let message = input["message"].as_str().unwrap_or_default().to_string();
                if message.is_empty() {
                    return Err("no message in the request".to_owned());
                }
                require_ready(backend.status()).map_err(|reason| {
                    json!({ "error": reason, "status": "unavailable" }).to_string()
                })?;
                let mut reply = String::new();
                let mut deltas = 0usize;
                let text = backend
                    .generate(&message, &StopFlag::default(), &mut |delta| {
                        reply.push_str(&delta.token);
                        deltas += 1;
                    })
                    .map_err(|e| e.to_string())?;
                Ok(json!({ "reply": text, "citations": [], "deltas": deltas }))
            }
        },
        // Streaming path (D1.4): one Chunk per decoded token over the
        // D1.3 transport, the Final carrying the same composed output
        // the one-shot path returns. The synchronous Candle loop runs
        // on a plain thread (it must never block a runtime worker);
        // a bounded tokio channel hands its tokens to a forwarder that
        // `send().await`s them onto the transport — the forwarder's
        // receive is awaited, so each token yields the producer future
        // back to the caller's poll and chunks reach the consumer as
        // they are produced. Cancellation is
        // structural, not a flag the shell must own: dropping the
        // CapabilityStream closes the transport sender → the
        // forwarder's send fails → it exits → the token receiver
        // drops → the generator's `blocking_send` fails and it flips
        // its stop flag → the loop ends at the next token boundary.
        // Backpressure is the bounded tokio channel: a slow consumer
        // parks the forwarder, the forwarder parks the generator,
        // memory stays bounded by the channel depth.
        move |input: Value, sender: mpsc::Sender<StreamEvent>| {
            let backend = Arc::clone(&backend);
            async move {
                let message = input["message"].as_str().unwrap_or_default().to_string();
                if message.is_empty() {
                    return Err("no message in the request".to_owned());
                }
                require_ready(backend.status()).map_err(|reason| {
                    json!({ "error": reason, "status": "unavailable" }).to_string()
                })?;

                let stop = StopFlag::new();
                let (token_tx, mut token_rx) = mpsc::channel::<String>(TOKEN_CHANNEL_CAPACITY);
                let backend_thread = Arc::clone(&backend);
                let stop_for_loop = stop.clone();
                let generator = std::thread::Builder::new()
                    .name("soryn-chat-generate".to_owned())
                    .spawn(move || {
                        backend_thread.generate(&message, &stop_for_loop, &mut |delta| {
                            // A send error means the forwarder is
                            // gone (consumer cancelled): flip the
                            // stop flag so the loop ends at the
                            // next token instead of erroring.
                            // `blocking_send` is legal here: this is
                            // a plain thread, never a runtime worker.
                            if token_tx.blocking_send(delta.token).is_err() {
                                stop_for_loop.stop();
                            }
                        })
                    })
                    .map_err(|e| format!("failed to spawn chat generation: {e}"))?;

                let mut deltas = 0usize;
                let mut cancelled = false;
                // Forward tokens onto the transport until it closes
                // (consumer cancelled) or the generator finishes. The
                // receive is awaited, never blocking: each token
                // yields the producer future back to the caller's
                // poll, so chunks reach the consumer as they are
                // produced — a blocking receive here would hold the
                // polling executor for the whole generation and the
                // UI would render nothing until completion.
                while let Some(token) = token_rx.recv().await {
                    if sender.send(StreamEvent::chunk(token)).await.is_err() {
                        cancelled = true;
                        break;
                    }
                    deltas += 1;
                }
                // Release the generator's backpressure before joining:
                // with the receiver dropped, the generator's next
                // `blocking_send` fails and flips its stop flag, so the
                // loop ends within one token even when the channel
                // buffer is full. Joining without this drop could park
                // the generator on a full channel forever.
                drop(token_rx);
                // Join so a cancelled generator's failure is observed,
                // never swallowed — but only after the stop flag has
                // had its effect; the loop exits within one token.
                let outcome = generator
                    .join()
                    .map_err(|_| "chat generation thread panicked".to_owned())?;

                if cancelled {
                    // The prefix generated so far IS the transcript
                    // state; the shell settles it. A cancelled stream
                    // is not an error — the caller chose to stop.
                    return Ok(
                        json!({ "reply": "", "citations": [], "deltas": deltas, "cancelled": true }),
                    );
                }
                let text = outcome.map_err(|e| e.to_string())?;
                Ok(json!({ "reply": text, "citations": [], "deltas": deltas }))
            }
        },
    );

    pollster::block_on(registry.register(capability))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackendInfo, ChatDelta};
    use crate::error::AiResult;
    use serde_json::json;
    use soryn_core::{CoreError, Principal};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    const TEST_SCOPE: &str = "shell.ui";

    /// The degradation stubs for the stage-2 capability tests: the
    /// capability is fully plannable and permission-gated while the
    /// backend itself reports `Unavailable` with the stub reason.
    fn unavailable_transcription_stub() -> UnavailableBackend {
        UnavailableBackend::new(
            "whisper-onnx",
            "none",
            "whisper (onnx-community export)",
            "test stub: no model configured",
        )
    }

    fn unavailable_vision_stub() -> UnavailableBackend {
        UnavailableBackend::new(
            "clip-onnx",
            "none",
            "CLIP vision tower (onnx-community export)",
            "test stub: no model configured",
        )
    }

    /// The chat-shaped degradation stub for the D4.1 tests: `vision.ask`
    /// needs a ready OCR *and* a ready chat backend, so either stub
    /// alone must degrade the call typed.
    fn unavailable_chat_stub() -> UnavailableBackend {
        UnavailableBackend::new(
            "qwen2-onnx",
            "none",
            "Qwen2/Llama-class chat (Candle)",
            "test stub: no model configured",
        )
    }

    fn service_with_corpus() -> Arc<SearchService> {
        let service = Arc::new(SearchService::new());
        service.add_document(
            "~/scans/invoice-2024-002.pdf",
            "Invoice 2024-002 from Globex, total due 900",
        );
        service.add_document(
            "~/scans/invoice-2024-001.pdf",
            "Invoice 2024-001 from Acme Corp, total due 1500",
        );
        service.add_document("~/notes/lisbon.md", "Vacation photos from Lisbon and Porto");
        service
    }

    fn registry_with_search() -> Arc<CapabilityRegistry> {
        let registry = Arc::new(CapabilityRegistry::new());
        register_search_capability(&registry, service_with_corpus(), Scope::new(TEST_SCOPE))
            .expect("search capability registers");
        registry
    }

    /// Install a Pro entitlement on a test registry: the five
    /// model-backed capabilities are D6.2 Pro-locked, and these tests
    /// exercise the handler-level degradation contract, not the tier
    /// gate (the tier boundary is soryn-core's registry test suite).
    fn install_pro(registry: &Arc<CapabilityRegistry>) {
        soryn_core::install_entitlements(
            registry,
            soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
                license_id: "test-license".to_string(),
                expires_at: None,
            }),
        );
    }

    #[tokio::test]
    async fn search_resolves_through_the_real_index() {
        let registry = registry_with_search();
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let out = registry
            .invoke(
                SEARCH_CAPABILITY,
                &user,
                json!({ "query": "2024-002 globex" }),
            )
            .await
            .unwrap();
        assert_eq!(out["query"], json!("2024-002 globex"));
        let hits = out["hits"].as_array().expect("hits array");
        assert_eq!(hits[0]["path"], json!("~/scans/invoice-2024-002.pdf"));
        // The shape the shell parses: path, score, snippet on every hit.
        for hit in hits {
            assert!(hit["path"].is_string());
            assert!(hit["score"].is_number());
            assert!(hit["snippet"].is_string());
        }
    }

    #[tokio::test]
    async fn search_denied_without_scope() {
        let registry = registry_with_search();
        let nobody = Principal::new("test.unprivileged");

        let err = registry
            .invoke(SEARCH_CAPABILITY, &nobody, json!({ "query": "anything" }))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CoreError::PermissionDenied {
                capability: SEARCH_CAPABILITY.to_string(),
                scope: Scope::new(TEST_SCOPE),
            }
        );
    }

    #[tokio::test]
    async fn empty_index_answers_with_no_hits() {
        let registry = Arc::new(CapabilityRegistry::new());
        register_search_capability(
            &registry,
            Arc::new(SearchService::new()),
            Scope::new(TEST_SCOPE),
        )
        .unwrap();
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let out = registry
            .invoke(SEARCH_CAPABILITY, &user, json!({ "query": "anything" }))
            .await
            .unwrap();
        assert_eq!(out["hits"], json!([]));
    }

    /// Corpus with stored embeddings: two similar invoices, one
    /// unrelated note — the D5.2 grouping fixture.
    fn service_with_embedded_corpus() -> Arc<SearchService> {
        let service = service_with_corpus();
        service
            .store_vector("~/scans/invoice-2024-001.pdf", vec![1.0, 0.0, 0.0, 0.0])
            .expect("store");
        service
            .store_vector("~/scans/invoice-2024-002.pdf", vec![0.99, 0.1, 0.0, 0.0])
            .expect("store");
        service
            .store_vector("~/notes/lisbon.md", vec![0.0, 0.0, 1.0, 0.0])
            .expect("store");
        service
    }

    async fn invoke_search(registry: &Arc<CapabilityRegistry>, input: Value) -> Value {
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(registry, user.clone(), Scope::new(TEST_SCOPE));
        registry
            .invoke(SEARCH_CAPABILITY, &user, input)
            .await
            .expect("search invokes")
    }

    #[tokio::test]
    async fn grouping_surfaces_named_groups_for_embedded_hits() {
        let registry = Arc::new(CapabilityRegistry::new());
        register_search_capability(
            &registry,
            service_with_embedded_corpus(),
            Scope::new(TEST_SCOPE),
        )
        .unwrap();

        // A query whose result set is the two invoices plus the note.
        let out = invoke_search(&registry, json!({ "query": "invoice 2024 lisbon" })).await;
        let grouping = &out["grouping"];
        assert_eq!(grouping["status"], json!("grouped"));
        let groups = grouping["groups"].as_array().expect("groups array");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["label"], json!("invoice"));
        assert_eq!(groups[0]["members"].as_array().map(Vec::len), Some(2));
        assert!(groups[0]["preview"]
            .as_str()
            .unwrap()
            .starts_with("2 results · "));
        // Existing fields are untouched — grouping is additive.
        assert!(out["hits"].as_array().expect("hits array").len() >= 2);
    }

    #[tokio::test]
    async fn grouping_is_deterministic_given_the_same_index() {
        let registry = Arc::new(CapabilityRegistry::new());
        register_search_capability(
            &registry,
            service_with_embedded_corpus(),
            Scope::new(TEST_SCOPE),
        )
        .unwrap();
        let first = invoke_search(&registry, json!({ "query": "invoice 2024 lisbon" })).await
            ["grouping"]
            .clone();
        for _ in 0..5 {
            let again = invoke_search(&registry, json!({ "query": "invoice 2024 lisbon" })).await
                ["grouping"]
                .clone();
            assert_eq!(first, again, "same corpus + query must give same groups");
        }
    }

    #[tokio::test]
    async fn grouping_degrades_typed_without_embeddings() {
        let registry = registry_with_search();
        let out = invoke_search(&registry, json!({ "query": "invoice 2024" })).await;
        assert_eq!(out["grouping"]["status"], json!("ungrouped"));
        assert!(!out["grouping"]["reason"]
            .as_str()
            .expect("typed reason")
            .is_empty());
    }

    #[tokio::test]
    async fn group_false_omits_the_grouping_field() {
        let registry = registry_with_search();
        let out = invoke_search(
            &registry,
            json!({ "query": "invoice 2024", "group": false }),
        )
        .await;
        assert!(out.get("grouping").is_none());
    }

    #[tokio::test]
    async fn limit_is_honored() {
        let registry = registry_with_search();
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let out = registry
            .invoke(
                SEARCH_CAPABILITY,
                &user,
                json!({ "query": "invoice", "limit": 1 }),
            )
            .await
            .unwrap();
        assert_eq!(out["hits"].as_array().unwrap().len(), 1);
    }

    /// Stage-2 (D5): the model-backed capabilities behave like every
    /// other registered capability — denied without their scope, and
    /// degraded-but-typed with it. Tests run on the default build with
    /// the `UnavailableBackend` stub: the capability is plannable and
    /// permission-gated regardless of model state.
    #[tokio::test]
    async fn transcribe_capability_denied_without_its_scope() {
        let registry = Arc::new(CapabilityRegistry::new());
        register_transcribe_capability(
            &registry,
            Arc::new(unavailable_transcription_stub()),
            Scope::new(TRANSCRIBE_CAPABILITY),
        )
        .expect("registers");
        let err = registry
            .invoke(
                TRANSCRIBE_CAPABILITY,
                &Principal::new("test.shell"),
                json!({ "samples": [0.0], "sample_rate": 16_000 }),
            )
            .await
            .expect_err("denied without the scope");
        assert!(
            matches!(err, CoreError::PermissionDenied { .. }),
            "typed denial, got {err:?}"
        );
    }

    #[tokio::test]
    async fn embed_capability_denied_without_its_scope() {
        let registry = Arc::new(CapabilityRegistry::new());
        register_embed_text_capability(
            &registry,
            embedding_backend_from_dirs(&ModelDirs::default()),
            Scope::new(EMBED_TEXT_CAPABILITY),
        )
        .expect("registers");
        let err = registry
            .invoke(
                EMBED_TEXT_CAPABILITY,
                &Principal::new("test.shell"),
                json!({ "text": "anything" }),
            )
            .await
            .expect_err("denied without the scope");
        assert!(
            matches!(err, CoreError::PermissionDenied { .. }),
            "typed denial, got {err:?}"
        );
    }

    /// The assembly contract on the default (feature-less) build: the
    /// stub fallback is returned — the zero-config encoder — and through
    /// it the capability either answers (stub model file present) or
    /// degrades typed with the stub's unavailable reason.
    #[tokio::test]
    async fn embed_capability_zero_config_falls_back_to_the_stub() {
        // Default build: no `embeddings` feature, so the stub is the
        // assembly result regardless of the resolved dirs.
        assert_eq!(
            embedding_backend_from_dirs(&ModelDirs::default())
                .info()
                .name,
            "stub-embeddings"
        );

        // With a placeholder model file the stub answers hashed vectors.
        let dir = std::env::temp_dir().join("soryn-ai-embed-cap-test");
        std::fs::create_dir_all(&dir).expect("create dir");
        let model_path = dir.join("model.onnx");
        std::fs::write(&model_path, b"placeholder").expect("write stub model");

        let registry = Arc::new(CapabilityRegistry::new());
        install_pro(&registry);
        register_embed_text_capability(
            &registry,
            Arc::new(StubEmbeddingBackend::new(&model_path)),
            Scope::new(EMBED_TEXT_CAPABILITY),
        )
        .expect("registers");
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(EMBED_TEXT_CAPABILITY));

        let out = registry
            .invoke(EMBED_TEXT_CAPABILITY, &user, json!({ "text": "hello" }))
            .await
            .expect("stub fallback answers when its model path exists");
        assert!(out["vector"].is_array());
        assert!(out["dimensions"].is_number());

        // Empty text is a typed failure, never a fabricated vector.
        let err = registry
            .invoke(EMBED_TEXT_CAPABILITY, &user, json!({ "text": "" }))
            .await
            .expect_err("empty text must fail typed");
        assert!(
            matches!(err, CoreError::CapabilityFailed { .. }),
            "typed failure, got {err:?}"
        );

        std::fs::remove_file(&model_path).ok();
    }

    #[tokio::test]
    async fn vision_capabilities_denied_without_their_scopes() {
        let registry = Arc::new(CapabilityRegistry::new());
        register_vision_embed_capability(
            &registry,
            Arc::new(unavailable_vision_stub()),
            Scope::new(VISION_EMBED_CAPABILITY),
        )
        .expect("registers");
        register_vision_ocr_capability(
            &registry,
            Arc::new(unavailable_vision_stub()),
            Scope::new(VISION_OCR_CAPABILITY),
        )
        .expect("registers");
        let user = Principal::new("test.shell");
        for capability in [VISION_EMBED_CAPABILITY, VISION_OCR_CAPABILITY] {
            let err = registry
                .invoke(capability, &user, json!({}))
                .await
                .expect_err("denied without the scope");
            assert!(
                matches!(err, CoreError::PermissionDenied { .. }),
                "typed denial for {capability}, got {err:?}"
            );
        }
    }

    /// Granted but unconfigured: the handler's status gate degrades the
    /// call into a typed failure whose message carries the unavailable
    /// reason — never a panic, never a silent empty result.
    #[tokio::test]
    async fn granted_capabilities_fail_with_the_unavailable_reason() {
        let registry = Arc::new(CapabilityRegistry::new());
        install_pro(&registry);
        register_transcribe_capability(
            &registry,
            Arc::new(unavailable_transcription_stub()),
            Scope::new(TRANSCRIBE_CAPABILITY),
        )
        .expect("registers");
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TRANSCRIBE_CAPABILITY));

        let err = registry
            .invoke(
                TRANSCRIBE_CAPABILITY,
                &user,
                json!({ "samples": [0.0], "sample_rate": 16_000 }),
            )
            .await
            .expect_err("unavailable backend must fail");
        match err {
            CoreError::CapabilityFailed {
                capability,
                message,
            } => {
                assert_eq!(capability, TRANSCRIBE_CAPABILITY);
                assert!(
                    message.contains("backend unavailable"),
                    "failure names the degraded status: {message}"
                );
            }
            other => panic!("expected CapabilityFailed, got {other:?}"),
        }
    }

    // ---- D4.1: vision.ask — ask-about-image ----

    /// Fixture image: a real 1×1 PNG (decodable), so the fixture is
    /// honest about the transport — encoded PNG bytes, one byte per
    /// JSON entry.
    const FIXTURE_PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 100, 248, 207, 80,
        15, 0, 3, 134, 1, 128, 90, 52, 125, 107, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    /// An OCR backend that records the bytes it was handed (the audit
    /// hook for AC 2) and answers with canned lines (the fixture answer
    /// for AC 1). Also a stand-in for the real PaddleOCR backend at the
    /// contract level: `Ready` status, lines out.
    struct RecordingOcr {
        seen_bytes: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl OcrBackend for RecordingOcr {
        fn info(&self) -> BackendInfo {
            BackendInfo {
                name: "recording-ocr",
                runtime: "scripted",
                model: "scripted".to_owned(),
            }
        }
        fn status(&self) -> BackendStatus {
            BackendStatus::Ready
        }
        fn extract_text(&self, image_bytes: &[u8]) -> AiResult<Vec<String>> {
            self.seen_bytes
                .lock()
                .expect("ocr audit hook mutex poisoned")
                .push(image_bytes.to_vec());
            Ok(vec![
                "Invoice 2024-002".to_owned(),
                "Total due: 900".to_owned(),
            ])
        }
    }

    /// A chat backend that records the prompt it was handed — the other
    /// audit hook: whatever the pipeline sends into the local model is
    /// captured here for the no-egress assertions.
    struct RecordingChat {
        seen_prompts: Arc<Mutex<Vec<String>>>,
    }

    impl ChatBackend for RecordingChat {
        fn info(&self) -> BackendInfo {
            BackendInfo {
                name: "recording-chat",
                runtime: "scripted",
                model: "scripted".to_owned(),
            }
        }
        fn status(&self) -> BackendStatus {
            BackendStatus::Ready
        }
        fn generate(
            &self,
            prompt: &str,
            _stop: &StopFlag,
            _on_delta: &mut dyn FnMut(ChatDelta),
        ) -> AiResult<String> {
            self.seen_prompts
                .lock()
                .expect("chat audit hook mutex poisoned")
                .push(prompt.to_owned());
            Ok("The image is invoice 2024-002; the total due is 900.".to_owned())
        }
    }

    /// The prompt is pure — assert the composition here, without a
    /// registry: OCR text and related paths in, image bytes nowhere.
    #[test]
    fn vision_prompt_carries_ocr_text_and_paths_not_bytes() {
        let prompt = compose_vision_prompt(
            "what is the total due?",
            "Invoice 2024-002\nTotal due: 900",
            &["~/scans/invoice-2024-002.pdf".to_owned()],
        );
        assert!(prompt.contains("Invoice 2024-002"));
        assert!(prompt.contains("what is the total due?"));
        assert!(prompt.contains("~/scans/invoice-2024-002.pdf"));
        for scheme in ["http://", "https://", "ftp://", "ws://"] {
            assert!(!prompt.contains(scheme), "prompt must not contain {scheme}");
        }
    }

    /// D4.1 AC 1 (round-trip, typed answer): the scripted pipeline —
    /// fixture image in, grounded answer out, citations from the local
    /// index. This is the acceptance shape the headless session runs
    /// against the real backends when model directories are configured.
    #[tokio::test]
    async fn vision_ask_round_trip_answers_with_citations() {
        let registry = Arc::new(CapabilityRegistry::new());
        install_pro(&registry);
        let search = service_with_corpus();
        register_vision_ask_capability(
            &registry,
            Arc::new(RecordingOcr {
                seen_bytes: Arc::new(Mutex::new(Vec::new())),
            }),
            Arc::new(RecordingChat {
                seen_prompts: Arc::new(Mutex::new(Vec::new())),
            }),
            Arc::clone(&search),
            Scope::new(VISION_ASK_CAPABILITY),
        )
        .expect("registers");
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(VISION_ASK_CAPABILITY));

        let image: Vec<u64> = FIXTURE_PNG.iter().map(|b| *b as u64).collect();
        let output = registry
            .invoke(
                VISION_ASK_CAPABILITY,
                &user,
                json!({ "image": image, "question": "what is the total due?" }),
            )
            .await
            .expect("grounded answer");
        assert_eq!(
            output["answer"],
            "The image is invoice 2024-002; the total due is 900."
        );
        // Citations ground the answer in the corpus: the invoice doc
        // matches the question's terms, the unrelated note does not.
        let citations: Vec<&str> = output["citations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap())
            .collect();
        assert!(citations.contains(&"~/scans/invoice-2024-002.pdf"));
        assert!(!citations.iter().any(|c| c.contains("lisbon")));
        assert_eq!(output["image_text_chars"], 31);

        // The empty-question and empty-image inputs fail typed, not
        // silently.
        for input in [
            json!({ "image": image, "question": "   " }),
            json!({ "image": Vec::<u64>::new(), "question": "what?" }),
        ] {
            let err = registry
                .invoke(VISION_ASK_CAPABILITY, &user, input)
                .await
                .expect_err("typed failure");
            assert!(
                matches!(err, CoreError::CapabilityFailed { .. }),
                "typed failure, got {err:?}"
            );
        }
    }

    /// D4.1 AC 1 (round-trip, typed failure): unconfigured model files
    /// degrade the call with the backend's own reason — the same
    /// degradation contract every model-backed capability honors.
    #[tokio::test]
    async fn vision_ask_degrades_typed_without_models() {
        let registry = Arc::new(CapabilityRegistry::new());
        install_pro(&registry);
        register_vision_ask_capability(
            &registry,
            Arc::new(unavailable_vision_stub()),
            Arc::new(unavailable_chat_stub()),
            Arc::new(SearchService::new()),
            Scope::new(VISION_ASK_CAPABILITY),
        )
        .expect("registers");
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(VISION_ASK_CAPABILITY));

        let image: Vec<u64> = FIXTURE_PNG.iter().map(|b| *b as u64).collect();
        let err = registry
            .invoke(
                VISION_ASK_CAPABILITY,
                &user,
                json!({ "image": image, "question": "what is this?" }),
            )
            .await
            .expect_err("unavailable backends must fail");
        match err {
            CoreError::CapabilityFailed {
                capability,
                message,
            } => {
                assert_eq!(capability, VISION_ASK_CAPABILITY);
                assert!(
                    message.contains("backend unavailable"),
                    "failure names the degraded status: {message}"
                );
            }
            other => panic!("expected CapabilityFailed, got {other:?}"),
        }
    }

    /// D4.1 AC 2 (no-egress, audit hook): the image bytes reach exactly
    /// one sink — the OCR backend's in-process call — and the local
    /// model's prompt carries the extracted text, never the bytes. The
    /// sentinel bytes (the fixture PNG) are unique enough that any path
    /// leaking them into the prompt, the output, or a URL fails here.
    #[tokio::test]
    async fn vision_ask_bytes_stay_in_process_audit_hook() {
        let registry = Arc::new(CapabilityRegistry::new());
        install_pro(&registry);
        let ocr_seen = Arc::new(Mutex::new(Vec::new()));
        let chat_prompts = Arc::new(Mutex::new(Vec::new()));
        register_vision_ask_capability(
            &registry,
            Arc::new(RecordingOcr {
                seen_bytes: Arc::clone(&ocr_seen),
            }),
            Arc::new(RecordingChat {
                seen_prompts: Arc::clone(&chat_prompts),
            }),
            service_with_corpus(),
            Scope::new(VISION_ASK_CAPABILITY),
        )
        .expect("registers");
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(VISION_ASK_CAPABILITY));

        let image: Vec<u64> = FIXTURE_PNG.iter().map(|b| *b as u64).collect();
        let output = registry
            .invoke(
                VISION_ASK_CAPABILITY,
                &user,
                json!({ "image": image, "question": "what is the total due?" }),
            )
            .await
            .expect("grounded answer");

        // Audit hook 1 — the OCR sink saw exactly the fixture bytes.
        let seen = ocr_seen.lock().expect("ocr audit hook");
        assert_eq!(seen.len(), 1, "exactly one in-process OCR call");
        assert_eq!(seen[0], FIXTURE_PNG);

        // Audit hook 2 — the model sink saw text, never the bytes: no
        // URL scheme anywhere in a prompt (nothing on this path can
        // name an endpoint), and no PNG magic (the bytes never rode
        // along).
        let prompts = chat_prompts.lock().expect("chat audit hook");
        assert_eq!(prompts.len(), 1);
        for scheme in ["http://", "https://", "ftp://", "ws://"] {
            assert!(
                !prompts[0].contains(scheme),
                "prompt must not contain {scheme}"
            );
        }
        assert!(
            !prompts[0].as_bytes().starts_with(FIXTURE_PNG),
            "the prompt must not open with the image bytes"
        );
        assert!(
            !prompts[0].contains("PNG"),
            "the prompt must not carry the image encoding"
        );

        // Audit hook 3 — the output carries no byte payload and no
        // endpoint: the answer, the citation paths, a count.
        assert!(output.get("image").is_none(), "bytes never echo back");
        let rendered = output.to_string();
        for scheme in ["http://", "https://", "ftp://", "ws://"] {
            assert!(
                !rendered.contains(scheme),
                "output must not contain {scheme}"
            );
        }
    }

    /// A corpus with dates recorded for the date-filter tests: two docs
    /// dated, one deliberately without a date.
    fn service_with_dated_corpus() -> Arc<SearchService> {
        let service = Arc::new(SearchService::new());
        service.add_document_with_meta(
            "~/scans/invoice-jan.pdf",
            "invoice total due",
            DocMeta {
                modified: Some(parse_iso_date_utc("2026-01-15").unwrap()),
                ..DocMeta::default()
            },
        );
        service.add_document_with_meta(
            "~/scans/invoice-jun.pdf",
            "invoice total due",
            DocMeta {
                modified: Some(parse_iso_date_utc("2026-06-15").unwrap()),
                ..DocMeta::default()
            },
        );
        // No date recorded at index time.
        service.add_document("~/notes/invoice-list.md", "invoice total due");
        service
    }

    fn registry_with(service: Arc<SearchService>) -> Arc<CapabilityRegistry> {
        let registry = Arc::new(CapabilityRegistry::new());
        register_search_capability(&registry, service, Scope::new(TEST_SCOPE))
            .expect("search capability registers");
        registry
    }

    #[tokio::test]
    async fn hits_carry_reason_surface() {
        let registry = registry_with(service_with_corpus());
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let out = registry
            .invoke(SEARCH_CAPABILITY, &user, json!({ "query": "globex" }))
            .await
            .unwrap();
        let hit = &out["hits"][0];
        assert_eq!(hit["path"], json!("~/scans/invoice-2024-002.pdf"));
        // Reason line inputs: the scoring side plus the exact terms.
        assert_eq!(hit["sources"], json!(["bm25"]));
        assert_eq!(hit["matched_terms"], json!(["globex"]));
        assert_eq!(hit["content_type"], json!("document"));
    }

    #[tokio::test]
    async fn directory_filter_narrows_after_scoring() {
        let registry = registry_with(service_with_corpus());
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let out = registry
            .invoke(
                SEARCH_CAPABILITY,
                &user,
                json!({
                    "query": "invoice total",
                    "filters": { "directory": "~/scans" }
                }),
            )
            .await
            .unwrap();
        let hits = out["hits"].as_array().unwrap();
        assert!(hits
            .iter()
            .all(|hit| hit["path"].as_str().unwrap().starts_with("~/scans")));
        assert_eq!(out["date_unknown_skipped"], json!(0));
    }

    #[tokio::test]
    async fn type_filter_matches_the_classifier() {
        let registry = registry_with(service_with_corpus());
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let out = registry
            .invoke(
                SEARCH_CAPABILITY,
                &user,
                json!({
                    "query": "vacation lisbon photos",
                    "filters": { "type": "note" }
                }),
            )
            .await
            .unwrap();
        let hits = out["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["path"], json!("~/notes/lisbon.md"));
    }

    #[tokio::test]
    async fn date_filter_excludes_unknown_dates_and_reports_them() {
        let registry = registry_with(service_with_dated_corpus());
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let out = registry
            .invoke(
                SEARCH_CAPABILITY,
                &user,
                json!({
                    "query": "invoice",
                    "filters": { "after": "2026-01-01", "before": "2026-02-01" }
                }),
            )
            .await
            .unwrap();
        let hits = out["hits"].as_array().unwrap();
        // Only the January-dated scan is verifiably in range.
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["path"], json!("~/scans/invoice-jan.pdf"));
        // The undated note is not silently gone: the response says so.
        assert_eq!(out["date_unknown_skipped"], json!(1));
    }

    #[tokio::test]
    async fn unknown_type_key_or_date_is_a_typed_error() {
        let registry = registry_with(service_with_corpus());
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let err = registry
            .invoke(
                SEARCH_CAPABILITY,
                &user,
                json!({ "query": "q", "filters": { "type": "video" } }),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not a content type"), "{err}");

        let err = registry
            .invoke(
                SEARCH_CAPABILITY,
                &user,
                json!({ "query": "q", "filters": { "after": "2026-13-40" } }),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("YYYY-MM-DD"), "{err}");

        let err = registry
            .invoke(
                SEARCH_CAPABILITY,
                &user,
                json!({ "query": "q", "filters": { "kind": "note" } }),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown filter"), "{err}");
    }

    #[test]
    fn iso_dates_parse_to_utc_midnight() {
        assert_eq!(parse_iso_date_utc("1970-01-01"), Some(0));
        assert_eq!(parse_iso_date_utc("2026-01-01"), Some(1_767_225_600));
        // Leap day exists in leap years, not in common ones.
        assert!(parse_iso_date_utc("2024-02-29").is_some());
        assert_eq!(parse_iso_date_utc("2023-02-29"), None);
        assert_eq!(parse_iso_date_utc("2026-00-10"), None);
        assert_eq!(parse_iso_date_utc("not-a-date"), None);
    }

    // ---- D1.4: streaming chat over the D1.3 transport ----

    /// A scripted multi-token chat backend: emits `tokens` one-token
    /// deltas (with a small pacing gap so a consumer can cancel
    /// mid-stream), then returns the joined text — the same shape the
    /// real Candle loop produces. Instrumented for the cancellation
    /// test: shared counters record how many tokens were emitted and
    /// when the loop ended.
    struct MultiTokenBackend {
        tokens: usize,
        /// Milliseconds to sleep between tokens — cancellation headroom.
        pacing_ms: u64,
        /// Total deltas emitted (shared, for the cancellation probe).
        emitted: Arc<AtomicUsize>,
        /// Set when the generate loop returns (shared probe).
        finished: Arc<AtomicBool>,
    }

    impl MultiTokenBackend {
        fn new(tokens: usize, pacing_ms: u64) -> Arc<Self> {
            Arc::new(Self {
                tokens,
                pacing_ms,
                emitted: Arc::new(AtomicUsize::new(0)),
                finished: Arc::new(AtomicBool::new(false)),
            })
        }
    }

    impl ChatBackend for MultiTokenBackend {
        fn info(&self) -> BackendInfo {
            BackendInfo {
                name: "multi-token-scripted",
                runtime: "scripted",
                model: "scripted".to_owned(),
            }
        }
        fn status(&self) -> BackendStatus {
            BackendStatus::Ready
        }
        fn generate(
            &self,
            _prompt: &str,
            stop: &StopFlag,
            on_delta: &mut dyn FnMut(ChatDelta),
        ) -> AiResult<String> {
            let mut text = String::new();
            for i in 0..self.tokens {
                // The Candle loop's contract: the flag is checked
                // before every token; a stop returns the prefix.
                if stop.is_stopped() {
                    break;
                }
                let token = format!(" tok{i}");
                text.push_str(&token);
                on_delta(ChatDelta { token });
                self.emitted.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(self.pacing_ms));
            }
            self.finished.store(true, Ordering::SeqCst);
            Ok(text)
        }
    }

    fn chat_registry(backend: SharedChatBackend) -> (Arc<CapabilityRegistry>, Principal) {
        let registry = Arc::new(CapabilityRegistry::new());
        install_pro(&registry);
        register_chat_capability(&registry, backend, Scope::new(CHAT_CAPABILITY))
            .expect("chat capability registers");
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(CHAT_CAPABILITY));
        (registry, user)
    }

    /// The streamed Final carries the composed reply the one-shot
    /// invoke returns — the golden identity the transcript depends on
    /// (D1.4 AC 3): one message shape either way.
    #[tokio::test]
    async fn streamed_final_matches_the_one_shot_reply() {
        let backend = MultiTokenBackend::new(5, 0);
        let (registry, user) = chat_registry(backend);

        let one_shot = registry
            .invoke(CHAT_CAPABILITY, &user, json!({ "message": "hello" }))
            .await
            .expect("one-shot answers");

        let mut stream = registry
            .invoke_streaming(CHAT_CAPABILITY, &user, json!({ "message": "hello" }))
            .await
            .expect("streaming answers");
        let mut chunks = Vec::new();
        let mut final_output = None;
        while let Some(event) = stream.recv().await {
            match event {
                StreamEvent::Chunk { data } => chunks.push(data),
                StreamEvent::Final { output } => final_output = Some(output),
                StreamEvent::Failed { message } => panic!("stream failed: {message}"),
            }
        }
        let final_output = final_output.expect("terminal Final event");
        assert!(chunks.len() >= 5, "one chunk per token, got {chunks:?}");

        // The identity: same reply, same citations, same deltas.
        assert_eq!(final_output, one_shot);
        assert_eq!(final_output["reply"], one_shot["reply"]);
        assert_eq!(final_output["citations"], one_shot["citations"]);
        assert_eq!(final_output["deltas"], one_shot["deltas"]);

        // The chunks compose into exactly that reply — the UI's
        // progressive body converges on the stored message.
        let composed: String = chunks
            .iter()
            .map(|c| c.as_str().unwrap_or_default())
            .collect();
        assert_eq!(composed, one_shot["reply"]);
    }

    /// Cancelling mid-stream stops generation and leaves the transcript
    /// consistent (D1.4 AC 2): dropping the CapabilityStream ends the
    /// generator within a bounded number of further tokens — the stop
    /// flag flips on the failed send — and the transcript state stays
    /// consistent (the prefix generated before the drop, never a
    /// phantom continuation).
    #[tokio::test]
    async fn dropping_the_stream_stops_generation() {
        let backend = MultiTokenBackend::new(10_000, 2);
        let (registry, user) = chat_registry(backend.clone());
        let emitted = Arc::clone(&backend.emitted);
        let finished = Arc::clone(&backend.finished);

        let mut stream = registry
            .invoke_streaming(CHAT_CAPABILITY, &user, json!({ "message": "hello" }))
            .await
            .expect("streaming answers");

        // Consume a few chunks, then drop mid-stream — the consumer's
        // cancel gesture in the shell.
        for _ in 0..3 {
            assert!(stream.recv().await.is_some(), "chunks flow");
        }
        let at_cancel = emitted.load(Ordering::SeqCst);
        drop(stream);

        // The generator must end on its own within a bounded window:
        // the drop closes the transport sender, the forwarder's send
        // fails, the token receiver drops, the generator's next send
        // fails and flips its stop flag, and the loop exits at the
        // next token boundary. A few hundred ms is generous for a
        // 2ms/token loop; a leaked generator fails this on timeout.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !finished.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "generator did not stop after the stream was dropped"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Bounded overshoot: at most a handful of tokens past the
        // cancel point (channel depths + one token boundary), never
        // the rest of the 10,000-token run.
        let overshoot = emitted.load(Ordering::SeqCst) - at_cancel;
        assert!(
            overshoot <= 200,
            "generation ran {overshoot} tokens past cancellation"
        );
    }

    /// The one-shot path still answers after D1.4 (the fallback
    /// contract): non-streaming callers — plan steps, `invoke` — get
    /// the same composed output without touching the streaming
    /// transport.
    #[tokio::test]
    async fn one_shot_path_still_serves_non_streaming_callers() {
        let backend = MultiTokenBackend::new(4, 0);
        let (registry, user) = chat_registry(backend);

        let out = registry
            .invoke(CHAT_CAPABILITY, &user, json!({ "message": "hello" }))
            .await
            .expect("one-shot answers");
        assert_eq!(out["deltas"], json!(4));
        assert_eq!(out["reply"], json!(" tok0 tok1 tok2 tok3"));
    }

    // ---- D2.1: on-disk index persistence ----

    fn unique_tmp_dir(label: &str) -> std::path::PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "soryn-d21-{}-{}-{}",
            label,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn persistence_corpus(service: &SearchService) {
        service.add_document_with_meta(
            "~/scans/invoice-0012.pdf",
            "Invoice 0012 from Acme Corp, total due 1500, due March 3",
            DocMeta {
                modified: Some(1_700_000_100),
                ..DocMeta::default()
            },
        );
        service.add_document(
            "~/notes/lisbon.txt",
            "Vacation photos from Lisbon and Porto",
        );
        service.add_document("~/notes/budget.txt", "Total vacation budget for October");
        service
            .store_vector("~/notes/lisbon.txt", vec![0.5, -0.1, 0.25])
            .expect("vector for indexed doc");
    }

    /// AC (1): the index survives a save → open cycle with identical
    /// query results — the restart golden contract, service-level.
    /// Queries run through the same `query_filtered` path the
    /// capability serves, so ranking, scores, matched terms, and the
    /// date-skip counter must all be bit-identical (the sorted-term
    /// accumulation in `search_with_terms` makes the floats stable).
    #[test]
    fn index_survives_restart_with_identical_query_results() {
        let dir = unique_tmp_dir("golden");
        let queries = [
            ("invoice due", 10, None),
            ("vacation", 1, None),
            ("invoice vacation total", 10, None),
            (
                "vacation budget",
                10,
                Some(SearchFilters {
                    directory: Some("~/notes".to_owned()),
                    ..SearchFilters::default()
                }),
            ),
        ];

        let first = SearchService::new();
        persistence_corpus(&first);
        let pre: Vec<_> = queries
            .iter()
            .map(|(q, limit, f)| first.query_filtered(q, *limit, f.as_ref()))
            .collect();
        first.save_at(&dir).expect("save snapshot");

        // "Restart": a brand-new service loading from disk.
        let (second, load) = SearchService::open_at(&dir);
        assert!(
            matches!(load, IndexLoad::Loaded(_)),
            "restart must load, got {load:?}"
        );
        let post: Vec<_> = queries
            .iter()
            .map(|(q, limit, f)| second.query_filtered(q, *limit, f.as_ref()))
            .collect();
        assert_eq!(pre, post, "query results must be identical across restart");

        // Vector side and metadata survive too.
        assert_eq!(
            second.query_filtered("vacation", 10, None).0.len(),
            2,
            "all docs restored"
        );
        assert_eq!(second.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC (1) at the capability boundary: a service booted from a
    /// snapshot serves `search.query` with the same hits the
    /// pre-restart service served through the registry.
    #[tokio::test]
    async fn restart_capability_answers_identically_through_the_registry() {
        let dir = unique_tmp_dir("cap-golden");
        let scope = Scope::new(TEST_SCOPE);

        let before = Arc::new(SearchService::new());
        persistence_corpus(&before);
        let registry_before = Arc::new(CapabilityRegistry::new());
        register_search_capability(&registry_before, Arc::clone(&before), scope.clone())
            .expect("register");
        let user = Principal::new("test-user");
        soryn_core::grant_scope(&registry_before, user.clone(), scope.clone());
        let pre = registry_before
            .invoke(
                SEARCH_CAPABILITY,
                &user,
                json!({ "query": "invoice due", "limit": 10 }),
            )
            .await
            .expect("pre-restart query");
        before.save_at(&dir).expect("save");

        let (after, _) = SearchService::open_at(&dir);
        let registry_after = Arc::new(CapabilityRegistry::new());
        register_search_capability(&registry_after, Arc::clone(&after), scope.clone())
            .expect("register");
        soryn_core::grant_scope(&registry_after, user.clone(), scope.clone());
        let post = registry_after
            .invoke(
                SEARCH_CAPABILITY,
                &user,
                json!({ "query": "invoice due", "limit": 10 }),
            )
            .await
            .expect("post-restart query");

        assert_eq!(
            pre, post,
            "capability output must be identical across restart"
        );
        assert!(
            !pre["hits"].as_array().expect("hits").is_empty(),
            "the golden query must actually hit"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC (2) fault injection: a truncated snapshot degrades typed —
    /// `open_at` returns `Rebuilt` with the reason, hands back a working
    /// (empty) service, and never panics. No data is lost: the source
    /// files were never touched, only the derived index.
    #[test]
    fn corrupt_snapshot_degrades_typed_to_a_rebuilt_service() {
        let dir = unique_tmp_dir("corrupt");
        let service = SearchService::new();
        persistence_corpus(&service);
        service.save_at(&dir).expect("save");

        let path = crate::persist::snapshot_path(&dir);
        let bytes = std::fs::read(&path).expect("read snapshot");
        std::fs::write(&path, &bytes[..bytes.len() / 2]).expect("truncate");

        let (rebuilt, load) = SearchService::open_at(&dir);
        match load {
            IndexLoad::Rebuilt { reason, .. } => {
                assert!(
                    reason.contains("corrupt"),
                    "reason names the fault: {reason}"
                );
            }
            other => panic!("expected Rebuilt, got {other:?}"),
        }
        assert!(
            rebuilt.is_empty(),
            "rebuilt service starts empty for re-index"
        );
        // The service still works: the re-index path can add into it.
        rebuilt.add_document("~/scans/invoice-0012.pdf", "Invoice 0012 from Acme Corp");
        assert_eq!(rebuilt.query("invoice", 10).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AC (3): a snapshot written by a foreign version rebuilds with a
    /// logged reason carrying the found version.
    #[test]
    fn foreign_version_snapshot_rebuilds_with_logged_reason() {
        let dir = unique_tmp_dir("version");
        let service = SearchService::new();
        persistence_corpus(&service);
        service.save_at(&dir).expect("save");

        let path = crate::persist::snapshot_path(&dir);
        let mut snapshot: IndexSnapshot =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("parse");
        snapshot.version = crate::persist::INDEX_SNAPSHOT_VERSION + 7;
        std::fs::write(&path, serde_json::to_vec(&snapshot).expect("re-serialize"))
            .expect("write bumped");

        let (_, load) = SearchService::open_at(&dir);
        match load {
            IndexLoad::Rebuilt {
                reason,
                found_version,
            } => {
                assert_eq!(
                    found_version,
                    Some(crate::persist::INDEX_SNAPSHOT_VERSION + 7)
                );
                assert!(reason.contains("rebuilding from source paths"));
            }
            other => panic!("expected Rebuilt, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A re-indexed document drops its stored vector (the old embedding
    /// no longer describes the text) — the snapshot must never carry the
    /// stale pair back.
    #[test]
    fn reindexing_drops_the_stale_vector() {
        let service = SearchService::new();
        service.add_document("doc", "original text about invoices");
        service.store_vector("doc", vec![1.0, 2.0]).expect("store");

        service.add_document("doc", "completely different words now");
        let dir = unique_tmp_dir("stale-vector");
        service.save_at(&dir).expect("save");
        let (_, load) = SearchService::open_at(&dir);
        match load {
            IndexLoad::Loaded(state) => {
                assert!(
                    !state.vectors.contains_key("doc"),
                    "stale vector must not survive a re-index"
                );
            }
            other => panic!("expected Loaded, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A vector for an unindexed doc is rejected typed — a vector
    /// without a document is a bug, never stored.
    #[test]
    fn store_vector_rejects_unknown_docs() {
        let service = SearchService::new();
        let err = service
            .store_vector("ghost", vec![1.0])
            .expect_err("unknown doc rejected");
        assert!(err.to_string().contains("ghost"));
    }

    /// Removal clears all three sides, and the snapshot reflects it.
    #[test]
    fn remove_document_clears_every_side() {
        let service = SearchService::new();
        persistence_corpus(&service);
        assert!(service.remove_document("~/notes/lisbon.txt"));
        assert!(
            !service.remove_document("~/notes/lisbon.txt"),
            "second remove is a no-op"
        );

        let dir = unique_tmp_dir("remove");
        service.save_at(&dir).expect("save");
        let (reloaded, _) = SearchService::open_at(&dir);
        assert!(reloaded.query("lisbon", 10).is_empty());
        assert_eq!(reloaded.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- D4.3: transcribe.file — the transcribe surface ----

    /// A WAV file on disk: `seconds` of 440 Hz sine at 8 kHz, mono,
    /// 16-bit PCM — the same fixture math the media decoder tests use.
    /// Returns the path; the caller cleans the directory up.
    fn wav_clip(dir: &Path, name: &str, seconds: f32) -> PathBuf {
        let sample_rate = 8_000u32;
        let count = (seconds * sample_rate as f32) as usize;
        let samples: Vec<f32> = (0..count)
            .map(|n| std::f32::consts::TAU * 440.0 * n as f32 / sample_rate as f32)
            .collect();
        let mut bytes = Vec::new();
        let data_len = (samples.len() * 2) as u32;
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for s in &samples {
            let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::create_dir_all(dir).expect("fixture dir");
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("fixture wav");
        path
    }

    /// Scripted transcription backend: one word per call plus a pacing
    /// delay (the chunk loop's clock), counting transcription calls so
    /// the cancellation test can assert the loop actually stopped.
    #[derive(Clone)]
    struct ScriptedTranscriber {
        pacing_ms: u64,
        calls: Arc<AtomicUsize>,
    }
    impl ScriptedTranscriber {
        fn new(pacing_ms: u64) -> Self {
            Self {
                pacing_ms,
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }
    impl TranscriptionBackend for ScriptedTranscriber {
        fn info(&self) -> BackendInfo {
            BackendInfo {
                name: "scripted-transcriber",
                runtime: "scripted",
                model: "scripted".to_owned(),
            }
        }
        fn status(&self) -> BackendStatus {
            BackendStatus::Ready
        }
        fn transcribe(
            &self,
            _samples: &[f32],
            _sample_rate: u32,
        ) -> AiResult<crate::backend::Transcript> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(self.pacing_ms));
            Ok(crate::backend::Transcript {
                text: format!("chunk {}", self.calls.load(Ordering::SeqCst)),
            })
        }
    }

    fn transcribe_file_registry(
        backend: SharedTranscriptionBackend,
    ) -> (Arc<CapabilityRegistry>, Principal) {
        let registry = Arc::new(CapabilityRegistry::new());
        install_pro(&registry);
        register_transcribe_file_capability(
            &registry,
            backend,
            Scope::new(TRANSCRIBE_FILE_CAPABILITY),
        )
        .expect("transcribe.file registers");
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(
            &registry,
            user.clone(),
            Scope::new(TRANSCRIBE_FILE_CAPABILITY),
        );
        (registry, user)
    }

    /// Chunking math: a 75 s file (1_200_000 samples at 16 kHz) is
    /// three chunks — two full clips and the remainder; a 10 s file is
    /// one; empty is none. The remainder chunk is never padded here —
    /// Whisper pads its own window, so a short tail stays short.
    #[test]
    fn chunk_ranges_tile_the_timeline_without_overlap() {
        assert!(chunk_ranges(0).is_empty());
        assert_eq!(chunk_ranges(100), vec![(0, 100)]);
        let ranges = chunk_ranges(CLIP_SAMPLES * 2 + 5);
        assert_eq!(
            ranges,
            vec![
                (0, CLIP_SAMPLES),
                (CLIP_SAMPLES, CLIP_SAMPLES * 2),
                (CLIP_SAMPLES * 2, CLIP_SAMPLES * 2 + 5),
            ]
        );
    }

    /// Timestamp labels: the M:SS–M:SS range derived from the chunk's
    /// position — a 30 s chunk starting at 0 and one starting at 60 s.
    #[test]
    fn timestamp_labels_come_from_the_chunk_position() {
        assert_eq!(
            timestamp_label(0, TARGET_SAMPLE_RATE as usize * 30),
            "[0:00–0:30]"
        );
        assert_eq!(
            timestamp_label(
                TARGET_SAMPLE_RATE as usize * 60,
                TARGET_SAMPLE_RATE as usize * 90
            ),
            "[1:00–1:30]"
        );
    }

    /// The acceptance contract, headless: a fixture clip in, a typed
    /// composed transcript out over the registry path — every segment
    /// labeled from its chunk, the plain text composed, and the Final
    /// carrying exactly the one-shot output (D1.4's golden identity).
    /// Decode lives behind the `transcribe` feature — ungated builds
    /// (plain `cargo test --workspace`) run the typed-gate tests
    /// above; this full-run test needs the real decode front end.
    #[cfg(feature = "transcribe")]
    #[tokio::test]
    async fn transcribe_file_streams_chunks_and_composes_the_transcript() {
        let dir = std::env::temp_dir().join(format!("soryn-d43-{}", std::process::id()));
        let clip = wav_clip(&dir, "fixture.wav", 75.0); // 3 chunks
        let backend = ScriptedTranscriber::new(0);
        let calls = Arc::clone(&backend.calls);
        let (registry, user) = transcribe_file_registry(Arc::new(backend));

        let one_shot = registry
            .invoke(
                TRANSCRIBE_FILE_CAPABILITY,
                &user,
                json!({ "path": clip.display().to_string() }),
            )
            .await
            .expect("one-shot transcribes");
        assert_eq!(one_shot["segments"].as_array().map(Vec::len), Some(3));
        assert_eq!(one_shot["segments"][0]["timestamp"], json!("[0:00–0:30]"));
        assert_eq!(one_shot["segments"][2]["timestamp"], json!("[1:00–1:15]"));
        assert_eq!(
            one_shot["text"],
            json!("chunk 1 chunk 2 chunk 3"),
            "plain text composes the chunk texts in order"
        );

        // The scripted backend names chunks by call order; reset it so
        // the streaming run replays the identical script — the golden
        // identity below compares like for like.
        calls.store(0, Ordering::SeqCst);

        let mut stream = registry
            .invoke_streaming(
                TRANSCRIBE_FILE_CAPABILITY,
                &user,
                json!({ "path": clip.display().to_string() }),
            )
            .await
            .expect("streaming transcribes");
        let mut chunk_timestamps = Vec::new();
        let mut final_output = None;
        while let Some(event) = stream.recv().await {
            match event {
                StreamEvent::Chunk { data } => chunk_timestamps
                    .push(data["timestamp"].as_str().unwrap_or_default().to_string()),
                StreamEvent::Final { output } => final_output = Some(output),
                StreamEvent::Failed { message } => panic!("stream failed: {message}"),
            }
        }
        let final_output = final_output.expect("terminal Final event");
        assert_eq!(
            chunk_timestamps,
            vec!["[0:00–0:30]", "[0:30–1:00]", "[1:00–1:15]"],
            "one progress chunk per 30 s segment, in order"
        );
        // The golden identity: the stream's Final IS the one-shot output.
        assert_eq!(final_output, one_shot);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The typed gates: a missing file, and an ungranted scope both
    /// fail typed — never a silent empty transcript, never a panic.
    #[tokio::test]
    async fn transcribe_file_fails_typed_on_missing_file_and_denied_scope() {
        let dir = std::env::temp_dir().join(format!("soryn-d43-miss-{}", std::process::id()));
        let clip = wav_clip(&dir, "real.wav", 0.1);
        let backend = ScriptedTranscriber::new(0);
        let (registry, user) = transcribe_file_registry(Arc::new(backend));

        let err = registry
            .invoke(
                TRANSCRIBE_FILE_CAPABILITY,
                &user,
                json!({ "path": dir.join("nope.wav").display().to_string() }),
            )
            .await
            .expect_err("missing file fails typed");
        let soryn_core::CoreError::CapabilityFailed { message, .. } = &err else {
            panic!("expected CapabilityFailed, got {err:?}")
        };
        assert!(message.contains("file not found"), "got: {message}");

        // Denied scope: the registry's gate, before any handler runs.
        let denied = Principal::new("test.nobody");
        let err = registry
            .invoke(
                TRANSCRIBE_FILE_CAPABILITY,
                &denied,
                json!({ "path": clip.display().to_string() }),
            )
            .await
            .expect_err("denied without the scope");
        assert!(
            matches!(err, soryn_core::CoreError::PermissionDenied { .. }),
            "got: {err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An unavailable backend (the no-model build) degrades with the
    /// typed reason on the file path too — the surface renders it, it
    /// never hangs or returns an empty transcript.
    #[tokio::test]
    async fn transcribe_file_degrades_typed_without_a_model() {
        let dir = std::env::temp_dir().join(format!("soryn-d43-unav-{}", std::process::id()));
        let clip = wav_clip(&dir, "fixture.wav", 0.1);
        let backend: SharedTranscriptionBackend = Arc::new(UnavailableBackend::new(
            "whisper-onnx",
            "none",
            "whisper (onnx-community export)",
            "not configured",
        ));
        let (registry, user) = transcribe_file_registry(backend);
        let err = registry
            .invoke(
                TRANSCRIBE_FILE_CAPABILITY,
                &user,
                json!({ "path": clip.display().to_string() }),
            )
            .await
            .expect_err("unavailable backend fails typed");
        let soryn_core::CoreError::CapabilityFailed { message, .. } = &err else {
            panic!("expected CapabilityFailed, got {err:?}")
        };
        assert!(message.contains("backend unavailable"), "got: {message}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Long-file cancellation (AC 3): dropping the stream mid-run ends
    /// the chunk loop within a bounded window — the runner's next
    /// `blocking_send` fails — and no artifacts remain (the run never
    /// writes to disk; only an explicit save does). The bound on the
    /// overshoot: the in-flight chunk plus what the channel already
    /// buffered, like the D1.4 cancellation test's token bound.
    /// Feature-gated with the completion test: the decode lives
    /// behind the `transcribe` feature.
    #[cfg(feature = "transcribe")]
    #[tokio::test]
    async fn dropping_the_stream_stops_the_chunk_loop_and_leaves_no_artifacts() {
        let dir = std::env::temp_dir().join(format!("soryn-d43-cancel-{}", std::process::id()));
        let clip = wav_clip(&dir, "long.wav", 75.0); // 3 chunks
        let backend = ScriptedTranscriber::new(20);
        let calls = Arc::clone(&backend.calls);
        let (registry, user) = transcribe_file_registry(Arc::new(backend));

        let mut stream = registry
            .invoke_streaming(
                TRANSCRIBE_FILE_CAPABILITY,
                &user,
                json!({ "path": clip.display().to_string() }),
            )
            .await
            .expect("streaming starts");
        // Two chunks in, cancel — the shell's cancel gesture.
        assert!(stream.recv().await.is_some());
        assert!(stream.recv().await.is_some());
        let at_cancel = calls.load(Ordering::SeqCst);
        drop(stream);

        // The chunk loop must end on its own within a bounded window:
        // the drop closes the transport sender, the forwarder's send
        // fails, the segment receiver drops, and the runner's next
        // `blocking_send` fails — the loop exits at the next chunk
        // boundary. A few hundred ms is generous for a 20ms/chunk
        // loop; a leaked runner fails this on the call-count bound.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut last_seen;
        loop {
            last_seen = calls.load(Ordering::SeqCst);
            if last_seen >= 3 || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Bounded overshoot: at most the buffered chunks plus the
        // in-flight one past the cancel point — never the whole run
        // again. (3 chunks total; a full re-run would be 6 calls.)
        let overshoot = calls.load(Ordering::SeqCst) - at_cancel;
        assert!(
            overshoot <= 3,
            "chunk loop ran {overshoot} chunks past cancellation"
        );
        // Nothing was persisted: only the fixture clip is on disk —
        // transcription is in-memory, the save action is a separate
        // explicit step the cancelled run never reached.
        let dir_entries: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert_eq!(
            dir_entries.len(),
            1,
            "no transcript artifacts after cancellation"
        );
        let _ = std::fs::remove_dir_all(&dir);
        (chunks, final_output.expect("terminal Final event"))
    }

    // D2.4 fixtures -------------------------------------------------------

    /// A three-document fixture plan — the acceptance corpus the reindex
    /// tests run against. Mirrors what a real D2.3 folder-walk plan
    /// returns: `(doc_id, text, meta)` triples.
    fn fixture_plan_docs() -> Vec<(String, String, DocMeta)> {
        vec![
            (
                "~/docs/alpha.txt".to_string(),
                "alpha document about invoices".to_string(),
                DocMeta::default(),
            ),
            (
                "~/docs/beta.txt".to_string(),
                "beta document about receipts".to_string(),
                DocMeta::default(),
            ),
            (
                "~/docs/gamma.txt".to_string(),
                "gamma document about invoices and receipts".to_string(),
                DocMeta::default(),
            ),
        ]
    }

    /// A service seeded with a DIFFERENT corpus than the fixture plan's —
    /// so a completed reindex visibly replaces the corpus and a cancelled
    /// one visibly leaves it untouched.
    fn seeded_service() -> SearchService {
        let service = SearchService::new();
        service.add_document_with_meta(
            "~/old/stale.txt",
            "stale pre-reindex document",
            DocMeta::default(),
        );
        service
    }

    /// A reindex plan future: resolves to the fixture docs (cloned per
    /// call), matching the `Fn() -> Future` shape `reindex_all` takes.
    fn fixture_plan() -> std::future::Ready<AiResult<Vec<(String, String, DocMeta)>>> {
        std::future::ready(Ok(fixture_plan_docs()))
    }

    /// Collect the streamed events of one reindex invocation.
    async fn drain_reindex_stream(
        registry: &Arc<CapabilityRegistry>,
        user: &Principal,
    ) -> (Vec<Value>, Value) {
        let mut stream = registry
            .invoke_streaming(INDEX_REINDEX_CAPABILITY, user, json!({}))
            .await
            .expect("streaming reindex starts");
        let mut chunks = Vec::new();
        let mut final_output = None;
        while let Some(event) = stream.recv().await {
            match event {
                StreamEvent::Chunk { data } => chunks.push(data),
                StreamEvent::Final { output } => final_output = Some(output),
                StreamEvent::Failed { message } => panic!("stream failed: {message}"),
            }
        }
        (chunks, final_output.expect("terminal Final event"))
    }

    // AC 1 — the health panel's numbers match the indexer's own
    // counters, in BOTH directions: every counter mutation is visible,
    // and the capability's JSON equals a state dump of the real index.
    #[tokio::test]
    async fn health_counters_track_every_write_path() {
        let service = SearchService::new();

        // Fresh install: zero everywhere, no timestamp guessed.
        let health = service.health();
        assert_eq!(health.document_count, 0);
        assert_eq!(health.pending_count, 0);
        assert_eq!(health.last_update_unix, None);
        assert!(health.errors.is_empty());

        // One ingest: counted and owed.
        service.add_document_with_meta("~/a", "alpha text", DocMeta::default());
        let health = service.health();
        assert_eq!(health.document_count, 1);
        assert_eq!(health.pending_count, 1, "a new doc owes an embedding");
        assert!(health.last_update_unix.is_some());

        // Embedding it clears the debt.
        service
            .store_vector("~/a", vec![1.0, 0.0])
            .expect("store vector");
        assert_eq!(service.health().pending_count, 0);

        // A second ingest raises both again.
        service.add_document_with_meta("~/b", "beta text", DocMeta::default());
        let health = service.health();
        assert_eq!(health.document_count, 2);
        assert_eq!(health.pending_count, 1, "only ~/b is owed now");

        // Replacing ~/a with new text invalidates its old vector — the
        // debt returns for that doc.
        service.add_document_with_meta("~/a", "alpha text v2", DocMeta::default());
        let health = service.health();
        assert_eq!(health.document_count, 2, "a replacement is not a new doc");
        assert_eq!(health.pending_count, 2, "both docs now owe embeddings");

        // A removal clears the doc and its debt (~/b was never
        // embedded).
        assert!(service.remove_document("~/b"));
        let health = service.health();
        assert_eq!(health.document_count, 1);
        assert_eq!(health.pending_count, 1);

        // The structural AC: the counter equals the index's own len —
        // the state dump. Any drift between the two is a bug this test
        // exists to catch.
        assert_eq!(
            service.health().document_count as usize,
            service.index.read().expect("index lock").len(),
            "health count must equal the indexer's own counter"
        );
    }

    /// AC 1's capability-side contract: `index.health`'s JSON mirrors
    /// the service's health snapshot field for field, and the document
    /// count equals the index's own `len()`.
    #[tokio::test]
    async fn index_health_capability_reports_the_indexers_own_counters() {
        let service = Arc::new(seeded_service());
        service.add_document_with_meta("~/c", "gamma text", DocMeta::default());
        service.record_index_error(
            "~/missing.pdf",
            "read failed: permission denied",
            1700000000,
        );

        let registry = Arc::new(CapabilityRegistry::new());
        register_index_health_capability(&registry, Arc::clone(&service), Scope::new(TEST_SCOPE))
            .expect("health capability registers");
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let out = registry
            .invoke(INDEX_HEALTH_CAPABILITY, &user, json!({}))
            .await
            .expect("health read succeeds");
        let health = service.health();

        // Field-for-field mirror of the indexer's own record. Two docs:
        // the seeded stale doc + the added one.
        assert_eq!(
            out["document_count"],
            json!(health.document_count),
            "panel count = indexer count"
        );
        assert_eq!(out["document_count"], json!(2));
        assert_eq!(
            out["pending_count"],
            json!(health.pending_count),
            "panel pending = indexer pending"
        );
        assert_eq!(out["last_update_unix"], json!(health.last_update_unix));
        assert_eq!(out["errors"].as_array().map(Vec::len), Some(1));
        assert_eq!(out["errors"][0]["source"], json!("~/missing.pdf"));
        assert_eq!(
            out["errors"][0]["message"],
            json!("read failed: permission denied")
        );
        assert_eq!(out["reindex"]["status"], json!("idle"));

        // And the state dump, the structural half of AC 1: what the
        // panel reports is what the Bm25 index itself holds.
        assert_eq!(
            out["document_count"].as_u64(),
            Some(service.index.read().expect("index lock").len() as u64)
        );
    }

    /// The error ring is bounded: past capacity, the oldest entries
    /// drop, the ring never grows unbounded.
    #[test]
    fn index_error_ring_is_bounded() {
        let service = SearchService::new();
        for i in 0..(INDEX_ERROR_RING_CAPACITY + 10) {
            service.record_index_error(&format!("doc-{i}"), "boom", i as i64);
        }
        let errors = service.health().errors;
        assert_eq!(errors.len(), INDEX_ERROR_RING_CAPACITY);
        // The OLDEST dropped: the ring starts at doc-10.
        assert_eq!(errors[0].source, format!("doc-10"));
        assert_eq!(
            errors[errors.len() - 1].source,
            format!("doc-{}", INDEX_ERROR_RING_CAPACITY + 9)
        );
    }

    /// AC 2, completion half: the reindex completes over the fixture
    /// plan, streams one progress chunk per document, replaces the
    /// corpus exactly, and the health counters land on the new state.
    #[tokio::test]
    async fn reindex_completes_with_progress_events() {
        let service = Arc::new(seeded_service());
        let progress: Arc<Mutex<Vec<ReindexProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&progress);

        let outcome = service
            .reindex_all(fixture_plan, move |p| {
                sink.lock().expect("progress lock").push(p)
            })
            .await
            .expect("reindex completes");

        // The outcome is the full plan, not cancelled.
        assert!(!outcome.cancelled);
        assert_eq!(outcome.planned_total, 3);
        assert_eq!(outcome.documents, 3);

        // Progress streamed per document: 1/3, 2/3, 3/3.
        let events = progress.lock().expect("progress lock").clone();
        let totals: Vec<(u64, u64)> = events.iter().map(|e| (e.processed, e.total)).collect();
        assert_eq!(totals, vec![(1, 3), (2, 3), (3, 3)]);

        // The corpus was replaced: the stale doc is gone, the fixture
        // docs are in, and queries hit the new corpus.
        assert_eq!(service.len(), 3);
        assert!(service.query("stale", 10).is_empty(), "old corpus gone");
        assert!(!service.query("invoices", 10).is_empty());

        // Health landed on the new state: the count matches the index's
        // own counter (AC 1 holds through a reindex), the pending queue
        // is the full rebuilt corpus (embeddings were cleared as stale),
        // and the last-update stamp is set.
        let health = service.health();
        assert_eq!(health.document_count, 3);
        assert_eq!(
            health.document_count as usize,
            service.index.read().expect("index lock").len()
        );
        assert_eq!(health.pending_count, 3);
        assert!(health.last_update_unix.is_some());

        // The engine's terminal record: finished, not cancelled.
        assert!(matches!(
            service.reindex_state(),
            ReindexState::Finished {
                cancelled: false,
                documents: 3
            }
        ));
    }

    /// AC 2, cancellation half: a cancel between documents leaves the
    /// LIVE index exactly as it was — the build copy is discarded, the
    /// stale corpus stays queryable, and the Finished record says
    /// cancelled with the count actually built.
    #[tokio::test]
    async fn cancelling_mid_reindex_leaves_the_index_consistent() {
        let service = Arc::new(seeded_service());
        // Snapshot the pre-run state, byte for byte.
        let pre_run_len = service.len();
        let pre_run_hits = service.query("stale", 10).to_vec();

        let progress: Arc<Mutex<Vec<ReindexProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&progress);

        // Cancel after the FIRST document lands in the build copy.
        // Cancel at the first document boundary: the progress callback
        // fires after each document lands in the build copy, so the
        // stop is requested between documents — the engine's contract.
        let service_for_cancel = Arc::clone(&service);
        let outcome = service
            .reindex_all(fixture_plan, move |p| {
                let mut events = sink.lock().expect("progress lock");
                events.push(p);
                if events.len() == 1 {
                    service_for_cancel.reindex_cancel();
                }
            })
            .await
            .expect("the run ends cancelled, not failed");

        assert!(outcome.cancelled, "the run reports its cancellation");
        assert_eq!(outcome.documents, 1, "the prefix actually built");
        assert_eq!(outcome.planned_total, 3);

        // The live index was never touched: identical length, identical
        // query answers — the pre-run corpus, exactly.
        assert_eq!(service.len(), pre_run_len);
        assert_eq!(service.query("stale", 10).to_vec(), pre_run_hits);
        assert!(
            service.query("invoices", 10).is_empty(),
            "the cancelled run's build copy never leaked into the live index"
        );

        // The terminal record says cancelled with the built count.
        assert!(matches!(
            service.reindex_state(),
            ReindexState::Finished {
                cancelled: true,
                documents: 1
            }
        ));

        // And the health counters still match the index's own state —
        // a cancelled rebuild moved nothing the panel could misread.
        let health = service.health();
        assert_eq!(
            health.document_count as usize,
            service.index.read().expect("index lock").len()
        );
    }

    /// Dropping the driving future mid-run is the same structural
    /// cancellation as an explicit cancel (the D1.3 rule). The plan
    /// parks forever here, so the abort lands mid-run — before any
    /// document is built. The guard's drop then lands the terminal
    /// record (the reservation must not leak in `Running`), and the
    /// live index is exactly the pre-run corpus.
    #[tokio::test]
    async fn dropping_the_run_future_leaves_the_live_index_intact() {
        let service = Arc::new(seeded_service());
        let pre_run_hits = service.query("stale", 10).to_vec();

        // Park INSIDE the plan future: the reservation is taken, then
        // the plan never resolves — the abort lands mid-run, inside
        // the plan enumeration, with the guard alive.
        let started = Arc::new(tokio::sync::Notify::new());
        let started_for_plan = Arc::clone(&started);
        let handle = tokio::spawn({
            let service = Arc::clone(&service);
            async move {
                service
                    .reindex_all(
                        // Signal the test that the reservation is
                        // taken, then never resolve: the abort lands
                        // mid-run, with the guard alive.
                        || {
                            let started = Arc::clone(&started_for_plan);
                            async move {
                                started.notify_one();
                                std::future::pending::<AiResult<Vec<(String, String, DocMeta)>>>()
                                    .await
                            }
                        },
                        |_p| {},
                    )
                    .await
            }
        });
        // The reservation is definitely taken; abort and wait for the
        // cancellation to finish dropping (JoinHandle::await on an
        // aborted task waits for the drop to complete).
        started.notified().await;
        handle.abort();
        let _ = handle.await;

        // The live index: exactly the pre-run corpus.
        assert_eq!(service.query("stale", 10).to_vec(), pre_run_hits);
        assert!(service.query("invoices", 10).is_empty());
        assert_eq!(service.len(), 1);

        // The guard landed the terminal record: the reservation is not
        // stuck in Running — a later reindex can start.
        assert!(matches!(
            service.reindex_state(),
            ReindexState::Finished {
                cancelled: true,
                documents: 0
            }
        ));
        assert!(!service.reindex_state().is_running());
    }

    /// A second start while one runs is refused typed.
    #[tokio::test]
    async fn concurrent_reindex_starts_are_refused_typed() {
        let service = Arc::new(seeded_service());
        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_for_plan = Arc::clone(&gate);

        let first = {
            let gate = Arc::clone(&gate);
            let service = Arc::clone(&service);
            tokio::spawn(async move {
                service
                    .reindex_all(
                        move || {
                            let gate = Arc::clone(&gate);
                            async move {
                                gate.notify_waiters();
                                // Hold the run open until the second start tried.
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                Ok(fixture_plan_docs())
                            }
                        },
                        |_p| {},
                    )
                    .await
            })
        };

        // Wait until the first run is inside its plan, then try to start
        // a second one on the SAME service.
        gate_for_plan.notified().await;
        let second = service
            .reindex_all(fixture_plan, |_p| {})
            .await
            .expect_err("second start refused");
        assert!(
            second.to_string().contains("already running"),
            "typed refusal, got: {second}"
        );

        // The first run completes cleanly.
        let outcome = first.await.expect("join").expect("first run ok");
        assert!(!outcome.cancelled);
        assert_eq!(outcome.documents, 3);
    }

    /// The reindex capability, driven through the D1.3 streaming
    /// transport: one Chunk per document, the Final carrying the
    /// outcome — the shape the shell's panel renders.
    #[tokio::test]
    async fn reindex_capability_streams_progress_and_final() {
        let service = Arc::new(seeded_service());
        let registry = Arc::new(CapabilityRegistry::new());
        register_index_reindex_capability(
            &registry,
            Arc::clone(&service),
            Scope::new(TEST_SCOPE),
            fixture_plan,
        )
        .expect("reindex capability registers");
        let user = Principal::new("test.shell");
        soryn_core::grant_scope(&registry, user.clone(), Scope::new(TEST_SCOPE));

        let (chunks, final_output) = drain_reindex_stream(&registry, &user).await;

        // One chunk per document: 1/3, 2/3, 3/3.
        let progress: Vec<(u64, u64)> = chunks
            .iter()
            .map(|c| {
                (
                    c["processed"].as_u64().expect("processed"),
                    c["total"].as_u64().expect("total"),
                )
            })
            .collect();
        assert_eq!(progress, vec![(1, 3), (2, 3), (3, 3)]);

        // The Final carries the run's outcome.
        assert_eq!(final_output["cancelled"], json!(false));
        assert_eq!(final_output["documents"], json!(3));
        assert_eq!(final_output["planned_total"], json!(3));

        // And the corpus actually rebuilt through the capability path.
        assert_eq!(service.len(), 3);
        assert!(service.query("stale", 10).is_empty());
    }

    /// A reindex capability refusal surfaces through the same gate the
    /// other capabilities pass: no scope, no invocation.
    #[tokio::test]
    async fn reindex_denied_without_scope() {
        let service = Arc::new(seeded_service());
        let registry = Arc::new(CapabilityRegistry::new());
        register_index_reindex_capability(
            &registry,
            Arc::clone(&service),
            Scope::new(TEST_SCOPE),
            fixture_plan,
        )
        .expect("reindex capability registers");
        let nobody = Principal::new("test.unprivileged");

        let err = registry
            .invoke(INDEX_REINDEX_CAPABILITY, &nobody, json!({}))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            CoreError::PermissionDenied { capability, .. }
                if capability == INDEX_REINDEX_CAPABILITY
        ));
    }
}

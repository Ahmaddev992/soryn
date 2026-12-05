//! Live ingestion (D2.2): the watch→index bridge that keeps the search
//! index current as files change.
//!
//! The fsevents pump (soryn-fsevents) delivers watch events; this module
//! consumes them and updates the [`SearchService`] incrementally —
//! created/modified paths re-read from disk and re-indexed, deleted paths
//! removed — debounced so a burst of events costs one index pass, not
//! one per event.
//!
//! Layering: soryn-ai owns the index, so it consumes the source; the
//! soryn-fsevents crate never depends back. The indexer drives the
//! [`FileEventSource`] directly, exactly like the event pump does — the
//! `fs.*` capabilities remain the gated surface for shell intents; this
//! is host-side assembly wiring.
//!
//! Backend selection is the env assembly's (`fs_event_source_from_env`):
//! `SORYN_FS_SOURCE=driver` names the minifilter/broker path when the
//! Windows driver is present, `watcher` the user-mode fallback, and unset
//! the unavailable stub. The indexer is generic over the source, so the
//! same code drives whichever backend is assembled; a degraded backend
//! fails `spawn` typed — no panic, no hang, no silent empty index.
//!
//! Bounded by construction: pending state is a per-path map capped at
//! [`IngestConfig::max_pending_paths`] — at the cap the batch flushes
//! inline before the new path parks, so an event storm grows memory with
//! the watched set, never with the event count. Each flush persists the
//! index snapshot (`SearchService::save_at`), so the D2.1 restart
//! contract stays true while files change.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use soryn_fsevents::event::{FileEvent, WatchRequest};
use soryn_fsevents::source::{EventStream, FileEventSource};

use crate::capability::{DocMeta, SearchService};
use crate::notes::NoteStore;

/// What one file event folds into for its path. A delete never carries
/// content, so it is its own op; everything else re-reads the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOp {
    /// Re-read the path from disk and (re-)index it.
    Upsert,
    /// Drop the path's document from the index.
    Remove,
}

/// The event's action token → pending op. `None` means the action does
/// not change index content (the pump records it; the indexer counts and
/// skips it). `renamed` reports only the new path, so it upserts the new
/// name — the watcher's reconciliation pass (Windows) is what eventually
/// retires the old path's doc; the driver path reports old and new as
/// separate events.
pub fn fold_action(action: &str) -> Option<PendingOp> {
    match action {
        "created" | "modified" | "written" | "renamed" => Some(PendingOp::Upsert),
        "deleted" | "removed" => Some(PendingOp::Remove),
        _ => None,
    }
}

/// Tuning for the ingest loop. The defaults trade a half-second of index
/// latency for coalescing; tests shrink everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestConfig {
    /// How long a path's last event waits for a follow-up before the
    /// batch flushes. The debounce window of the AC.
    pub debounce: Duration,
    /// Cap on pending paths. A new path arriving at the cap flushes the
    /// batch inline first — the bound that makes a storm survivable.
    pub max_pending_paths: usize,
    /// Files larger than this are skipped (counted in the stats, never
    /// silently dropped).
    pub max_file_bytes: u64,
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            debounce: Duration::from_millis(500),
            max_pending_paths: 4096,
            max_file_bytes: 8 * 1024 * 1024,
        }
    }
}

/// One flush's outcome, folded into the stats.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct FlushCounts {
    upserts: u64,
    removals: u64,
    /// Re-reads that could not index: missing file, non-UTF-8 content,
    /// over the size cap. Never silent — counted here, logged at debug.
    skipped: u64,
    /// Note anchors that followed a renamed file (D5.3).
    notes_followed: u64,
}

/// Counters the shell's health surface (D2.4) reads. All atomics: the
/// ingest task writes, any reader samples.
#[derive(Debug, Default)]
pub struct IngestStats {
    pub events_received: AtomicU64,
    /// Events collapsed into an already-pending op for the same path.
    pub events_coalesced: AtomicU64,
    /// Events whose action carried no index change.
    pub events_ignored: AtomicU64,
    pub upserts: AtomicU64,
    pub removals: AtomicU64,
    pub skipped: AtomicU64,
    /// Note anchors that followed a renamed file (D5.3).
    pub notes_followed: AtomicU64,
    pub flushes: AtomicU64,
    /// Snapshot saves that failed — logged, never fatal (the next
    /// successful flush re-persists everything).
    pub save_failures: AtomicU64,
    /// High-water mark of pending paths — the storm-soak evidence.
    pub max_pending_observed: AtomicU64,
}

/// A plain copy of [`IngestStats`] for assertions and displays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestStatsSnapshot {
    pub events_received: u64,
    pub events_coalesced: u64,
    pub events_ignored: u64,
    pub upserts: u64,
    pub removals: u64,
    pub skipped: u64,
    pub notes_followed: u64,
    pub flushes: u64,
    pub save_failures: u64,
    pub max_pending_observed: u64,
}

impl IngestStats {
    fn snapshot(&self) -> IngestStatsSnapshot {
        IngestStatsSnapshot {
            events_received: self.events_received.load(Ordering::SeqCst),
            events_coalesced: self.events_coalesced.load(Ordering::SeqCst),
            events_ignored: self.events_ignored.load(Ordering::SeqCst),
            upserts: self.upserts.load(Ordering::SeqCst),
            removals: self.removals.load(Ordering::SeqCst),
            skipped: self.skipped.load(Ordering::SeqCst),
            notes_followed: self.notes_followed.load(Ordering::SeqCst),
            flushes: self.flushes.load(Ordering::SeqCst),
            save_failures: self.save_failures.load(Ordering::SeqCst),
            max_pending_observed: self.max_pending_observed.load(Ordering::SeqCst),
        }
    }
}

type PendingMap = HashMap<String, (PendingOp, u64)>;

/// Renames seen since the last flush: new path → the previous path the
/// source reported. The flush retires the old document, upserts the new
/// one, and follows note anchors (D5.3) from the old path to the new.
type PendingRenames = HashMap<String, String>;

/// The host's end of the ingest loop: live stats, the pending-path
/// count, the flush trigger, and the task handle.
#[derive(Debug)]
pub struct IngestHandle {
    stats: Arc<IngestStats>,
    pending: Arc<Mutex<PendingMap>>,
    flush_notify: Arc<tokio::sync::Notify>,
    stop_notify: Arc<tokio::sync::Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl IngestHandle {
    pub fn stats(&self) -> IngestStatsSnapshot {
        self.stats.snapshot()
    }

    /// Paths currently parked, awaiting the debounce window.
    pub fn pending_len(&self) -> usize {
        self.pending
            .lock()
            .expect("pending map mutex poisoned")
            .len()
    }

    /// Ask for a flush as soon as the loop can take one. Fire and
    /// forget: the loop applies it on its next wake.
    pub fn flush_now(&self) {
        self.flush_notify.notify_one();
    }

    /// Graceful stop: signals the loop, which drains what is queued,
    /// flushes what is pending, and ends. Await the returned handle to
    /// observe the final state. The loop does not rely on the stream
    /// closing — a scripted/test source keeps its sender alive, so an
    /// explicit signal is the only reliable end.
    pub fn stop(self) -> tokio::task::JoinHandle<()> {
        self.stop_notify.notify_one();
        self.task
    }
}

/// Start the watch→index loop: register the watch on `source`, take its
/// event stream, and keep the index current until the stream closes or
/// [`IngestHandle::stop`] is called. Fails typed when the source cannot
/// serve (no backend configured, driver transport unwired) — the
/// degraded assembly's index simply stays as it booted.
///
/// `data_dir`, when given, is where every flush persists the snapshot
/// (`SearchService::save_at`); `None` indexes in memory only (tests,
/// ephemeral sessions). `notes`, when given, is the knowledge-notes
/// store (D5.3): a rename whose event carries the previous path
/// retargets every file anchor pointing at the old path, so a note
/// follows its file within the watched scope.
pub async fn spawn(
    source: Arc<dyn FileEventSource>,
    service: Arc<SearchService>,
    roots: Vec<String>,
    data_dir: Option<PathBuf>,
    notes: Option<Arc<NoteStore>>,
    config: IngestConfig,
) -> Result<IngestHandle, soryn_fsevents::FsError> {
    let _ack = source.watch_start(WatchRequest { paths: roots }).await?;
    let stream = source.take_event_stream().await?;

    let stats = Arc::new(IngestStats::default());
    let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
    let renames: Arc<Mutex<PendingRenames>> = Arc::new(Mutex::new(HashMap::new()));
    let flush_notify = Arc::new(tokio::sync::Notify::new());
    let stop_notify = Arc::new(tokio::sync::Notify::new());

    let task = tokio::spawn(
        IngestLoop {
            service,
            data_dir,
            notes,
            config,
            stats: Arc::clone(&stats),
            pending: Arc::clone(&pending),
            renames,
            flush_notify: Arc::clone(&flush_notify),
            stop_notify: Arc::clone(&stop_notify),
        }
        .run(stream),
    );

    Ok(IngestHandle {
        stats,
        pending,
        flush_notify,
        stop_notify,
        task,
    })
}

/// The ingest loop's shared state, bundled so the task boundary stays
/// readable: the loop task is the only writer of every field.
struct IngestLoop {
    service: Arc<SearchService>,
    data_dir: Option<PathBuf>,
    /// The knowledge-notes store (D5.3) when the assembly owns one:
    /// renames retarget file anchors through it at flush.
    notes: Option<Arc<NoteStore>>,
    config: IngestConfig,
    stats: Arc<IngestStats>,
    pending: Arc<Mutex<PendingMap>>,
    renames: Arc<Mutex<PendingRenames>>,
    flush_notify: Arc<tokio::sync::Notify>,
    stop_notify: Arc<tokio::sync::Notify>,
}

impl IngestLoop {
    /// Biased select: queued events drain before a flush fires, so a
    /// burst coalesces into one index pass.
    async fn run(self, mut stream: EventStream) {
        let mut deadline: Option<tokio::time::Instant> = None;

        loop {
            let timer = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                biased;

                event = stream.recv() => {
                    let Some(event) = event else {
                        // The source is gone: final flush, then the loop ends.
                        self.flush();
                        break;
                    };
                    self.stats.events_received.fetch_add(1, Ordering::SeqCst);
                    match fold_action(&event.action) {
                        Some(op) => {
                            self.park(&event, op);
                            // A rename that knows its old path records
                            // the mapping; the flush consumes it.
                            if let ("renamed", Some(previous)) =
                                (event.action.as_str(), &event.previous_path)
                            {
                                self.renames
                                    .lock()
                                    .expect("pending renames mutex poisoned")
                                    .insert(event.path.clone(), previous.clone());
                            }
                            deadline = Some(tokio::time::Instant::now() + self.config.debounce);
                            // The bound: a full map cannot take another path.
                            if self.pending_len() >= self.config.max_pending_paths {
                                self.flush();
                                deadline = None;
                            }
                        }
                        None => {
                            self.stats.events_ignored.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }

                // Stop drains the queued events first (bias above), then
                // flushes and ends — see `IngestHandle::stop`.
                _ = self.stop_notify.notified() => {
                    self.flush();
                    break;
                }

                // An early `flush_now` permit (stored by the Notify) just
                // flushes an empty map — `flush` no-ops when nothing parked.
                _ = self.flush_notify.notified() => {
                    self.flush();
                    deadline = None;
                }

                _ = timer, if deadline.is_some() => {
                    self.flush();
                    deadline = None;
                }
            }
        }
    }

    /// Fold one event into the pending map, coalescing with whatever is
    /// already parked for the path (the latest event wins — a delete after
    /// three modifies stays a delete). The loop task is the map's only
    /// writer; the handle only reads `len`.
    fn park(&self, event: &FileEvent, op: PendingOp) {
        let mut map = self.lock_pending();
        if map
            .insert(event.path.clone(), (op, event.timestamp_ms))
            .is_some()
        {
            self.stats.events_coalesced.fetch_add(1, Ordering::SeqCst);
        }
        let observed = map.len() as u64;
        self.stats
            .max_pending_observed
            .fetch_max(observed, Ordering::SeqCst);
    }

    fn pending_len(&self) -> usize {
        self.lock_pending().len()
    }

    fn lock_pending(&self) -> std::sync::MutexGuard<'_, PendingMap> {
        self.pending.lock().expect("pending map mutex poisoned")
    }

    /// Apply the pending batch to the index and persist it. Deterministic
    /// order (sorted paths): the same batch produces the same index state,
    /// which the golden tests and the D2.1 restart contract rely on.
    fn flush(&self) {
        let mut map = self.lock_pending();
        if map.is_empty() {
            return;
        }
        let mut counts = FlushCounts::default();
        // Drain into a sorted vec: index writes happen outside the lock,
        // and the order is stable regardless of the map's hash order.
        let mut batch: Vec<(String, PendingOp)> =
            map.drain().map(|(path, (op, _))| (path, op)).collect();
        drop(map);
        batch.sort_by(|a, b| a.0.cmp(&b.0));

        // Renames first: the old document is retired before the new
        // path upserts (a same-name re-create after a delete must not
        // resurrect the old doc), and note anchors follow the file.
        let renames: Vec<(String, String)> = self
            .renames
            .lock()
            .expect("pending renames mutex poisoned")
            .drain()
            .collect();
        for (new_path, old_path) in &renames {
            if self.service.remove_document(old_path) {
                counts.removals += 1;
            }
            if let Some(notes) = &self.notes {
                let moved = notes.apply_file_move(&self.service, old_path, new_path);
                counts.notes_followed += moved.len() as u64;
            }
        }

        for (path, op) in batch {
            match op {
                PendingOp::Upsert => match upsert_from_disk(&self.service, &path, &self.config) {
                    Ok(()) => counts.upserts += 1,
                    Err(reason) => {
                        counts.skipped += 1;
                        tracing::debug!(path = %path, reason = %reason, "ingest skipped an upsert");
                    }
                },
                PendingOp::Remove => {
                    if self.service.remove_document(&path) {
                        counts.removals += 1;
                    } else {
                        // Deleting an un-indexed path (index rebuilt, event
                        // replay) is nothing to surface beyond the count.
                        counts.skipped += 1;
                    }
                }
            }
        }

        self.stats
            .upserts
            .fetch_add(counts.upserts, Ordering::SeqCst);
        self.stats
            .removals
            .fetch_add(counts.removals, Ordering::SeqCst);
        self.stats
            .skipped
            .fetch_add(counts.skipped, Ordering::SeqCst);
        self.stats
            .notes_followed
            .fetch_add(counts.notes_followed, Ordering::SeqCst);
        self.stats.flushes.fetch_add(1, Ordering::SeqCst);

        if let Some(dir) = &self.data_dir {
            if let Err(error) = self.service.save_at(dir) {
                self.stats.save_failures.fetch_add(1, Ordering::SeqCst);
                tracing::warn!(
                    error = %error,
                    "ingest could not persist the index snapshot — the next flush retries"
                );
            }
        }
    }
}

/// Re-read one path and (re-)index it. Anything that makes the file
/// un-indexable is a typed skip reason, not an error: files vanish
/// between event and flush, binary content is not BM25 text, and the
/// size cap protects the loop from a runaway file.
fn upsert_from_disk(
    service: &Arc<SearchService>,
    path: &str,
    config: &IngestConfig,
) -> Result<(), String> {
    let fs_path = Path::new(path);
    let meta = std::fs::metadata(fs_path).map_err(|error| format!("stat failed: {error}"))?;
    if !meta.is_file() {
        return Err(format!(
            "not a regular file ({} bytes reported)",
            meta.len()
        ));
    }
    if meta.len() > config.max_file_bytes {
        return Err(format!(
            "file is {} bytes, over the {} cap",
            meta.len(),
            config.max_file_bytes
        ));
    }
    let bytes = std::fs::read(fs_path).map_err(|error| format!("read failed: {error}"))?;
    let text = String::from_utf8(bytes).map_err(|_| "content is not UTF-8 text".to_owned())?;
    let modified = file_mtime_secs(&meta);
    // Size rides along with the date (D5.1 `size:` predicates).
    service.add_document_with_meta(
        path.to_owned(),
        &text,
        DocMeta {
            modified,
            size_bytes: Some(meta.len()),
            ..DocMeta::default()
        },
    );
    Ok(())
}

/// The file's modification time in unix seconds, when the platform
/// reports one (the `DocMeta` date filters consume it).
fn file_mtime_secs(meta: &std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(action: &str, path: &str, ts: u64) -> FileEvent {
        FileEvent {
            watch_id: 1,
            path: path.to_owned(),
            action: action.to_owned(),
            timestamp_ms: ts,
            previous_path: None,
        }
    }

    #[test]
    fn content_actions_fold_and_unknown_actions_are_ignored() {
        assert_eq!(fold_action("created"), Some(PendingOp::Upsert));
        assert_eq!(fold_action("modified"), Some(PendingOp::Upsert));
        assert_eq!(fold_action("renamed"), Some(PendingOp::Upsert));
        assert_eq!(fold_action("deleted"), Some(PendingOp::Remove));
        assert_eq!(fold_action("removed"), Some(PendingOp::Remove));
        // Access/metadata-only actions change no index content.
        assert_eq!(fold_action("accessed"), None);
        assert_eq!(fold_action(""), None);
    }

    #[tokio::test]
    async fn pending_map_coalesces_to_the_latest_op_per_path() {
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let loop_state = IngestLoop {
            service: Arc::new(SearchService::new()),
            data_dir: None,
            notes: None,
            config: IngestConfig::default(),
            stats: Arc::new(IngestStats::default()),
            pending: Arc::clone(&pending),
            renames: Arc::new(Mutex::new(HashMap::new())),
            flush_notify: Arc::new(tokio::sync::Notify::new()),
            stop_notify: Arc::new(tokio::sync::Notify::new()),
        };
        let stats = Arc::clone(&loop_state.stats);

        // Three events for one path: upsert, upsert, delete — one entry.
        for (action, ts) in [("created", 1), ("modified", 2), ("deleted", 3)] {
            stats.events_received.fetch_add(1, Ordering::SeqCst);
            loop_state.park(
                &event(action, "~/docs/a.txt", ts),
                fold_action(action).unwrap(),
            );
        }
        // A different path parks separately.
        stats.events_received.fetch_add(1, Ordering::SeqCst);
        loop_state.park(&event("created", "~/docs/b.txt", 4), PendingOp::Upsert);

        let map = pending.lock().unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map["~/docs/a.txt"], (PendingOp::Remove, 3));
        assert_eq!(stats.snapshot().events_coalesced, 2);
        assert_eq!(stats.snapshot().max_pending_observed, 2);
        assert_eq!(stats.snapshot().events_received, 4);
    }
}

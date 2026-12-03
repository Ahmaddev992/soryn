//! The fallback watcher's runtime: the pass loop that ties the pure
//! pieces (checkpoint arithmetic, record folding, reconcile) to the
//! per-watch task, and the [`WatcherSource`] backend that exposes it all
//! as a [`FileEventSource`](crate::source::FileEventSource) — the
//! capability consumer cannot tell which source produced an event
//! (spec D3).
//!
//! Loop shape: one task per watched path (the USN journal is per-volume,
//! and a path names its volume). The task runs a journal pass at start —
//! a full scan that seeds the FRN map without emitting events — then
//! wakes on hint signals (`ReadDirectoryChangesW` reader) or the poll
//! interval. The poll is the safety net; hints are the latency. Every
//! pass is checkpointed; every gap or overflow reconciles, recorded.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;

use crate::error::FsError;
use crate::event::{EventBatch, EventsQuery, FileEvent, WatchAck, WatchRequest};
use crate::source::{EventStream, FileEventSource, SourceFuture};
use crate::watcher::checkpoint::{checkpoint_key, CheckpointStore};
use crate::watcher::coalesce::{apply_records, decide_hint, Hint};
use crate::watcher::journal::{plan_pass, Checkpoint, JournalError, JournalPlan, UsnJournal};
use crate::watcher::reconcile::{reconcile, ReconcileReason, ReconcileRecord};
use crate::watcher::scan::{FilesystemProbe, FrnMap};

/// Events kept for `fs.events` replay per source — old events fall off.
const MAX_RECORDED_EVENTS: usize = 1024;

/// Reconcile records kept per source (the resynchronization log).
const MAX_RECONCILE_RECORDS: usize = 64;

/// Default journal-poll cadence. Hints provide latency; this bounds how
/// long a change can sit undelivered when the hint stream is quiet or
/// its reader died — the journal is authoritative either way.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// A signal from the platform hint reader (`ReadDirectoryChangesW`).
/// Overflow and failure are *normal* outcomes — the lossy hint buffer is
/// exactly why the journal is the backbone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HintSignal {
    /// A change notification (path + action token, hints only).
    Hint(Hint),
    /// The notification buffer overflowed (zero-byte completion or
    /// `ERROR_NOTIFY_ENUM_DIR`): missed hints are unrecoverable —
    /// reconcile.
    Overflow { detail: String },
    /// The hint reader failed (watch handle error) — reconcile, and the
    /// poll interval keeps the watch alive.
    Failed { detail: String },
}

/// Everything one per-path watch task needs. Built by the deps factory —
/// the Windows platform builder (real journal/probe/hints) or a test's
/// scripted builder. `hints` is the receiving end of the platform
/// reader's signal channel; the producer keeps the sender.
pub struct WatcherDeps {
    pub root: PathBuf,
    pub journal: Box<dyn UsnJournal>,
    pub probe: Box<dyn FilesystemProbe>,
    pub checkpoints: Arc<dyn CheckpointStore>,
    pub hints: mpsc::UnboundedReceiver<HintSignal>,
}

/// Builds the platform deps for one watch root. The seam that keeps the
/// runtime testable: production (Windows) builds real USN/RDCW deps;
/// tests script them.
pub type DepsFactory = Box<dyn Fn(&Path) -> Result<WatcherDeps, String> + Send + Sync>;

/// One journal pass's outcome: emitted events plus any reconcile it ran.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PassOutcome {
    pub events: Vec<FileEvent>,
    pub reconciled: Option<ReconcileRecord>,
}

/// Run one journal pass against `map`: plan from the checkpoint, read
/// records, fold them into the map, persist the advanced checkpoint, and
/// reconcile (recorded) on any gap. `Err` propagates only transient
/// journal I/O — gaps reconcile inside the pass.
pub fn run_pass(
    watch_id: u64,
    deps: &WatcherDeps,
    map: &mut FrnMap,
) -> Result<PassOutcome, JournalError> {
    let header = deps.journal.query()?;
    let key = checkpoint_key(&deps.root);
    let checkpoint = deps
        .checkpoints
        .load(&key)
        .map_err(|error| JournalError::Io(error.to_string()))?;

    match plan_pass(checkpoint.as_ref(), &header) {
        JournalPlan::Resume { from_usn } => {
            let records = deps.journal.read_after(from_usn)?;
            let result = apply_records(watch_id, &records, map);
            let mut outcome = PassOutcome {
                events: result.events,
                reconciled: None,
            };
            if result.needs_reconcile {
                let record = run_reconcile(deps, map, ReconcileReason::MapGap)?;
                outcome.reconciled = Some(record);
            }
            persist_checkpoint(deps, &header)?;
            Ok(outcome)
        }
        JournalPlan::FullScan { reason } => {
            // A fresh watch or a gap: the scan seeds the map and the
            // checkpoint re-establishes — existing tree state is not
            // replayed as events (a new watch reports changes from now,
            // not history).
            let record = run_reconcile(deps, map, ReconcileReason::JournalGap { reason })?;
            persist_checkpoint(deps, &header)?;
            Ok(PassOutcome {
                events: Vec::new(),
                reconciled: Some(record),
            })
        }
    }
}

fn persist_checkpoint(
    deps: &WatcherDeps,
    header: &crate::watcher::journal::JournalHeader,
) -> Result<(), JournalError> {
    deps.checkpoints
        .store(
            &checkpoint_key(&deps.root),
            &Checkpoint {
                journal_id: header.journal_id,
                next_usn: header.next_usn,
            },
        )
        .map_err(|error| JournalError::Io(error.to_string()))
}

/// Full scan, map rebuild, record. The old map is discarded wholesale —
/// a reconcile never patches a suspect view.
fn run_reconcile(
    deps: &WatcherDeps,
    map: &mut FrnMap,
    reason: ReconcileReason,
) -> Result<ReconcileRecord, JournalError> {
    tracing::info!(
        root = %deps.root.display(),
        kind = reason.kind(),
        detail = %reason.detail(),
        "fs watcher: full reconciliation scan"
    );
    let (fresh, entries) =
        reconcile(deps.probe.as_ref(), &deps.root.to_string_lossy()).map_err(JournalError::Io)?;
    *map = fresh;
    Ok(ReconcileRecord { reason, entries })
}

/// One wake of the watch loop. `Poll` and `HintsClosed` are both journal
/// passes — the distinction is only whether the hint reader's death is
/// recorded (once, on the transition).
enum Wake {
    Hint(Hint),
    Overflow {
        detail: String,
    },
    Failed {
        detail: String,
    },
    /// The poll interval fired: the safety-net pass (a quiet or dead
    /// hint stream never silences the watch).
    Poll,
    /// The hint channel closed (platform reader gone): record the loss
    /// once, then poll-only.
    HintsClosed,
}

/// The per-path watch loop: pass at start, then wake on hints or the
/// poll interval; reconcile on overflow/failure/gap; exit on cancel.
/// Emitted events go to `emit`; reconcile records to `reconciles`.
pub(crate) async fn run_loop(
    watch_id: u64,
    mut deps: WatcherDeps,
    emit: mpsc::UnboundedSender<FileEvent>,
    reconciles: Arc<Mutex<Vec<ReconcileRecord>>>,
    cancel: Arc<tokio::sync::Notify>,
    poll_interval: Duration,
) {
    let mut map = FrnMap::default();
    let mut delivered: HashSet<String> = HashSet::new();
    let mut hints_alive = true;

    // First pass: establishes the checkpoint (full scan on first watch).
    match run_pass(watch_id, &deps, &mut map) {
        Ok(outcome) => deliver(outcome, &emit, &mut delivered, &reconciles),
        Err(error) => tracing::warn!(%error, "fs watcher: initial pass failed"),
    }

    // Sleep-based poll (not `interval`): the first tick of an interval
    // fires immediately, which would read as a spurious wake here.
    let mut poll_sleep = Box::pin(tokio::time::sleep(poll_interval));
    loop {
        let wake = tokio::select! {
            _ = poll_sleep.as_mut() => {
                poll_sleep.as_mut().set(tokio::time::sleep(poll_interval));
                Wake::Poll
            }
            signal = deps.hints.recv(), if hints_alive => match signal {
                Some(HintSignal::Hint(hint)) => Wake::Hint(hint),
                Some(HintSignal::Overflow { detail }) => Wake::Overflow { detail },
                Some(HintSignal::Failed { detail }) => Wake::Failed { detail },
                None => Wake::HintsClosed,
            },
            _ = cancel.notified() => break,
        };
        match wake {
            Wake::HintsClosed => {
                // The hint reader is gone (platform thread exited): the
                // poll interval keeps the watch correct; record the loss
                // once and continue poll-only.
                hints_alive = false;
                record_reconcile(
                    &reconciles,
                    ReconcileRecord {
                        reason: ReconcileReason::WatcherError {
                            detail: "hint reader stopped; falling back to journal polling"
                                .to_owned(),
                        },
                        entries: map.len(),
                    },
                );
            }
            Wake::Poll => {
                // The safety-net pass: the journal is authoritative, so a
                // poll pass delivers whatever the hints missed.
                match run_pass(watch_id, &deps, &mut map) {
                    Ok(outcome) => deliver(outcome, &emit, &mut delivered, &reconciles),
                    Err(error) => handle_pass_error(
                        watch_id,
                        &deps,
                        &mut map,
                        &error,
                        &emit,
                        &mut delivered,
                        &reconciles,
                    ),
                }
            }
            Wake::Overflow { detail } => {
                let record =
                    run_reconcile(&deps, &mut map, ReconcileReason::HintOverflow { detail });
                finish_reconcile(
                    watch_id,
                    &deps,
                    &mut map,
                    record,
                    &emit,
                    &mut delivered,
                    &reconciles,
                );
            }
            Wake::Failed { detail } => {
                let record =
                    run_reconcile(&deps, &mut map, ReconcileReason::WatcherError { detail });
                finish_reconcile(
                    watch_id,
                    &deps,
                    &mut map,
                    record,
                    &emit,
                    &mut delivered,
                    &reconciles,
                );
            }
            Wake::Hint(hint) => {
                // The hint gate: a duplicate (already-delivered path)
                // skips the pass; anything else wakes a journal pass —
                // the journal decides what actually happened.
                let decision = decide_hint(&hint, &HashSet::new(), &delivered);
                if decision == crate::watcher::coalesce::HintDecision::Duplicate {
                    continue;
                }
                match run_pass(watch_id, &deps, &mut map) {
                    Ok(outcome) => deliver(outcome, &emit, &mut delivered, &reconciles),
                    Err(error) => handle_pass_error(
                        watch_id,
                        &deps,
                        &mut map,
                        &error,
                        &emit,
                        &mut delivered,
                        &reconciles,
                    ),
                }
            }
        }
    }
}

/// After a reconcile triggered by a signal: record it, then run a journal
/// pass to emit anything the fresh state surfaced.
fn finish_reconcile(
    watch_id: u64,
    deps: &WatcherDeps,
    map: &mut FrnMap,
    record: Result<ReconcileRecord, JournalError>,
    emit: &mpsc::UnboundedSender<FileEvent>,
    delivered: &mut HashSet<String>,
    reconciles: &Arc<Mutex<Vec<ReconcileRecord>>>,
) {
    match record {
        Ok(record) => {
            record_reconcile(reconciles, record);
            match run_pass(watch_id, deps, map) {
                Ok(outcome) => deliver(outcome, emit, delivered, reconciles),
                Err(error) => tracing::warn!(%error, "fs watcher: post-reconcile pass failed"),
            }
        }
        Err(error) => tracing::warn!(%error, "fs watcher: reconcile scan failed"),
    }
}

/// A journal pass failed: gaps reconcile (recorded); transient I/O waits
/// for the next pass — the journal is durable, nothing is lost by waiting.
fn handle_pass_error(
    watch_id: u64,
    deps: &WatcherDeps,
    map: &mut FrnMap,
    error: &JournalError,
    emit: &mpsc::UnboundedSender<FileEvent>,
    delivered: &mut HashSet<String>,
    reconciles: &Arc<Mutex<Vec<ReconcileRecord>>>,
) {
    match ReconcileReason::from_journal_error(error) {
        Some(reason) => {
            let record = run_reconcile(deps, map, reason);
            finish_reconcile(watch_id, deps, map, record, emit, delivered, reconciles);
        }
        None => tracing::warn!(%error, "fs watcher: journal pass failed; will retry"),
    }
}

fn deliver(
    outcome: PassOutcome,
    emit: &mpsc::UnboundedSender<FileEvent>,
    delivered: &mut HashSet<String>,
    reconciles: &Arc<Mutex<Vec<ReconcileRecord>>>,
) {
    if let Some(record) = outcome.reconciled {
        record_reconcile(reconciles, record);
    }
    for event in outcome.events {
        delivered.insert(event.path.clone());
        // Unbounded channel: send fails only when the receiver was
        // dropped (pump gone) — a shutdown race, not a watch error.
        let _ = emit.send(event);
    }
}

fn record_reconcile(reconciles: &Arc<Mutex<Vec<ReconcileRecord>>>, record: ReconcileRecord) {
    let mut records = reconciles.lock().expect("reconcile log mutex poisoned");
    if records.len() >= MAX_RECONCILE_RECORDS {
        records.remove(0);
    }
    records.push(record);
}

/// Controls for one registered watch: cancelling its loop(s).
struct WatchControl {
    cancel: Arc<tokio::sync::Notify>,
}

/// The user-mode fallback backend (spec D3): a USN-journal watcher with
/// `ReadDirectoryChangesW` latency hints, behind the same
/// [`FileEventSource`] the broker-backed source implements. Selected by
/// `SORYN_FS_SOURCE=watcher` or when the broker is absent; capability
/// consumers cannot tell which source produced an event.
pub struct WatcherSource {
    inner: Arc<Inner>,
}

struct Inner {
    next_watch_id: AtomicU64,
    watches: Mutex<HashMap<u64, Vec<WatchControl>>>,
    sender: Mutex<Option<mpsc::UnboundedSender<FileEvent>>>,
    receiver: Mutex<Option<EventStream>>,
    events: Arc<Mutex<Vec<FileEvent>>>,
    reconciles: Arc<Mutex<Vec<ReconcileRecord>>>,
    deps_factory: DepsFactory,
    poll_interval: Duration,
}

impl WatcherSource {
    /// The production source: platform deps (real USN journal + RDCW on
    /// Windows; a typed failure elsewhere — the watcher is a Windows
    /// fallback, and off-Windows assemblies degrade typed).
    pub fn new() -> Self {
        Self::with_factory(
            Box::new(crate::watcher::platform::default_deps_factory),
            DEFAULT_POLL_INTERVAL,
        )
    }

    /// A source over an injected deps factory — the test seam (scripted
    /// journal/probe/hints on any platform) and the host override seam.
    pub fn with_factory(deps_factory: DepsFactory, poll_interval: Duration) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        Self {
            inner: Arc::new(Inner {
                next_watch_id: AtomicU64::new(1),
                watches: Mutex::new(HashMap::new()),
                sender: Mutex::new(Some(sender)),
                receiver: Mutex::new(Some(receiver)),
                events: Arc::new(Mutex::new(Vec::new())),
                reconciles: Arc::new(Mutex::new(Vec::new())),
                deps_factory,
                poll_interval,
            }),
        }
    }

    /// The resynchronization log: every reconcile this source ran, why,
    /// and what the fresh scan found. Resynchronization is visible, never
    /// silent (spec D3).
    pub fn reconcile_log(&self) -> Vec<ReconcileRecord> {
        self.inner
            .reconciles
            .lock()
            .expect("reconcile log mutex poisoned")
            .clone()
    }

    /// Synchronous read of the replay log — the same data `fs.events`
    /// serves, without an await. For hosts and tests that poll from
    /// outside the async runtime.
    pub fn replay_events(&self, query: EventsQuery) -> Vec<FileEvent> {
        let events = self
            .inner
            .events
            .lock()
            .expect("watcher events mutex poisoned");
        events
            .iter()
            .filter(|event| query.watch_id.is_none_or(|id| event.watch_id == id))
            .take(query.limit.unwrap_or(usize::MAX))
            .cloned()
            .collect()
    }
}

impl Default for WatcherSource {
    fn default() -> Self {
        Self::new()
    }
}

impl FileEventSource for WatcherSource {
    fn watch_start(&self, request: WatchRequest) -> SourceFuture<'_, WatchAck> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if request.paths.is_empty() {
                return Err(FsError::Unavailable {
                    reason: "watch request has no paths".to_owned(),
                });
            }
            let watch_id = inner.next_watch_id.fetch_add(1, Ordering::SeqCst);
            let pump_sender = inner
                .sender
                .lock()
                .expect("watcher sender mutex poisoned")
                .as_ref()
                .ok_or(FsError::StreamTaken)?
                .clone();

            // One loop per watched path (per-volume journals). A forward
            // task per loop records events into the shared replay log and
            // pushes them onto the single pump stream.
            let mut controls = Vec::new();
            for path in &request.paths {
                let deps = (inner.deps_factory)(Path::new(path))
                    .map_err(|reason| FsError::Unavailable { reason })?;
                let cancel = Arc::new(tokio::sync::Notify::new());
                let (tx, mut rx) = mpsc::unbounded_channel::<FileEvent>();
                let log = Arc::clone(&inner.events);
                let pump = pump_sender.clone();
                tokio::spawn(async move {
                    while let Some(event) = rx.recv().await {
                        let mut events = log.lock().expect("watcher events mutex poisoned");
                        if events.len() >= MAX_RECORDED_EVENTS {
                            events.remove(0);
                        }
                        events.push(event.clone());
                        drop(events);
                        let _ = pump.send(event);
                    }
                });
                let reconciles = Arc::clone(&inner.reconciles);
                let poll_interval = inner.poll_interval;
                let cancel_for_loop = Arc::clone(&cancel);
                tokio::spawn(async move {
                    run_loop(
                        watch_id,
                        deps,
                        tx,
                        reconciles,
                        cancel_for_loop,
                        poll_interval,
                    )
                    .await;
                });
                controls.push(WatchControl { cancel });
            }

            inner
                .watches
                .lock()
                .expect("watcher watches mutex poisoned")
                .insert(watch_id, controls);
            Ok(WatchAck { watch_id })
        })
    }

    fn watch_stop(&self, watch_id: u64) -> SourceFuture<'_, WatchAck> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let controls = inner
                .watches
                .lock()
                .expect("watcher watches mutex poisoned")
                .remove(&watch_id)
                .ok_or(FsError::NoWatch { watch_id })?;
            for control in controls {
                control.cancel.notify_waiters();
            }
            Ok(WatchAck { watch_id })
        })
    }

    fn events(&self, query: EventsQuery) -> SourceFuture<'_, EventBatch> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let events = inner.events.lock().expect("watcher events mutex poisoned");
            let matched = events
                .iter()
                .filter(|event| query.watch_id.is_none_or(|id| event.watch_id == id))
                .take(query.limit.unwrap_or(usize::MAX))
                .cloned()
                .collect();
            Ok(EventBatch { events: matched })
        })
    }

    fn take_event_stream(&self) -> SourceFuture<'_, EventStream> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner
                .receiver
                .lock()
                .expect("watcher receiver mutex poisoned")
                .take()
                .ok_or(FsError::StreamTaken)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watcher::checkpoint::MemoryCheckpointStore;
    use crate::watcher::journal::{
        JournalHeader, RawUsnRecord, USN_REASON_CLOSE, USN_REASON_FILE_CREATE,
    };
    use crate::watcher::scan::{ScannedEntry, ScannedTree};

    // ---------- scripted platform ----------

    struct ScriptedJournal {
        state: Mutex<JournalState>,
        read_after_calls: Mutex<Vec<u64>>,
    }

    struct JournalState {
        header: JournalHeader,
        records: Vec<RawUsnRecord>,
    }

    impl ScriptedJournal {
        fn new(header: JournalHeader) -> Self {
            Self {
                state: Mutex::new(JournalState {
                    header,
                    records: Vec::new(),
                }),
                read_after_calls: Mutex::new(Vec::new()),
            }
        }

        fn add_record(&self, record: RawUsnRecord) {
            let mut state = self.state.lock().expect("journal state mutex poisoned");
            state.records.push(record);
            // The journal's next USN advances past the newest record.
            if let Some(last) = state.records.last() {
                state.header.next_usn = last.usn + 1;
            }
        }
    }

    impl UsnJournal for ScriptedJournal {
        fn query(&self) -> Result<JournalHeader, JournalError> {
            Ok(self
                .state
                .lock()
                .expect("journal state mutex poisoned")
                .header
                .clone())
        }

        fn read_after(&self, after_usn: u64) -> Result<Vec<RawUsnRecord>, JournalError> {
            self.read_after_calls
                .lock()
                .expect("read calls mutex poisoned")
                .push(after_usn);
            let state = self.state.lock().expect("journal state mutex poisoned");
            Ok(state
                .records
                .iter()
                .filter(|record| record.usn >= after_usn)
                .cloned()
                .collect())
        }
    }

    #[derive(Clone)]
    struct ScriptedProbe {
        tree: Arc<Mutex<ScannedTree>>,
    }

    impl ScriptedProbe {
        fn new(tree: ScannedTree) -> Self {
            Self {
                tree: Arc::new(Mutex::new(tree)),
            }
        }
    }

    impl FilesystemProbe for ScriptedProbe {
        fn scan_root(&self) -> Result<ScannedTree, String> {
            Ok(self.tree.lock().expect("probe tree mutex poisoned").clone())
        }
    }

    /// The test platform: one scripted journal/probe shared by all
    /// watches, a memory checkpoint store, and the hint sender the test
    /// drives. The deps factory hands the shared hint receiver to the
    /// first watch it builds (tests use single-path watches).
    struct ScriptedPlatform {
        journal: Arc<ScriptedJournal>,
        probe: ScriptedProbe,
        checkpoints: Arc<MemoryCheckpointStore>,
        hint_tx: mpsc::UnboundedSender<HintSignal>,
        hint_rx: Mutex<Option<mpsc::UnboundedReceiver<HintSignal>>>,
    }

    impl ScriptedPlatform {
        fn new(header: JournalHeader, tree: ScannedTree) -> Self {
            let journal = Arc::new(ScriptedJournal::new(header));
            let probe = ScriptedProbe::new(tree);
            let (hint_tx, hint_rx) = mpsc::unbounded_channel();
            Self {
                journal,
                probe,
                checkpoints: Arc::new(MemoryCheckpointStore::new()),
                hint_tx,
                hint_rx: Mutex::new(Some(hint_rx)),
            }
        }

        fn factory(&self) -> DepsFactory {
            let journal = Arc::clone(&self.journal);
            let probe = self.probe.clone();
            let checkpoints: Arc<dyn CheckpointStore> = self.checkpoints.clone();
            let hint_rx = Mutex::new(self.hint_rx.lock().unwrap().take());
            Box::new(move |_root| {
                let hints = hint_rx
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or_else(|| mpsc::unbounded_channel().1);
                Ok(WatcherDeps {
                    root: PathBuf::from("C:\\docs"),
                    journal: Box::new(SharedJournal(Arc::clone(&journal))),
                    probe: Box::new(probe.clone()),
                    checkpoints: Arc::clone(&checkpoints),
                    hints,
                })
            })
        }
    }

    /// Forward `UsnJournal` through a shared Arc (Box<dyn UsnJournal> is
    /// per-deps; the script state is shared across watches).
    struct SharedJournal(Arc<ScriptedJournal>);

    impl UsnJournal for SharedJournal {
        fn query(&self) -> Result<JournalHeader, JournalError> {
            self.0.query()
        }
        fn read_after(&self, after_usn: u64) -> Result<Vec<RawUsnRecord>, JournalError> {
            self.0.read_after(after_usn)
        }
    }

    fn header(journal_id: u64, first_usn: u64, next_usn: u64) -> JournalHeader {
        JournalHeader {
            journal_id,
            first_usn,
            next_usn,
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
                    filename: "src".into(),
                },
            ],
        }
    }

    fn record(usn: u64, frn: u64, reason: u32, name: &str) -> RawUsnRecord {
        RawUsnRecord {
            usn,
            frn,
            parent_frn: 2,
            reason,
            timestamp_filetime: 0,
            filename: name.to_owned(),
        }
    }

    /// Poll until `condition` passes, yielding between checks so the
    /// watcher tasks on this runtime make progress. Never blocks the
    /// runtime thread — a blocking wait here would starve the very tasks
    /// being waited on.
    async fn wait_for<F: Fn() -> bool>(condition: F) {
        for _ in 0..200 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not met within the wait budget");
    }

    /// Sync-view of an events query for the async `wait_for` closures:
    /// reads the shared replay log directly (the same data `fs.events`
    /// serves).
    fn recorded_events(source: &WatcherSource) -> Vec<FileEvent> {
        source.replay_events(EventsQuery::default())
    }

    // ---------- tests ----------

    /// The checkpoint resume test: a stored checkpoint resumes from its
    /// USN (read_after is called with exactly it), and the pass persists
    /// the journal's next USN as the new checkpoint.
    #[tokio::test]
    async fn checkpoint_resume_reads_from_the_saved_usn() {
        let platform = ScriptedPlatform::new(header(7, 0, 100), tree());
        platform
            .checkpoints
            .store(
                "c:\\docs",
                &Checkpoint {
                    journal_id: 7,
                    next_usn: 100,
                },
            )
            .unwrap();

        let deps = WatcherDeps {
            root: PathBuf::from("C:\\docs"),
            journal: Box::new(SharedJournal(Arc::clone(&platform.journal))),
            probe: Box::new(platform.probe.clone()),
            checkpoints: platform.checkpoints.clone(),
            hints: mpsc::unbounded_channel().1,
        };
        let mut map = FrnMap::default();
        let outcome = run_pass(1, &deps, &mut map).unwrap();

        // Resumed from the saved USN, not a full scan.
        assert!(outcome.reconciled.is_none());
        assert_eq!(
            platform.journal.read_after_calls.lock().unwrap().last(),
            Some(&100)
        );
        // The checkpoint advanced to the journal's next USN.
        assert_eq!(
            platform.checkpoints.load("c:\\docs").unwrap(),
            Some(Checkpoint {
                journal_id: 7,
                next_usn: 100
            })
        );
    }

    /// The journal-gap test: a stale checkpoint (journal id changed) is
    /// never resumed — the pass full-scans, records the reconcile, and
    /// re-establishes the checkpoint. No silent data loss: the next pass
    /// resumes from the re-established position.
    #[tokio::test]
    async fn journal_gap_triggers_a_recorded_reconcile_and_reestablishment() {
        let platform = ScriptedPlatform::new(header(7, 0, 100), tree());
        // A checkpoint from the dead journal generation.
        platform
            .checkpoints
            .store(
                "c:\\docs",
                &Checkpoint {
                    journal_id: 6,
                    next_usn: 100,
                },
            )
            .unwrap();

        let deps = WatcherDeps {
            root: PathBuf::from("C:\\docs"),
            journal: Box::new(SharedJournal(Arc::clone(&platform.journal))),
            probe: Box::new(platform.probe.clone()),
            checkpoints: platform.checkpoints.clone(),
            hints: mpsc::unbounded_channel().1,
        };
        let mut map = FrnMap::default();
        let outcome = run_pass(1, &deps, &mut map).unwrap();

        // The gap reconciled, recorded, and the map was rebuilt from the
        // fresh scan.
        let record = outcome.reconciled.expect("gap reconciles");
        assert_eq!(record.reason.kind(), "journal_gap");
        assert_eq!(record.entries, 2);
        assert_eq!(map.path_of(2), Some("C:\\docs\\src"));

        // The checkpoint was re-established on the live journal.
        assert_eq!(
            platform.checkpoints.load("c:\\docs").unwrap(),
            Some(Checkpoint {
                journal_id: 7,
                next_usn: 100
            })
        );

        // The next pass resumes (no second reconcile).
        let outcome = run_pass(1, &deps, &mut map).unwrap();
        assert!(outcome.reconciled.is_none());
    }

    /// The overflow test at the trait seam: a forced overflow
    /// (`HintSignal::Overflow` — the zero-byte completion /
    /// `ERROR_NOTIFY_ENUM_DIR` shape the platform reader reports) triggers
    /// a full reconciliation, recorded with the `hint_overflow` kind, and
    /// the journal's record still flows — nothing silently lost.
    #[tokio::test]
    async fn forced_hint_overflow_triggers_a_recorded_full_reconciliation() {
        let platform = ScriptedPlatform::new(header(7, 0, 100), tree());
        let source = Arc::new(WatcherSource::with_factory(
            platform.factory(),
            Duration::from_millis(20),
        ));
        let ack = source
            .watch_start(WatchRequest {
                paths: vec!["C:\\docs".into()],
            })
            .await
            .unwrap();
        // Let the initial pass (full scan, no events) settle.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The change the hint stream lost: the journal holds it.
        platform.journal.add_record(record(
            100,
            5,
            USN_REASON_FILE_CREATE | USN_REASON_CLOSE,
            "a.txt",
        ));

        // Force the overflow through the trait seam.
        platform
            .hint_tx
            .send(HintSignal::Overflow {
                detail: "zero-byte completion (buffer overflow)".to_owned(),
            })
            .unwrap();

        wait_for(|| {
            source
                .reconcile_log()
                .iter()
                .any(|record| record.reason.kind() == "hint_overflow")
        })
        .await;
        let record = source
            .reconcile_log()
            .into_iter()
            .find(|record| record.reason.kind() == "hint_overflow")
            .unwrap();
        assert!(record.reason.detail().contains("zero-byte"));

        // The journal's record survived the overflow: the pass after the
        // reconcile emits it.
        wait_for(|| !recorded_events(&source).is_empty()).await;
        let batch = source.events(EventsQuery::default()).await.unwrap();
        assert_eq!(batch.events[0].path, "C:\\docs\\src\\a.txt");
        assert_eq!(batch.events[0].action, "created");
        assert_eq!(batch.events[0].watch_id, ack.watch_id);

        source.watch_stop(ack.watch_id).await.unwrap();
    }

    /// The hint/authority separation test, end to end: duplicated hints
    /// never corrupt the authoritative view — after the journal's event
    /// is delivered once, duplicate hints for the same path run no pass
    /// and emit nothing.
    #[tokio::test]
    async fn duplicated_hints_deliver_the_journal_event_exactly_once() {
        let platform = ScriptedPlatform::new(header(7, 0, 100), tree());
        let source = Arc::new(WatcherSource::with_factory(
            platform.factory(),
            Duration::from_millis(20),
        ));
        let ack = source
            .watch_start(WatchRequest {
                paths: vec!["C:\\docs".into()],
            })
            .await
            .unwrap();
        let mut stream = source.take_event_stream().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The change lands, then one real hint plus two duplicates.
        // FILE_CREATE (not DATA_OVERWRITE): the record must be one the
        // map can resolve — a create inserts the FRN — so the event is
        // emitted and the test exercises duplication, not a map gap.
        platform.journal.add_record(record(
            100,
            5,
            USN_REASON_FILE_CREATE | USN_REASON_CLOSE,
            "a.txt",
        ));
        for _ in 0..3 {
            platform
                .hint_tx
                .send(HintSignal::Hint(Hint {
                    path: "C:\\docs\\src\\a.txt".into(),
                    action: "modified".into(),
                }))
                .unwrap();
        }
        eprintln!("DBG: hints sent, waiting for delivery");

        let first = tokio::time::timeout(Duration::from_secs(2), stream.recv())
            .await
            .expect("the journal event arrives")
            .expect("event present");
        assert_eq!(first.path, "C:\\docs\\src\\a.txt");

        // Drain briefly: no second copy may arrive from the duplicates.
        let extra = tokio::time::timeout(Duration::from_millis(150), stream.recv()).await;
        assert!(
            extra.is_err(),
            "duplicate hints must not re-deliver the authoritative event, got {extra:?}"
        );

        source.watch_stop(ack.watch_id).await.unwrap();
    }

    /// A live hint for a *new* journal record wakes delivery ahead of the
    /// poll interval — the hint's latency job — and the emitted event is
    /// the journal's, not the hint's.
    #[tokio::test]
    async fn a_live_hint_delivers_the_journal_event_promptly() {
        let platform = ScriptedPlatform::new(header(7, 0, 100), tree());
        let source = Arc::new(WatcherSource::with_factory(
            platform.factory(),
            Duration::from_secs(60), // poll would never fire in-test
        ));
        let ack = source
            .watch_start(WatchRequest {
                paths: vec!["C:\\docs".into()],
            })
            .await
            .unwrap();
        let mut stream = source.take_event_stream().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The change lands, then the hint wakes the watcher.
        platform.journal.add_record(record(
            100,
            5,
            USN_REASON_FILE_CREATE | USN_REASON_CLOSE,
            "new.txt",
        ));
        platform
            .hint_tx
            .send(HintSignal::Hint(Hint {
                path: "C:\\docs\\src\\new.txt".into(),
                action: "created".into(),
            }))
            .unwrap();

        let event = tokio::time::timeout(Duration::from_secs(2), stream.recv())
            .await
            .expect("the hint wakes delivery well inside the poll interval")
            .expect("event present");
        assert_eq!(event.path, "C:\\docs\\src\\new.txt");
        assert_eq!(
            event.action, "created",
            "the journal's action, not the hint's"
        );

        source.watch_stop(ack.watch_id).await.unwrap();
    }

    /// Source-agnosticism, end to end: the same capability path D1's
    /// scripted backend serves also serves the watcher — register, grant,
    /// start a watch through `fs.watch_start`, deliver via the journal,
    /// and read it back through `fs.events`. The consumer never learns
    /// which source produced the event.
    #[tokio::test]
    async fn watcher_source_serves_the_capability_contract() {
        use crate::capability::register_fs_event_capabilities;
        use soryn_core::{grant_scope, CapabilityRegistry, Principal, Scope};

        let platform = ScriptedPlatform::new(header(7, 0, 100), tree());
        let source = Arc::new(WatcherSource::with_factory(
            platform.factory(),
            Duration::from_millis(20),
        ));

        let registry = Arc::new(CapabilityRegistry::new());
        register_fs_event_capabilities(&registry, Arc::clone(&source) as _).unwrap();

        let user = Principal::new("test.shell");
        for capability in ["fs.watch_start", "fs.events"] {
            grant_scope(&registry, user.clone(), Scope::new(capability));
        }

        let output = registry
            .invoke(
                "fs.watch_start",
                &user,
                serde_json::json!({
                    "paths": ["C:\\docs"],
                    "react": {"capability": "test.reaction", "owner": "test.shell"}
                }),
            )
            .await
            .unwrap();
        let watch_id = output["watch_id"].as_u64().unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // A change + hint → the event is queryable through fs.events.
        platform.journal.add_record(record(
            100,
            5,
            USN_REASON_FILE_CREATE | USN_REASON_CLOSE,
            "via-capability.txt",
        ));
        platform
            .hint_tx
            .send(HintSignal::Hint(Hint {
                path: "C:\\docs\\src\\via-capability.txt".into(),
                action: "created".into(),
            }))
            .unwrap();

        // The event is queryable through fs.events — poll the replay
        // log (the same data fs.events serves) without blocking the
        // runtime, then assert through the capability itself.
        wait_for(|| !recorded_events(&source).is_empty()).await;

        let batch = registry
            .invoke("fs.events", &user, serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(
            batch["events"][0]["path"],
            "C:\\docs\\src\\via-capability.txt"
        );
        assert_eq!(batch["events"][0]["watch_id"], watch_id);
    }

    /// A bare-CLOSE record (no event reason) advances the view without
    /// emitting — the checkpoint moves, no event is fabricated.
    #[tokio::test]
    async fn reasonless_records_advance_without_emitting() {
        let platform = ScriptedPlatform::new(header(7, 0, 100), tree());
        let source = Arc::new(WatcherSource::with_factory(
            platform.factory(),
            Duration::from_millis(20),
        ));
        let ack = source
            .watch_start(WatchRequest {
                paths: vec!["C:\\docs".into()],
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        platform
            .journal
            .add_record(record(100, 9, USN_REASON_CLOSE, "ignored.txt"));
        platform
            .hint_tx
            .send(HintSignal::Hint(Hint {
                path: "C:\\docs\\src\\ignored.txt".into(),
                action: "modified".into(),
            }))
            .unwrap();

        // The pass ran (checkpoint advanced) but emitted nothing.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(recorded_events(&source).is_empty());
        assert_eq!(
            platform.checkpoints.load("c:\\docs").unwrap(),
            Some(Checkpoint {
                journal_id: 7,
                next_usn: 101
            })
        );

        source.watch_stop(ack.watch_id).await.unwrap();
    }
}

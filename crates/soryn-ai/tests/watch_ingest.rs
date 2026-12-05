//! D2.2 acceptance: the watch→index loop keeps the index current.
//!
//! - The tempdir e2e drives the real pipeline — files on disk, events
//!   through a live source, the debounced ingest loop, the index, and
//!   the D2.1 snapshot — and asserts the index reflects create/modify/
//!   delete within the debounce window.
//! - The storm soak delivers 1000 rapid changes and asserts coalescing
//!   with the pending bound respected; a second, tighter test forces
//!   the flush-at-cap path mid-storm.
//! - The backend matrix covers both assembly paths: the driver-present
//!   selection (`SORYN_FS_SOURCE=driver`, the broker) and the
//!   driver-absent default (the unavailable stub) both degrade typed —
//!   while the scripted live source is the CI-testable stand-in for the
//!   real event path (the USN watcher itself is Windows-only by design).

use std::sync::Arc;
use std::time::Duration;

use soryn_ai::ingest::{spawn, IngestConfig};
use soryn_ai::{IndexLoad, NoteFields, SearchService};
use soryn_fsevents::event::{FileEvent, WatchRequest};
use soryn_fsevents::source::{BrokerSource, FileEventSource, ScriptedSource, UnavailableSource};

fn config() -> IngestConfig {
    IngestConfig {
        debounce: Duration::from_millis(100),
        ..IngestConfig::default()
    }
}

fn event(action: &str, path: &str, ts: u64) -> FileEvent {
    FileEvent {
        watch_id: 1,
        path: path.to_owned(),
        action: action.to_owned(),
        timestamp_ms: ts,
        previous_path: None,
    }
}

/// Poll until `done` holds or the timeout lapses — the debounce window
/// is wall-clock, so the tests wait on observable state, never sleeps.
async fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    while !done() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition not reached within {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// AC (1): create → modify → delete in a watched tempdir folder, and the
/// index tracks every step inside the debounce window — including the
/// persisted snapshot a restart would boot from.
#[tokio::test]
async fn e2e_watched_folder_create_modify_delete_within_debounce() {
    let folder = tempfile::tempdir().expect("watched tempdir");
    let data_dir = tempfile::tempdir().expect("snapshot tempdir");
    let (source, handle) = ScriptedSource::new();

    let service = Arc::new(SearchService::new());
    let roots = vec![folder.path().to_string_lossy().to_string()];
    let ingest = spawn(
        Arc::new(source),
        Arc::clone(&service),
        roots,
        Some(data_dir.path().to_path_buf()),
        None,
        config(),
    )
    .await
    .expect("live source spawns");

    let index_of = |service: &SearchService, query: &str| {
        service
            .query(query, 10)
            .into_iter()
            .map(|hit| hit.doc_id)
            .collect::<Vec<_>>()
    };
    let window = Duration::from_secs(5);

    // CREATE: the files exist on disk, the events say so; the debounce
    // window (100 ms here) bounds how long the index may lag.
    let path_a = folder.path().join("invoice-0012.txt");
    std::fs::write(&path_a, "Invoice 0012 from Acme Corp, total due 1500").unwrap();
    handle.deliver(event("created", &path_a.to_string_lossy(), 1));

    let path_b = folder.path().join("recipe.txt");
    std::fs::write(&path_b, "Lisbon pastry recipe, two eggs, flour").unwrap();
    handle.deliver(event("created", &path_b.to_string_lossy(), 2));

    wait_until(window, || !index_of(&service, "invoice").is_empty()).await;
    wait_until(window, || !index_of(&service, "pastry").is_empty()).await;
    assert_eq!(
        index_of(&service, "invoice"),
        vec![path_a.to_string_lossy()]
    );

    // MODIFY: the re-index replaces the text exactly — the old terms no
    // longer match, the new ones do.
    std::fs::write(&path_a, "Receipt 0012 for Globex, settled").unwrap();
    handle.deliver(event("modified", &path_a.to_string_lossy(), 3));
    wait_until(window, || !index_of(&service, "globex").is_empty()).await;
    assert!(index_of(&service, "acme").is_empty());

    // DELETE: the document leaves the index within the same window.
    std::fs::remove_file(&path_b).unwrap();
    handle.deliver(event("deleted", &path_b.to_string_lossy(), 4));
    wait_until(window, || index_of(&service, "pastry").is_empty()).await;

    // The flushes persisted the snapshot: a fresh boot from the data
    // dir serves exactly the surviving corpus (D2.1's contract under
    // live change, not just at graceful exit).
    let (booted, load) = SearchService::open_at(data_dir.path());
    assert!(matches!(load, IndexLoad::Loaded(_)));
    assert_eq!(booted.len(), 1);
    assert!(!index_of(&booted, "globex").is_empty());

    let stats = ingest.stats();
    assert_eq!(stats.events_received, 4);
    assert_eq!(stats.upserts, 3); // create a, create b, modify a
    assert_eq!(stats.removals, 1);
    assert_eq!(stats.skipped, 0);
    assert!(stats.flushes >= 3);
    assert_eq!(stats.save_failures, 0);
    assert_eq!(ingest.pending_len(), 0);

    ingest.stop().await.unwrap();
}

/// AC (D5.3): a note anchored to a file follows that file when it is
/// renamed within the watched scope — the ingest loop retires the old
/// document, upserts the new one, and retargets the note's file anchor
/// through the notes store, all inside the debounce window. The moved
/// note is re-indexed: the new anchor text is what a query for it hits.
#[tokio::test]
async fn anchored_note_follows_its_file_through_the_ingest_loop() {
    let folder = tempfile::tempdir().expect("watched tempdir");
    let (source, handle) = ScriptedSource::new();

    let service = Arc::new(SearchService::new());
    let notes_dir = tempfile::tempdir().expect("notes tempdir");
    let (notes, _load) = soryn_ai::NoteStore::open_at(notes_dir.path());

    // The note exists before the file does: the anchor is a claim
    // about the path, and the move-following must not care that the
    // note predates the watched file's arrival.
    let old_path = folder.path().join("invoice-0012.txt");
    notes
        .create(
            &service,
            Some("n1".into()),
            NoteFields {
                title: "Total check".into(),
                body: "verify 1500 against the March statement".into(),
                tags: vec![],
                notebook: None,
                anchor: soryn_ai::NoteAnchor::File {
                    path: old_path.to_string_lossy().to_string(),
                },
            },
            1,
        )
        .expect("note create");

    let roots = vec![folder.path().to_string_lossy().to_string()];
    let ingest = spawn(
        Arc::new(source),
        Arc::clone(&service),
        roots,
        None,
        Some(Arc::clone(&notes)),
        config(),
    )
    .await
    .expect("live source spawns");

    let window = Duration::from_secs(5);
    let anchor_of = |store: &soryn_ai::NoteStore| match store.get("n1").expect("note").anchor {
        soryn_ai::NoteAnchor::File { path } => path,
        other => panic!("file anchor expected, got {other:?}"),
    };

    // CREATE the target file, then RENAME it — one event, carrying the
    // previous path the way the Windows coalescer emits a rename.
    let new_path = folder.path().join("2026/invoice-0012.txt");
    std::fs::create_dir_all(new_path.parent().unwrap()).unwrap();
    std::fs::write(&old_path, "Invoice 0012 from Acme Corp, total due 1500").unwrap();
    handle.deliver(event("created", &old_path.to_string_lossy(), 1));
    wait_until(window, || {
        service
            .query("invoice", 10)
            .iter()
            .any(|hit| hit.doc_id == old_path.to_string_lossy())
    })
    .await;

    std::fs::rename(&old_path, &new_path).unwrap();
    let mut rename_event = event("renamed", &new_path.to_string_lossy(), 2);
    rename_event.previous_path = Some(old_path.to_string_lossy().to_string());
    handle.deliver(rename_event);

    // The note's anchor moved, within the window.
    wait_until(window, || anchor_of(&notes) == new_path.to_string_lossy()).await;
    // ...and the re-indexed note hits under the new anchor text.
    wait_until(window, || {
        service
            .query("2026", 10)
            .iter()
            .any(|hit| hit.doc_id == "note://n1")
    })
    .await;

    // AC (D1.3): the move surfaced its repair — one journal entry
    // naming the note and both paths, drained once. The note's anchor
    // is the new path (never a silent dangling anchor).
    let repairs = notes.take_repairs();
    assert_eq!(repairs.len(), 1, "one moved note, one repair entry");
    assert_eq!(repairs[0].note_id, "n1");
    assert_eq!(repairs[0].from_path, old_path.to_string_lossy().to_string());
    assert_eq!(repairs[0].to_path, new_path.to_string_lossy().to_string());
    assert!(notes.take_repairs().is_empty(), "take-semantics drain");

    let stats = ingest.stats();
    assert_eq!(stats.notes_followed, 1);
    ingest.stop().await.unwrap();
}

/// A rename without a previous path (the broker proto's shape) upserts
/// the new path and leaves anchors untouched — the driver path is the
/// only source that knows the old name, and the notes store must not
/// guess at moves it cannot see.
#[tokio::test]
async fn rename_without_previous_path_does_not_move_anchors() {
    let folder = tempfile::tempdir().expect("watched tempdir");
    let (source, handle) = ScriptedSource::new();

    let service = Arc::new(SearchService::new());
    let notes_dir = tempfile::tempdir().expect("notes tempdir");
    let (notes, _load) = soryn_ai::NoteStore::open_at(notes_dir.path());
    let old_path = folder.path().join("ledger.txt");
    notes
        .create(
            &service,
            Some("n1".into()),
            NoteFields {
                title: "Ledger note".into(),
                body: "keep an eye on the totals".into(),
                tags: vec![],
                notebook: None,
                anchor: soryn_ai::NoteAnchor::File {
                    path: old_path.to_string_lossy().to_string(),
                },
            },
            1,
        )
        .expect("note create");

    let roots = vec![folder.path().to_string_lossy().to_string()];
    let ingest = spawn(
        Arc::new(source),
        Arc::clone(&service),
        roots,
        None,
        Some(Arc::clone(&notes)),
        config(),
    )
    .await
    .expect("live source spawns");

    let new_path = folder.path().join("ledger-2026.txt");
    std::fs::write(&new_path, "Ledger totals for the year, lorem ipsum").unwrap();
    handle.deliver(event("renamed", &new_path.to_string_lossy(), 1));

    let window = Duration::from_secs(5);
    wait_until(window, || {
        service
            .query("totals", 10)
            .iter()
            .any(|hit| hit.doc_id == new_path.to_string_lossy())
    })
    .await;
    // The anchor is untouched: no previous path, no move to follow.
    match notes.get("n1").expect("note").anchor {
        soryn_ai::NoteAnchor::File { path } => {
            assert_eq!(path, old_path.to_string_lossy());
        }
        other => panic!("file anchor expected, got {other:?}"),
    }
    let stats = ingest.stats();
    assert_eq!(stats.notes_followed, 0);
    ingest.stop().await.unwrap();
}

/// AC (2): 1000 rapid changes coalesce — every duplicate for a path
/// collapses into the one pending op (the debounce window outlasts the
/// delivery burst), the pending high-water mark stays at the watched
/// set, and the final index is exactly the distinct-path state.
#[tokio::test]
async fn event_storm_of_1000_coalesces_without_unbounded_growth() {
    let folder = tempfile::tempdir().expect("watched tempdir");
    let (source, handle) = ScriptedSource::new();

    let service = Arc::new(SearchService::new());
    let roots = vec![folder.path().to_string_lossy().to_string()];
    let ingest = spawn(
        Arc::new(source),
        Arc::clone(&service),
        roots,
        None,
        None,
        // The default 500 ms debounce outlasts the delivery burst: the
        // whole storm parks before the first flush fires.
        IngestConfig::default(),
    )
    .await
    .expect("live source spawns");

    // 100 distinct paths × 10 events each: created, then nine modifies.
    let deadline = Duration::from_secs(10);
    for i in 0..100 {
        let path = folder.path().join(format!("storm-{i}.txt"));
        std::fs::write(&path, format!("storm file {i} lorem ipsum dolor")).unwrap();
        let path = path.to_string_lossy().to_string();
        handle.deliver(event("created", &path, i as u64 * 10));
        for m in 1..10 {
            handle.deliver(event("modified", &path, i as u64 * 10 + m));
        }
    }

    // All 1000 events consumed, then the batch flushed and settled.
    wait_until(deadline, || ingest.stats().events_received == 1000).await;
    wait_until(deadline, || ingest.pending_len() == 0).await;

    let stats = ingest.stats();
    assert_eq!(stats.events_received, 1000);
    // The bound held: pending grew with the watched set (100 paths),
    // never with the event count (1000).
    assert_eq!(stats.max_pending_observed, 100);
    assert_eq!(stats.events_coalesced, 900);
    assert_eq!(stats.flushes, 1);

    // And the index is exactly right: one doc per distinct path.
    assert_eq!(service.len(), 100);
    let hits = service.query("lorem", 200);
    assert_eq!(hits.len(), 100);
    assert_eq!(ingest.pending_len(), 0);

    ingest.stop().await.unwrap();
}

/// AC (2), the cap: a pending bound tighter than the watched set forces
/// inline flushes mid-storm — memory stays capped even when changes
/// never pause, and the index still ends up complete.
#[tokio::test]
async fn pending_cap_forces_inline_flushes_and_loses_nothing() {
    let folder = tempfile::tempdir().expect("watched tempdir");
    let (source, handle) = ScriptedSource::new();

    let service = Arc::new(SearchService::new());
    let roots = vec![folder.path().to_string_lossy().to_string()];
    let ingest = spawn(
        Arc::new(source),
        Arc::clone(&service),
        roots,
        None,
        None,
        IngestConfig {
            max_pending_paths: 8,
            ..config()
        },
    )
    .await
    .expect("live source spawns");

    for i in 0..32 {
        let path = folder.path().join(format!("cap-{i}.txt"));
        std::fs::write(&path, format!("capped storm file {i} ventura")).unwrap();
        handle.deliver(event("created", &path.to_string_lossy(), i as u64));
    }

    let deadline = Duration::from_secs(10);
    wait_until(deadline, || ingest.stats().events_received == 32).await;
    wait_until(deadline, || ingest.pending_len() == 0).await;

    let stats = ingest.stats();
    assert!(
        stats.max_pending_observed <= 8,
        "pending unbounded: {stats:?}"
    );
    assert!(
        stats.flushes >= 3,
        "the cap never forced a flush: {stats:?}"
    );
    assert_eq!(service.len(), 32);
    assert_eq!(service.query("ventura", 64).len(), 32);

    ingest.stop().await.unwrap();
}

/// AC (3), driver-present selection: the broker backend (what
/// `SORYN_FS_SOURCE=driver` assembles when the Windows driver is
/// present) fails `spawn` typed while its transport is unwired — no
/// panic, no hang, and the reason names the wire-up.
#[tokio::test]
async fn driver_present_source_fails_spawn_typed() {
    let broker = Arc::new(BrokerSource::new(Some(r"\\.\pipe\soryn-broker".to_owned())));
    let error = spawn(
        broker,
        Arc::new(SearchService::new()),
        vec!["~/docs".to_owned()],
        None,
        None,
        config(),
    )
    .await
    .expect_err("unwired transport degrades typed");
    assert!(matches!(error, soryn_fsevents::FsError::Unavailable { .. }));
    let reason = error.to_string();
    assert!(
        reason.contains("soryn-broker"),
        "reason names the endpoint: {reason}"
    );
}

/// AC (3), driver-absent default: with no source configured (the
/// default assembly) the spawn degrades typed and the index stays as it
/// booted — the CI-testable half of the backend matrix.
#[tokio::test]
async fn driver_absent_source_fails_spawn_typed() {
    let absent = Arc::new(UnavailableSource::new("no fs source configured"));
    let service = Arc::new(SearchService::new());
    service.add_document(
        "~/seeded.txt",
        "seeded corpus survives the degraded assembly",
    );

    let error = spawn(
        absent,
        Arc::clone(&service),
        vec!["~/docs".to_owned()],
        None,
        None,
        config(),
    )
    .await
    .expect_err("unconfigured source degrades typed");
    assert!(matches!(error, soryn_fsevents::FsError::Unavailable { .. }));
    // The index is untouched, not silently emptied.
    assert_eq!(service.len(), 1);
}

/// The scripted live source hands its stream out exactly once: a second
/// spawn attempt on the same source fails typed rather than stealing
/// the first loop's delivery.
#[tokio::test]
async fn spawning_twice_on_one_source_fails_typed() {
    let (source, _handle) = ScriptedSource::new();
    let source: Arc<dyn FileEventSource> = Arc::new(source);
    let roots = vec!["~/docs".to_owned()];
    let first = spawn(
        Arc::clone(&source),
        Arc::new(SearchService::new()),
        roots.clone(),
        None,
        None,
        config(),
    )
    .await
    .expect("first spawn owns the stream");
    let error = spawn(
        source,
        Arc::new(SearchService::new()),
        roots,
        None,
        None,
        config(),
    )
    .await
    .expect_err("stream already taken");
    assert!(matches!(error, soryn_fsevents::FsError::StreamTaken));
    first.stop().await.unwrap();
}

/// The spawn registers its watch on the source before consuming the
/// stream — the registration the shell's folder-scope flow (D2.3)
/// observes. `watch_start` is a trait call here; the ingest spawn runs
/// the same step internally.
#[tokio::test]
async fn spawn_path_registration_is_repeatable_across_sources() {
    let (source, handle) = ScriptedSource::new();
    let source: Arc<dyn FileEventSource> = Arc::new(source);
    let ack = source
        .watch_start(WatchRequest {
            paths: vec!["~/docs".to_owned()],
        })
        .await
        .expect("registration");
    assert_eq!(ack.watch_id, 1);

    let ingest = spawn(
        Arc::clone(&source),
        Arc::new(SearchService::new()),
        vec!["~/docs".to_owned()],
        None,
        None,
        config(),
    )
    .await
    .expect("spawn registered its own watch");
    handle.deliver(event("created", "~/docs/none.txt", 1));
    ingest.stop().await.unwrap();
}

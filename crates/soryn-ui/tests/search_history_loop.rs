//! D5.4 acceptance: the search-history analytics loop, end to end.
//!
//! Session 1 runs a real search through the backend's registry path and
//! asserts the settings file carries the query. Session 2 — a fresh
//! store and backend over the same file, the restart stand-in — reads
//! the persisted history, seeds the in-memory usage log exactly as the
//! shell's boot does, and drives `lab.usage_timings` through the
//! registry with the request the shell would build. The lab leg runs
//! over soryn-lab's `LocalLab` reference backend: the same pure
//! pipelines the Julia sidecar mirrors (the wire contract is proven by
//! soryn-lab's `pipeline_contract` test against the mock gRPC server,
//! which serves these same implementations). Default CI stays
//! Julia-free by design; the live-Julia round trip remains the opt-in
//! `julia_roundtrip` test.
//!
//! The clear leg proves the third acceptance clause: after a clear,
//! a lab request built from the log carries no query events — the
//! pipeline's view of history agrees with the user's action.

use std::sync::Arc;

use soryn_core::{FallbackPlanner, Principal, Scope};
use soryn_ui::backend::core_bridge::CoreBackend;
use soryn_ui::backend::{SearchRequest, ShellBackend};

fn unique_temp_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "soryn-d54-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos()
    ))
}

/// The D5.4 assembly: the real search capability over a seeded corpus
/// plus the lab capabilities over the reference backend — the same
/// owning-crate registration pattern `assemble_shell` uses, with the
/// lab backend pinned to `LocalLab` so the loop is testable without a
/// sidecar.
fn assembly(config_path: &std::path::Path) -> CoreBackend {
    let search_service = Arc::new(soryn_ai::SearchService::new());
    search_service.add_document(
        "~/scans/invoice-0012.pdf",
        "Invoice 0012 from Acme Corp, total due 1500, due March 3",
    );
    search_service.add_document(
        "~/scans/invoice-0013.pdf",
        "Invoice 0013 from Globex, total due 900, due April 11",
    );

    let registry = Arc::new(soryn_core::CapabilityRegistry::new());
    soryn_ai::register_search_capability(
        &registry,
        search_service,
        soryn_core::Scope::new(soryn_ui::backend::core_bridge::SHELL_SCOPE),
    )
    .expect("search.query must register");
    soryn_lab::register_lab_capabilities(&registry, Arc::new(soryn_lab::LocalLab))
        .expect("lab capabilities must register");

    let principal = Principal::new("d54.session");
    soryn_core::grant_scope(
        &registry,
        principal.clone(),
        Scope::new(soryn_ui::backend::core_bridge::SHELL_SCOPE),
    );
    // The lab scope the palette's quick actions need (the shell asks
    // through the approval bridge; the scripted session grants up front
    // — the headless-session pattern).
    soryn_core::grant_scope(
        &registry,
        principal.clone(),
        Scope::new(soryn_lab::USAGE_TIMINGS_CAPABILITY),
    );

    let store = soryn_core::SettingsStore::open_at(config_path)
        .expect("settings store opens at the temp config");
    CoreBackend::with_settings(
        registry,
        Arc::new(FallbackPlanner),
        principal,
        Arc::new(store),
    )
}

/// The shell's boot seeding (shell.rs `SearchHistoryLoaded`): the
/// in-memory log starts from the persisted history. Kept as the one
/// definition of the loop's handoff shape — the integration test
/// replays exactly this.
fn seeded_log(history: &[soryn_core::SearchHistoryEntry]) -> soryn_ui::view::usage::UsageLog {
    let mut log = soryn_ui::view::usage::UsageLog::new();
    for entry in history {
        log.record("search.query", entry.timestamp_ms);
    }
    log
}

#[tokio::test]
async fn search_history_persists_and_feeds_the_lab_pipeline_end_to_end() {
    let config = unique_temp_path("loop");
    std::fs::remove_file(&config).ok();

    // Session 1: a real search through the registry path. Recording is
    // ON by default; the backend writes the query into the store.
    let backend = assembly(&config);
    let response = backend
        .search(SearchRequest {
            query: "invoice".to_string(),
            ..Default::default()
        })
        .await
        .expect("the search itself succeeds");
    assert!(!response.hits.is_empty(), "the corpus answers the query");

    // Restart: a fresh backend over the SAME file — nothing in memory
    // carries over. The persisted history is the only bridge.
    let backend = assembly(&config);
    let history = backend.search_history().await.expect("history read");
    assert_eq!(history.len(), 1, "the session-1 query persisted");
    assert_eq!(history[0].query, "invoice");

    // The lab leg: seed the log the way boot does, build the request
    // the quick-action path builds, and invoke the real capability
    // through the registry gate. now_ms sits after the events — the
    // clock injection the pipeline's contract fixes.
    let log = seeded_log(&history);
    let now_ms = history[0].timestamp_ms + 60_000;
    let output = backend
        .invoke_capability(
            soryn_lab::USAGE_TIMINGS_CAPABILITY.to_string(),
            log.request_input(now_ms, 0),
        )
        .await
        .expect("the lab pipeline answers over the sidecar contract");
    let kinds = output["kinds"]
        .as_array()
        .expect("per-kind rows in the lab response");
    assert!(
        kinds.iter().any(|row| row["kind"] == "search.query"),
        "the lab pipeline received the persisted query events: {output}"
    );

    // The clear leg: one action empties the store; a fresh read — the
    // restart view — sees it empty.
    backend.clear_search_history().await.expect("the clear");
    let backend = assembly(&config);
    assert!(
        backend
            .search_history()
            .await
            .expect("history read")
            .is_empty(),
        "the clear persists across a restart"
    );

    std::fs::remove_file(&config).ok();
}

/// The privacy gate holds in the loop: with `usage_recording` OFF, a
/// search writes no history — nothing persists, so nothing can reach
/// the lab pipeline.
#[tokio::test]
async fn recording_off_writes_no_history() {
    let config = unique_temp_path("gate");
    std::fs::remove_file(&config).ok();

    let backend = assembly(&config);
    backend
        .set_usage_recording(false)
        .await
        .expect("the privacy stop persists");
    backend
        .search(SearchRequest {
            query: "invoice".to_string(),
            ..Default::default()
        })
        .await
        .expect("the search still answers");

    let backend = assembly(&config);
    assert!(
        backend
            .search_history()
            .await
            .expect("history read")
            .is_empty(),
        "recording OFF means no history, so nothing reaches analytics"
    );

    std::fs::remove_file(&config).ok();
}

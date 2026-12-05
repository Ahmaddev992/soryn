//! SORYN desktop binary. GUI mode opens the iced shell; `--headless`
//! drives the full session (backend, view-models, scene loop) with no
//! display — the CI smoke-run target.

use std::process::ExitCode;
use std::sync::Arc;

use iced::Subscription;
use soryn_core::Principal;
use soryn_ui::backend::core_bridge::{self, CoreBackend};
use soryn_ui::shell::{self, ShellState};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--headless") {
        return headless_main();
    }
    match gui_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("soryn-ui: {error}");
            eprintln!("(no display? run `soryn-ui --headless` for the smoke run)");
            ExitCode::FAILURE
        }
    }
}

fn gui_main() -> iced::Result {
    // D2.1: boot from the on-disk index snapshot when one exists. A
    // corrupt or foreign-version snapshot degrades typed (logged reason,
    // fresh index, re-index from source paths) — never a failed launch.
    let (search_service, index_load) = soryn_ai::SearchService::open();
    match &index_load {
        soryn_ai::IndexLoad::Loaded(state) => {
            tracing::info!(docs = state.index.len(), "search index restored from disk");
        }
        soryn_ai::IndexLoad::Rebuilt { reason, .. } => {
            tracing::warn!(%reason, "search index rebuilt from source paths");
        }
        soryn_ai::IndexLoad::Absent => {}
    }
    // Dogfood seed (off by default): `SORYN_DEMO_CORPUS=1` seeds the same
    // scripted documents the headless session uses, so the search pane
    // can be exercised in a live shell before folder indexing ships.
    // No effect on normal launches and CI — the index stays empty.
    if std::env::var("SORYN_DEMO_CORPUS").as_deref() == Ok("1") {
        search_service.add_document(
            "~/scans/invoice-0012.pdf",
            "Invoice 0012 from Acme Corp, total due 1500, due March 3",
        );
        search_service.add_document(
            "~/scans/invoice-0013.pdf",
            "Invoice 0013 from Globex, total due 900, due April 11",
        );
    }
    // D2.3: one assembly — the registry (with folders.manage registered
    // against its settings store) plus that same store, so the backend's
    // settings surface and the folder capability share one store.
    let assembly = core_bridge::stage1_assembly(search_service);
    let mut backend = CoreBackend::with_settings(
        assembly.registry.clone(),
        // D1.1: planner selection follows the assembly contract — the
        // local-LLM planner when built and configured, the fallback
        // otherwise (both catalog-validated). The default config path
        // is the same read assemble_shell performs; an unparsable
        // soryn.toml is a startup failure naming the path.
        core_bridge::shell_planner_from_config(),
        Principal::new("soryn.shell"),
        Arc::clone(&assembly.settings),
    );
    // D4.1: the backend owns the SAME search instance the assembly
    // registered `vision.ask` against — the save-exchange path needs it.
    backend.with_search(Arc::clone(&assembly.search));
    // D5.3: the backend owns the SAME notes store the assembly
    // registered `notes.manage` against — the settings export carries
    // its notes and an import restores into it.
    backend.with_notes(Arc::clone(&assembly.notes));
    backend.grant_shell_scope();

    let state = ShellState::new(Arc::new(backend), Principal::new("soryn.shell"));
    let boot = state.boot_task();

    iced::application("SORYN", shell::update, shell::view)
        .theme(|_| soryn_ui::shell::theme())
        .subscription(|_| {
            Subscription::batch([
                soryn_ui::shell::keyboard_subscription(),
                // D4.1: window file drops feed the vision surface.
                soryn_ui::shell::file_drop_subscription(),
            ])
        })
        .run_with(move || (state, boot))
}

fn headless_main() -> ExitCode {
    let session = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())
        .and_then(|runtime| runtime.block_on(soryn_ui::headless::run_session(128, 6)));

    match session {
        Ok(summary) => {
            println!("SORYN headless session — all local, no network");
            println!("  catalog:      {}", summary.catalog.join(", "));
            println!("  search hits:  {}", summary.search_hits);
            println!("  chat served:  {}", summary.chat_ok);
            println!(
                "  plan strip:   {:?} ({} steps)",
                summary.strip.status,
                summary.strip.steps.len()
            );
            println!(
                "  scene:        {} frames, rendered={}",
                summary.scene_frames, summary.scene_frames_rendered
            );
            println!(
                "  kernels:      dot_f32={:.4} (shm ring), chunk_hash64={:016x}, scan_tokens={} tokens",
                summary.kernel_dot, summary.kernel_hash, summary.kernel_tokens
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("soryn-ui headless session failed: {error}");
            ExitCode::FAILURE
        }
    }
}

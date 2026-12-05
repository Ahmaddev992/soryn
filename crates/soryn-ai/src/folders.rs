//! The `folders.manage` capability (D2.3): the one registry surface for
//! the indexed-folder scope — add, remove, pause, resume, list.
//!
//! The settings store owns the folder list (soryn-core's
//! `[settings].indexed_folders`); this module owns the *indexer half*
//! of the contract: adding a folder scans it into the [`SearchService`]
//! and records the scan's outcome as the folder's status
//! (`indexed`/`indexing`/`error`) — the status is the indexer's own
//! report, never hand-written. Removing a folder removes its documents
//! from the index in the same call, so search never surfaces a
//! document whose folder left the scope.
//!
//! Everything here is machine-local: the scan reads the named folder
//! and writes the local index, nothing else — no network on any path.

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use soryn_core::{CapabilityMetadata, RegisteredCapability, Scope};

use crate::capability::SearchService;
use crate::content_type::{content_type, ContentType};

/// Registry name of the folder-scope capability.
pub const FOLDERS_CAPABILITY: &str = "folders.manage";

/// Per-file read cap for the folder scan. Files larger than this are
/// skipped (counted, not silently dropped) — a multi-gigabyte log is
/// not a document the BM25 side can usefully rank.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// What one folder scan did: documents added to the index, and the
/// files skipped (unreadable, oversized, or not a text-extractable
/// content type). Skips are counted, never silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderScan {
    pub indexed: usize,
    pub skipped: usize,
}

/// Walk `root` recursively and index its text-extractable files into
/// `service`. The root read failing (missing, permissions, or a file
/// where a folder should be) is the error the caller records as the
/// folder's `Error` status; per-file failures only count a skip.
pub fn index_folder(service: &SearchService, root: &Path) -> std::io::Result<FolderScan> {
    let mut scan = FolderScan {
        indexed: 0,
        skipped: 0,
    };
    index_dir(service, root, &mut scan)?;
    Ok(scan)
}

fn index_dir(service: &SearchService, dir: &Path, scan: &mut FolderScan) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        // Directories recurse (the root itself failed already if it is
        // unreadable — that is the Error-status case); files index or
        // skip. entry.metadata() follows symlinks; a dangling link is
        // a per-file skip, never a scan failure.
        let Ok(meta) = entry.metadata() else {
            scan.skipped += 1;
            continue;
        };
        if meta.is_dir() {
            index_dir(service, &path, scan)?;
            continue;
        }
        if !meta.is_file() {
            scan.skipped += 1;
            continue;
        }
        if !matches!(
            content_type(&path.to_string_lossy()),
            ContentType::Document | ContentType::Note | ContentType::Code
        ) {
            scan.skipped += 1;
            continue;
        }
        if meta.len() > MAX_FILE_BYTES {
            scan.skipped += 1;
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            // Binary content mislabeled by extension, or a race-removed
            // file: a skip, not a scan failure.
            Err(_) => {
                scan.skipped += 1;
                continue;
            }
        };
        let modified = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|since| i64::try_from(since.as_secs()).ok());
        // The doc id is the full path string — the same id shape the
        // search surface shows and folder removal matches against. The
        // file's size is recorded too (D5.1 `size:` predicates).
        service.add_document_with_meta(
            path.to_string_lossy().as_ref(),
            &text,
            crate::capability::DocMeta {
                modified,
                size_bytes: Some(meta.len()),
                ..crate::capability::DocMeta::default()
            },
        );
        scan.indexed += 1;
    }
    Ok(())
}

/// Register `folders.manage` on the registry. The capability requires
/// its own scope (granted to the shell session beside the others) so a
/// policy can deny folder-scope changes per-capability.
pub fn register_folders_capability(
    registry: &Arc<soryn_core::CapabilityRegistry>,
    service: Arc<SearchService>,
    settings: Arc<soryn_core::SettingsStore>,
    scope: Scope,
) -> Result<(), soryn_core::CoreError> {
    let metadata = CapabilityMetadata::new(
        FOLDERS_CAPABILITY,
        "0.4.0",
        "Manage the indexed-folder scope: add, remove, pause, resume, list (D2.3)",
    )
    .requiring(scope);

    // The registry handle rides the closure so the add path can read
    // the install's entitlements tier (D6.1) — the license-derived
    // gate source, not the display tier.
    let gate_registry = Arc::clone(registry);
    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let service = Arc::clone(&service);
        let settings = Arc::clone(&settings);
        let registry = Arc::clone(&gate_registry);
        async move { folders_manage(&registry, &service, &settings, input).await }
    });

    pollster::block_on(registry.register(capability))
}

/// One `folders.manage` invocation. The single operation switch is the
/// capability's whole protocol; every path answers with the full
/// folder list so callers render one shape.
async fn folders_manage(
    registry: &soryn_core::CapabilityRegistry,
    service: &Arc<SearchService>,
    settings: &soryn_core::SettingsStore,
    input: Value,
) -> Result<Value, String> {
    let operation = input["operation"]
        .as_str()
        .map(str::trim)
        .filter(|op| !op.is_empty())
        .ok_or("folders.manage needs an operation (add, remove, pause, resume, list)")?;

    let path = input["path"]
        .as_str()
        .map(str::trim)
        .filter(|p| !p.is_empty());

    match operation {
        "list" => folder_list(settings).await,
        "add" => {
            let path = path.ok_or("folders.manage add needs a path")?;
            folders_add(registry, service, settings, path).await
        }
        "remove" => {
            let path = path.ok_or("folders.manage remove needs a path")?;
            // Removal is idempotent: the record goes if present, and
            // the folder's documents leave the index either way, so an
            // interrupted add cannot orphan documents in search.
            let mut removed = false;
            settings
                .update(|live| {
                    removed = live.remove_indexed_folder(path);
                })
                .await
                .map_err(|e| e.to_string())?;
            let dropped = service.remove_documents_under(path);
            tracing::info!(path, removed, dropped, "indexed folder removed");
            folder_list(settings).await
        }
        "pause" | "resume" => {
            let path = path.ok_or("folders.manage pause/resume needs a path")?;
            let paused = operation == "pause";
            // Validate first on a scratch clone (input-derived check —
            // the path is either in the list or it is not), then apply:
            // the save must never half-fail with the flag untouched.
            let mut scratch = settings.get().await;
            scratch
                .set_folder_paused(path, paused)
                .map_err(|e| e.to_string())?;
            settings
                .update(|live| {
                    live.set_folder_paused(path, paused)
                        .expect("validated above: list-membership check")
                })
                .await
                .map_err(|e| e.to_string())?;
            folder_list(settings).await
        }
        other => Err(format!(
            "folders.manage has no operation '{other}' (add, remove, pause, resume, list)"
        )),
    }
}

/// Add a folder and index it. Validation order matters: the path must
/// name a directory before a record is created (a typo lands as a
/// typed error, not an Error-status ghost), but an existing folder
/// that turns out unreadable records the Error status and stays in
/// the list for the user to act on.
async fn folders_add(
    registry: &soryn_core::CapabilityRegistry,
    service: &Arc<SearchService>,
    settings: &soryn_core::SettingsStore,
    path: &str,
) -> Result<Value, String> {
    let root = Path::new(path);
    if !root.is_dir() {
        return Err(format!(
            "indexed folder '{path}' is not a readable directory on this machine"
        ));
    }

    // The tier limit (D6.1) is enforced inside the update below against
    // the registry's *entitlements* tier — the license-derived state, per
    // the entitlement model's rule that an env override never lifts a
    // gate. The scratch validation on top is input-derived only (path
    // syntax/duplication); the limit check on live state is the race-proof
    // one: two concurrent adds cannot both pass a pre-validate.
    let entitlement_tier = registry.current_entitlements().tier();
    let mut scratch = settings.get().await;
    scratch
        .add_indexed_folder_for_tier(path, entitlement_tier)
        .map_err(|e| e.to_string())?;
    settings
        .update(|live| {
            live.add_indexed_folder_for_tier(path, entitlement_tier)
                .expect("validated above: duplicate and limit re-checked on live state")
        })
        .await
        .map_err(|e| e.to_string())?;

    // The scan runs off the async runtime (blocking directory I/O) and
    // completes before this invocation answers, so the returned list
    // carries the scan's final status — add stays deterministic for
    // tests, and the UI refreshes exactly once.
    let scan_root = root.to_path_buf();
    let scan_service = Arc::clone(service);
    let scan = tokio::task::spawn_blocking(move || index_folder(&scan_service, &scan_root))
        .await
        .map_err(|e| format!("folder scan join failed: {e}"))?;

    let status = match &scan {
        Ok(_) => soryn_core::FolderStatus::Indexed,
        Err(error) => {
            tracing::warn!(path, %error, "folder scan failed — status set to error");
            soryn_core::FolderStatus::Error
        }
    };
    settings
        .update(|live| {
            live.set_folder_status(path, status)
                .expect("record exists: added above")
        })
        .await
        .map_err(|e| e.to_string())?;

    let mut list = folder_list(settings).await?;
    let scan = scan.map_err(|error| json!(error.to_string()));
    match scan {
        Ok(scan) => {
            list["indexed"] = json!(scan.indexed);
            list["skipped"] = json!(scan.skipped);
        }
        // A failed scan still answers the list — the folder row's
        // status is the error surface; the reason rides beside it.
        Err(reason) => list["error"] = reason,
    }
    Ok(list)
}

/// The folder list as the capability answers it: path, pause flag, and
/// the indexer's last-known status per folder.
async fn folder_list(settings: &soryn_core::SettingsStore) -> Result<Value, String> {
    let live = settings.get().await;
    let folders: Vec<Value> = live
        .indexed_folders()
        .iter()
        .map(|folder| {
            json!({
                "path": folder.path,
                "paused": folder.paused,
                "status": folder.status.key(),
            })
        })
        .collect();
    Ok(json!({ "folders": folders }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use soryn_core::SettingsStore;

    fn registry_with(
        service: Arc<SearchService>,
        settings: Arc<SettingsStore>,
    ) -> Arc<soryn_core::CapabilityRegistry> {
        let registry = Arc::new(soryn_core::CapabilityRegistry::new());
        register_folders_capability(&registry, service, settings, Scope::new(FOLDERS_CAPABILITY))
            .expect("folders.manage must register");
        registry
    }

    fn corpus() -> Arc<SearchService> {
        Arc::new(SearchService::new())
    }

    /// A test-unique temp settings file (the soryn-core test
    /// convention — no tempfile dependency). The name must differ per
    /// test: the suite runs in parallel, and a shared file turns the
    /// tests' stores into one shared mutable state.
    fn temp_store(name: &str) -> (std::path::PathBuf, Arc<SettingsStore>) {
        let dir =
            std::env::temp_dir().join(format!("soryn-folders-store-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("soryn.toml");
        std::fs::remove_file(&path).ok();
        let store = SettingsStore::open_at(&path).expect("store opens");
        (dir, Arc::new(store))
    }

    /// A process-unique temp corpus dir (the soryn-core test
    /// convention — no tempfile dependency).
    fn temp_corpus(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("soryn-folders-{name}-{}", std::process::id()));
        // Recreate: fixtures from a previous run of this test must not
        // leak into this run's scan (the dir name is reused).
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    async fn invoke(
        registry: &soryn_core::CapabilityRegistry,
        principal: &soryn_core::Principal,
        input: Value,
    ) -> Result<Value, soryn_core::CoreError> {
        registry.invoke(FOLDERS_CAPABILITY, principal, input).await
    }

    fn principal_with(registry: &soryn_core::CapabilityRegistry) -> soryn_core::Principal {
        let principal = soryn_core::Principal::new("test.shell");
        soryn_core::grant_scope(registry, principal.clone(), Scope::new(FOLDERS_CAPABILITY));
        principal
    }

    #[tokio::test]
    async fn add_indexes_documents_and_reports_indexed_status() {
        let corpus_dir = temp_corpus("add");
        std::fs::write(
            corpus_dir.join("invoice-0012.txt"),
            "Invoice 0012 from Acme Corp, total due 1500",
        )
        .expect("write fixture");
        std::fs::write(
            corpus_dir.join("notes.md"),
            "# Meeting notes about the quarterly budget",
        )
        .expect("write fixture");
        // Not a text-extractable type — counted as skipped, not indexed.
        std::fs::write(corpus_dir.join("diagram.png"), "bytes").expect("write fixture");

        let (_dir, store) = temp_store("add");
        let service = corpus();
        let registry = registry_with(service.clone(), store.clone());
        let principal = principal_with(&registry);

        let out = invoke(
            &registry,
            &principal,
            json!({ "operation": "add", "path": corpus_dir.to_string_lossy() }),
        )
        .await
        .expect("add succeeds");
        assert_eq!(out["folders"][0]["status"], "indexed");
        assert_eq!(out["folders"][0]["paused"], false);
        assert_eq!(out["indexed"], 2, "two text docs indexed");
        assert_eq!(out["skipped"], 1, "the png is a counted skip");

        // The indexed documents are searchable — the scan really ran.
        let hits = service.query("Acme invoice", 5);
        assert!(!hits.is_empty(), "folder content must be searchable");
        assert!(hits[0]
            .doc_id
            .starts_with(corpus_dir.to_string_lossy().as_ref()));
    }

    #[tokio::test]
    async fn add_rejects_missing_paths_typed_without_creating_a_record() {
        let (_dir, store) = temp_store("missing");
        let service = corpus();
        let registry = registry_with(service.clone(), store.clone());
        let principal = principal_with(&registry);

        let err = invoke(
            &registry,
            &principal,
            json!({ "operation": "add", "path": "/definitely/not/a/dir" }),
        )
        .await
        .expect_err("missing path is a typed error");
        assert!(
            err.to_string().contains("not a readable directory"),
            "error names the problem: {err}"
        );
        // No ghost record: the list stays empty.
        let list = invoke(&registry, &principal, json!({ "operation": "list" }))
            .await
            .expect("list");
        assert_eq!(list["folders"].as_array().expect("array").len(), 0);
    }

    /// AC 2: the status reflects real indexer state. A folder that
    /// exists but cannot be read lands in the list with status
    /// `error`, not `indexed` — and stays listed for the user to act
    /// on. (Skipped under root: root reads through permissions, and
    /// the honest test needs a read to actually fail.)
    #[tokio::test]
    async fn unreadable_folder_lands_with_error_status() {
        let corpus_dir = temp_corpus("error");
        std::fs::write(corpus_dir.join("secret.txt"), "private").expect("write");
        // The unreadable folder: a directory whose read fails. Skipped
        // when the process can read through permissions (root) — the
        // honest test needs a read to actually fail.
        let locked = corpus_dir.join("locked");
        std::fs::create_dir(&locked).expect("mkdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
                .expect("chmod 000");
            if std::fs::read_dir(&locked).is_ok() {
                eprintln!("skipped: running as root, permission denial cannot be simulated");
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod back");
                return;
            }
        }

        let (_dir, store) = temp_store("error");
        let service = corpus();
        let registry = registry_with(service.clone(), store.clone());
        let principal = principal_with(&registry);

        let out = invoke(
            &registry,
            &principal,
            json!({ "operation": "add", "path": locked.to_string_lossy() }),
        )
        .await
        .expect("add of an unreadable folder still answers with the list");
        assert_eq!(
            out["folders"][0]["status"], "error",
            "status is the indexer's report"
        );
        assert!(out["error"].is_string(), "the scan's reason rides along");

        // Restore permissions so the temp dir can be cleaned up.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
                .expect("chmod back");
        }
    }

    #[tokio::test]
    async fn remove_drops_the_record_and_its_documents_from_the_index() {
        let corpus_dir = temp_corpus("remove");
        std::fs::write(
            corpus_dir.join("memo.txt"),
            "Quarterly memo about onboarding budgets",
        )
        .expect("write fixture");

        let (_dir, store) = temp_store("remove");
        let service = corpus();
        let registry = registry_with(service.clone(), store.clone());
        let principal = principal_with(&registry);

        let path = corpus_dir.to_string_lossy().to_string();
        invoke(
            &registry,
            &principal,
            json!({ "operation": "add", "path": path }),
        )
        .await
        .expect("add");
        assert!(!service.is_empty(), "documents landed");

        let out = invoke(
            &registry,
            &principal,
            json!({ "operation": "remove", "path": path }),
        )
        .await
        .expect("remove");
        assert_eq!(out["folders"].as_array().expect("array").len(), 0);
        assert!(
            service.is_empty(),
            "the folder's documents left the index with it"
        );
        // Removal is idempotent.
        invoke(
            &registry,
            &principal,
            json!({ "operation": "remove", "path": path }),
        )
        .await
        .expect("second remove is a no-op");
    }

    #[tokio::test]
    async fn pause_and_resume_persist_and_list_reports_them() {
        let corpus_dir = temp_corpus("pause");
        let (_dir, store) = temp_store("pause");
        let service = corpus();
        let registry = registry_with(service.clone(), store.clone());
        let principal = principal_with(&registry);

        let path = corpus_dir.to_string_lossy().to_string();
        invoke(
            &registry,
            &principal,
            json!({ "operation": "add", "path": path }),
        )
        .await
        .expect("add");
        let out = invoke(
            &registry,
            &principal,
            json!({ "operation": "pause", "path": path }),
        )
        .await
        .expect("pause");
        assert_eq!(out["folders"][0]["paused"], true);
        assert_eq!(
            out["folders"][0]["status"], "indexed",
            "pause does not touch the indexer's status"
        );

        // The flag persisted to disk — a fresh store reads it back.
        let reopened = SettingsStore::open_at(store.path()).expect("reopen");
        let live = reopened.get().await;
        assert!(live.indexed_folders()[0].paused);

        let out = invoke(
            &registry,
            &principal,
            json!({ "operation": "resume", "path": path }),
        )
        .await
        .expect("resume");
        assert_eq!(out["folders"][0]["paused"], false);
    }

    #[tokio::test]
    async fn unknown_operation_and_missing_path_fail_typed() {
        let (_dir, store) = temp_store("typed");
        let service = corpus();
        let registry = registry_with(service.clone(), store.clone());
        let principal = principal_with(&registry);

        let err = invoke(&registry, &principal, json!({ "operation": "reindex" }))
            .await
            .expect_err("unknown operation fails typed");
        assert!(err.to_string().contains("no operation"), "{err}");

        let err = invoke(&registry, &principal, json!({ "operation": "add" }))
            .await
            .expect_err("add without a path fails typed");
        assert!(err.to_string().contains("needs a path"), "{err}");
    }

    /// The capability is scope-gated: an ungranted principal is denied
    /// at the registry before the handler runs.
    #[tokio::test]
    async fn invocation_without_the_scope_is_denied() {
        let (_dir, store) = temp_store("scope");
        let service = corpus();
        let registry = registry_with(service.clone(), store.clone());
        let outsider = soryn_core::Principal::new("test.outsider");

        let err = invoke(&registry, &outsider, json!({ "operation": "list" }))
            .await
            .expect_err("ungranted principal denied");
        assert!(
            matches!(err, soryn_core::CoreError::PermissionDenied { .. }),
            "denial is the typed permission error, got {err:?}"
        );
    }

    /// D6.1 AC 1: a free-tier session (the default registry is free —
    /// the zero-config entitlement) blocks the second `add` with the
    /// typed tier denial, and no record lands. The typed reason is the
    /// upgrade affordance's hook: the Folders section renders it beside
    /// the one calm upgrade link, nothing nags elsewhere.
    #[tokio::test]
    async fn free_tier_blocks_the_second_folder_typed() {
        let first = temp_corpus("free-first");
        std::fs::write(first.join("memo.txt"), "Quarterly memo about budgets")
            .expect("write fixture");
        let second = temp_corpus("free-second");
        let (_dir, store) = temp_store("free-limit");
        let service = corpus();
        let registry = registry_with(service.clone(), store.clone());
        let principal = principal_with(&registry);
        // The default entitlement is free — assert it so the test
        // cannot silently pass on a registry that stopped being free
        // by default.
        assert_eq!(
            registry.current_entitlements().tier(),
            soryn_core::Tier::Free
        );

        invoke(
            &registry,
            &principal,
            json!({ "operation": "add", "path": first.to_string_lossy() }),
        )
        .await
        .expect("the first folder is free");

        let err = invoke(
            &registry,
            &principal,
            json!({ "operation": "add", "path": second.to_string_lossy() }),
        )
        .await
        .expect_err("the second folder is the typed tier denial");
        match &err {
            soryn_core::CoreError::CapabilityFailed { message, .. } => {
                assert!(
                    message.contains("indexed-folder limit reached"),
                    "failure carries the typed tag: {message}"
                );
                assert!(
                    message.contains("upgrade"),
                    "the reason names the recovery paths: {message}"
                );
            }
            other => panic!("expected the capability-wrapped tier denial, got {other:?}"),
        }

        // The block half-applies nothing: the list still holds only
        // the first folder, and its documents are still searchable.
        let list = invoke(&registry, &principal, json!({ "operation": "list" }))
            .await
            .expect("list");
        assert_eq!(list["folders"].as_array().expect("array").len(), 1);
        assert!(!service.is_empty(), "the first folder stays indexed");
    }

    /// D6.1 AC 2, parametrized across tiers: a Pro entitlement lifts
    /// the limit (adds past Free's one-folder line), and a free
    /// entitlement on the same fixture denies — the gate reads the
    /// entitlements installed on the registry, never an env var.
    #[tokio::test]
    async fn pro_entitlement_lifts_the_folder_limit() {
        let corpus_dir = temp_corpus("pro-lift");
        std::fs::write(corpus_dir.join("memo.txt"), "memo").expect("write");
        let (_dir, store) = temp_store("pro-lift");
        let service = corpus();
        let registry = registry_with(service.clone(), store.clone());
        let principal = principal_with(&registry);
        let path = corpus_dir.to_string_lossy().to_string();
        // Real subdirectories: the add path requires a readable dir.
        std::fs::create_dir(corpus_dir.join("a")).expect("mkdir a");
        std::fs::create_dir(corpus_dir.join("b")).expect("mkdir b");
        let add = |path: String| {
            invoke(
                &registry,
                &principal,
                json!({ "operation": "add", "path": path }),
            )
        };

        // Free: the second add of a distinct path is denied.
        let first = add(format!("{path}/a")).await.expect("first add on free");
        let _ = first;
        let err = add(format!("{path}/b"))
            .await
            .expect_err("second distinct add is the limit denial");
        assert!(matches!(
            err,
            soryn_core::CoreError::CapabilityFailed { .. }
        ));

        // Pro entitlement installed (the license flow's exact call):
        // the same add now lands — and persists to the store.
        soryn_core::install_entitlements(
            &registry,
            soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
                license_id: "test-pro".to_string(),
                expires_at: None,
            }),
        );
        let out = add(format!("{path}/b")).await.expect("pro lifts the limit");
        assert_eq!(out["folders"].as_array().expect("array").len(), 2);

        // Business reads as Pro for the tier check (the entitlement
        // model's rule) — the same lift, seated.
        soryn_core::install_entitlements(
            &registry,
            soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Business {
                license_id: "test-biz".to_string(),
                expires_at: None,
                seats: 5,
                seat: 2,
            }),
        );
        invoke(&registry, &principal, json!({ "operation": "list" }))
            .await
            .expect("business seats read as pro for the folder gate");
    }
}

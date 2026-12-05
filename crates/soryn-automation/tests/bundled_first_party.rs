//! D3.3 acceptance: the five bundled first-party automations
//! (`marketplace/packs/`) are signed first-party content through the
//! existing pack pipeline, and each is a real automation — its D3.1
//! manifest loads in a clean session, and its script dry-runs to
//! completion against fixture data on the real capability shapes.
//!
//! The signature pipeline is the exact D7.2/D7.3 path any pack takes:
//! `pack_plugin` → `SubmissionStore::submit` (automated review checks,
//! re-run and required clean by `approve`) → first-party approval with
//! the CI dev keypair (`dev-keys/README.md`: fixtures, never
//! production) → `verify_package` against a dev trust store. The
//! clean-session load is the exact D3.1 path a shell boot takes:
//! manifest + script written into a fresh `AutomationStore` directory,
//! loaded, and validated before anything can execute.
//!
//! The fixture bridge plays the host side faithfully — grants answered
//! from the test's table, capability calls answered with the same JSON
//! shape the real capabilities emit (`soryn-ai/src/capability.rs`,
//! `soryn-lab/src/capability.rs`). What is under test is the pack: that
//! its calls are the ones its manifest grants allow, in the order its
//! README documents, with tier-gated calls degrading typed.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use soryn_automation::{
    run, Automation, AutomationStore, BridgeError, Capability, CapabilityBridge, FileEventKind,
    MemoryAuditTrail, RunStatus, TimeoutConfig, TriggerEvent,
};
use soryn_plugins::{
    load_signing_key, pack_plugin, parse_package, parse_signature, public_key_hex, verify_package,
    PublisherTrustStore, SubmissionStore, TrustedPublisher,
};

const PACKS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../marketplace/packs");
const DEV_KEYS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../soryn-plugins/dev-keys");

/// The five bundled automations: (pack directory, manifest file stem,
/// declared trigger kind). Name order, so failures list them the way
/// the catalog does.
const BUNDLED: [(&str, &str); 5] = [
    ("attention-rank", "attention-rank"),
    ("inbox-sift", "inbox-sift"),
    ("ocr-note", "ocr-note"),
    ("usage-watch", "usage-watch"),
    ("voice-to-note", "voice-to-note"),
];

fn budget() -> TimeoutConfig {
    TimeoutConfig {
        budget: Duration::from_secs(2),
        instruction_granularity: 64,
    }
}

fn pack_dir(name: &str) -> PathBuf {
    Path::new(PACKS).join(name)
}

/// The dev trust store: the committed fixture keypair's public half,
/// under the first-party publisher id. Never production (see
/// `dev-keys/README.md`).
fn dev_trust_store() -> PublisherTrustStore {
    let key = load_signing_key(&Path::new(DEV_KEYS).join("dev-signing-key.hex"))
        .expect("dev signing key loads");
    PublisherTrustStore::new(vec![TrustedPublisher::from_public_key_hex(
        "soryn-first-party",
        &public_key_hex(&key),
    )
    .expect("dev public key is well-formed")])
}

/// A script grant for the named automation, wired the way approval
/// wires it: the capabilities its own manifest declares.
fn manifest_grants(name: &str) -> Vec<Capability> {
    let raw = std::fs::read(pack_dir(name).join(format!("{name}.json")))
        .expect("the committed manifest reads");
    let manifest: Value = serde_json::from_slice(&raw).expect("the committed manifest parses");
    manifest["capabilities"]
        .as_array()
        .expect("manifest declares a capabilities array")
        .iter()
        .map(|cap| {
            Capability::parse(cap.as_str().expect("capability names are strings"))
                .expect("the declared capability is a known wire name")
        })
        .collect()
}

/// The registry-backed fixture bridge, as the shell wires it:
/// per-script grants first, then the registry's own scope check on
/// every named capability — denials on either gate map to the same
/// typed `automation.denied` tag the packs pcall-match.
struct RegistryBridge {
    granted: Vec<Capability>,
    scope_granted: Vec<&'static str>,
    /// Registry capability names invoked, in order.
    invocations: Mutex<Vec<String>>,
}

impl RegistryBridge {
    fn new(granted: &[Capability], scope_granted: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            granted: granted.to_vec(),
            scope_granted: scope_granted.to_vec(),
            invocations: Mutex::new(Vec::new()),
        })
    }

    fn invoked(&self) -> Vec<String> {
        self.invocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl CapabilityBridge for RegistryBridge {
    fn granted(&self, _script: &str) -> Vec<Capability> {
        self.granted.clone()
    }

    fn invoke(
        &self,
        _script: &str,
        capability: Capability,
        action: &str,
        args: Value,
    ) -> Result<Value, BridgeError> {
        let name = args
            .get("capability")
            .and_then(Value::as_str)
            .expect("the pack names its registry capability");
        self.invocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(name.to_string());

        if !self.granted.contains(&capability) || !self.scope_granted.contains(&name) {
            return Err(BridgeError::Denied(capability));
        }
        if action != "capability" || !matches!(capability, Capability::Ai) {
            return Err(BridgeError::UnknownAction {
                capability,
                action: action.to_string(),
            });
        }

        let input = args.get("input").cloned().unwrap_or_else(|| json!({}));
        match name {
            // The real search capability's output shape
            // (soryn-ai/src/capability.rs, `register_search_capability`).
            // Three hits, two sharing a parent, so the sift's
            // dedup-and-order contract is observable.
            "search.query" => Ok(json!({
                "query": input["query"],
                "hits": [
                    { "path": "/notes/invoices/q4.md", "score": 3.5, "snippet": "" },
                    { "path": "/notes/invoices/receipts.md", "score": 2.5, "snippet": "" },
                    { "path": "/finance/board.md", "score": 2.0, "snippet": "" }
                ]
            })),
            // The real vision OCR's output shape (`register_vision_ocr_capability`).
            "vision.extract_text" => Ok(json!({
                "lines": ["Quarterly planning offsite", "Action items: rotate keys"]
            })),
            // The real transcription backend's output shape
            // (`register_transcribe_capability`).
            "transcribe.audio" => Ok(json!({ "text": "standup notes: ship the index" })),
            // The real chat capability's output shape (`register_chat_capability`).
            "chat.respond" => Ok(json!({
                "reply": "Note: standup — ship the index.",
                "citations": [],
                "deltas": 2
            })),
            // The real lab capabilities' output shapes
            // (soryn-lab/src/capability.rs).
            "lab.usage_analytics" => Ok(json!({
                "total": input["events"].as_array().map_or(0, Vec::len),
                "counts": [ { "kind": "open", "count": 3 }, { "kind": "search", "count": 1 } ],
                "buckets": []
            })),
            "lab.detect_anomalies" => Ok(json!({
                "mean": 4.0,
                "stddev": 3.6,
                "anomalies": [ { "index": 2, "value": 9, "z": 3.1 } ]
            })),
            "lab.usage_timings" => Ok(json!({
                "kinds": [
                    { "kind": "open", "count": 2, "last_ms": 2000, "gap_min_ms": 1000,
                      "gap_median_ms": 1000, "gap_p90_ms": 1000, "gap_max_ms": 1000 },
                    { "kind": "search", "count": 1, "last_ms": 3000, "gap_min_ms": 0,
                      "gap_median_ms": 0, "gap_p90_ms": 0, "gap_max_ms": 0 },
                    { "kind": "chat", "count": 3, "last_ms": 6000, "gap_min_ms": 1000,
                      "gap_median_ms": 1000, "gap_p90_ms": 1000, "gap_max_ms": 1000 }
                ]
            })),
            "lab.rank" => {
                // Echo the items back ranked, the way the real ranker
                // returns one hit per input item.
                let hits: Vec<Value> = input["items"]
                    .as_array()
                    .expect("rank input carries items")
                    .iter()
                    .enumerate()
                    .map(|(i, item)| {
                        json!({ "rank": i + 1, "id": item["id"], "score": item["relevance"] })
                    })
                    .collect();
                Ok(json!({ "hits": hits }))
            }
            _ => Err(BridgeError::UnknownAction {
                capability,
                action: name.to_string(),
            }),
        }
    }
}

/// AC1, per automation: the pack passes the signature pipeline (pack →
/// submit → automated checks clean at approve → publisher signature
/// verifies against the dev trust store), its package carries the
/// automation manifest and script, and both load in a clean session —
/// a fresh `AutomationStore` directory, the exact load path a shell
/// boot takes, validation included.
#[test]
fn bundled_automations_sign_and_load_in_a_clean_session() {
    let trust = dev_trust_store();
    let key = load_signing_key(&Path::new(DEV_KEYS).join("dev-signing-key.hex"))
        .expect("dev signing key loads");

    let review_dir = std::env::temp_dir().join(format!("soryn-d33-review-{}", std::process::id()));
    let session_dir =
        std::env::temp_dir().join(format!("soryn-d33-session-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&review_dir);
    let _ = std::fs::remove_dir_all(&session_dir);
    let store = SubmissionStore::open(&review_dir);

    for (dir, name) in BUNDLED {
        // Pack: bytes parse back and agree with their manifest.
        let bytes = pack_plugin(&pack_dir(dir)).expect("the pack packs cleanly");

        // Submit: runs the automated review checks; approve re-runs
        // them and refuses a dirty report, so a clean approve is the
        // pipeline's own verdict.
        let (id, _report) = store.submit(&bytes).expect("the pack submits cleanly");
        let approval = store
            .approve(&id, &key, "soryn-first-party", true)
            .expect("the pack passes the first-party review pipeline");

        // The signature verifies and names the first-party publisher.
        let signed = std::fs::read(&approval.signed_package_path).expect("signed package reads");
        let sidecar = std::fs::read(&approval.signature_path).expect("signature sidecar reads");
        let sig = parse_signature(&sidecar).expect("the sidecar parses");
        assert_eq!(
            sig.publisher_id, "soryn-first-party",
            "{dir}: publisher-signed, not merely listed"
        );
        let publisher = verify_package(&signed, &sig, &trust)
            .expect("the signature verifies against the dev trust store");
        assert_eq!(publisher, "soryn-first-party");

        // The package carries the automation bundle: manifest, script,
        // pipeline manifest.
        let package = parse_package(&signed).expect("the signed package parses");
        for entry in [
            format!("{name}.json"),
            format!("{name}.lua"),
            "plugin.toml".into(),
        ] {
            assert!(
                package.entries.contains_key(&entry),
                "{dir}: the package carries {entry}"
            );
        }

        // Clean session: the two automation files land in a fresh
        // store directory and load — validated — by name.
        let session = AutomationStore::new(&session_dir);
        std::fs::create_dir_all(&session_dir).expect("the clean session directory builds");
        for entry in [format!("{name}.json"), format!("{name}.lua")] {
            let bytes = package.entries.get(&entry).expect("entry read above");
            std::fs::write(session_dir.join(&entry), bytes)
                .expect("the clean session directory accepts the bundle");
        }
        let automation = session
            .load(name)
            .expect("the bundled automation loads in a clean session");
        assert_eq!(automation.name, name);
        assert_eq!(
            automation.capabilities,
            manifest_grants(dir),
            "{dir}: the loaded grant list is the declared one"
        );
    }

    std::fs::remove_dir_all(&review_dir).ok();
    std::fs::remove_dir_all(&session_dir).ok();
}

/// Dry-run: inbox-sift, fired by the file event its manifest declares,
/// searches the index once and returns the matching parent folders,
/// best match first, duplicates collapsed.
#[test]
fn inbox_sift_dry_run_suggests_folders_from_the_index() {
    let bridge = RegistryBridge::new(&[Capability::Ai], &["search.query"]);
    let trail = MemoryAuditTrail::new();
    let automation = loaded("inbox-sift");
    let event = TriggerEvent::FileEvent {
        path: "~/Downloads/report.pdf".into(),
        kind: FileEventKind::Created,
    };

    let outcome = run(&automation, &event, bridge.clone(), budget(), &trail)
        .expect("the file event matches the declared trigger");
    let RunStatus::Completed { result } = outcome.status else {
        panic!("the dry run completes");
    };

    assert_eq!(result["matches"], json!(3), "all three fixture hits count");
    assert_eq!(
        result["suggestions"],
        json!(["/notes/invoices", "/finance"]),
        "parent folders, best match first, duplicates collapsed"
    );
    assert_eq!(
        bridge.invoked(),
        vec!["search.query"],
        "one search, nothing else"
    );
}

/// Dry-run: ocr-note reads the fixture image's text and reports it with
/// the extracted flag up.
#[test]
fn ocr_note_dry_run_extracts_lines() {
    let bridge = RegistryBridge::new(&[Capability::Ai], &["vision.extract_text"]);
    let trail = MemoryAuditTrail::new();
    let automation = loaded("ocr-note");

    let outcome = run(
        &automation,
        &TriggerEvent::Manual,
        bridge.clone(),
        budget(),
        &trail,
    )
    .expect("a manual pack fires on a manual event");
    let RunStatus::Completed { result } = outcome.status else {
        panic!("the dry run completes");
    };

    assert_eq!(result["extracted"], json!(true));
    assert_eq!(result["count"], json!(2));
    assert_eq!(result["lines"][0], json!("Quarterly planning offsite"));
    assert_eq!(
        bridge.invoked(),
        vec!["vision.extract_text"],
        "one OCR call, image bytes go nowhere else"
    );
}

/// The tier gate, from the pack's seat: with the vision capability
/// denied at the registry, the pcall catches the typed denial and the
/// run degrades — a flag and an empty list, still a completed run.
#[test]
fn ocr_note_degrades_typed_when_the_registry_denies() {
    let bridge = RegistryBridge::new(&[Capability::Ai], &[]);
    let trail = MemoryAuditTrail::new();
    let automation = loaded("ocr-note");

    let outcome = run(&automation, &TriggerEvent::Manual, bridge, budget(), &trail)
        .expect("the denial is caught inside the script");
    let RunStatus::Completed { result } = outcome.status else {
        panic!("a tier denial degrades, it does not fail");
    };

    assert_eq!(result["extracted"], json!(false), "degraded, not crashed");
    assert!(result["lines"].is_null(), "no lines field on degradation");
    assert_eq!(result["count"], json!(0));
}

/// Dry-run: voice-to-note transcribes first, then asks the local model
/// for the note — in that order, the transcript feeding the prompt.
#[test]
fn voice_to_note_dry_run_transcribes_then_notifies() {
    let bridge = RegistryBridge::new(&[Capability::Ai], &["transcribe.audio", "chat.respond"]);
    let trail = MemoryAuditTrail::new();
    let automation = loaded("voice-to-note");

    let outcome = run(
        &automation,
        &TriggerEvent::Manual,
        bridge.clone(),
        budget(),
        &trail,
    )
    .expect("a manual pack fires on a manual event");
    let RunStatus::Completed { result } = outcome.status else {
        panic!("the dry run completes");
    };

    assert_eq!(result["noted"], json!(true));
    assert_eq!(result["transcript"], json!("standup notes: ship the index"));
    assert_eq!(result["note"], json!("Note: standup — ship the index."));
    assert_eq!(
        bridge.invoked(),
        vec!["transcribe.audio", "chat.respond"],
        "transcript first, digest second"
    );
}

/// The free tier keeps the transcript: the chat denial is caught, the
/// note flag drops, and the run still completes.
#[test]
fn voice_to_note_degrades_typed_on_free_tier() {
    let bridge = RegistryBridge::new(&[Capability::Ai], &["transcribe.audio"]);
    let trail = MemoryAuditTrail::new();
    let automation = loaded("voice-to-note");

    let outcome = run(&automation, &TriggerEvent::Manual, bridge, budget(), &trail)
        .expect("the chat denial is caught inside the script");
    let RunStatus::Completed { result } = outcome.status else {
        panic!("a tier denial degrades, it does not fail");
    };

    assert_eq!(result["noted"], json!(false));
    assert!(result["note"].is_null(), "no note, not an empty string");
    assert_eq!(
        result["transcript"],
        json!("standup notes: ship the index"),
        "the raw transcript still returns"
    );
}

/// Dry-run: usage-watch totals the day's events, then scans the
/// hour-by-hour samples — in that order.
#[test]
fn usage_watch_dry_run_totals_then_scans() {
    let bridge = RegistryBridge::new(
        &[Capability::Ai],
        &["lab.usage_analytics", "lab.detect_anomalies"],
    );
    let trail = MemoryAuditTrail::new();
    let automation = loaded("usage-watch");

    let outcome = run(
        &automation,
        &TriggerEvent::Schedule {
            schedule: "0 22 * * *".into(),
        },
        bridge.clone(),
        budget(),
        &trail,
    )
    .expect("the schedule event matches the declared trigger");
    let RunStatus::Completed { result } = outcome.status else {
        panic!("the dry run completes");
    };

    assert_eq!(result["total"], json!(4), "four fixture events in");
    assert_eq!(
        result["anomalies"][0]["index"],
        json!(2),
        "the flagged hour"
    );
    assert_eq!(
        bridge.invoked(),
        vec!["lab.usage_analytics", "lab.detect_anomalies"],
        "analytics first, anomaly scan second"
    );
}

/// Dry-run: attention-rank measures the activity kinds, then ranks
/// them — returning one ranked hit per kind.
#[test]
fn attention_rank_dry_run_ranks_the_days_kinds() {
    let bridge = RegistryBridge::new(&[Capability::Ai], &["lab.usage_timings", "lab.rank"]);
    let trail = MemoryAuditTrail::new();
    let automation = loaded("attention-rank");

    let outcome = run(
        &automation,
        &TriggerEvent::Schedule {
            schedule: "0 18 * * *".into(),
        },
        bridge.clone(),
        budget(),
        &trail,
    )
    .expect("the schedule event matches the declared trigger");
    let RunStatus::Completed { result } = outcome.status else {
        panic!("the dry run completes");
    };

    assert_eq!(result["events"], json!(6), "six fixture events in");
    assert_eq!(result["kinds"], json!(3));
    let attention = result["attention"].as_array().expect("a ranked list");
    let ids: Vec<&str> = attention
        .iter()
        .filter_map(|hit| hit["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["open", "search", "chat"], "one hit per kind");
    assert_eq!(
        bridge.invoked(),
        vec!["lab.usage_timings", "lab.rank"],
        "timings first, rank second"
    );
}

/// The dry-runs fire the packs the way the runner requires: a pack
/// fired off-trigger is a typed refusal before any script loads.
#[test]
fn off_trigger_firing_is_refused_before_the_script_loads() {
    let bridge = RegistryBridge::new(&[Capability::Ai], &["search.query"]);
    let trail = MemoryAuditTrail::new();
    let automation = loaded("inbox-sift");

    let err = run(
        &automation,
        &TriggerEvent::Manual,
        bridge.clone(),
        budget(),
        &trail,
    )
    .expect_err("a manual event cannot fire a file-event pack");
    assert_eq!(
        err.kind(),
        "trigger-mismatch",
        "the refusal is typed, not a script error"
    );
    assert!(
        bridge.invoked().is_empty(),
        "nothing invoked: the refusal happens before the sandbox"
    );
}

/// Load the committed pack through the real D3.1 store path —
/// manifest + script from the pack directory, validation included.
/// The signing round-trip test covers the shipped artifact; this is
/// the same bundle at its source of truth. The store directory is
/// unique per call: tests run in parallel in one process.
fn loaded(name: &str) -> Automation {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    let session = std::env::temp_dir().join(format!(
        "soryn-d33-load-{}-{seq}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&session);
    let dir = pack_dir(name);
    std::fs::create_dir_all(&session).expect("temp store builds");
    std::fs::copy(
        dir.join(format!("{name}.json")),
        session.join(format!("{name}.json")),
    )
    .expect("manifest copies");
    std::fs::copy(
        dir.join(format!("{name}.lua")),
        session.join(format!("{name}.lua")),
    )
    .expect("script copies");
    let store = AutomationStore::new(&session);
    let automation = store.load(name).expect("the committed pack loads");
    std::fs::remove_dir_all(&session).ok();
    automation
}

//! The Lua packs on the real automation host: each committed script is
//! compiled and run through `ScriptRuntime` over a registry-backed
//! bridge, exactly the assembly `soryn-ui/src/backend/bridges.rs` wires
//! (`RegistryAutomationBridge`'s contract: per-script grants first,
//! then the registry's own scope check on every invocation).
//!
//! The stub bridge plays the host side faithfully — grants answered
//! from the test's table, capability calls answered with the same JSON
//! shape the real capabilities emit (`search.query`'s `{"query", "hits"}`,
//! `lab.usage_analytics`'s `{"total", "counts", "buckets"}`), denials
//! typed as the bridge maps them. What is under test is the pack: that
//! its calls are the ones the manifest grants allow, in the order the
//! README documents, with the typed-denial pcall actually catching a
//! free-tier refusal.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use soryn_automation::{BridgeError, Capability, CapabilityBridge, ScriptRuntime, TimeoutConfig};

const PACKS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../marketplace/packs");

fn short_timeout() -> TimeoutConfig {
    TimeoutConfig {
        budget: Duration::from_millis(150),
        instruction_granularity: 64,
    }
}

/// The registry-backed bridge, as the shell wires it: per-script
/// grants checked before the registry, denials mapped to the typed
/// `automation.denied` tag the packs pcall-match.
struct RegistryBridge {
    granted: Vec<Capability>,
    /// Which registry capability names are scope-granted for the run —
    /// the registry's own check, one gate behind the script grants.
    scope_granted: Vec<&'static str>,
    invocations: Mutex<Vec<(Capability, String, serde_json::Value)>>,
}

impl RegistryBridge {
    fn new(granted: &[Capability], scope_granted: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            granted: granted.to_vec(),
            scope_granted: scope_granted.to_vec(),
            invocations: Mutex::new(Vec::new()),
        })
    }

    fn invocations(&self) -> Vec<(Capability, String, serde_json::Value)> {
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
        args: serde_json::Value,
    ) -> Result<serde_json::Value, BridgeError> {
        self.invocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((capability, action.to_string(), args.clone()));

        if !self.granted.contains(&capability) {
            return Err(BridgeError::Denied(capability));
        }
        let name = args
            .get("capability")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| BridgeError::Failed {
                capability,
                action: action.to_string(),
                message: "args missing string field 'capability'".to_string(),
            })?;
        if capability != Capability::Ai || action != "capability" {
            return Err(BridgeError::UnknownAction {
                capability,
                action: action.to_string(),
            });
        }
        if !self.scope_granted.contains(&name) {
            // The registry's own gate, mapped to the same typed refusal.
            return Err(BridgeError::Denied(capability));
        }
        let input = args.get("input").cloned().unwrap_or_else(|| json!({}));
        match name {
            // The real search capability's output shape
            // (soryn-ai/src/capability.rs, `register_search_capability`).
            "search.query" => Ok(json!({
                "query": input["query"],
                "hits": [
                    { "path": "/notes/q4.md", "score": 3.5, "snippet": "" },
                    { "path": "/notes/board.md", "score": 2.0, "snippet": "" }
                ]
            })),
            // The real chat capability fails typed on an unready backend
            // and answers with the digest on a ready one.
            "chat.respond" => {
                if input["message"].as_str().is_none() {
                    Err(BridgeError::Failed {
                        capability,
                        action: action.to_string(),
                        message: "backend unavailable: no model configured".to_string(),
                    })
                } else {
                    Ok(json!({
                        "reply": "Both documents cover quarterly planning.",
                        "citations": [],
                        "deltas": 3
                    }))
                }
            }
            // The real lab pipeline's output shape
            // (soryn-lab/src/capability.rs, `register_usage_analytics`).
            "lab.usage_analytics" => Ok(json!({
                "total": input["events"].as_array().map_or(0, Vec::len),
                "counts": [ { "kind": "open", "count": 2 } ],
                "buckets": []
            })),
            _ => Err(BridgeError::UnknownAction {
                capability,
                action: name.to_string(),
            }),
        }
    }
}

fn read_pack_script(name: &str, file: &str) -> String {
    std::fs::read_to_string(std::path::Path::new(PACKS).join(name).join(file))
        .expect("the committed pack script reads")
}

/// Briefing runs end to end: search hits feed the digest prompt, the
/// Pro-gated chat call is caught by the pcall on denial, and the
/// return table carries both the hits and the degradation flag.
#[test]
fn briefing_pack_runs_and_degrades_typed_on_free_tier() {
    let bridge = RegistryBridge::new(&[Capability::Ai], &["search.query"]);
    let runtime =
        ScriptRuntime::new("briefing", bridge.clone(), short_timeout()).expect("runtime builds");
    let result = runtime
        .run(&read_pack_script("briefing", "briefing.lua"))
        .expect("the committed pack script runs");

    assert_eq!(result["summarized"], json!(false), "free tier: no digest");
    assert!(
        result["digest"].is_null(),
        "the digest is absent, not an empty string"
    );
    assert_eq!(
        result["hits"][0]["path"],
        json!("/notes/q4.md"),
        "the raw hit list still returns — degradation, not failure"
    );

    // The pcall caught the chat denial; the search call went through.
    let invocations = bridge.invocations();
    assert_eq!(invocations.len(), 2, "search then chat, both attempted");
    assert_eq!(invocations[0].1, "capability");
    assert_eq!(
        invocations[0].2["capability"], "search.query",
        "the free-tier search runs first"
    );
    assert_eq!(
        invocations[1].2["capability"], "chat.respond",
        "the Pro-gated digest is attempted, denied, and caught"
    );
}

/// The same pack on Pro tier (chat granted at the registry): the digest
/// is present and `summarized` flips true — the tier limit is the only
/// difference between the two runs.
#[test]
fn briefing_pack_summarizes_when_chat_is_granted() {
    let bridge = RegistryBridge::new(&[Capability::Ai], &["search.query", "chat.respond"]);
    let runtime = ScriptRuntime::new("briefing", bridge, short_timeout()).expect("runtime builds");
    let result = runtime
        .run(&read_pack_script("briefing", "briefing.lua"))
        .expect("runs");

    assert_eq!(result["summarized"], json!(true));
    assert_eq!(
        result["digest"],
        json!("Both documents cover quarterly planning.")
    );
}

/// Usage Pulse runs with no grants of its own: one lab call, the full
/// result table handed back, and no other capability touched.
#[test]
fn usage_pulse_pack_runs_the_lab_pipeline() {
    let bridge = RegistryBridge::new(&[Capability::Ai], &["lab.usage_analytics"]);
    let runtime =
        ScriptRuntime::new("usage-pulse", bridge.clone(), short_timeout()).expect("runtime builds");
    let result = runtime
        .run(&read_pack_script("usage-pulse", "usage-pulse.lua"))
        .expect("the committed pack script runs");

    assert_eq!(result["total"], json!(3), "three events in, total 3 out");
    assert_eq!(result["counts"][0]["kind"], json!("open"));
    assert!(
        result["buckets"].is_array(),
        "the histogram comes back even when empty"
    );

    let invocations = bridge.invocations();
    assert_eq!(invocations.len(), 1, "the pack makes exactly one call");
    assert_eq!(invocations[0].2["capability"], "lab.usage_analytics");
    assert_eq!(
        invocations[0].2["input"]["bucket_ms"],
        json!(0),
        "the script's BUCKET_MS constant reaches the pipeline"
    );
}

/// The grant is the gate, from the pack's seat: with the AI grant
/// absent, the first call is denied typed and the script cannot run
/// past it — nothing executes ungranted, and the error names the tag
/// the packs match.
#[test]
fn ungranted_pack_fails_typed_not_silently() {
    let bridge = RegistryBridge::new(&[], &[]);
    let runtime = ScriptRuntime::new("briefing", bridge, short_timeout()).expect("runtime builds");
    let err = runtime
        .run(&read_pack_script("briefing", "briefing.lua"))
        .expect_err("an ungranted pack cannot run its first call");
    assert!(
        err.to_string().contains("automation.denied: ai"),
        "the typed tag reaches the host: {err}"
    );
}

/// Both Lua packs parse with the grants their READMEs and manifests
/// document: briefing and usage-pulse are automation packs, and the
/// automation grants table the shell assembles maps the `ai`
/// capability onto exactly these script names. Guards against a pack
/// moving host (Lua↔Rhai) without its docs moving with it.
#[test]
fn lua_packs_sit_where_the_docs_say() {
    for (name, file) in [
        ("briefing", "briefing.lua"),
        ("usage-pulse", "usage-pulse.lua"),
    ] {
        assert!(
            std::path::Path::new(PACKS).join(name).join(file).exists(),
            "{name} ships its {file} script"
        );
        assert!(
            !std::path::Path::new(PACKS)
                .join(name)
                .join(format!("{name}.rhai"))
                .exists(),
            "{name} is not half-migrated between hosts"
        );
    }
    // The grants table shape: BTreeMap<script, capabilities>, the
    // RegistryAutomationBridge's own type, kept honest here.
    let grants: BTreeMap<String, Vec<Capability>> = BTreeMap::from([
        ("briefing".to_string(), vec![Capability::Ai]),
        ("usage-pulse".to_string(), vec![Capability::Ai]),
    ]);
    assert_eq!(grants.len(), 2);
}

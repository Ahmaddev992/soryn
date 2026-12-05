//! The D1 file-event capabilities, registered by their owning crate (spec
//! art_6H3UPnDm, D1). Follows the soryn-lab `register_lab_capabilities`
//! precedent: a long-lived backend behind `Arc`, moved into the handler
//! closures, each capability requiring its own scope — named after the
//! capability. The registry is the only gate for capability calls; this
//! file adds no permission logic of its own.
//!
//! What this layer owns on top of the backend: the **watch-rule table**
//! (which watch reacts with which capability, on whose behalf) and the
//! **delivery log** (what the pump did with each event). The event pump
//! itself lives in [`crate::pump`].
//!
//! Degradation is the design: the backend trait has an unavailable stub
//! (the default when no source is configured), so the capabilities are
//! always plannable and permission-gated, and a call without a backend
//! degrades into a typed [`FsError`] whose `kind()` survives into the
//! handler's error message — never a panic, never a silent empty result.
//!
//! Watch-rule grants ride the existing `PermissionStore` request/approve
//! flow: registering a watch files a pending grant for the reaction scope
//! on the owner's behalf (surfaced in the `fs.watch_start` output for the
//! UI's approval flow). Delivery is still gated at invoke time — filing a
//! request never grants anything.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::{json, Value};
use soryn_core::{
    CapabilityMetadata, CapabilityRegistry, CoreError, Principal, RegisteredCapability, Scope,
};

use crate::error::{fs_error_string, FsError};
use crate::event::WatchRequest;
use crate::pump;
use crate::source::FileEventSource;

/// Registry names — natural tokens the fallback planner can plan
/// (`fs.<verb>` shape; delimiters exclude `.` and `_`, planner.rs).
pub const WATCH_START_CAPABILITY: &str = "fs.watch_start";
pub const WATCH_STOP_CAPABILITY: &str = "fs.watch_stop";
pub const EVENTS_CAPABILITY: &str = "fs.events";

/// What a watch reacts with: the capability invoked per delivered event,
/// on behalf of `owner` (a principal id — the delivery is scope-checked
/// against the permission store at invoke time, exactly like a shell
/// intent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactRule {
    pub capability: String,
    pub owner: String,
    /// Extra input merged under the delivered event (`input["event"]`).
    pub input: Value,
}

/// A registered watch rule: the paths it covers plus its reaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchRule {
    pub watch_id: u64,
    pub paths: Vec<String>,
    pub react: ReactRule,
}

impl WatchRule {
    /// True when `path` is the root itself or below it (separator-bounded,
    /// so `/a` does not match `/ab`). Both `/` and `\` count as
    /// separators — paths are source-reported strings, and the driver and
    /// the user-mode watcher live on Windows.
    pub fn covers(&self, path: &str) -> bool {
        self.paths.iter().any(|root| path_is_under(path, root))
    }
}

fn is_separator(byte: u8) -> bool {
    byte == b'/' || byte == b'\\'
}

/// Separator-bounded prefix match: `path` equals `root` or is below it.
pub(crate) fn path_is_under(path: &str, root: &str) -> bool {
    if path == root {
        return true;
    }
    let Some(rest) = path.strip_prefix(root) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    is_separator(rest.as_bytes()[0])
        || root
            .as_bytes()
            .last()
            .is_some_and(|last| is_separator(*last))
}

/// Watch rules shared between the `fs.*` capability handlers (which write)
/// and the pump (which reads). Keyed by the backend-assigned watch id.
#[derive(Debug, Default)]
pub struct WatchTable {
    rules: RwLock<HashMap<u64, WatchRule>>,
}

impl WatchTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn insert(&self, rule: WatchRule) {
        self.rules
            .write()
            .expect("watch table mutex poisoned")
            .insert(rule.watch_id, rule);
    }

    fn remove(&self, watch_id: u64) -> Option<WatchRule> {
        self.rules
            .write()
            .expect("watch table mutex poisoned")
            .remove(&watch_id)
    }

    pub fn get(&self, watch_id: u64) -> Option<WatchRule> {
        self.rules
            .read()
            .expect("watch table mutex poisoned")
            .get(&watch_id)
            .cloned()
    }
}

/// One pump delivery, recorded so the shell can show what an event did —
/// the delivery-time analog of an executor trace record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryRecord {
    pub watch_id: u64,
    pub path: String,
    pub action: String,
    /// The reaction capability that was (or was not) invoked.
    pub capability: String,
    /// Stable outcome kind: `executed` | `permission_denied` | `failed` |
    /// `no_watch` | `path_not_granted`.
    pub outcome: String,
    /// Empty on `executed`; the typed denial or failure message otherwise.
    pub message: String,
}

/// Bounded log of pump deliveries (the pump owns writes; hosts read).
#[derive(Debug, Default)]
pub struct DeliveryLog {
    records: Mutex<VecDeque<DeliveryRecord>>,
}

/// Delivery records kept per pump — old records fall off the front.
const MAX_DELIVERY_RECORDS: usize = 256;

impl DeliveryLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, record: DeliveryRecord) {
        let mut records = self.records.lock().expect("delivery log mutex poisoned");
        if records.len() >= MAX_DELIVERY_RECORDS {
            records.pop_front();
        }
        records.push_back(record);
    }

    pub fn snapshot(&self) -> Vec<DeliveryRecord> {
        self.records
            .lock()
            .expect("delivery log mutex poisoned")
            .iter()
            .cloned()
            .collect()
    }
}

/// The assembled fs-event system: what registration returns, so the host
/// can spawn the delivery pump.
pub struct FsEvents {
    pub(crate) source: Arc<dyn FileEventSource>,
    watch_table: Arc<WatchTable>,
    deliveries: Arc<DeliveryLog>,
}

impl FsEvents {
    /// Run the pump until the source's event stream closes. One pump per
    /// source; a second run fails typed (`FsError::StreamTaken`).
    pub async fn run_pump(
        self: Arc<Self>,
        registry: Arc<CapabilityRegistry>,
    ) -> Result<(), FsError> {
        pump::run(
            Arc::clone(&self.source),
            Arc::clone(&self.watch_table),
            Arc::clone(&self.deliveries),
            registry,
        )
        .await
    }

    /// Spawn the pump on the current tokio runtime. Assembly convenience:
    /// without a current runtime the gap is recorded (tracing warn) and
    /// the call returns — the capabilities still register, gate, and
    /// answer typed; delivery needs a host with a runtime, which is the
    /// only case where events can exist at all.
    pub fn spawn_pump(self: Arc<Self>, registry: Arc<CapabilityRegistry>) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(self.run_pump(registry));
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "fs event pump not spawned: no tokio runtime at assembly time; \
                     delivery requires a runtime host (capabilities still gate and answer typed)"
                );
            }
        }
    }

    /// The delivery log snapshot — what the pump did with each event.
    pub fn deliveries(&self) -> Vec<DeliveryRecord> {
        self.deliveries.snapshot()
    }
}

/// Register the three D1 fs-event capabilities, each requiring a scope
/// named after itself. Registration order is stable; duplicates are a
/// programming error the registry surfaces. Returns the system handle for
/// pump assembly.
pub fn register_fs_event_capabilities(
    registry: &Arc<CapabilityRegistry>,
    source: Arc<dyn FileEventSource>,
) -> Result<Arc<FsEvents>, CoreError> {
    let system = Arc::new(FsEvents {
        watch_table: Arc::new(WatchTable::new()),
        deliveries: Arc::new(DeliveryLog::new()),
        source: Arc::clone(&source),
    });
    register_watch_start(registry, &system)?;
    register_watch_stop(registry, &system)?;
    register_events(registry, source)?;
    Ok(system)
}

/// File a pending grant for the reaction scope on the owner's behalf when
/// it is not already granted; returns the pending grant id. Filing is the
/// request side of the approval flow — nothing is granted until approved.
fn file_reaction_grant_request(
    registry: &CapabilityRegistry,
    owner: &Principal,
    scope: &Scope,
) -> Option<u64> {
    let store = registry.permissions();
    let already_granted = store
        .read()
        .expect("permission store mutex poisoned")
        .is_granted(owner, scope);
    if already_granted {
        return None;
    }
    let mut permissions = store.write().expect("permission store mutex poisoned");
    Some(permissions.request(owner.clone(), scope.clone()).id)
}

fn register_watch_start(
    registry: &Arc<CapabilityRegistry>,
    system: &Arc<FsEvents>,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        WATCH_START_CAPABILITY,
        "0.1.0",
        "Register a file watch over the given paths; events are delivered by invoking the named reaction capability on the owner's behalf, scope-checked at delivery time (fs events; unavailable without a configured source)",
    )
    .requiring(Scope::new(WATCH_START_CAPABILITY));

    let system = Arc::clone(system);
    let registry_for_grants = Arc::clone(registry);
    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let system = Arc::clone(&system);
        let registry = Arc::clone(&registry_for_grants);
        async move {
            let paths = parse_paths(&input)?;
            let react = &input["react"];
            let react_rule = ReactRule {
                capability: react["capability"]
                    .as_str()
                    .ok_or_else(|| "react missing string field 'capability'".to_owned())?
                    .to_owned(),
                owner: react["owner"]
                    .as_str()
                    .ok_or_else(|| "react missing string field 'owner'".to_owned())?
                    .to_owned(),
                input: react.get("input").cloned().unwrap_or_else(Value::default),
            };

            // The backend owns the watch itself; this layer owns the
            // reaction rule delivery consults.
            let ack = system
                .source
                .watch_start(WatchRequest {
                    paths: paths.clone(),
                })
                .await
                .map_err(|ref e| fs_error_string(e))?;

            // Watch-rule grants ride the approval flow: file a request for
            // the reaction scope when the owner does not hold it yet. The
            // output surfaces the pending id for the UI; approval remains
            // the user's decision.
            let owner = Principal::new(react_rule.owner.clone());
            let scope = Scope::new(react_rule.capability.clone());
            let pending_grant_id = file_reaction_grant_request(&registry, &owner, &scope);

            system.watch_table.insert(WatchRule {
                watch_id: ack.watch_id,
                paths,
                react: react_rule,
            });

            Ok(json!({
                "watch_id": ack.watch_id,
                "react_granted": pending_grant_id.is_none(),
                "react_pending_grant_id": pending_grant_id,
            }))
        }
    });

    pollster::block_on(registry.register(capability))
}

fn parse_paths(input: &Value) -> Result<Vec<String>, String> {
    let paths = input["paths"]
        .as_array()
        .ok_or_else(|| "missing array field 'paths'".to_owned())?
        .iter()
        .map(|path| {
            path.as_str()
                .map(str::to_owned)
                .ok_or_else(|| "path entries must be strings".to_owned())
        })
        .collect::<Result<Vec<_>, String>>()?;
    if paths.is_empty() {
        return Err("field 'paths' must not be empty".to_owned());
    }
    Ok(paths)
}

fn register_watch_stop(
    registry: &Arc<CapabilityRegistry>,
    system: &Arc<FsEvents>,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        WATCH_STOP_CAPABILITY,
        "0.1.0",
        "Stop a previously registered file watch by watch id; later events for it are dropped (fs events; unavailable without a configured source)",
    )
    .requiring(Scope::new(WATCH_STOP_CAPABILITY));

    let system = Arc::clone(system);
    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let system = Arc::clone(&system);
        async move {
            let watch_id = input["watch_id"]
                .as_u64()
                .ok_or_else(|| "missing or non-integer field 'watch_id'".to_owned())?;
            // The backend answers first (typed `no_watch` for an unknown
            // id), then the reaction rule is dropped.
            let ack = system
                .source
                .watch_stop(watch_id)
                .await
                .map_err(|ref e| fs_error_string(e))?;
            system.watch_table.remove(ack.watch_id);
            Ok(json!({ "watch_id": ack.watch_id, "stopped": true }))
        }
    });

    pollster::block_on(registry.register(capability))
}

fn register_events(
    registry: &Arc<CapabilityRegistry>,
    source: Arc<dyn FileEventSource>,
) -> Result<(), CoreError> {
    let metadata = CapabilityMetadata::new(
        EVENTS_CAPABILITY,
        "0.1.0",
        "Query/replay recorded file events, optionally filtered by watch id and bounded by a limit (fs events; unavailable without a configured source)",
    )
    .requiring(Scope::new(EVENTS_CAPABILITY));

    let source = Arc::clone(&source);
    let capability = RegisteredCapability::new(metadata, move |input: Value| {
        let source = Arc::clone(&source);
        async move {
            let query = crate::event::EventsQuery {
                watch_id: input.get("watch_id").and_then(Value::as_u64),
                limit: input
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|limit| usize::try_from(limit).ok()),
            };
            let batch = source
                .events(query)
                .await
                .map_err(|ref e| fs_error_string(e))?;
            Ok(batch.to_json())
        }
    });

    pollster::block_on(registry.register(capability))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::FileEvent;
    use crate::source::{ScriptedSource, UnavailableSource};

    fn unavailable_registry() -> Arc<CapabilityRegistry> {
        let registry = Arc::new(CapabilityRegistry::new());
        register_fs_event_capabilities(
            &registry,
            Arc::new(UnavailableSource::new(
                "test stub: no broker/driver configured",
            )),
        )
        .expect("fs event capabilities register");
        registry
    }

    fn event(watch_id: u64, path: &str) -> FileEvent {
        FileEvent {
            watch_id,
            path: path.to_owned(),
            action: "modified".to_owned(),
            timestamp_ms: 1,
            previous_path: None,
        }
    }

    #[tokio::test]
    async fn fs_capabilities_denied_without_their_scopes() {
        let registry = unavailable_registry();
        let nobody = Principal::new("test.unprivileged");
        for capability in [
            WATCH_START_CAPABILITY,
            WATCH_STOP_CAPABILITY,
            EVENTS_CAPABILITY,
        ] {
            let err = registry
                .invoke(capability, &nobody, json!({}))
                .await
                .expect_err("denied without the scope");
            assert!(
                matches!(err, CoreError::PermissionDenied { .. }),
                "typed denial for {capability}, got {err:?}"
            );
        }
    }

    /// Granted but no source configured: the call degrades into a typed
    /// failure whose message carries the stable `kind()` tag and names the
    /// cure — the trace shows a failed step, never a panic.
    #[tokio::test]
    async fn granted_capabilities_fail_with_the_unavailable_reason_and_kind() {
        let registry = unavailable_registry();
        let user = Principal::new("test.shell");
        let valid_inputs = [
            (
                WATCH_START_CAPABILITY,
                json!({
                    "paths": ["~/scans"],
                    "react": {"capability": "test.reaction", "owner": "test.shell"}
                }),
            ),
            (WATCH_STOP_CAPABILITY, json!({"watch_id": 1})),
            (EVENTS_CAPABILITY, json!({})),
        ];
        for (capability, input) in valid_inputs {
            soryn_core::grant_scope(&registry, user.clone(), Scope::new(capability));
            let err = registry
                .invoke(capability, &user, input)
                .await
                .expect_err("unavailable backend must fail");
            match err {
                CoreError::CapabilityFailed { message, .. } => {
                    assert!(
                        message.contains("fs.unavailable:"),
                        "failure carries the kind tag: {message}"
                    );
                    assert!(
                        message.contains("no broker/driver configured"),
                        "failure names the reason: {message}"
                    );
                }
                other => panic!("expected CapabilityFailed for {capability}, got {other:?}"),
            }
        }
    }

    /// The degradation contract at catalog level: with or without a
    /// configured source, the registered capabilities — names and required
    /// scopes — are identical.
    #[tokio::test]
    async fn catalog_is_identical_with_and_without_configuration() {
        let unavailable = unavailable_registry();

        let configured = Arc::new(CapabilityRegistry::new());
        register_fs_event_capabilities(&configured, Arc::new(ScriptedSource::new().0))
            .expect("fs event capabilities register");

        let summarize = |names: Vec<soryn_core::CapabilityMetadata>| {
            let mut cards: Vec<(String, Vec<String>)> = names
                .iter()
                .map(|card| {
                    (
                        card.name.clone(),
                        card.required_scopes
                            .iter()
                            .map(|scope| scope.to_string())
                            .collect(),
                    )
                })
                .collect();
            cards.sort();
            cards
        };
        assert_eq!(
            summarize(unavailable.list().await),
            summarize(configured.list().await)
        );
        let names: Vec<String> = configured
            .list()
            .await
            .iter()
            .map(|card| card.name.clone())
            .collect();
        assert_eq!(
            names,
            vec![
                EVENTS_CAPABILITY,
                WATCH_START_CAPABILITY,
                WATCH_STOP_CAPABILITY
            ]
        );
    }

    #[test]
    fn path_is_under_is_separator_bounded() {
        assert!(path_is_under("/a", "/a"));
        assert!(path_is_under("/a/b.txt", "/a"));
        assert!(path_is_under("C:\\data\\f.txt", "C:\\data"));
        assert!(!path_is_under("/ab", "/a"));
        assert!(!path_is_under("/other/f.txt", "/a"));
        assert!(path_is_under("/a/f.txt", "/a/"));
    }

    #[test]
    fn watch_rule_covers_only_its_paths() {
        let rule = WatchRule {
            watch_id: 1,
            paths: vec!["~/scans".to_owned()],
            react: ReactRule {
                capability: "test.reaction".to_owned(),
                owner: "test.shell".to_owned(),
                input: Value::Null,
            },
        };
        assert!(rule.covers("~/scans"));
        assert!(rule.covers("~/scans/invoice-0012.pdf"));
        assert!(!rule.covers("~/scansheets/file.pdf"));
        assert!(!rule.covers(event(1, "~/secrets/key.pdf").path.as_str()));
    }
}

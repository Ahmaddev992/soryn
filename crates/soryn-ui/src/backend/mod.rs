//! Backend abstraction: the bridge between the shell and SORYN's core.
//!
//! The shell talks only to the [`ShellBackend`] trait — never to soryn-ai
//! or soryn-automation internals. Stage 0 wires the trait in-process
//! through soryn-core's registry, planner, and executor
//! ([`core_bridge::CoreBackend`]); the tonic control plane replaces the
//! implementation later without touching the shell.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures::stream::BoxStream;
use serde_json::{json, Value};
use soryn_core::streaming::StreamEvent;

pub mod bridges;
pub mod core_bridge;
pub mod scene_bridge;

pub use crate::backend::core_bridge::{
    AutomationDryRun, AUTOMATION_DRY_RUN_CAPABILITY, AUTOMATION_STORE_CAPABILITY,
};
pub use soryn_automation::Automation;

/// One search result from the local index.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    /// File path (or location id) the hit points at.
    pub path: String,
    /// Retrieval score, higher is better.
    pub score: f64,
    /// Short excerpt shown under the path. Empty until extraction runs
    /// at index time — the pane says so honestly rather than faking one.
    pub snippet: String,
    /// Query terms that matched this hit (D7.1 reason lines). Empty for
    /// payloads from an older core — reason lines render only when the
    /// data exists, never invented.
    pub matched_terms: Vec<String>,
    /// Which index sides produced the hit (e.g. `bm25`); reason-line
    /// input. Empty for older payloads.
    pub sources: Vec<String>,
    /// Content-type key (document/note/image/code/other) used for
    /// grouping; empty for older payloads (ungrouped rendering).
    pub content_type: String,
}

/// One semantic group of similar hits (D5.2), display-ready.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticGroup {
    /// Locally derived group name (e.g. `invoices`).
    pub label: String,
    /// Member doc ids.
    pub members: Vec<String>,
    /// Group-level preview line.
    pub preview: String,
}

/// The `grouping` field of a search response (D5.2): semantic groups
/// over the result set's stored embeddings, or the typed reason there
/// are none. `None` for older payloads without the field — the
/// established additive-contract default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchGrouping {
    Grouped { groups: Vec<SemanticGroup> },
    Ungrouped { reason: String },
}

/// The result of a hybrid search call.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResponse {
    pub query: String,
    pub hits: Vec<SearchHit>,
    /// Docs excluded from a date-scoped query only because no date was
    /// recorded for them at index time (D7.2 honesty counter). `0` for
    /// older payloads without the field.
    pub date_unknown_skipped: u64,
    /// Semantic grouping of the result set (D5.2). `None` for older
    /// payloads — the pane renders no band then, nothing invented.
    pub grouping: Option<SearchGrouping>,
}

/// The palette's typed permission state for one capability (D6.1). The
/// label is computed in the registry's own gate order — policy deny,
/// then scope, then tier — so it predicts what `registry.invoke` will
/// enforce for the same principal. The palette renders the label; it
/// never decides permissions itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionState {
    /// Every required scope is granted, tier satisfied, no policy deny.
    Allowed,
    /// A required scope is not granted to this principal: invoking
    /// returns the typed permission denial naming this scope.
    NeedsApproval { scope: String },
    /// The install's entitlement does not meet the capability's tier
    /// requirement; the tier panel's upgrade/import path is the fix.
    TierLocked { required_tier: String },
    /// A signed admin policy denies this principal this capability —
    /// binding even when scopes and tier would allow.
    DeniedByPolicy { policy_id: String },
    /// The user's own capability policy denies this capability (0.4
    /// D6.2): invoking returns the typed `CapabilityPolicyDenied`.
    /// Distinct from the admin deny so the label can point at the
    /// editor instead of the signed file.
    DeniedByUserPolicy { pattern: String },
    /// The user's own capability policy asks for approval on this
    /// capability (0.4 D6.2): invoking returns the typed
    /// `CapabilityPolicyAsk` until the session approval is granted.
    AsksApproval,
}

/// The parameter prompt a palette row renders for a capability card
/// (D4.5): every schema property as `name: type` with a `· required`
/// marker on required ones. Pure, so the tests pin exactly what the
/// palette shows. Empty for a schemaless card — the palette never
/// invents a parameter the catalog does not declare.
pub fn parameter_prompt(metadata: &soryn_core::CapabilityMetadata) -> String {
    let Some(properties) = metadata
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
    else {
        return String::new();
    };
    let mut prompt = String::new();
    for (name, spec) in properties {
        if !prompt.is_empty() {
            prompt.push_str(", ");
        }
        prompt.push_str(name);
        if let Some(expected) = spec.get("type").and_then(Value::as_str) {
            prompt.push_str(": ");
            prompt.push_str(expected);
        }
        let required = spec
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if required {
            prompt.push_str(" · required");
        }
    }
    prompt
}

/// One palette row: the capability card plus its typed permission
/// state, as of the snapshot call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteCapabilityState {
    /// Registry capability name, e.g. `search.query`.
    pub id: String,
    /// One-line description from the capability card.
    pub description: String,
    /// The typed permission state (D6.1), computed in gate order.
    pub state: PermissionState,
    /// D4.5: the capability's typed parameter contract, rendered as the
    /// row's parameter prompt — `image: array (required), question:
    /// string (required)`. Empty for a schemaless capability: no
    /// contract, no prompt, no invented parameters.
    pub parameters: String,
}

/// One row of a plan preview (D1.2): what the planned step will invoke,
/// what it is, and the typed permission state the registry's gate will
/// enforce for it — the preview predicts the gate, it never bypasses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPreviewStep {
    /// Registry capability name, e.g. `search.query`.
    pub capability: String,
    /// One-line description from the capability card.
    pub description: String,
    /// The input the planned step will hand the capability.
    pub input: Value,
    /// Typed permission state (D6.1 gate order), as of the preview call.
    pub permission: PermissionState,
}

/// The plan a preview Intent produced (D1.2): steps in planned order,
/// each with its capability card and permission requirements. Pure data —
/// approval hands the steps back to [`ShellBackend::execute_plan`] in the
/// order the user left them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPreviewSnapshot {
    pub steps: Vec<PlanPreviewStep>,
}

/// One per-kind row of a `lab.usage_timings` response (stage-2
/// pipeline), view-ready. The pipeline's own order is slowest median
/// cadence first — the "slowest capability" ranking; "top by recent
/// use" re-ranks by `last_ms` descending.
#[derive(Debug, Clone, PartialEq)]
pub struct KindTimingRow {
    pub kind: String,
    pub count: u64,
    pub last_ms: u64,
    pub gap_median_ms: f64,
    pub gap_p90_ms: f64,
}

/// Parse a `lab.usage_timings` capability payload into view rows.
/// Pure so malformed backend payloads fail here, not in a widget.
/// Rows arrive in the pipeline's order (slowest cadence first) and are
/// returned unchanged — ranking for the "recent" quick action is a
/// separate pure sort on `last_ms`.
pub fn parse_usage_timings(value: Value) -> Result<Vec<KindTimingRow>, BackendError> {
    let kinds = value
        .get("kinds")
        .and_then(Value::as_array)
        .ok_or_else(|| BackendError::CapabilityFailed {
            capability: "lab.usage_timings".to_string(),
            message: "output missing 'kinds' array".to_string(),
        })?;
    let mut rows = Vec::with_capacity(kinds.len());
    for kind in kinds {
        let name = kind.get("kind").and_then(Value::as_str).ok_or_else(|| {
            BackendError::CapabilityFailed {
                capability: "lab.usage_timings".to_string(),
                message: "kind row missing 'kind'".to_string(),
            }
        })?;
        rows.push(KindTimingRow {
            kind: name.to_string(),
            count: kind.get("count").and_then(Value::as_u64).unwrap_or(0),
            last_ms: kind.get("last_ms").and_then(Value::as_u64).unwrap_or(0),
            gap_median_ms: kind
                .get("gap_median_ms")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            gap_p90_ms: kind
                .get("gap_p90_ms")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
        });
    }
    Ok(rows)
}

/// The install's tier state for the shell's tier surface (D6.4): the
/// entitlement state the registry enforces (D6.2/D6.3) plus the
/// settings store's resolved tier (D6.1 — what `SORYN_TIER` overrides).
/// The panel derives everything it renders from these two; enforcement
/// stays at `registry.invoke`, this is a read.
#[derive(Debug, Clone, PartialEq)]
pub struct TierStateSnapshot {
    pub entitlements: soryn_core::Entitlements,
    pub settings_tier: soryn_core::Tier,
}

/// The plugin catalog's browse state (D7.4): what the panel renders.
/// Entries come from the signed manifest (verified, not just fetched);
/// `installed` is what the catalog previously put on this machine.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginCatalogSnapshot {
    pub entries: Vec<soryn_plugins::CatalogEntry>,
    pub installed: Vec<soryn_plugins::InstalledPlugin>,
    /// The catalog URL the snapshot came from. `None` is the
    /// zero-config state — the panel says so honestly; it is not an
    /// error.
    pub url: Option<String>,
}

/// The outcome of one catalog install press, view-ready (D7.4). The
/// version-tagged variants let the panel say "installed" or "updated
/// to" truthfully — the core already distinguishes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginInstallOutcome {
    Installed { name: String, version: String },
    Updated { name: String, version: String },
}

/// A chat answer: generated text plus the files it cites.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatResponse {
    pub reply: String,
    /// File paths cited by the answer; every claim is an openable file.
    pub citations: Vec<String>,
}

/// Typed backend failures the shell can render. Core's own error taxonomy
/// is preserved, not stringly-flattened.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    #[error("intent could not be parsed into a plan")]
    UnknownIntent,
    #[error("invalid plan: {message}")]
    InvalidPlan { message: String },
    #[error("permission denied: missing scope '{missing_scope}'")]
    PermissionDenied { missing_scope: String },
    #[error("tier denied: this capability requires the '{required_tier}' tier")]
    TierDenied { required_tier: String },
    #[error("denied by policy '{policy_id}': rule denies '{capability}' — {rule}")]
    PolicyDenied {
        capability: String,
        policy_id: String,
        rule: String,
    },
    #[error(
        "denied by your capability policy: '{capability}' matches the '{pattern}' rule set to deny"
    )]
    CapabilityPolicyDenied { capability: String, pattern: String },
    #[error(
        "'{capability}' asks for approval — approve it for this session or set its policy to allow in Settings → Capability policies"
    )]
    CapabilityPolicyAsk { capability: String },
    #[error("capability '{capability}' failed: {message}")]
    CapabilityFailed { capability: String, message: String },
    #[error("capability '{name}' is not registered")]
    CapabilityMissing { name: String },
    #[error("backend unavailable: {reason}")]
    Unavailable { reason: String },
    /// D6.3 — the subject's permission set needs approval before it
    /// runs. The pending grants are already filed under the subject's
    /// principal; the settings surface's grant list shows the open
    /// prompt, and approval remembers the grant.
    #[error("permission prompt open for {subject}: {} the requested scope(s) to run it",
            if *.first { "first run — approve" } else { "the declared permissions changed — re-approve" })]
    PermissionPromptOpen {
        subject: String,
        /// The scopes awaiting approval.
        scopes: Vec<String>,
        /// `true` on the first run, `false` on a changed set.
        first: bool,
    },
    /// D6.3 — the grant was revoked: the run is blocked until the
    /// user approves it again from the settings grant list. Typed,
    /// never a silent refusal.
    #[error("grant for {subject} was revoked: approve it again from the settings permission list to run it")]
    PermissionRevoked { subject: String },
}

/// D1.2: the outcome of an editor save — the note as stored, or a
/// typed conflict carrying the store's current copy (the editor's
/// optimistic base no longer matches; nothing was overwritten).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteSaveOutcome {
    Saved(crate::view::notes::NoteSummary),
    Conflict(crate::view::notes::NoteSummary),
}

/// One permission grant row (D6.3): a subject's remembered approval,
/// revocation tombstone, or open prompt, as the settings surface
/// renders it. `status` is `granted`, `revoked`, or `prompt-open` —
/// rendered as reported, never decided in the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionGrantRow {
    /// The subject key (`automation:nightly-sweep`).
    pub subject: String,
    /// The prompt-open scopes when a prompt is open (the set the user
    /// is being asked about), otherwise the remembered scope set.
    pub scopes: Vec<String>,
    /// `granted`, `revoked`, or `prompt-open`.
    pub status: String,
    /// Unix ms of the remembered approval; `0` while only a prompt is
    /// open (nothing is remembered yet).
    pub approved_at_ms: u64,
}

/// A search request (D7.2): the query text plus optional scoped
/// filters. All filters optional — an all-`None` request is an unscoped
/// query. The strings are the user-typed values; the capability
/// validates them (unknown type keys and bad dates fail typed there).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchRequest {
    pub query: String,
    /// Path-prefix filter on doc ids.
    pub directory: Option<String>,
    /// Content-type key (document/note/image/code/other).
    pub content_type: Option<String>,
    /// Inclusive ISO date lower bound (`YYYY-MM-DD`).
    pub after: Option<String>,
}

impl SearchRequest {
    /// The capability input JSON: base fields plus `filters` only when
    /// at least one is set, so unscoped queries look exactly like they
    /// did before D7.2.
    pub fn to_capability_input(&self) -> Value {
        let mut input = json!({ "query": self.query });
        let mut filters = serde_json::Map::new();
        if let Some(directory) = self.directory.as_deref().filter(|d| !d.trim().is_empty()) {
            filters.insert("directory".into(), json!(directory.trim()));
        }
        if let Some(kind) = self
            .content_type
            .as_deref()
            .filter(|t| !t.trim().is_empty())
        {
            filters.insert("type".into(), json!(kind.trim()));
        }
        if let Some(after) = self.after.as_deref().filter(|a| !a.trim().is_empty()) {
            filters.insert("after".into(), json!(after.trim()));
        }
        if !filters.is_empty() {
            input["filters"] = Value::Object(filters);
        }
        input
    }

    /// True when any filter is set — the shell's "scoped" indicator.
    pub fn is_scoped(&self) -> bool {
        self.directory
            .as_deref()
            .is_some_and(|d| !d.trim().is_empty())
            || self
                .content_type
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
            || self.after.as_deref().is_some_and(|a| !a.trim().is_empty())
    }
}

/// Boxed async output; keeps the trait object-safe so the shell holds
/// `Arc<dyn ShellBackend>` and the transport can be swapped freely.
pub type BackendFuture<T> = Pin<Box<dyn Future<Output = Result<T, BackendError>> + Send>>;

/// D1.4: the target→note answers for one search — the notes anchored
/// to the query itself, and the notes anchored to each hit path (file
/// or transcript anchors), in request order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchBacklinks {
    pub query_notes: Vec<crate::view::notes::BacklinkRow>,
    pub path_notes: Vec<(String, Vec<crate::view::notes::BacklinkRow>)>,
}

/// What the shell needs from SORYN: search, chat, and the intent loop.
/// Every call is async so the in-process bridge and a later gRPC client
/// both fit without shell changes.
pub trait ShellBackend: Send + Sync {
    /// Hybrid BM25/vector search over the local index, with optional
    /// scoped filters (D7.2).
    fn search(&self, request: SearchRequest) -> BackendFuture<SearchResponse>;

    /// The saved searches (D7.2), oldest first, from the local settings
    /// store. Local-only I/O: a file read, never a network call.
    fn saved_searches(&self) -> BackendFuture<Vec<soryn_core::SavedSearch>>;

    /// Persist a saved search (replace-by-name) and return the updated
    /// list. A blank name or query is a typed backend error, not a
    /// silent no-op.
    fn save_search(
        &self,
        name: String,
        request: SearchRequest,
    ) -> BackendFuture<Vec<soryn_core::SavedSearch>>;

    /// The recent searches (D5.4), oldest first, from the local
    /// settings store. Local-only I/O: a file read, never a network
    /// call.
    fn search_history(&self) -> BackendFuture<Vec<soryn_core::SearchHistoryEntry>>;

    /// Clear the recent searches (D5.4) and return the updated (now
    /// empty) list so the caller can render the outcome.
    fn clear_search_history(&self) -> BackendFuture<Vec<soryn_core::SearchHistoryEntry>>;

    /// Local chat with cited answers.
    fn chat(&self, message: String) -> BackendFuture<ChatResponse>;

    /// D4.1: ask-about-image — the grounded answer (or typed failure)
    /// for an in-memory image over the `vision.ask` capability.
    fn vision_ask(
        &self,
        image_bytes: Arc<Vec<u8>>,
        question: String,
    ) -> BackendFuture<crate::view::vision::VisionAnswer>;

    /// D4.1: persist the exchange as a searchable note — the user's
    /// explicit save action, the only path that writes anything.
    /// Returns the note path it indexed.
    fn save_vision_exchange(
        &self,
        question: String,
        answer: String,
        citations: Vec<String>,
        image_path: Option<String>,
    ) -> BackendFuture<String>;

    /// D4.2: capture a screen region (the keyboard-first entry is
    /// `x,y,w,h`; empty means the whole screen) and hand back the
    /// flow's PNG-encoded image. Platform-gated — the typed
    /// unavailability is the non-Windows answer, never a fake frame.
    fn capture_screen(
        &self,
        region_entry: String,
    ) -> BackendFuture<crate::view::ocr::CapturedImage>;

    /// D4.2: OCR one in-memory image over the `vision.extract_text`
    /// capability — the same registry gate every capability takes.
    /// Returns the text lines in reading order (or the typed failure).
    fn ocr_extract(&self, image_png: Arc<Vec<u8>>) -> BackendFuture<Vec<String>>;

    /// D4.2: put an OCR result into the stage-2 index as a searchable
    /// document ("index result"). Returns the doc id it is searchable
    /// under.
    fn index_ocr_result(&self, text: String) -> BackendFuture<String>;

    /// D4.2: persist an OCR result as a markdown note that joins the
    /// index ("save as note") — the user's explicit save action, the
    /// only path that writes anything. Returns the note path.
    fn save_ocr_note(&self, text: String, source: String) -> BackendFuture<String>;

    /// D1.4: streaming chat over the D1.3 transport — a stream of
    /// typed events (token chunks, then the terminal `Final` carrying
    /// the same composed `ChatResponse` the one-shot path returns).
    /// The shell renders chunks as they arrive; the one-shot `chat`
    /// stays as the aggregation fallback for non-streaming callers.
    /// Dropping the returned stream cancels generation.
    fn chat_streaming(
        &self,
        message: String,
    ) -> BackendFuture<BoxStream<'static, Result<StreamEvent, BackendError>>>;

    /// Full intent → plan → execute loop; the plan/execute/result strip
    /// renders the returned trace.
    fn submit_intent(
        &self,
        text: String,
        principal: soryn_core::Principal,
    ) -> BackendFuture<soryn_core::ExecutionReport>;

    /// Plan an intent and validate it WITHOUT executing anything (D1.2)
    /// — the preview the shell shows before approval. Every step arrives
    /// with its capability card and typed permission state, computed in
    /// the registry's own gate order so the preview predicts the gate.
    /// `payload` is the intent's structured context (paths, options, …);
    /// a planned step carries it as the step input.
    fn preview_intent(
        &self,
        text: String,
        payload: Value,
        principal: soryn_core::Principal,
    ) -> BackendFuture<PlanPreviewSnapshot>;

    /// Execute the approved plan (D1.2) — the previewed steps, in the
    /// order the user left them. The executor validates the plan against
    /// the catalog first: a reordered or edited plan naming an
    /// unregistered capability is rejected typed and nothing runs. Each
    /// step still passes the full registry gate (policy, scope, tier) —
    /// approval is not a bypass.
    fn execute_plan(
        &self,
        steps: Vec<soryn_core::PlanStep>,
        principal: soryn_core::Principal,
    ) -> BackendFuture<soryn_core::ExecutionReport>;

    /// The capability catalog, for the command palette and status line.
    fn catalog(&self) -> BackendFuture<Vec<soryn_core::CapabilityMetadata>>;

    /// The palette snapshot (D6.1): every registered capability with
    /// its typed permission state as of this call — the same state the
    /// registry's invoke gate will enforce for this principal, read in
    /// the same precedence (policy, then scope, then tier).
    fn palette_state(&self) -> BackendFuture<Vec<PaletteCapabilityState>>;

    /// Invoke one capability by name through the registry's permission
    /// bridge (D6.1) — the same gate path `search`/`chat` take: admin
    /// policy deny first, then scope, then tier, then the handler. A
    /// denial arrives typed; the palette renders it, never a silent
    /// failure. Input is the caller's responsibility — the palette
    /// sends `{}` for capabilities without a pane flow.
    fn invoke_capability(&self, name: String, input: Value) -> BackendFuture<Value>;

    /// The install's tier state (D6.4): entitlements plus the settings
    /// tier, for the tier panel and status-bar badge.
    fn tier_state(&self) -> BackendFuture<TierStateSnapshot>;

    /// Open the configured external checkout (D6.5) in the user's
    /// default browser. The app makes no network connection itself —
    /// the OS browser launcher is the only network touch, and the URL
    /// is configuration (settings store / env), not code. The outcome
    /// is typed: opened, or the reason checkout could not start.
    fn open_checkout(&self) -> BackendFuture<soryn_core::CheckoutOutcome>;

    /// Import license bytes (a picked file's contents or pasted text),
    /// validate them offline against the deploy-time public key, and on
    /// success flip the install's tier — enforcement and the persisted
    /// settings tier together. Every failure mode is typed and leaves
    /// the install on free tier with data access unchanged.
    fn import_license(&self, bytes: Vec<u8>) -> BackendFuture<soryn_core::ImportOutcome>;

    /// Fetch and verify the plugin catalog (D7.4). The catalog read is
    /// the product's ONE documented network touch: the static signed
    /// manifest is fetched, its signature verified against the
    /// deploy-time publisher key, and only then does it become a
    /// listing. No user data leaves the device — the request carries a
    /// URL, nothing else. A zero-config install (no URL) returns the
    /// honest empty state rather than an error.
    fn plugin_catalog(&self) -> BackendFuture<PluginCatalogSnapshot>;

    /// Install (or update) one catalog entry by name (D7.4). The
    /// manifest is re-verified at press time — a stale panel is not an
    /// install oracle — then the four-gate install path runs: name,
    /// digest, publisher signature, identity. Nothing touches the
    /// plugin directory until all pass.
    fn plugin_catalog_install(&self, name: String) -> BackendFuture<PluginInstallOutcome>;

    /// Apply a built-in scene theme by name (stage 8, D8.1) and
    /// persist the choice. The apply goes through the registry's
    /// permission bridge — the same gate every capability takes
    /// (policy, scope, tier) — so a denial arrives typed and nothing
    /// persists. Returns the applied theme name.
    fn apply_theme(&self, theme: String) -> BackendFuture<String>;

    /// The boot restore (stage 8, D8.1): re-apply the persisted theme
    /// so the look comes back without a restart-bound re-selection.
    /// `Ok(None)` when nothing is persisted or the persisted name no
    /// longer applies — a stale theme never blocks startup (the
    /// zero-config no-lockout rule); the failure is logged backend-side.
    fn restore_theme(&self) -> BackendFuture<Option<String>>;

    /// The settings read (D9.1): one snapshot of what the indexed
    /// settings view renders — persisted theme, checkout/catalog
    /// configuration, the usage-recording stop's state, and whether a
    /// lab endpoint is configured. A local file/env read, never a
    /// network call.
    fn settings_snapshot(&self) -> BackendFuture<crate::view::settings::SettingsSnapshot>;

    /// Persist the analytics-privacy stop (D9.1): `true` records the
    /// shell's session usage events (in-memory, session-local), `false`
    /// stops recording them. The choice persists in the local settings
    /// store; it changes recording behavior only — no data is deleted.
    fn set_usage_recording(&self, enabled: bool) -> BackendFuture<()>;

    /// 0.4 D7.4: persist the first-run tour's completion. Once the
    /// store holds the preference, the shell never re-opens the tour —
    /// a skipped tour is a declined tour, not one to ask again.
    fn complete_first_run(&self) -> BackendFuture<()>;

    /// D4.4: persist the palette's pinned quick actions (capability
    /// ids, pin order). The full list replaces the store's list —
    /// pin/unpin is a whole-row write.
    fn set_quick_action_pins(&self, pins: Vec<String>) -> BackendFuture<()>;

    /// D6.4 — the privacy dashboard's rows: one per persistence
    /// surface the backend owns (index, notes, history, audit, model
    /// files), each with its live count/size and its on-disk location.
    /// The session-analytics row is the shell's own in-memory state
    /// and is rendered by the shell, not this read. A local read,
    /// never a network call.
    fn privacy_snapshot(&self) -> BackendFuture<Vec<crate::view::settings::PrivacyRowSnapshot>>;

    /// D6.4 — clear one persistence surface by its row id, deleting
    /// the underlying data (not a display filter). Returns the typed
    /// summary of what was deleted (`cleared 12 documents`) for the
    /// row's outcome line. The `analytics` surface is the shell's
    /// in-memory state: the shell clears it synchronously and never
    /// routes it here — a request that arrives is a typed error.
    fn privacy_clear(&self, surface: String) -> BackendFuture<String>;

    /// Export the settings (D9.2) as signed file bytes: the tier is
    /// dropped at the type level, the signature is Ed25519 over the
    /// canonical payload, and the machine-local signing key is created
    /// on first export. The caller writes the bytes to the user-picked
    /// destination — this call does no dialog I/O.
    fn export_settings(&self) -> BackendFuture<Vec<u8>>;

    /// Import settings (D9.2) from picked file bytes: verify the
    /// signature before anything is applied, then apply everything the
    /// user configured except the tier (license-derived on every
    /// machine). Every rejection is typed — a mutated, wrong-version,
    /// or malformed file is an error and nothing is written. The
    /// returned summary names what moved, for the Backup section's
    /// outcome line.
    fn import_settings(&self, bytes: Vec<u8>) -> BackendFuture<String>;

    /// D5.5 — export the saved searches (plus their folder
    /// organization) as signed snippet bytes: the same machine-local
    /// key and Ed25519-over-canonical-JSON discipline as the settings
    /// backup, but a focused payload — only the saved-search section
    /// rides, so sharing a search never shares the rest of the
    /// settings. The caller writes the bytes to the user-picked
    /// destination — this call does no dialog I/O.
    fn export_saved_searches(&self) -> BackendFuture<Vec<u8>>;

    /// D5.5 — import saved searches (D5.5) from picked file bytes:
    /// verify the signature before anything is applied, then merge the
    /// carried folders and searches through the store's own
    /// validation. Every rejection is typed — a mutated, wrong-version,
    /// or invalid-member snippet is an error and nothing is written.
    /// The returned summary names what moved.
    fn import_saved_searches(&self, bytes: Vec<u8>) -> BackendFuture<String>;

    /// D2.3 — folder scope management. Each operation goes through the
    /// `folders.manage` capability (the one gate: scope, policy, tier)
    /// and answers the full folder list with the indexer's reported
    /// status, so a clean operation IS the refresh.
    fn add_folder(&self, path: String)
        -> BackendFuture<Vec<crate::view::settings::FolderSnapshot>>;
    /// Remove a folder from the scope and its documents from the index.
    fn remove_folder(
        &self,
        path: String,
    ) -> BackendFuture<Vec<crate::view::settings::FolderSnapshot>>;
    /// Pause or resume a folder — kept in the scope, skipped by scans.
    fn set_folder_paused(
        &self,
        path: String,
        paused: bool,
    ) -> BackendFuture<Vec<crate::view::settings::FolderSnapshot>>;

    /// 0.4 D6.2 — capability policy editor. Set (upsert) one
    /// capability's effect; the write persists through the settings
    /// store and re-installs the registry's user policy in the same
    /// call, so a save and the gate agree without a restart. Answers
    /// the full policy list — a clean operation IS the refresh.
    fn set_capability_policy(
        &self,
        capability: String,
        effect: soryn_core::PolicyEffect,
    ) -> BackendFuture<Vec<crate::view::settings::PolicyRowSnapshot>>;

    /// Remove a capability policy by name. Idempotent — removing an
    /// unlisted name answers the unchanged list.
    fn remove_capability_policy(
        &self,
        capability: String,
    ) -> BackendFuture<Vec<crate::view::settings::PolicyRowSnapshot>>;

    /// Approve an `ask` policy for this session — the approval
    /// surface's action after the user accepts the prompt. Session-
    /// scoped by design; a restart re-asks.
    fn approve_capability_ask(&self, capability: String) -> BackendFuture<()>;

    /// D3.2 — the automation editor's persistence surface. Every
    /// stored automation, validated, in name order. A store read
    /// failure is typed, never an empty list pretending nothing is
    /// saved.
    fn automations_list(&self) -> BackendFuture<Vec<Automation>>;

    /// D1.1 — the notes library's list: every stored knowledge note,
    /// display-ready, in the store's stable order (the view-model
    /// sorts and filters). A store that is not attached is a typed
    /// unavailable error — the overlay renders the degraded state,
    /// never a silent empty library. A local read, never a network
    /// call.
    fn notes_list(&self) -> BackendFuture<Vec<crate::view::notes::NoteSummary>>;

    /// D1.2 — create a note from the editor's draft. The store's own
    /// validation is the typed gate (empty title/body, malformed
    /// anchor); the shell surfaces the reason and keeps the draft.
    fn notes_create(
        &self,
        draft: crate::view::note_editor::NoteDraft,
    ) -> BackendFuture<crate::view::notes::NoteSummary>;

    /// D1.2 — save an edited note with optimistic concurrency: the
    /// editor's base `updated_at_ms` is compared to the store's copy
    /// before anything is written. A mismatch answers
    /// [`NoteSaveOutcome::Conflict`] with the store's current note —
    /// nothing is overwritten silently.
    fn notes_update(
        &self,
        id: String,
        base_updated_at_ms: u64,
        draft: crate::view::note_editor::NoteDraft,
    ) -> BackendFuture<NoteSaveOutcome>;

    /// D1.2 — delete the note and return it as the undo buffer's
    /// payload. Unknown ids are typed errors; the note in the answer
    /// is exactly what was deleted.
    fn notes_delete(&self, id: String) -> BackendFuture<crate::view::note_editor::DeletedNote>;

    /// D1.2 — undo a delete: recreate the note verbatim (same id,
    /// same anchor, original created stamp). A duplicate id is a
    /// typed failure and the buffer survives.
    fn notes_restore(
        &self,
        deleted: crate::view::note_editor::DeletedNote,
    ) -> BackendFuture<crate::view::notes::NoteSummary>;

    /// D1.3 — re-anchor one note with the editor's optimistic
    /// concurrency: the panel's base `updated_at_ms` is compared to
    /// the store's copy before anything is written; a mismatch answers
    /// [`NoteSaveOutcome::Conflict`]. Title, body, tags, and notebook
    /// are preserved from the store's copy — the anchor is the only
    /// thing this write touches.
    fn notes_reanchor(
        &self,
        request: crate::view::note_anchor::ReanchorRequest,
    ) -> BackendFuture<NoteSaveOutcome>;

    /// D1.3 — drain the file-move repair journal (take-semantics:
    /// each repair surfaces once). Without the store attached the
    /// answer is the empty journal, not an error — the banner simply
    /// has nothing to show.
    fn notes_repairs(&self) -> BackendFuture<Vec<crate::view::notes::AnchorRepairNotice>>;

    /// D1.4 — the notes anchored to a search's targets: the query
    /// itself (search-anchor notes, "notes about this search") plus
    /// every hit path (file- and transcript-anchor notes, the
    /// per-card backlink rows). Answers come back in request order;
    /// one round-trip per search keeps the pane to one extra hop.
    fn notes_backlinks(&self, query: String, paths: Vec<String>) -> BackendFuture<SearchBacklinks>;

    /// D1.1 — the notes library's full-text search: the same
    /// `search.query` capability the search pane drives, scoped to
    /// the knowledge type (the notes-only filter — `note://` docs are
    /// exactly the knowledge type), with the hits mapped to note ids
    /// in retrieval rank order. A failure is typed; the caller keeps
    /// its previous list.
    fn notes_search(&self, query: String) -> BackendFuture<Vec<String>>;

    /// D3.2 — persist an authored automation (the editor's Save). The
    /// store validates before writing; an invalid automation is
    /// rejected typed and nothing touches the disk.
    fn automation_save(&self, automation: Automation) -> BackendFuture<()>;

    /// D3.2 — the dry run: execute the authored script against a
    /// stubbed capability environment and report what would run —
    /// invocations and outcome, nothing real executed.
    fn automation_dry_run(&self, automation: Automation) -> BackendFuture<AutomationDryRun>;

    /// D6.3 — the permission grant list: every automation's and
    /// plugin's remembered approval (or revocation tombstone) plus
    /// every open prompt, one row per subject. The settings surface
    /// renders it; approve/revoke ride the row buttons.
    fn permission_grants(&self) -> BackendFuture<Vec<PermissionGrantRow>>;

    /// D6.3 — approve a subject's open prompt: the pending grants are
    /// approved through the existing permission bridge and the grant
    /// is remembered in the settings, so the next run proceeds
    /// without prompting. Answers the refreshed grant list.
    fn permission_prompt_approve(&self, subject: String) -> BackendFuture<Vec<PermissionGrantRow>>;

    /// D6.3 — revoke a subject's remembered grant: the record stays
    /// as a tombstone and the run gate blocks with a typed denial
    /// until a fresh approval. Answers the refreshed grant list.
    fn permission_grant_revoke(&self, subject: String) -> BackendFuture<Vec<PermissionGrantRow>>;

    /// D4.3: streaming file transcription over the D1.3 transport —
    /// a stream of typed events, one Chunk per finished 30 s segment
    /// (the long-file progress surface), then the terminal `Final`
    /// carrying the same composed transcript the one-shot path
    /// returns. Dropping the returned stream cancels the run; nothing
    /// is persisted by a transcription — saving is the explicit
    /// [`ShellBackend::save_transcript`] action.
    fn transcribe_file_streaming(
        &self,
        path: String,
    ) -> BackendFuture<BoxStream<'static, Result<StreamEvent, BackendError>>>;

    /// D4.3: persist the finished transcript as a searchable note —
    /// the user's explicit save action, the only path that writes
    /// anything. Same contract as `save_vision_exchange` (D4.2's):
    /// the note lands under the index's data directory and is added
    /// to the index; returns the note path it indexed.
    fn save_transcript(
        &self,
        source_path: String,
        transcript_text: String,
        segments_json: String,
    ) -> BackendFuture<String>;

    /// The index health read (D2.4): the indexer's own counters —
    /// document count, pending queue, last update, recent errors —
    /// plus the reindex engine's state. One capability invocation
    /// (`index.health`), so policy/scope denials surface typed.
    fn index_health(&self) -> BackendFuture<crate::view::settings::IndexHealthSnapshot>;

    /// The one-command full reindex (D2.4): a stream of typed events —
    /// one `Chunk` per progress report, the terminal `Final` carrying
    /// the run's outcome (completed or cancelled, with the count
    /// actually built). Dropping the returned stream cancels the run:
    /// the build copy is discarded and the live index is untouched
    /// (the D1.3 structural-cancellation rule).
    fn index_reindex(&self)
        -> BackendFuture<BoxStream<'static, Result<StreamEvent, BackendError>>>;
}

/// Parse the `index.health` capability's JSON output into an
/// [`IndexHealthSnapshot`]. Pure so malformed backend payloads fail
/// typed here, not in a widget — the same rule
/// [`parse_search_response`] applies. Field-for-field with the
/// capability's payload: the panel renders exactly what the indexer's
/// own counters hold (D2.4 AC 1's contract, tested against a state
/// dump in both directions).
pub fn parse_index_health(
    value: Value,
) -> Result<crate::view::settings::IndexHealthSnapshot, BackendError> {
    let capability = "index.health";
    let fail = |message: String| BackendError::CapabilityFailed {
        capability: capability.to_string(),
        message,
    };
    let obj = value
        .as_object()
        .ok_or_else(|| fail("output is not an object".to_string()))?;
    let document_count = obj
        .get("document_count")
        .and_then(Value::as_u64)
        .ok_or_else(|| fail("output missing 'document_count'".to_string()))?;
    let pending_count = obj
        .get("pending_count")
        .and_then(Value::as_u64)
        .ok_or_else(|| fail("output missing 'pending_count'".to_string()))?;
    let last_update_unix = obj.get("last_update_unix").and_then(Value::as_i64);
    let errors = obj
        .get("errors")
        .and_then(Value::as_array)
        .ok_or_else(|| fail("output missing 'errors' array".to_string()))?
        .iter()
        .map(|error| {
            let source = error
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let at_unix = error.get("at_unix").and_then(Value::as_i64).unwrap_or(0);
            crate::view::settings::IndexErrorLine {
                source,
                message,
                at_unix,
            }
        })
        .collect();
    Ok(crate::view::settings::IndexHealthSnapshot {
        document_count,
        pending_count,
        last_update_unix,
        errors,
    })
}

/// Parse a capability's JSON output into [`SearchResponse`].
/// Pure so malformed backend payloads fail here, not in a widget.
pub fn parse_search_response(query: &str, value: Value) -> Result<SearchResponse, BackendError> {
    let hits = value.get("hits").and_then(Value::as_array).ok_or_else(|| {
        BackendError::CapabilityFailed {
            capability: "search.query".to_string(),
            message: "output missing 'hits' array".to_string(),
        }
    })?;

    let mut parsed = Vec::with_capacity(hits.len());
    for hit in hits {
        let path = hit.get("path").and_then(Value::as_str).ok_or_else(|| {
            BackendError::CapabilityFailed {
                capability: "search.query".to_string(),
                message: "hit missing 'path'".to_string(),
            }
        })?;
        let score = hit.get("score").and_then(Value::as_f64).unwrap_or(0.0);

        let snippet = hit
            .get("snippet")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        // D7.1 additive fields: absent in older payloads → typed
        // defaults, so old cores and new shells (and vice versa) parse.
        let matched_terms = string_list(hit.get("matched_terms"));
        let sources = string_list(hit.get("sources"));
        let content_type = hit
            .get("content_type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        parsed.push(SearchHit {
            path: path.to_string(),
            score,
            snippet,
            matched_terms,
            sources,
            content_type,
        });
    }

    let grouping = parse_grouping(&value);

    Ok(SearchResponse {
        query: query.to_string(),
        hits: parsed,
        date_unknown_skipped: value
            .get("date_unknown_skipped")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        grouping,
    })
}

/// The optional `grouping` field (D5.2). Unknown statuses and
/// malformed group entries degrade to `None`/defaults per the
/// additive-contract convention — an unexpected grouping never fails
/// the whole response.
fn parse_grouping(value: &Value) -> Option<SearchGrouping> {
    let field = value.get("grouping")?;
    match field.get("status").and_then(Value::as_str)? {
        "grouped" => {
            let groups = field
                .get("groups")
                .and_then(Value::as_array)?
                .iter()
                .map(|group| SemanticGroup {
                    label: group
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    members: string_list(group.get("members")),
                    preview: group
                        .get("preview")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                })
                .collect();
            Some(SearchGrouping::Grouped { groups })
        }
        "ungrouped" => Some(SearchGrouping::Ungrouped {
            reason: field
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }),
        _ => None,
    }
}

/// String-array field with a typed default: missing/null/non-array
/// entries parse to empty rather than failing the whole response.
fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Parse a capability's JSON output into [`ChatResponse`].
pub fn parse_chat_response(value: Value) -> Result<ChatResponse, BackendError> {
    let reply = value.get("reply").and_then(Value::as_str).ok_or_else(|| {
        BackendError::CapabilityFailed {
            capability: "chat.respond".to_string(),
            message: "output missing 'reply'".to_string(),
        }
    })?;
    let citations = value
        .get("citations")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    Ok(ChatResponse {
        reply: reply.to_string(),
        citations,
    })
}

/// D4.1: parse the `vision.ask` capability's output into the view's
/// answer type. Missing fields fail typed — a silent empty answer
/// would be an invisible bug.
pub fn parse_vision_answer(
    value: Value,
) -> Result<crate::view::vision::VisionAnswer, BackendError> {
    let answer = value.get("answer").and_then(Value::as_str).ok_or_else(|| {
        BackendError::CapabilityFailed {
            capability: "vision.ask".to_string(),
            message: "output missing 'answer'".to_string(),
        }
    })?;
    let citations = value
        .get("citations")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let image_text_chars = value
        .get("image_text_chars")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;

    Ok(crate::view::vision::VisionAnswer {
        answer: answer.to_string(),
        citations,
        image_text_chars,
    })
}

/// D4.2: the `vision.extract_text` output — text lines in reading
/// order. A payload without `lines` is a typed parse failure, never an
/// empty success (an empty extraction reports itself).
pub fn parse_ocr_lines(value: Value) -> Result<Vec<String>, BackendError> {
    let lines = value
        .get("lines")
        .and_then(Value::as_array)
        .ok_or_else(|| BackendError::CapabilityFailed {
            capability: soryn_ai::VISION_OCR_CAPABILITY.to_string(),
            message: "output missing 'lines'".to_string(),
        })?;
    Ok(lines
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn search_response_parses_hits() {
        let payload = json!({
            "hits": [
                {"path": "~/scans/invoice-12.pdf", "score": 0.91, "snippet": "total: $1,200",
                 "matched_terms": ["invoice", "total"], "sources": ["bm25"], "content_type": "document"},
                {"path": "~/notes/quarter.md", "score": 0.42}
            ],
            "date_unknown_skipped": 2
        });
        let response = parse_search_response("invoice", payload).unwrap();
        assert_eq!(response.query, "invoice");
        assert_eq!(response.hits.len(), 2);
        assert_eq!(response.hits[0].path, "~/scans/invoice-12.pdf");
        assert_eq!(response.hits[0].score, 0.91);
        assert_eq!(response.hits[1].snippet, "");
        // Reason surface parses when present, defaults when absent.
        assert_eq!(response.hits[0].matched_terms, vec!["invoice", "total"]);
        assert_eq!(response.hits[0].sources, vec!["bm25"]);
        assert_eq!(response.hits[0].content_type, "document");
        assert!(response.hits[1].matched_terms.is_empty());
        assert_eq!(response.date_unknown_skipped, 2);
    }

    /// An older core without the D7.1/D7.2 fields still parses.
    #[test]
    fn search_response_without_reason_fields_defaults_empty() {
        let payload = json!({
            "hits": [{"path": "~/notes/quarter.md", "score": 0.42}]
        });
        let response = parse_search_response("quarter", payload).unwrap();
        assert!(response.hits[0].matched_terms.is_empty());
        assert!(response.hits[0].sources.is_empty());
        assert_eq!(response.hits[0].content_type, "");
        assert_eq!(response.date_unknown_skipped, 0);
        // D5.2: no grouping field at all — the additive default.
        assert!(response.grouping.is_none());
    }

    /// D5.2: the grouping field parses into typed groups, and an
    /// unknown grouping status degrades to `None` rather than failing
    /// the whole response.
    #[test]
    fn search_response_parses_grouping_additively() {
        let payload = json!({
            "hits": [{"path": "~/scans/invoice-1.pdf", "score": 0.9}],
            "grouping": {
                "status": "grouped",
                "groups": [
                    {"label": "invoice", "members": ["~/scans/invoice-1.pdf", "~/scans/invoice-2.pdf"],
                     "preview": "2 results · invoice-1.pdf, invoice-2.pdf"}
                ]
            }
        });
        let response = parse_search_response("invoice", payload).unwrap();
        match response.grouping {
            Some(SearchGrouping::Grouped { groups }) => {
                assert_eq!(groups.len(), 1);
                assert_eq!(groups[0].label, "invoice");
                assert_eq!(
                    groups[0].members,
                    vec!["~/scans/invoice-1.pdf", "~/scans/invoice-2.pdf"]
                );
                assert_eq!(
                    groups[0].preview,
                    "2 results · invoice-1.pdf, invoice-2.pdf"
                );
            }
            other => panic!("expected grouped, got {other:?}"),
        }

        let degraded = parse_search_response(
            "q",
            json!({"hits": [], "grouping": {"status": "ungrouped", "reason": "no embedded documents in the result set"}}),
        )
        .unwrap();
        assert_eq!(
            degraded.grouping,
            Some(SearchGrouping::Ungrouped {
                reason: "no embedded documents in the result set".to_string()
            })
        );

        let unknown = parse_search_response(
            "q",
            json!({"hits": [], "grouping": {"status": "something-new"}}),
        )
        .unwrap();
        assert!(unknown.grouping.is_none());
    }

    #[test]
    fn search_response_rejects_missing_hits() {
        assert!(matches!(
            parse_search_response("q", json!({})),
            Err(BackendError::CapabilityFailed { capability, .. })
                if capability == "search.query"
        ));
    }

    #[test]
    fn chat_response_parses_reply_and_citations() {
        let payload = json!({
            "reply": "Twelve invoices totaling $14k.",
            "citations": ["~/scans/invoice-1.pdf", "~/scans/invoice-2.pdf"]
        });
        let response = parse_chat_response(payload).unwrap();
        assert_eq!(response.citations.len(), 2);
        assert!(response.reply.contains("Twelve invoices"));
    }

    #[test]
    fn vision_answer_parses_answer_citations_and_grounding_count() {
        let payload = json!({
            "answer": "The total due is 900.",
            "citations": ["~/scans/invoice-2024-002.pdf"],
            "image_text_chars": 31
        });
        let answer = parse_vision_answer(payload).unwrap();
        assert_eq!(answer.answer, "The total due is 900.");
        assert_eq!(answer.citations, vec!["~/scans/invoice-2024-002.pdf"]);
        assert_eq!(answer.image_text_chars, 31);

        // Missing answer field fails typed, never a silent empty pane.
        let err = parse_vision_answer(json!({ "citations": [] })).unwrap_err();
        assert!(
            err.to_string().contains("missing 'answer'"),
            "typed parse failure, got {err}"
        );

        // Older/shorter payloads default the optional fields honestly.
        let answer = parse_vision_answer(json!({ "answer": "ok" })).unwrap();
        assert!(answer.citations.is_empty());
        assert_eq!(answer.image_text_chars, 0);
    }
}

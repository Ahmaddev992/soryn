//! Backend abstraction: the bridge between the shell and SORYN's core.
//!
//! The shell talks only to the [`ShellBackend`] trait — never to soryn-ai
//! or soryn-automation internals. Stage 0 wires the trait in-process
//! through soryn-core's registry, planner, and executor
//! ([`core_bridge::CoreBackend`]); the tonic control plane replaces the
//! implementation later without touching the shell.

use std::future::Future;
use std::pin::Pin;

use serde_json::Value;

pub mod bridges;
pub mod core_bridge;
pub mod scene_bridge;

/// One search result from the local index.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    /// File path (or location id) the hit points at.
    pub path: String,
    /// Retrieval score, higher is better.
    pub score: f64,
    /// Short excerpt shown under the path.
    pub snippet: String,
}

/// The result of a hybrid search call.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResponse {
    pub query: String,
    pub hits: Vec<SearchHit>,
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
    #[error("permission denied: missing scope '{missing_scope}'")]
    PermissionDenied { missing_scope: String },
    #[error("tier denied: this capability requires the '{required_tier}' tier")]
    TierDenied { required_tier: String },
    #[error("capability '{capability}' failed: {message}")]
    CapabilityFailed { capability: String, message: String },
    #[error("capability '{name}' is not registered")]
    CapabilityMissing { name: String },
    #[error("backend unavailable: {reason}")]
    Unavailable { reason: String },
}

/// Boxed async output; keeps the trait object-safe so the shell holds
/// `Arc<dyn ShellBackend>` and the transport can be swapped freely.
pub type BackendFuture<T> = Pin<Box<dyn Future<Output = Result<T, BackendError>> + Send>>;

/// What the shell needs from SORYN: search, chat, and the intent loop.
/// Every call is async so the in-process bridge and a later gRPC client
/// both fit without shell changes.
pub trait ShellBackend: Send + Sync {
    /// Hybrid BM25/vector search over the local index.
    fn search(&self, query: String) -> BackendFuture<SearchResponse>;

    /// Local chat with cited answers.
    fn chat(&self, message: String) -> BackendFuture<ChatResponse>;

    /// Full intent → plan → execute loop; the plan/execute/result strip
    /// renders the returned trace.
    fn submit_intent(
        &self,
        text: String,
        principal: soryn_core::Principal,
    ) -> BackendFuture<soryn_core::ExecutionReport>;

    /// The capability catalog, for the command palette and status line.
    fn catalog(&self) -> BackendFuture<Vec<soryn_core::CapabilityMetadata>>;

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
        parsed.push(SearchHit {
            path: path.to_string(),
            score,
            snippet,
        });
    }

    Ok(SearchResponse {
        query: query.to_string(),
        hits: parsed,
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn search_response_parses_hits() {
        let payload = json!({
            "hits": [
                {"path": "~/scans/invoice-12.pdf", "score": 0.91, "snippet": "total: $1,200"},
                {"path": "~/notes/quarter.md", "score": 0.42}
            ]
        });
        let response = parse_search_response("invoice", payload).unwrap();
        assert_eq!(response.query, "invoice");
        assert_eq!(response.hits.len(), 2);
        assert_eq!(response.hits[0].path, "~/scans/invoice-12.pdf");
        assert_eq!(response.hits[0].score, 0.91);
        assert_eq!(response.hits[1].snippet, "");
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
}

//! Registry integration: a plugin's run entry point as plannable work.
//!
//! Follows the `register_kernel_capabilities` precedent from
//! soryn-native: the owning crate builds the `RegisteredCapability`
//! next to the host it wraps, requires its own scope, and lets
//! `registry.invoke` gate every execution. The name `plugin.<name>.run`
//! is a natural token for the fallback planner (delimiters exclude `.`
//! and `_`), so an intent can name a plugin step directly.

use std::sync::Arc;

use serde_json::Value;
use soryn_core::{CapabilityMetadata, CapabilityRegistry, CoreError, RegisteredCapability, Scope};

/// The registry capability name for a plugin's run entry point.
pub fn plugin_run_capability(plugin: &str) -> String {
    format!("plugin.{plugin}.run")
}

/// Register a plugin's `run` capability into the registry.
///
/// `run_fn` is the host-side entry point the orchestrator supplies —
/// typically "run the plugin's top level under its quotas" — so the
/// registry invokes the plugin exactly like a kernel: scope check
/// first, typed denial before anything runs, handler failure as typed
/// `CapabilityFailed`.
pub async fn register_plugin_capability(
    registry: &Arc<CapabilityRegistry>,
    plugin: &str,
    run_fn: impl Fn(Value) -> Result<Value, String> + Send + Sync + 'static,
) -> Result<(), CoreError> {
    let name = plugin_run_capability(plugin);
    let metadata = CapabilityMetadata::new(
        name.clone(),
        "0.1.0",
        format!("Run the '{plugin}' plugin under its manifest quotas"),
    )
    .requiring(Scope::new(name.clone()));

    let run_fn = std::sync::Arc::new(run_fn);
    registry
        .register(RegisteredCapability::new(metadata, move |input: Value| {
            // The registry wraps the string error typed; the async block
            // just carries the sync result across the await point.
            let run_fn = std::sync::Arc::clone(&run_fn);
            async move { run_fn(input) }
        }))
        .await
}

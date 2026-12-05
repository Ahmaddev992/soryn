//! Capability model: typed metadata plus the handler contract every
//! SORYN component implements to become plannable work.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::permission::Scope;
use crate::settings::Tier;
use crate::streaming::{StreamEvent, StreamHandlerFn};

/// Boxed async handler output; lets handlers be ordinary async fns
/// while staying object-safe behind the registry.
pub type HandlerFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;

/// What a capability does when invoked. Receives the step input, returns
/// the step output — or a human-readable failure message.
pub type HandlerFn = Arc<dyn Fn(Value) -> HandlerFuture + Send + Sync>;

/// Identity card for a capability, as the planner and the shell see it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CapabilityMetadata {
    /// Registry-unique name, e.g. `search.index_folder`.
    pub name: String,
    /// Capability's own semantic version.
    pub version: String,
    /// One-line description shown in the plan strip.
    pub description: String,
    /// JSON-Schema-ish description of the accepted input.
    pub input_schema: Value,
    /// JSON-Schema-ish description of the produced output.
    pub output_schema: Value,
    /// Scopes the invoking principal must hold, checked at invoke time.
    pub required_scopes: Vec<Scope>,
    /// Tier the invoking install's entitlement must satisfy (D6.2):
    /// `None` runs on every tier; `Some(Tier::Pro)` locks the capability
    /// to Pro. Runtime entitlements, never compile-time features — the
    /// check happens in `registry.invoke` beside the scope check.
    pub required_tier: Option<Tier>,

    /// Whether this capability can stream. Private on purpose: the only
    /// path that sets it is
    /// [`RegisteredCapability::new_streaming`](RegisteredCapability::new_streaming),
    /// whose signature requires the streaming handler — a catalog card
    /// cannot claim stream support without the producer to back it
    /// (0.4 D1.3, compile-time enforced). Not serialized: the flag is
    /// a routing fact for the registry, not wire data.
    #[serde(skip)]
    streaming: bool,
}

impl CapabilityMetadata {
    /// Convenience constructor: empty schemas, no scopes.
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            description: description.into(),
            input_schema: Value::Null,
            output_schema: Value::Null,
            required_scopes: Vec::new(),
            required_tier: None,
            streaming: false,
        }
    }

    /// Builder-style scope additions, so registration reads declaratively.
    pub fn requiring(mut self, scope: Scope) -> Self {
        self.required_scopes.push(scope);
        self
    }

    /// Builder-style tier lock (D6.2): the capability runs only when the
    /// install's entitlement satisfies `tier`.
    pub fn requiring_tier(mut self, tier: Tier) -> Self {
        self.required_tier = Some(tier);
        self
    }

    /// Builder-style input-schema attachment (D4.5): the typed parameter
    /// contract plan validation checks and the palette renders as
    /// parameter prompts. A card without a schema stays schemaless —
    /// validation is permissive about inputs it has no contract for.
    pub fn with_input_schema(mut self, schema: Value) -> Self {
        self.input_schema = schema;
        self
    }

    /// Whether the capability was built with a streaming handler. The
    /// planner and the palette read this off the catalog card.
    pub fn supports_streaming(&self) -> bool {
        self.streaming
    }

    /// Crate-internal: the stream declaration lives with the handler
    /// pairing in `new_streaming`; nothing else may set the flag.
    pub(crate) fn set_streaming(&mut self) {
        self.streaming = true;
    }
}

/// A registered capability: its public card plus its handler closure.
#[derive(Clone)]
pub struct RegisteredCapability {
    pub metadata: CapabilityMetadata,
    handler: HandlerFn,
    /// The streaming producer when the capability declares stream
    /// support (`metadata.supports_streaming()`); `None` routes the
    /// streaming transport to the one-shot fallback (one final chunk).
    stream_handler: Option<StreamHandlerFn>,
}

impl RegisteredCapability {
    /// Build from a metadata card and an async function/closure.
    pub fn new<F, Fut>(metadata: CapabilityMetadata, handler: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, String>> + Send + 'static,
    {
        // Wrap the generic async fn into the type-erased handler slot.
        Self {
            metadata,
            handler: Arc::new(move |input| Box::pin(handler(input))),
            stream_handler: None,
        }
    }

    /// Build a capability that can stream (0.4 D1.3). The streaming
    /// handler receives the bounded sender and emits `Chunk` events as
    /// it produces; its return value becomes the terminal event. The
    /// one-shot handler stays required — `invoke` remains total for
    /// every registered capability (the aggregation fallback). This is
    /// the only constructor that sets the catalog's stream flag: the
    /// compiler enforces the claim-with-producer pairing.
    pub fn new_streaming<F, Fut, S, SFut>(
        mut metadata: CapabilityMetadata,
        handler: F,
        stream_handler: S,
    ) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, String>> + Send + 'static,
        S: Fn(Value, mpsc::Sender<StreamEvent>) -> SFut + Send + Sync + 'static,
        SFut: Future<Output = Result<Value, String>> + Send + 'static,
    {
        let stream: StreamHandlerFn =
            Arc::new(move |input, sender| Box::pin(stream_handler(input, sender)) as HandlerFuture);
        metadata.set_streaming();
        Self {
            metadata,
            handler: Arc::new(move |input| Box::pin(handler(input))),
            stream_handler: Some(stream),
        }
    }

    pub fn metadata(&self) -> &CapabilityMetadata {
        &self.metadata
    }

    /// Invoke the handler. Never panics across the boundary — the caller
    /// decides what a failure means (fail the step, deny, retry).
    pub async fn invoke(&self, input: Value) -> Result<Value, String> {
        (self.handler)(input).await
    }

    /// The streaming producer, for the registry's streaming transport.
    /// `None` on a capability built without one — the transport then
    /// wraps the one-shot result as a single final chunk.
    pub(crate) fn stream_handler(&self) -> Option<StreamHandlerFn> {
        self.stream_handler.clone()
    }
}

impl std::fmt::Debug for RegisteredCapability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredCapability")
            .field("metadata", &self.metadata)
            .finish_non_exhaustive()
    }
}

/// Deserialization helper for handlers: parse input or fail with a message.
pub fn parse_input<T: DeserializeOwned>(input: &Value) -> Result<T, String> {
    serde_json::from_value(input.clone()).map_err(|e| format!("invalid capability input: {e}"))
}

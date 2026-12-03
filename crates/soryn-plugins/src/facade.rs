//! The `app.v1` facade: the only surface a plugin script sees.
//!
//! Versioned-facade rule (spec: art_oGldoTy8, D2): scripts address host
//! functionality exclusively through `app.v1.*` modules built from
//! immutable value objects and opaque IDs — no internal Rust type ever
//! crosses the boundary. Breaking the facade means shipping `app.v2`;
//! `app.v1` objects never change shape.
//!
//! The facade is *not* a security boundary (Rhai's own docs are explicit
//! that the interpreter sandbox is not one): it is the API contract that
//! keeps plugin scripts source-compatible across host releases and keeps
//! internal types out of script-reachable positions. The security model
//! is the manifest + bridge + quotas, and for untrusted code the helper
//! process (D3).

use rhai::{CustomType, Dynamic, EvalAltResult, ImmutableString};

/// Opaque handle to a host resource (an opened file, a subscription, a
/// timer). Scripts can hold and pass them but never inspect or forge
/// them: the id is a random-looking token the host issued, and every
/// use is validated host-side.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OpaqueId {
    /// Namespaced kind, e.g. `file` — part of the id's identity so a
    /// handle from one facade area cannot be presented to another.
    pub kind: &'static str,
    /// Host-issued token (hex).
    pub token: String,
}

impl OpaqueId {
    pub fn new(kind: &'static str, token: impl Into<String>) -> Self {
        Self {
            kind,
            token: token.into(),
        }
    }
}

/// Build the `to_string`-style display a script sees for an id: opaque,
/// stable, and kind-prefixed so mistakes are readable in the plan strip.
impl std::fmt::Display for OpaqueId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", self.kind, self.token)
    }
}

/// Immutable file-info value object: `app.v1.fs.info` returns it; the
/// script can read fields but no mutation API exists on the type.
#[derive(Debug, Clone, CustomType, PartialEq)]
pub struct FileInfo {
    /// Granted, displayable path — never the raw filesystem spelling.
    pub path: ImmutableString,
    /// Size in bytes.
    pub size: i64,
    /// True when the host can read the file's contents.
    pub readable: bool,
}

/// Immutable result of `app.v1.fs.read`: the granted path and the bytes
/// (as a Rhai string; binary content is host-decoded, not raw).
#[derive(Debug, Clone, CustomType, PartialEq)]
pub struct FileContent {
    /// The granted path the content was read from.
    pub path: ImmutableString,
    /// File content. The bridge decides encoding; scripts never see a
    /// raw byte buffer type.
    pub text: ImmutableString,
}

/// Immutable result of `app.v1.events.subscribe` / `app.v1.timers.schedule`:
/// an opaque handle plus the human-readable subject.
#[derive(Debug, Clone, CustomType, PartialEq)]
pub struct Subscription {
    /// Opaque handle; pass it to `unsubscribe`/`cancel`.
    pub id: ImmutableString,
    /// The event name or timer description.
    pub subject: ImmutableString,
}

/// The facade version, surfaced to scripts so they can assert
/// compatibility (`app.v1.version()`).
pub const FACADE_VERSION: &str = "1.0";

/// The `app` facade root. A unit marker: it carries no data, only the
/// version accessor and the `v1` namespace getter.
#[derive(Debug, Clone, Copy, CustomType, PartialEq)]
pub struct AppV1;

/// `app.v1` — the versioned namespace marker. A v2 facade adds a `v2`
/// getter; `v1` objects never change shape.
#[derive(Debug, Clone, Copy, CustomType, PartialEq)]
pub struct V1Api;

/// `app.v1.fs` — file access marker; methods check the fs grant.
#[derive(Debug, Clone, Copy, CustomType, PartialEq)]
pub struct FsApi;

/// `app.v1.events` — event subscription marker.
#[derive(Debug, Clone, Copy, CustomType, PartialEq)]
pub struct EventsApi;

/// `app.v1.timers` — timer scheduling marker.
#[derive(Debug, Clone, Copy, CustomType, PartialEq)]
pub struct TimersApi;

/// `app.v1.system` — host identity marker (version reporting).
#[derive(Debug, Clone, Copy, CustomType, PartialEq)]
pub struct SystemApi;

impl AppV1 {
    /// The Rhai global name this facade registers under.
    pub const GLOBAL: &str = "app";

    /// The namespaced module paths the facade exposes, for tests and
    /// documentation: scripts address `app.v1.fs.read`, etc.
    pub const MODULES: &[&str] = &[
        "app.v1.fs",
        "app.v1.events",
        "app.v1.timers",
        "app.v1.system",
    ];

    /// The facade identity every script can assert on.
    pub fn version() -> ImmutableString {
        FACADE_VERSION.into()
    }
}

/// Convert a JSON value into a [`Dynamic`] for returning across the
/// facade. Serde does the mapping; a JSON `null` becomes Rhai `()`.
pub fn dynamic_from_json(json: serde_json::Value) -> Result<Dynamic, Box<EvalAltResult>> {
    rhai::serde::to_dynamic(json)
}

/// Convert a [`Dynamic`] argument into JSON for the bridge. Facade
/// methods accept plain script values; the bridge speaks JSON.
pub fn json_from_dynamic(value: &Dynamic) -> Result<serde_json::Value, Box<EvalAltResult>> {
    rhai::serde::from_dynamic(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn opaque_ids_are_opaque_but_readable() {
        let id = OpaqueId::new("file", "a1b2c3");
        assert_eq!(id.to_string(), "file#a1b2c3");
        // Kind is part of identity: a file id is not a timer id.
        assert_ne!(id, OpaqueId::new("timer", "a1b2c3"));
    }

    #[test]
    fn value_objects_are_immutable_by_api_shape() {
        // No `&mut` methods exist on facade value objects; this test
        // pins the contract by exercising the read path only. If a
        // mutable accessor is ever added, this test gains a mutation
        // assertion with it.
        let info = FileInfo {
            path: "/tmp/demo/invoice.pdf".into(),
            size: 1024,
            readable: true,
        };
        assert_eq!(info.path.as_str(), "/tmp/demo/invoice.pdf");
        assert_eq!(info.size, 1024);
        assert!(info.readable);
    }

    #[test]
    fn json_round_trips_through_dynamic() {
        let value = json!({"path": "/tmp/demo/a.txt", "count": 3, "nested": {"ok": true}});
        let dynamic = dynamic_from_json(value.clone()).expect("json to dynamic");
        let back = json_from_dynamic(&dynamic).expect("dynamic to json");
        assert_eq!(back, value);
    }

    #[test]
    fn json_null_becomes_unit() {
        let dynamic = dynamic_from_json(serde_json::Value::Null).expect("null to dynamic");
        assert!(dynamic.is_unit());
    }

    #[test]
    fn facade_version_is_reported() {
        assert_eq!(AppV1::version().as_str(), FACADE_VERSION);
        assert!(AppV1::MODULES.iter().all(|m| m.starts_with("app.v1.")));
    }
}

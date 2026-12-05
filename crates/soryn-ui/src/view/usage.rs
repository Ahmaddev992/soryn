//! Session usage log (D6.2): the shell's own capability activity,
//! kept in memory for the palette's quick actions.
//!
//! Every completed capability invocation the shell drives appends one
//! event (kind = capability name, timestamp = wall clock). The log is
//! session-local — no settings store, no disk, no network — and dies
//! with the process. The `lab.usage_timings` pipeline stays a pure
//! function of the request: the clock rides the request as `now_ms`.

use serde_json::{json, Value};

/// One recorded usage event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageEventPoint {
    /// Capability name, e.g. `search.query`.
    pub kind: String,
    /// Wall-clock instant the invocation completed, unix ms.
    pub timestamp_ms: u64,
}

/// The session's usage events, bounded so a long session cannot grow
/// the shell without limit. Oldest events drop first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageLog {
    events: Vec<UsageEventPoint>,
    capacity: usize,
}

/// Capacity bound: enough for a full working session of quick-action
/// statistics, small enough that the shell never notices it.
const USAGE_LOG_CAPACITY: usize = 1_000;

impl UsageLog {
    pub fn new() -> Self {
        Self {
            events: Vec::new(),
            capacity: USAGE_LOG_CAPACITY,
        }
    }

    /// Record one completed invocation.
    pub fn record(&mut self, kind: &str, timestamp_ms: u64) {
        if self.events.len() == self.capacity {
            self.events.remove(0);
        }
        self.events.push(UsageEventPoint {
            kind: kind.to_string(),
            timestamp_ms,
        });
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// D6.4: the privacy dashboard's analytics row — drop every
    /// recorded event. Session-local state, so the clear is
    /// synchronous and total; nothing persists to resurrect it.
    pub fn clear(&mut self) {
        self.events.clear();
    }

    /// The `lab.usage_timings` request body over the recorded events:
    /// the event list as the pipeline expects it, the clock injected —
    /// the caller passes `now_ms` at request time. Pure.
    pub fn request_input(&self, now_ms: u64, limit: u64) -> Value {
        json!({
            "events": self
                .events
                .iter()
                .map(|event| json!({
                    "kind": event.kind,
                    "timestamp_ms": event.timestamp_ms,
                }))
                .collect::<Vec<_>>(),
            "now_ms": now_ms,
            "limit": limit,
        })
    }
}

impl Default for UsageLog {
    fn default() -> Self {
        Self::new()
    }
}

/// Wall-clock milliseconds — the UI layer's one clock read, same
/// precedent as the license-import timestamp: a user action's record,
/// never a capability's input.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_and_request_round_trip() {
        let mut log = UsageLog::new();
        log.record("search.query", 100);
        log.record("chat.respond", 250);
        let input = log.request_input(500, 0);
        assert_eq!(input["now_ms"], 500);
        let events = input["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["kind"], "search.query");
        assert_eq!(events[1]["timestamp_ms"], 250);
    }

    #[test]
    fn capacity_bound_drops_the_oldest() {
        let mut log = UsageLog::new();
        log.capacity = 3;
        for t in 1..=5u64 {
            log.record("kind", t);
        }
        assert_eq!(log.len(), 3);
        let input = log.request_input(5, 0);
        let kinds: Vec<&str> = input["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect();
        // Deterministic even though kinds repeat: timestamps order them.
        assert_eq!(kinds, vec!["kind", "kind", "kind"]);
        let stamps: Vec<u64> = input["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["timestamp_ms"].as_u64().unwrap())
            .collect();
        assert_eq!(stamps, vec![3, 4, 5]);
    }

    #[test]
    fn empty_log_requests_an_empty_event_list() {
        let log = UsageLog::new();
        assert!(log.is_empty());
        let input = log.request_input(10, 0);
        assert!(input["events"].as_array().unwrap().is_empty());
    }
}

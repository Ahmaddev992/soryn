//! The egress guard (D6.5): the network tripwire behind the first-class
//! audit suite.
//!
//! The privacy invariant is structural before it is tested: the default
//! workspace build links no HTTP client (reqwest is `soryn-ai`'s
//! opt-in `download` feature), and every remote exchange the product
//! does have — the lab sidecar and the broker — is a *local* channel
//! (Unix domain socket, loopback TCP for the Julia sidecar, named pipe,
//! the broker's UDS/pipe transports). The audit keeps it that way:
//!
//! 1. **Dial funnel.** Every channel the product dials is built through
//!    one guarded connector (`soryn-lab`'s `connect_channel`, the same
//!    funnel the lab sidecar and the broker client use). When the guard
//!    is armed, each dial is classified: proven-local targets
//!    (loopback IPs, `localhost`) pass; anything else is recorded as a
//!    violation and refused — fail-closed, a dial the classifier cannot
//!    prove local is egress, never benign.
//! 2. **Structural no-HTTP check.** The audit suite asserts the
//!    shipping surface never links a fetcher: the `download` feature is
//!    off in the audited build (CI compiles the audit both ways — the
//!    gated feature build stays a separate, non-default leg).
//! 3. **The violation fixture.** A deliberate egress attempt through
//!    the armed funnel must trip it — proving the audit can fail, not
//!    only pass.
//!
//! Paths that have no network code at all (chat, planner, search,
//! vision, OCR, transcribe, automation — all in-process model or pure
//! compute) are audited by driving them under the armed guard: any
//! surprise dial from any of them trips the suite. See
//! `crates/soryn-ui/tests/egress_audit.rs` for that parametrized leg.

use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

/// The longest host label a dial's destination can carry before the
/// guard reports it. Bound kept so a hostile endpoint string can never
/// balloon an audit failure message.
const MAX_ENDPOINT_LEN: usize = 128;

/// What one tripwire fire records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressEvent {
    /// The host the dial targeted, as a display string (IP or
    /// hostname — never a secret; the address of an attempted call is
    /// the fact the audit reports).
    pub host: String,
    /// The port the dial targeted.
    pub port: u16,
}

impl std::fmt::Display for EgressEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

/// The audit's verdict for one guarded run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressVerdict {
    /// Every dial the audited paths made stayed local (or no dial was
    /// made at all).
    Clean,
    /// At least one non-local dial was attempted. Carries the first
    /// event — the earliest egress attempt — not all of them: the
    /// first is the path that broke the invariant; the rest are its
    /// echoes.
    Violation(EgressEvent),
}

/// Classify a `(host, port)` dial target: `true` only when the target
/// is *proven* local — a loopback IP literal or the `localhost` name.
/// Fail-closed by construction: a dial the classifier cannot prove
/// local is egress, never benign. Exposed `pub` for the audit suite's
/// classifier-acceptance leg.
pub fn classify(host: &str, port: u16) -> bool {
    // `port` participates in the signature so a future per-port
    // allowlist has its seam; nothing currently qualifies a
    // non-local port as local.
    let _ = port;
    let trimmed = host.trim_matches(['[', ']']);
    match trimmed.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => trimmed.eq_ignore_ascii_case("localhost"),
    }
}

struct GuardState {
    armed: AtomicBool,
    /// Suspend depth (test-only): 0 = enforcing, >0 = dials allowed.
    suspended: AtomicUsize,
    /// First non-local dial since arm, if any.
    first_violation: Mutex<Option<EgressEvent>>,
    /// Dial attempts observed while enforcing (local and violating
    /// both — the suite asserts the guard actually saw the paths it
    /// audits, so a refactor that silently stopped routing through the
    /// funnel surfaces as a failed audit, not a vacuous pass).
    dial_count: AtomicUsize,
    /// Hosts observed on local dials (dedup, bounded). Diagnostic.
    local_hosts: Mutex<HashSet<String>>,
}

static GUARD: OnceLock<GuardState> = OnceLock::new();

fn guard() -> &'static GuardState {
    GUARD.get_or_init(|| GuardState {
        armed: AtomicBool::new(false),
        suspended: AtomicUsize::new(0),
        first_violation: Mutex::new(None),
        dial_count: AtomicUsize::new(0),
        local_hosts: Mutex::new(HashSet::new()),
    })
}

/// The process-wide egress tripwire. Arm before driving audited paths,
/// read [`EgressGuard::verdict`] after.
pub struct EgressGuard;

/// The result of a guarded dial attempt — what every guarded funnel
/// must honor. The guard cannot un-dial; enforcement sits *before* the
/// socket is touched, so a [`DialDecision::Refused`] dial never
/// reaches the operating system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialDecision {
    /// Guard not armed or suspended: proceed unobserved.
    Unaudited,
    /// A proven-local dial, observed and allowed.
    LocalAllowed,
    /// Egress while enforcing: the dial must not be made; the event is
    /// recorded on the armed guard.
    Refused,
}

/// The one entry point a dial funnel calls. Public so the transport
/// crates (`soryn-lab`, `soryn-ipc`) guard their channels without a
/// dependency inversion: they already depend on `soryn-core`.
pub fn guarded_dial(host: &str, port: u16) -> DialDecision {
    match EgressGuard::intercept(host, port) {
        Intercept::Allow => DialDecision::Unaudited,
        Intercept::AllowLocal => DialDecision::LocalAllowed,
        Intercept::Block => DialDecision::Refused,
    }
}

impl EgressGuard {
    /// Arm the tripwire. Enforcing begins immediately and lasts until
    /// [`EgressGuard::verdict`] disarms.
    ///
    /// Not re-entrant: a second `arm` in one process means two audits
    /// are racing for one tripwire — a logic error in the audit — and
    /// is refused.
    pub fn arm() -> Result<Self, &'static str> {
        let state = guard();
        if state.armed.swap(true, Ordering::SeqCst) {
            return Err("egress audit already armed in this process");
        }
        state
            .first_violation
            .lock()
            .map(|mut v| {
                *v = None;
            })
            .map_err(|_| "violation slot poisoned")?;
        state.dial_count.store(0, Ordering::SeqCst);
        Ok(Self)
    }

    /// Whether the guard currently enforces (armed, not suspended).
    pub fn enforcing() -> bool {
        let state = guard();
        state.armed.load(Ordering::SeqCst) && state.suspended.load(Ordering::SeqCst) == 0
    }

    /// The hook the guarded dial funnel consults. Cheap in the common
    /// path (one relaxed-ordered load): [`Intercept::Allow`] means the
    /// dial proceeds unobserved — the guard is either not armed
    /// (production, non-audit CI jobs) or suspended (a deliberate
    /// violation fixture). [`Intercept::AllowLocal`] records a
    /// proven-local dial and lets it proceed; [`Intercept::Block`]
    /// records a violation and refuses the dial.
    pub(crate) fn intercept(host: &str, port: u16) -> Intercept {
        let state = guard();
        if !Self::enforcing() {
            return Intercept::Allow;
        }
        state.dial_count.fetch_add(1, Ordering::SeqCst);
        let trimmed = host.trim_matches(['[', ']']);
        if classify(host, port) {
            if let Ok(mut hosts) = state.local_hosts.lock() {
                if hosts.len() < 64 {
                    hosts.insert(format!("{trimmed}:{port}"));
                }
            }
            return Intercept::AllowLocal;
        }
        if let Ok(mut v) = state.first_violation.lock() {
            if v.is_none() {
                *v = Some(EgressEvent {
                    host: trimmed.chars().take(MAX_ENDPOINT_LEN).collect(),
                    port,
                });
            }
        }
        Intercept::Block
    }

    /// Read the audit's verdict and disarm. `Clean` only when no
    /// non-local dial was attempted; `Violation` names the first
    /// offending endpoint.
    pub fn verdict(self) -> EgressVerdict {
        guard().armed.store(false, Ordering::SeqCst);
        match guard()
            .first_violation
            .lock()
            .ok()
            .and_then(|mut v| v.take())
        {
            Some(event) => EgressVerdict::Violation(event),
            None => EgressVerdict::Clean,
        }
    }

    /// How many dial attempts the guard observed while enforcing. The
    /// audit asserts a floor per dialing path so a refactor that
    /// stopped routing through the guarded funnel surfaces as a failed
    /// audit, not as a vacuous pass.
    pub fn dials_observed() -> usize {
        guard().dial_count.load(Ordering::SeqCst)
    }

    /// Suspend enforcement for the duration of `f` — the deliberate-
    /// violation fixture's seam. The suspension is scoped: it ends
    /// when the closure returns, nesting stacks, and there is no way
    /// to leave it dangling.
    pub fn suspend<R>(&self, f: impl FnOnce() -> R) -> R {
        let token = SuspendToken::take();
        let out = f();
        drop(token);
        out
    }
}

/// What [`EgressGuard::intercept`] told the dial site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Intercept {
    /// Guard not armed or suspended: the dial proceeds unobserved.
    Allow,
    /// A proven-local dial, observed and allowed.
    AllowLocal,
    /// Egress: the dial is refused, the event recorded.
    Block,
}

/// Scoped enforcement-suspension token (see [`EgressGuard::suspend`]).
struct SuspendToken;

impl SuspendToken {
    fn take() -> Self {
        guard().suspended.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for SuspendToken {
    fn drop(&mut self) {
        guard().suspended.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guard is one process-wide tripwire and libtest runs tests in
    /// parallel threads of one process, so every armed section holds
    /// this lock: armed sections serialize, classifier-only tests (no
    /// arm) stay parallel.
    static AUDIT_LOCK: Mutex<()> = Mutex::new(());

    fn audit_lock() -> std::sync::MutexGuard<'static, ()> {
        AUDIT_LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }

    #[test]
    fn loopback_literals_classify_local() {
        assert!(classify("127.0.0.1", 8080));
        assert!(classify("127.9.9.9", 443));
        assert!(classify("::1", 9000));
    }

    #[test]
    fn bracketed_ipv6_literals_classify_local() {
        assert!(classify("[::1]", 9000));
    }

    #[test]
    fn localhost_classifies_local_case_insensitive() {
        assert!(classify("localhost", 8080));
        assert!(classify("LOCALHOST", 1));
    }

    #[test]
    fn public_addresses_classify_egress() {
        assert!(!classify("93.184.216.34", 443));
        assert!(!classify("example.com", 443));
        assert!(!classify("::ffff:93.184.216.34", 443));
        assert!(!classify("0.0.0.0", 1));
    }

    #[test]
    fn unproven_names_classify_egress() {
        // Fail-closed: anything not provably loopback is egress.
        assert!(!classify("soryn.lab.internal", 1));
        assert!(!classify("", 1));
    }

    #[test]
    fn unguarded_process_allows_dials_unobserved() {
        // A process that never armed the audit (production, every
        // non-audit CI job): the funnel hands back Unaudited and no
        // counter moves. Enforcement must never leak into a run that
        // did not ask for it. The counter is process-wide and only
        // `arm()` clears it, so under the audit lock we reset it
        // through an arm/verdict pair — then disarm and dial.
        let _lock = audit_lock();
        EgressGuard::arm().expect("guard arms").verdict();
        assert_eq!(guarded_dial("93.184.216.34", 443), DialDecision::Unaudited);
        assert_eq!(guarded_dial("localhost", 9000), DialDecision::Unaudited);
        assert_eq!(EgressGuard::dials_observed(), 0);
    }

    #[test]
    fn armed_guard_blocks_public_dial_and_records_it() {
        // The deliberate-violation contract, at the unit level: an
        // armed guard refuses a public dial and records the endpoint.
        let _lock = audit_lock();
        let guard = EgressGuard::arm().expect("guard arms");
        assert_eq!(guarded_dial("93.184.216.34", 443), DialDecision::Refused);
        assert_eq!(guarded_dial("example.com", 8080), DialDecision::Refused);
        assert_eq!(EgressGuard::dials_observed(), 2);
        match guard.verdict() {
            EgressVerdict::Violation(event) => {
                assert_eq!(event.host, "93.184.216.34");
                assert_eq!(event.port, 443);
            }
            other => panic!("expected a violation, got {other:?}"),
        }
    }

    #[test]
    fn armed_guard_allows_and_counts_local_dials() {
        // Loopback and localhost pass under enforcement — the lab
        // sidecar's and the broker's documented local transports.
        let _lock = audit_lock();
        let guard = EgressGuard::arm().expect("guard arms");
        assert_eq!(guarded_dial("127.0.0.1", 9001), DialDecision::LocalAllowed);
        assert_eq!(guarded_dial("localhost", 9001), DialDecision::LocalAllowed);
        assert_eq!(guarded_dial("::1", 9001), DialDecision::LocalAllowed);
        assert_eq!(EgressGuard::dials_observed(), 3);
        assert_eq!(guard.verdict(), EgressVerdict::Clean);
    }

    #[test]
    fn suspension_allows_dials_and_ends_at_the_closure() {
        // The deliberate-violation fixture's seam: a suspended guard
        // lets the dial through (the fixture's egress attempt must be
        // able to run), and enforcement is back the instant the
        // closure ends — after which the next public dial trips.
        let _lock = audit_lock();
        let guard = EgressGuard::arm().expect("guard arms");
        let dialed = guard.suspend(|| guarded_dial("93.184.216.34", 443));
        assert_eq!(dialed, DialDecision::Unaudited, "suspended = unobserved");
        assert_eq!(
            EgressGuard::dials_observed(),
            0,
            "no dial is counted under suspension"
        );
        assert_eq!(guarded_dial("93.184.216.34", 443), DialDecision::Refused);
        assert_eq!(
            guard.verdict(),
            EgressVerdict::Violation(EgressEvent {
                host: "93.184.216.34".to_string(),
                port: 443,
            })
        );
    }

    #[test]
    fn double_arm_is_refused_and_disarm_via_verdict_restores_it() {
        let _lock = audit_lock();
        let guard = EgressGuard::arm().expect("first arm");
        assert!(
            EgressGuard::arm().is_err(),
            "a second arm in one process is refused"
        );
        assert_eq!(guard.verdict(), EgressVerdict::Clean);
        let rearm = EgressGuard::arm().expect("verdict disarmed the guard");
        assert_eq!(rearm.verdict(), EgressVerdict::Clean);
    }

    #[test]
    fn violation_message_is_bounded() {
        // A hostile endpoint string cannot balloon the audit report.
        let _lock = audit_lock();
        let guard = EgressGuard::arm().expect("guard arms");
        assert_eq!(guarded_dial(&"a".repeat(10_000), 1), DialDecision::Refused);
        match guard.verdict() {
            EgressVerdict::Violation(event) => {
                assert!(event.host.len() <= 128, "{}", event.host.len());
            }
            other => panic!("expected a violation, got {other:?}"),
        }
    }
}

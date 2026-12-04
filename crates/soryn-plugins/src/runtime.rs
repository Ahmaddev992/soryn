//! The Rhai plugin runtime: `Engine::new_raw()` with an explicit host-API
//! set, per-run quotas, and structured suspension.
//!
//! Trust model (spec: art_oGldoTy8, D2): a plugin is *untrusted* code.
//! Rhai's interpreter limits are defense in depth — Rhai's own docs state
//! the interpreter sandbox is not a security boundary and suspension is
//! cooperative — so the real gates are the manifest-first grants checked
//! at every bridge call, the host-side counters, and (for unsigned
//! publishers, D3) the helper process. This runtime is the in-process
//! core those layers wrap — and since D7.2, reaching it at all requires
//! a publisher-verified package (`signature::classify_package`);
//!
//! Mirrors soryn-automation's shape: a bridge trait injected at
//! construction, invocation records for the plan strip, and a fresh
//! environment per (re)load. Denials stay typed end to end.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rhai::{
    packages::{
        BasicArrayPackage, BasicFnPackage, BasicIteratorPackage, BasicMapPackage, BasicMathPackage,
        BasicStringPackage, LanguageCorePackage, LogicPackage, MoreStringPackage, Package,
    },
    Dynamic, Engine, EvalAltResult, Scope,
};
use serde_json::Value as Json;

use crate::error::{PluginBridgeError, PluginError, Suspension, SuspensionReason};
use crate::facade::json_from_dynamic;
use crate::manifest::{PluginCapabilities, PluginManifest};

/// What a plugin script may call. The host (orchestrator) implements
/// this so the registry and permission gate stay the single source of
/// truth — the plugin host never answers "may I?" itself.
///
/// `granted` is the manifest-first surface: the scopes the user approved
/// for this plugin. `invoke` re-checks at *every* sensitive operation.
pub trait PluginBridge: Send + Sync + 'static {
    /// Approved scopes for the named plugin, e.g. `["plugin.fs"]`.
    fn granted(&self, plugin: &str) -> Vec<String>;

    /// Run a host capability. Called on every facade operation; the
    /// implementation denies anything the manifest did not declare and
    /// the user did not approve.
    fn invoke(
        &self,
        plugin: &str,
        capability: &str,
        action: &str,
        args: Json,
    ) -> Result<Json, PluginBridgeError>;
}

/// One recorded capability invocation, for the plan/execute/result strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvocationRecord {
    /// Capability namespace, e.g. `"fs"`.
    pub capability: String,
    /// Action name within the capability, e.g. `"read"`.
    pub action: String,
    /// `"ok"`, `"denied"`, `"suspended"`, or the [`PluginBridgeError::kind`].
    pub outcome: String,
}

/// Accumulates invocation outcomes for one plugin run.
#[derive(Debug, Default)]
pub struct InvocationLog {
    records: Mutex<Vec<InvocationRecord>>,
}

impl InvocationLog {
    fn push(&self, record: InvocationRecord) {
        // The log is append-only diagnostics; recover from a poisoned
        // lock rather than dropping the record on the floor.
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(record);
    }

    /// The recorded invocations, in order.
    pub fn records(&self) -> Vec<InvocationRecord> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Number of recorded invocations — the queue-limit quota counter.
    pub fn len(&self) -> usize {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Whether nothing has been recorded.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Per-run quota state shared between the engine limits and the facade
/// host functions. Counters are host-side: they count what the plugin
/// *did*, independent of what the engine limits caught.
pub(crate) struct RunState {
    pub plugin: String,
    pub deadline: Instant,
    pub host_calls: u32,
    pub max_host_calls: u32,
    pub queue_limit: u32,
    /// Live event subscriptions this run holds.
    pub subscriptions: u32,
    pub max_subscriptions: u32,
    /// Live timers this run holds.
    pub timers: u32,
    pub max_timers: u32,
    /// The manifest's declared capabilities — the runtime denies
    /// undeclared operations *before* the bridge is even asked.
    pub caps: PluginCapabilities,
    pub log: Arc<InvocationLog>,
}

impl RunState {
    /// Re-check the wall-clock budget at host-call entry. A script that
    /// parks inside a long host call still respects the budget — the
    /// automation house pattern (host functions re-check the deadline).
    pub fn check_deadline(&self) -> Result<(), Box<EvalAltResult>> {
        if Instant::now() >= self.deadline {
            Err(suspension_error(SuspensionReason::WallClock))
        } else {
            Ok(())
        }
    }

    /// Count one host call, suspending the plugin over either the
    /// queued-command limit or the host-call budget.
    pub fn begin_host_call(&mut self) -> Result<(), Box<EvalAltResult>> {
        self.check_deadline()?;
        if self.log.len() >= self.queue_limit as usize {
            return Err(suspension_error(SuspensionReason::CommandQueue));
        }
        self.host_calls += 1;
        if self.host_calls > self.max_host_calls {
            return Err(suspension_error(SuspensionReason::HostCallBudget));
        }
        Ok(())
    }

    pub fn record(&self, record: InvocationRecord) {
        self.log.push(record);
    }
}

/// Build the Rhai runtime error that carries a suspension tag.
pub(crate) fn suspension_error(reason: SuspensionReason) -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorRuntime(
        Dynamic::from(reason.tag()),
        rhai::Position::NONE,
    ))
}

/// Recover a structured suspension from a Rhai error, or `None` when the
/// error is not a suspension (plain script error, compile error, ...).
fn recover_suspension(err: &EvalAltResult) -> Option<SuspensionReason> {
    // A host-thrown error is wrapped in `ErrorInFunctionCall` on its way
    // out of the registered closure — peel the wrappers to the tag.
    let mut current = err;
    loop {
        current = match current {
            EvalAltResult::ErrorInFunctionCall(_, _, inner, _) => inner.as_ref(),
            _ => break,
        };
    }
    let reason = match current {
        // on_progress termination: the token carries the tag.
        EvalAltResult::ErrorTerminated(token, _) => SuspensionReason::from_tag(&token.to_string())?,
        // Thrown runtime errors (deadline re-check, host-call budget).
        EvalAltResult::ErrorRuntime(value, _) => SuspensionReason::from_tag(&value.to_string())?,
        // Engine limits surface as these variants; map them to the
        // structured quota classes so every runaway ends as a Suspension.
        EvalAltResult::ErrorTooManyOperations(_) => SuspensionReason::OperationBudget,
        EvalAltResult::ErrorStackOverflow(_) | EvalAltResult::ErrorTooManyVariables(_) => {
            SuspensionReason::CallLevels
        }
        EvalAltResult::ErrorDataTooLarge(..) => SuspensionReason::OperationBudget,
        _ => return None,
    };
    Some(reason)
}

/// Map a Rhai error to a [`PluginError`], preferring structured
/// suspension over raw error text.
fn map_rhai_error(plugin: &str, err: Box<EvalAltResult>) -> PluginError {
    if let Some(reason) = recover_suspension(&err) {
        return PluginError::Suspended(Suspension {
            plugin: plugin.to_string(),
            reason,
        });
    }
    match *err {
        EvalAltResult::ErrorParsing(..) => PluginError::Compile(err.to_string()),
        _ => PluginError::Script(err.to_string()),
    }
}

/// A Rhai engine prepared for one plugin: raw engine, explicit host API
/// (the `app` facade), and quota limits.
pub struct PluginRuntime {
    engine: Engine,
    ast: rhai::AST,
    state: Arc<Mutex<RunState>>,
    log: Arc<InvocationLog>,
    plugin: String,
}

impl PluginRuntime {
    /// Build a runtime for the manifest. The engine is `new_raw()` — no
    /// standard library — with the manifest's quota limits applied and
    /// only the `app` facade registered. Compile the script separately
    /// with [`PluginRuntime::compile`]; a broken plugin is a
    /// [`PluginError::Compile`] before anything runs.
    pub fn new(manifest: &PluginManifest, bridge: Arc<dyn PluginBridge>) -> Self {
        let mut engine = Engine::new_raw();
        let quota = &manifest.quota;

        // The raw engine ships no functions at all — not even `+` or
        // `len`. Register exactly the language-core packages a plugin
        // needs (arithmetic, logic, string/array/map basics, iteration,
        // function calls) and nothing more: no time, no IO, no debug,
        // no bit-field/blob extras. This is the explicit host-API set.
        LanguageCorePackage::new().register_into_engine(&mut engine);
        BasicMathPackage::new().register_into_engine(&mut engine);
        LogicPackage::new().register_into_engine(&mut engine);
        BasicStringPackage::new().register_into_engine(&mut engine);
        MoreStringPackage::new().register_into_engine(&mut engine);
        BasicArrayPackage::new().register_into_engine(&mut engine);
        BasicMapPackage::new().register_into_engine(&mut engine);
        BasicIteratorPackage::new().register_into_engine(&mut engine);
        BasicFnPackage::new().register_into_engine(&mut engine);

        // Defense in depth: engine-level caps. These are cooperative
        // limits, not security boundaries (see the module doc).
        engine.set_max_operations(quota.operations);
        engine.set_max_call_levels(quota.call_levels as usize);
        engine.set_max_string_size(quota.max_string);
        engine.set_max_array_size(quota.max_array);
        engine.set_max_map_size(quota.max_map);
        engine.set_max_expr_depths(quota.call_levels as usize, quota.call_levels as usize);

        // Wall-clock budget: the progress callback fires per operation
        // and terminates the script with the suspension tag.
        let deadline = Instant::now() + Duration::from_millis(quota.wall_clock_ms);
        let progress_tag = SuspensionReason::WallClock.tag();
        engine.on_progress(move |_ops| {
            if Instant::now() >= deadline {
                Some(Dynamic::from(progress_tag.clone()))
            } else {
                None
            }
        });

        // Silence print/debug — a plugin has no business writing to the
        // host's stdout; the plan strip is its output surface.
        engine.on_print(|_| ());
        engine.on_debug(|_, _, _| ());

        let log = Arc::new(InvocationLog::default());
        let state = Arc::new(Mutex::new(RunState {
            plugin: manifest.name.clone(),
            deadline,
            host_calls: 0,
            max_host_calls: quota.host_calls,
            queue_limit: quota.queue_limit,
            subscriptions: 0,
            max_subscriptions: quota.subscriptions,
            timers: 0,
            max_timers: quota.timers,
            caps: manifest.capabilities.clone(),
            log: Arc::clone(&log),
        }));

        crate::hostapi::register_facade(&mut engine, bridge, state.clone());

        Self {
            engine,
            ast: rhai::AST::empty(),
            state,
            log,
            plugin: manifest.name.clone(),
        }
    }

    /// The plugin name this runtime is bound to.
    pub fn plugin_name(&self) -> &str {
        &self.plugin
    }

    /// Compile the plugin source and stash the AST for `run`.
    pub fn compile(&mut self, source: &str) -> Result<(), PluginError> {
        let ast = self
            .engine
            .compile(source)
            .map_err(|err| PluginError::Compile(err.to_string()))?;
        self.ast = ast;
        Ok(())
    }

    /// Run the compiled plugin top level, returning its result as JSON.
    ///
    /// A quota breach surfaces as [`PluginError::Suspended`] with the
    /// structured reason; the host keeps running — the *plugin* is
    /// suspended, never the host.
    pub fn run(&mut self) -> Result<Json, PluginError> {
        let mut scope = Scope::new();
        // The facade enters as a scope constant: scripts see `app` but
        // cannot reassign it, and no internal type sits in globals.
        crate::hostapi::push_app_constant(&mut scope);

        {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .check_deadline()
                .map_err(|err| map_rhai_error(&self.plugin, err))?;
        }

        match self
            .engine
            .eval_ast_with_scope::<Dynamic>(&mut scope, &self.ast)
        {
            Ok(value) => {
                json_from_dynamic(&value).map_err(|err| PluginError::Script(err.to_string()))
            }
            Err(err) => Err(map_rhai_error(&self.plugin, err)),
        }
    }

    /// Capability invocations recorded during the run, in order, for the
    /// plan/execute/result strip.
    pub fn invocations(&self) -> Vec<InvocationRecord> {
        self.log.records()
    }

    /// The run's invocation log handle (fresh per runtime instance —
    /// the hot-reload freshness contract).
    pub fn log(&self) -> &InvocationLog {
        &self.log
    }
}

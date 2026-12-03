//! The LuaJIT script runtime: sandboxed environment, capability API,
//! and hook-based execution timeout.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use mlua::{HookTriggers, Lua, LuaSerdeExt, Table, Value, VmState};
use serde_json::Value as Json;

use crate::{
    bridge_error_to_lua_string, AutomationError, BridgeError, Capability, CapabilityBridge,
    InvocationRecord,
};

/// Prefix of the error a script sees when its deadline expires; the
/// deadline checks in the VM hook and in host functions raise this so
/// [`AutomationError::Timeout`] can be recovered from the Lua error text.
const TIMEOUT_MESSAGE: &str = "script exceeded its execution timeout";

/// Libraries that would let a script escape the capability model: file
/// I/O, processes, the debug hook, and foreign code loading. Stripped
/// from globals before a script runs. `jit` is stripped too — the host
/// disables the JIT compiler itself (see `ScriptRuntime::new`) and must
/// be the only one controlling it.
const BLOCKED_GLOBALS: &[&str] = &[
    "io", "os", "debug", "package", "require", "loadfile", "dofile", "jit",
];

/// Per-script execution budget knobs.
///
/// The hook checks the deadline every `instruction_granularity` VM
/// instructions — fine-grained enough to stop tight loops quickly,
/// coarse enough not to dominate runtime on hot paths.
#[derive(Debug, Clone, Copy)]
pub struct TimeoutConfig {
    /// Wall-clock budget per script run.
    pub budget: std::time::Duration,
    /// Hook check frequency, in VM instruction counts.
    pub instruction_granularity: u32,
}

impl Default for TimeoutConfig {
    fn default() -> Self {
        Self {
            budget: std::time::Duration::from_secs(2),
            instruction_granularity: 16,
        }
    }
}

/// State shared between the VM hook and the `automation.*` host
/// functions for one script run.
struct ScriptState {
    script_name: String,
    deadline: Instant,
    log: Mutex<Vec<InvocationRecord>>,
}

impl ScriptState {
    fn check_deadline(&self) -> Result<(), mlua::Error> {
        if Instant::now() >= self.deadline {
            Err(mlua::Error::RuntimeError(TIMEOUT_MESSAGE.to_string()))
        } else {
            Ok(())
        }
    }

    fn record(&self, record: InvocationRecord) {
        // The log is append-only diagnostics; recover from a poisoned
        // lock rather than dropping the record on the floor.
        self.log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(record);
    }

    fn map_lua_error(&self, err: mlua::Error) -> AutomationError {
        let text = err.to_string();
        if text.contains(TIMEOUT_MESSAGE) {
            AutomationError::Timeout
        } else if matches!(err, mlua::Error::SyntaxError { .. }) {
            AutomationError::Compile(text)
        } else {
            AutomationError::Script(text)
        }
    }
}

/// A LuaJIT VM prepared for one trusted automation script: sandboxed
/// globals, the `automation` capability API, and a deadline hook.
pub struct ScriptRuntime {
    lua: Lua,
    state: Arc<ScriptState>,
}

impl ScriptRuntime {
    /// Create a runtime for the named script.
    ///
    /// Builds the VM, strips escaping libraries from globals, installs
    /// the capability API backed by `bridge`, and arms the timeout hook.
    pub fn new(
        script_name: &str,
        bridge: Arc<dyn CapabilityBridge>,
        config: TimeoutConfig,
    ) -> Result<Self, AutomationError> {
        let lua = Lua::new();
        // The deadline hook cannot fire inside JIT-compiled traces, so a
        // hot loop would run unchecked. Disabling the JIT compiler keeps
        // every instruction on the interpreter path where the hook runs.
        lua.load("jit.off()")
            .set_name("=soryn-host-jit-off")
            .exec()
            .map_err(AutomationError::from)?;
        sanitize_globals(&lua)?;

        let state = Arc::new(ScriptState {
            script_name: script_name.to_string(),
            deadline: Instant::now() + config.budget,
            log: Mutex::new(Vec::new()),
        });

        let api = build_api(&lua, bridge, &state)?;
        lua.globals().set("automation", api)?;

        let hook_state = Arc::clone(&state);
        lua.set_hook(
            HookTriggers::new().every_nth_instruction(config.instruction_granularity.max(1)),
            move |_lua, _debug| {
                if Instant::now() >= hook_state.deadline {
                    Err(mlua::Error::RuntimeError(TIMEOUT_MESSAGE.to_string()))
                } else {
                    Ok(VmState::Continue)
                }
            },
        );

        Ok(Self { lua, state })
    }

    /// The script name this runtime is bound to.
    pub fn script_name(&self) -> &str {
        &self.state.script_name
    }

    /// Compile and run the script's top level, returning its result as
    /// JSON. A deadline breach surfaces as [`AutomationError::Timeout`].
    pub fn run(&self, source: &str) -> Result<Json, AutomationError> {
        let value = self
            .lua
            .load(source)
            .set_name(self.state.script_name.clone())
            .eval::<Value>()
            .map_err(|err| self.state.map_lua_error(err))?;
        Ok(self.lua.from_value(value)?)
    }

    /// Whether a global is unreachable from the script environment —
    /// the test and status-line seam for the sandbox contract.
    pub fn global_is_nil(&self, name: &str) -> bool {
        self.lua
            .globals()
            .get::<Value>(name)
            .map(|value| value.is_nil())
            .unwrap_or(true)
    }

    /// Capability invocations recorded during the run, in order, for the
    /// plan/execute/result strip.
    pub fn invocations(&self) -> Vec<InvocationRecord> {
        self.state
            .log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// Strip every library a script could use to bypass the capability
/// model.
fn sanitize_globals(lua: &Lua) -> Result<(), AutomationError> {
    let globals = lua.globals();
    for name in BLOCKED_GLOBALS {
        globals.set(*name, Value::Nil)?;
    }
    Ok(())
}

/// Build the `automation` table: capability discovery plus the single
/// invocation entry point, both backed by the injected bridge.
fn build_api(
    lua: &Lua,
    bridge: Arc<dyn CapabilityBridge>,
    state: &Arc<ScriptState>,
) -> Result<Table, AutomationError> {
    let automation = lua.create_table()?;

    // automation.capabilities() -> { "files", ... } — the names the
    // permission gate approved for this script.
    let granted_bridge = Arc::clone(&bridge);
    let granted_state = Arc::clone(state);
    let capabilities = lua.create_function(move |lua, (): ()| {
        granted_state.check_deadline()?;
        let granted = granted_bridge.granted(&granted_state.script_name);
        let names: Vec<&str> = granted.iter().map(Capability::as_str).collect();
        Ok(lua.to_value(&names))
    })?;
    automation.set("capabilities", capabilities)?;

    // automation.call(capability, action, args_table) -> result
    //
    // Every call goes through the bridge — the host's permission gate —
    // and denials surface as typed `automation.denied` errors so scripts
    // can match on them with pcall.
    let call_bridge = Arc::clone(&bridge);
    let call_state = Arc::clone(state);
    let call = lua.create_function(
        move |lua, (capability, action, args): (String, String, Value)| {
            call_state.check_deadline()?;
            let cap = Capability::parse(&capability).ok_or_else(|| {
                mlua::Error::RuntimeError(format!("unknown capability '{capability}'"))
            })?;
            let args: Json = lua.from_value(args).map_err(|err| {
                mlua::Error::RuntimeError(format!("args are not serializable: {err}"))
            })?;

            let result = call_bridge.invoke(&call_state.script_name, cap, &action, args);
            let outcome = match &result {
                Ok(_) => "ok",
                Err(BridgeError::Denied(_)) => "denied",
                Err(_) => "bridge",
            };
            call_state.record(InvocationRecord {
                capability: capability.clone(),
                action: action.clone(),
                outcome: outcome.to_string(),
            });

            match result {
                Ok(json) => Ok(lua.to_value(&json)),
                Err(err) => Err(mlua::Error::RuntimeError(bridge_error_to_lua_string(&err))),
            }
        },
    )?;
    automation.set("call", call)?;

    Ok(automation)
}

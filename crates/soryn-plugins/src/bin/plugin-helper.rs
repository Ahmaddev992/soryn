//! The untrusted-plugin helper process (stage-2 D3).
//!
//! Spawned by the shell's `HelperHost` behind the `SpawnSandbox` seam —
//! on Windows under a restricted token + Job Object + protected DACL.
//! The process holds no privileges and no permissions: it connects back
//! to the host's supervisor service by name (its only argument) and
//! executes run tickets through the D2 plugin runtime. Every capability
//! call crosses the process boundary back to the host's bridge, so the
//! registry remains the only gate even for code running here.
//!
//! Exit conventions (checked by the supervision liveness probe):
//! `0` never (the loop only ends on error), `1` transport error,
//! `2` usage error.

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let arg = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("usage: plugin-helper <unix:path|pipe:name|tcp:addr>");
        std::process::exit(2);
    });
    let Some(endpoint) = soryn_plugins::parse_endpoint(&arg) else {
        eprintln!("plugin-helper: unparseable supervisor endpoint '{arg}'");
        std::process::exit(2);
    };
    if let Err(error) = soryn_plugins::run_session(endpoint, env!("CARGO_PKG_VERSION")).await {
        eprintln!("plugin-helper: {error}");
        std::process::exit(1);
    }
}

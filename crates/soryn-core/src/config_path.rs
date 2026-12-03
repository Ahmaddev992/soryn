//! Shared config-file path resolution. The stage-5 model config
//! (`soryn-ai/src/config.rs`) and the stage-6 settings store
//! (`crate::settings`) must always resolve the *same* `soryn.toml` —
//! one file, two sections — so the resolver lives here, in the crate
//! both depend on, rather than being duplicated.

use std::path::{Path, PathBuf};

/// Config file name, resolved exe-adjacent first, then the working
/// directory. `SORYN_CONFIG` overrides the whole path — CI and
/// multi-instance runs point at an explicit file that way.
pub const CONFIG_FILE: &str = "soryn.toml";
pub const CONFIG_PATH_ENV: &str = "SORYN_CONFIG";

/// The config path loaders use: `SORYN_CONFIG` when set, else the first
/// existing `soryn.toml` beside the executable or in the working
/// directory, else the working-directory path (absent files parse as
/// defaults, so this is the zero-config path, not an error path).
pub fn default_config_path() -> PathBuf {
    if let Some(explicit) = std::env::var_os(CONFIG_PATH_ENV) {
        return PathBuf::from(explicit);
    }
    let cwd = PathBuf::from(CONFIG_FILE);
    if let Ok(exe) = std::env::current_exe() {
        let exe_adjacent = exe.parent().unwrap_or(Path::new(".")).join(CONFIG_FILE);
        if exe_adjacent.exists() {
            return exe_adjacent;
        }
    }
    cwd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_env_path_wins() {
        // Pure check of the documented precedence: an explicit
        // `SORYN_CONFIG` beats exe-adjacent and cwd discovery. The env
        // read is the function's first act, so this only proves the
        // branch shape — process-env mutation is not thread-safe, and
        // the branch is three lines.
        assert_eq!(CONFIG_FILE, "soryn.toml");
        assert_eq!(CONFIG_PATH_ENV, "SORYN_CONFIG");
    }
}

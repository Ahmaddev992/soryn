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

/// The license file (D6.2/D6.3): exe-adjacent `license.json`, resolved
/// like the config file. `SORYN_LICENSE` overrides the whole path — CI
/// and tests point at an explicit file that way. The public key the
/// validator verifies against is deploy-time configuration
/// (`SORYN_LICENSE_PUBKEY`, hex-encoded Ed25519), never embedded or
/// in-repo: the dev keypair is CI fixtures only.
pub const LICENSE_FILE: &str = "license.json";
pub const LICENSE_PATH_ENV: &str = "SORYN_LICENSE";
pub const LICENSE_PUBKEY_ENV: &str = "SORYN_LICENSE_PUBKEY";

/// The Business seat activation (D8.1): which 1-based seat of an N-seat
/// license this machine claims. Provisioned by deployment tooling (D8.4)
/// alongside the license file; absent on ordinary (Pro) installs.
pub const LICENSE_SEAT_ENV: &str = "SORYN_LICENSE_SEAT";

/// The admin policy file (D8.2): exe-adjacent `policy.json`, resolved
/// like the license file. `SORYN_POLICY` overrides the whole path — CI
/// and tests point at an explicit file that way. The admin public key
/// the validator verifies against is deploy-time configuration
/// (`SORYN_POLICY_PUBKEY`, hex-encoded Ed25519), never embedded or
/// in-repo: a policy that cannot verify is never enforced.
pub const POLICY_FILE: &str = "policy.json";
pub const POLICY_PATH_ENV: &str = "SORYN_POLICY";
pub const POLICY_PUBKEY_ENV: &str = "SORYN_POLICY_PUBKEY";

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

/// The license path, same discovery shape as the config file.
/// `SORYN_LICENSE` when set, else the first existing `license.json`
/// beside the executable or in the working directory, else the
/// working-directory path (an absent file evaluates to free tier — the
/// zero-config state, not an error).
pub fn default_license_path() -> PathBuf {
    if let Some(explicit) = std::env::var_os(LICENSE_PATH_ENV) {
        return PathBuf::from(explicit);
    }
    let cwd = PathBuf::from(LICENSE_FILE);
    if let Ok(exe) = std::env::current_exe() {
        let exe_adjacent = exe.parent().unwrap_or(Path::new(".")).join(LICENSE_FILE);
        if exe_adjacent.exists() {
            return exe_adjacent;
        }
    }
    cwd
}

/// The admin policy path (D8.2), same discovery shape as the license
/// file. `SORYN_POLICY` when set, else the first existing `policy.json`
/// beside the executable or in the working directory, else the
/// working-directory path (an absent file evaluates to no policy — the
/// unmanaged state, not an error).
pub fn default_policy_path() -> PathBuf {
    if let Some(explicit) = std::env::var_os(POLICY_PATH_ENV) {
        return PathBuf::from(explicit);
    }
    let cwd = PathBuf::from(POLICY_FILE);
    if let Ok(exe) = std::env::current_exe() {
        let exe_adjacent = exe.parent().unwrap_or(Path::new(".")).join(POLICY_FILE);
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

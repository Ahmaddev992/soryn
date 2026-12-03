//! Hot-reload: checksum correspondence and re-sync of the plugins
//! directory on demand.
//!
//! The *plan* half is engine-neutral and reused from the
//! soryn-automation pattern (checksums + `reload_plan`); only the
//! extension list changes (`rhai` instead of `lua`). The *apply* half —
//! rebuild the runtime, compile fresh, atomically replace — is the
//! caller's: it owns the plugin table and the approval flow.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

/// The checksum of one known plugin, keyed by plugin name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginChecksum {
    /// Plugin name, e.g. `demo-invoice` for `demo-invoice.rhai`.
    pub name: String,
    /// SHA-256 of the file bytes, hex-encoded.
    pub checksum: String,
}

/// Per-file checksums for a plugins directory, keyed by plugin name.
pub type PluginChecksums = BTreeMap<String, PluginChecksum>;

/// Files with these extensions are plugin scripts; anything else in the
/// directory is ignored (manifests are read separately, by name).
pub const PLUGIN_EXTENSIONS: &[&str] = &["rhai"];

/// The single script extension, for callers that append file names.
pub const SCRIPT_EXTENSION: &str = "rhai";

/// Errors that can occur while syncing a plugins directory.
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    /// The plugins directory could not be read.
    #[error("failed to read plugins directory {dir:?}: {source}")]
    ReadDir {
        dir: String,
        #[source]
        source: std::io::Error,
    },
    /// A directory entry could not be converted to a plugin name.
    #[error("plugins directory contains an invalid entry: {0}")]
    InvalidEntry(String),
}

/// Checksum one plugin script in memory — the seam for hashing embedded
/// test scripts without touching the filesystem.
pub fn plugin_checksum(name: &str, bytes: &[u8]) -> PluginChecksum {
    PluginChecksum {
        name: name.to_string(),
        checksum: hex_digest(bytes),
    }
}

/// Hex-encode the SHA-256 of `bytes`.
fn hex_digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Checksum every plugin script in `dir` (non-recursive).
///
/// Per-file checksums rather than a whole-directory hash: the
/// hot-reload loop needs to know *which* plugin changed, so it can
/// reload only the affected runtime and leave siblings untouched.
pub fn checksums_for_plugins(dir: &Path) -> Result<PluginChecksums, SyncError> {
    let mut out = BTreeMap::new();
    for entry in fs::read_dir(dir).map_err(|source| SyncError::ReadDir {
        dir: dir.display().to_string(),
        source,
    })? {
        let entry = entry.map_err(|_| SyncError::InvalidEntry(dir.display().to_string()))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| SyncError::InvalidEntry(path.display().to_string()))?;
        if !path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| PLUGIN_EXTENSIONS.contains(&ext))
            .unwrap_or(false)
        {
            continue;
        }
        let bytes = fs::read(&path).map_err(|source| SyncError::ReadDir {
            dir: path.display().to_string(),
            source,
        })?;
        out.insert(stem.to_string(), plugin_checksum(stem, &bytes));
    }
    Ok(out)
}

/// The action the sync loop should take for one plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadAction {
    /// New plugin — validate its manifest, request grants, compile and start it.
    Add,
    /// Known plugin whose checksum changed — hot-reload it (and
    /// re-trigger the approval flow if its manifest changed).
    Update,
    /// Known plugin whose checksum is unchanged — leave it running.
    Keep,
    /// Plugin file was removed — dispose the old instance.
    Remove,
}

/// Decide, per plugin, what the reload loop should do: compare current
/// checksums against the previous snapshot.
pub fn reload_plan(
    previous: &PluginChecksums,
    current: &PluginChecksums,
) -> BTreeMap<String, ReloadAction> {
    let mut plan = BTreeMap::new();
    for (name, checksum) in current {
        match previous.get(name) {
            Some(prev) if prev.checksum == checksum.checksum => {
                plan.insert(name.clone(), ReloadAction::Keep);
            }
            Some(_) => {
                plan.insert(name.clone(), ReloadAction::Update);
            }
            None => {
                plan.insert(name.clone(), ReloadAction::Add);
            }
        }
    }
    for name in previous.keys() {
        if !current.contains_key(name) {
            plan.insert(name.clone(), ReloadAction::Remove);
        }
    }
    plan
}

/// Walk a plugins directory once and report which plugins to add,
/// update, keep, or remove.
///
/// The caller runs this from its own trigger (inotify, timer, or an
/// explicit request) and applies the returned plan to its runtime
/// table, re-reading each changed plugin's manifest so a manifest
/// change re-triggers the approval flow.
pub fn sync_plugins_dir(
    dir: &Path,
    previous: &PluginChecksums,
) -> Result<BTreeMap<String, ReloadAction>, SyncError> {
    let current = checksums_for_plugins(dir)?;
    Ok(reload_plan(previous, &current))
}

/// Read one plugin's source from the plugins directory, for the
/// `Add`/`Update` arms of a reload plan.
pub fn read_plugin_source(dir: &Path, name: &str) -> Result<String, SyncError> {
    let path = dir.join(format!("{name}.{SCRIPT_EXTENSION}"));
    fs::read_to_string(&path).map_err(|source| SyncError::ReadDir {
        dir: path.display().to_string(),
        source,
    })
}

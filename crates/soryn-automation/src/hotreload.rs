//! Hot-reload: checksum-script correspondence and re-sync of the
//! scripts directory on demand.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

/// The checksum of one known script, keyed by file stem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptChecksum {
    /// File stem, e.g. `monthly-totals` for `monthly-totals.lua`.
    pub name: String,
    /// SHA-256 of the file bytes, hex-encoded.
    pub checksum: String,
}

/// Per-file checksums for a scripts directory, keyed by file stem.
pub type ScriptChecksums = BTreeMap<String, ScriptChecksum>;

/// Files with these extensions are scripts; anything else in the
/// directory is ignored.
const SCRIPT_EXTENSIONS: &[&str] = &["lua", "luac"];

/// Errors that can occur while syncing a scripts directory.
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    /// The scripts directory could not be read.
    #[error("failed to read scripts directory {dir:?}: {source}")]
    ReadDir {
        dir: String,
        #[source]
        source: std::io::Error,
    },
    /// A directory entry could not be converted to a file stem.
    #[error("scripts directory contains an invalid entry: {0}")]
    InvalidEntry(String),
}

/// Checksum one script in memory — the seam for hashing embedded test
/// scripts without touching the filesystem.
pub fn script_checksum(name: &str, bytes: &[u8]) -> ScriptChecksum {
    ScriptChecksum {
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

/// Checksum every script file in `dir` (non-recursive).
///
/// Returns a per-file checksum list rather than a whole-directory hash:
/// the hot-reload loop needs to know *which* script changed, so it can
/// reload only the affected runtime and leave sibling scripts untouched.
pub fn checksums_for_dir(dir: &Path) -> Result<ScriptChecksums, SyncError> {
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
            .map(|ext| SCRIPT_EXTENSIONS.contains(&ext))
            .unwrap_or(false)
        {
            continue;
        }
        let bytes = fs::read(&path).map_err(|source| SyncError::ReadDir {
            dir: path.display().to_string(),
            source,
        })?;
        out.insert(stem.to_string(), script_checksum(stem, &bytes));
    }
    Ok(out)
}

/// The action the sync loop should take for one script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadAction {
    /// New script — compile and start it.
    Add,
    /// Known script whose checksum changed — hot-reload it.
    Update,
    /// Known script whose checksum is unchanged — leave it running.
    Keep,
    /// Script file was removed — dispose the old instance.
    Remove,
}

/// Decide, per script, what the reload loop should do: compare current
/// checksums against the previous snapshot.
///
/// Scripts present in both snapshots with identical checksums yield
/// [`ReloadAction::Keep`]; changed files yield `Update`; new files
/// `Add`; vanished files `Remove`.
pub fn reload_plan(
    previous: &ScriptChecksums,
    current: &ScriptChecksums,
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

/// Walk a scripts directory once and report which scripts to add,
/// update, keep, or remove.
///
/// This is the entry point for the on-demand reload: the caller runs it
/// from its own trigger (inotify, timer, or an explicit request) and
/// applies the returned plan to its runtime table.
pub fn sync_scripts_dir(
    dir: &Path,
    previous: &ScriptChecksums,
) -> Result<BTreeMap<String, ReloadAction>, SyncError> {
    let current = checksums_for_dir(dir)?;
    Ok(reload_plan(previous, &current))
}

/// Read one script's source from the scripts directory, for the
/// `Add`/`Update` arms of a reload plan.
pub fn read_script_source(dir: &Path, name: &str) -> Result<String, SyncError> {
    let path = dir.join(format!("{name}.lua"));
    fs::read_to_string(&path).map_err(|source| SyncError::ReadDir {
        dir: path.display().to_string(),
        source,
    })
}

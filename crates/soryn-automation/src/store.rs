//! Machine-local automation storage (D3.1): one directory holding a
//! versioned manifest JSON and a paired `.lua` script per automation.
//!
//! Layout — `<dir>/<name>.json` (manifest) + `<dir>/<name>.lua`
//! (script) — keeps the existing hot-reload checksum loop working over
//! the same directory, so a saved automation is immediately reloadable.
//! Writes are atomic (temp file + rename) so a crash mid-save cannot
//! leave a half-written manifest or script.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::model::{validate_manifest, Automation, AutomationManifest, LoadError};

/// The paired files of one stored automation.
pub struct AutomationStore {
    dir: PathBuf,
}

impl AutomationStore {
    /// A store over `dir`; the directory is created on first save.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The backing directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Persist an automation atomically: manifest and script are each
    /// written to a temp file and renamed into place. `save` validates
    /// first — an invalid automation is never stored, so never loaded.
    pub fn save(&self, automation: &Automation) -> Result<(), LoadError> {
        automation.validate()?;
        fs::create_dir_all(&self.dir).map_err(|source| LoadError::Write {
            path: self.dir.display().to_string(),
            source,
        })?;

        let manifest = automation.manifest();
        let manifest_json = serde_json::to_string_pretty(&manifest)
            .expect("AutomationManifest is JSON-serializable by construction");
        write_atomic(
            &self.manifest_path(&automation.name),
            manifest_json.as_bytes(),
        )?;
        write_atomic(
            &self.script_path(&automation.name),
            automation.script.as_bytes(),
        )
    }

    /// Load and validate one automation by name. Validation runs before
    /// the caller can possibly execute: a typed [`LoadError`] means the
    /// automation was never run.
    pub fn load(&self, name: &str) -> Result<Automation, LoadError> {
        let manifest_path = self.manifest_path(name);
        let raw = fs::read(&manifest_path).map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                LoadError::ManifestMissing {
                    name: name.to_string(),
                    expected: manifest_path.display().to_string(),
                }
            } else {
                LoadError::Read {
                    path: manifest_path.display().to_string(),
                    source,
                }
            }
        })?;
        let manifest: AutomationManifest =
            serde_json::from_slice(&raw).map_err(|source| LoadError::ParseManifest {
                name: name.to_string(),
                source,
            })?;
        let script = self.read_script(&manifest.name)?;
        validate_manifest(manifest, script)
    }

    /// Load every stored automation. Each entry is reported separately:
    /// one invalid manifest is a typed error for that automation only —
    /// it never blocks the others, and none of them execute.
    pub fn load_all(&self) -> Result<Vec<Result<Automation, LoadError>>, LoadError> {
        let mut loaded = Vec::new();
        let entries = fs::read_dir(&self.dir).map_err(|source| LoadError::ReadDir {
            dir: self.dir.display().to_string(),
            source,
        })?;
        for entry in entries {
            let path = entry
                .map_err(|source| LoadError::ReadDir {
                    dir: self.dir.display().to_string(),
                    source,
                })?
                .path();
            let is_manifest = path.extension().and_then(|e| e.to_str()) == Some("json");
            if !path.is_file() || !is_manifest {
                continue;
            }
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            loaded.push(self.load(&name));
        }
        Ok(loaded)
    }

    /// Remove an automation's manifest and script. Missing files are
    /// tolerated — removing an already-absent automation is idempotent.
    pub fn remove(&self, name: &str) -> Result<(), LoadError> {
        for path in [self.manifest_path(name), self.script_path(name)] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(source) if source.kind() == io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(LoadError::Write {
                        path: path.display().to_string(),
                        source,
                    })
                }
            }
        }
        Ok(())
    }

    fn manifest_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    fn script_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.lua"))
    }

    fn read_script(&self, name: &str) -> Result<String, LoadError> {
        let path = self.script_path(name);
        fs::read_to_string(&path).map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                LoadError::ScriptMissing {
                    name: name.to_string(),
                    expected: path.display().to_string(),
                }
            } else {
                LoadError::Read {
                    path: path.display().to_string(),
                    source,
                }
            }
        })
    }
}

/// Write `bytes` to `path` atomically: temp file in the same directory,
/// fsync, rename over the target.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), LoadError> {
    let tmp = path.with_extension("tmp");
    {
        let mut file = fs::File::create(&tmp).map_err(|source| LoadError::Write {
            path: tmp.display().to_string(),
            source,
        })?;
        file.write_all(bytes).map_err(|source| LoadError::Write {
            path: tmp.display().to_string(),
            source,
        })?;
        file.sync_all().map_err(|source| LoadError::Write {
            path: tmp.display().to_string(),
            source,
        })?;
    }
    fs::rename(&tmp, path).map_err(|source| LoadError::Write {
        path: path.display().to_string(),
        source,
    })
}

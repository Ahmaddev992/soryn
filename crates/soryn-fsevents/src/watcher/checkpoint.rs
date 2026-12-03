//! The durable checkpoint store — the seam that makes the USN position
//! survive process restarts (spec D3: "persist the next USN as the
//! durable checkpoint"). The production store is a small JSON file under
//! the host data dir; tests use the in-memory store. Both are sync: the
//! checkpoint write is a tiny atomic file replace on the watch runtime
//! task, never on a hot path.

use std::path::{Path, PathBuf};

use crate::watcher::journal::Checkpoint;

/// Where checkpoints live. The default layout is one file per volume,
/// keyed by the volume's serial or a stable slug — the store is keyed by
/// string, and the caller derives the key from the watched volume.
pub trait CheckpointStore: Send + Sync {
    fn load(&self, key: &str) -> std::io::Result<Option<Checkpoint>>;
    fn store(&self, key: &str, checkpoint: &Checkpoint) -> std::io::Result<()>;
    /// Drop the checkpoint (watch stopped, volume gone) so the next watch
    /// starts clean instead of resuming a stale position.
    fn clear(&self, key: &str) -> std::io::Result<()>;
}

/// In-memory store — the test double and the no-filesystem fallback (a
/// lost checkpoint costs one full scan, which is correct, just slower).
#[derive(Debug, Default)]
pub struct MemoryCheckpointStore {
    checkpoints: std::sync::Mutex<std::collections::HashMap<String, Checkpoint>>,
}

impl MemoryCheckpointStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl CheckpointStore for MemoryCheckpointStore {
    fn load(&self, key: &str) -> std::io::Result<Option<Checkpoint>> {
        Ok(self
            .checkpoints
            .lock()
            .expect("checkpoint map mutex poisoned")
            .get(key)
            .cloned())
    }

    fn store(&self, key: &str, checkpoint: &Checkpoint) -> std::io::Result<()> {
        self.checkpoints
            .lock()
            .expect("checkpoint map mutex poisoned")
            .insert(key.to_owned(), checkpoint.clone());
        Ok(())
    }

    fn clear(&self, key: &str) -> std::io::Result<()> {
        self.checkpoints
            .lock()
            .expect("checkpoint map mutex poisoned")
            .remove(key);
        Ok(())
    }
}

/// File-backed store: JSON at `<dir>/<key>.json`, written to a temp file
/// and renamed into place so a crash mid-write never yields a torn
/// checkpoint (a torn checkpoint is just a gap — correct, but avoidable).
pub struct FileCheckpointStore {
    dir: PathBuf,
}

impl FileCheckpointStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn path_for(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }
}

impl CheckpointStore for FileCheckpointStore {
    fn load(&self, key: &str) -> std::io::Result<Option<Checkpoint>> {
        let path = self.path_for(key);
        if !path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&path)?;
        let parsed: CheckpointFile = serde_json::from_str(&raw)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        Ok(Some(parsed.into_checkpoint()))
    }

    fn store(&self, key: &str, checkpoint: &Checkpoint) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.path_for(key);
        let temp = self.dir.join(format!("{key}.json.tmp"));
        let file = CheckpointFile::from_checkpoint(checkpoint);
        serde_json::to_string_pretty(&file)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
            .and_then(|raw| std::fs::write(&temp, raw))?;
        std::fs::rename(&temp, &path)
    }

    fn clear(&self, key: &str) -> std::io::Result<()> {
        let path = self.path_for(key);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            // Already gone: clearing to absence is success.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// The on-disk shape — versioned so a future field change can migrate
/// instead of misreading (house versioning discipline).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct CheckpointFile {
    version: u32,
    journal_id: u64,
    next_usn: u64,
}

const CHECKPOINT_VERSION: u32 = 1;

impl CheckpointFile {
    fn from_checkpoint(checkpoint: &Checkpoint) -> Self {
        Self {
            version: CHECKPOINT_VERSION,
            journal_id: checkpoint.journal_id,
            next_usn: checkpoint.next_usn,
        }
    }

    fn into_checkpoint(self) -> Checkpoint {
        Checkpoint {
            journal_id: self.journal_id,
            next_usn: self.next_usn,
        }
    }
}

/// Derive the store key for a watch root. Windows roots are per-volume
/// (`C:\`), and the journal is per volume — the key is the root itself,
/// lowercased so `C:\Users` and `c:\users` share a checkpoint.
pub fn checkpoint_key(root: &Path) -> String {
    root.to_string_lossy().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkpoint(journal_id: u64, next_usn: u64) -> Checkpoint {
        Checkpoint {
            journal_id,
            next_usn,
        }
    }

    #[test]
    fn memory_store_round_trips_and_clears() {
        let store = MemoryCheckpointStore::new();
        assert_eq!(store.load("C:\\").unwrap(), None);
        store.store("C:\\", &checkpoint(7, 100)).unwrap();
        assert_eq!(store.load("C:\\").unwrap(), Some(checkpoint(7, 100)));
        store.clear("C:\\").unwrap();
        assert_eq!(store.load("C:\\").unwrap(), None);
        // Clearing an absent key is success, not an error.
        store.clear("C:\\").unwrap();
    }

    #[test]
    fn file_store_round_trips_through_the_versioned_shape() {
        let dir = std::env::temp_dir().join(format!("soryn-d3-checkpoint-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = FileCheckpointStore::new(&dir);

        assert_eq!(store.load("d").unwrap(), None);
        store.store("d", &checkpoint(9, 250)).unwrap();
        assert_eq!(store.load("d").unwrap(), Some(checkpoint(9, 250)));

        // The on-disk shape carries the version field.
        let raw = std::fs::read_to_string(dir.join("d.json")).unwrap();
        assert!(raw.contains("\"version\": 1"), "{raw}");

        // Overwrite replaces; clear removes; clear is idempotent.
        store.store("d", &checkpoint(9, 300)).unwrap();
        assert_eq!(store.load("d").unwrap(), Some(checkpoint(9, 300)));
        store.clear("d").unwrap();
        assert_eq!(store.load("d").unwrap(), None);
        store.clear("d").unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn checkpoint_key_is_case_insensitive_for_windows_roots() {
        assert_eq!(
            checkpoint_key(Path::new("C:\\Users")),
            checkpoint_key(Path::new("c:\\users"))
        );
    }
}

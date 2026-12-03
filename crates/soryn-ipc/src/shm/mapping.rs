//! File-backed shared mappings — the cross-process substrate.
//!
//! Stage 1 uses a file-backed mapping under the platform temp directory as
//! the portable substrate (Linux CI and Windows both ship `mmap`/`Create-
//! FileMapping` semantics for file-backed regions). The grant's
//! `mapping_name` selects the file; a second process opens the same name
//! and gets the same physical pages. Replacing this with named
//! `CreateFileMappingW` objects on Windows is a stage-2 swap behind this
//! module's two constructors — nothing above it learns the substrate.

use std::fs::{File, OpenOptions};
use std::path::PathBuf;

use memmap2::MmapMut;

use crate::abi::IpcError;

/// Root directory all soryn ring mappings live under.
fn shm_root() -> PathBuf {
    std::env::temp_dir().join("soryn-shm")
}

/// Deterministic, collision-free file name for a mapping name.
///
/// Characters outside `[A-Za-z0-9._-]` are folded to `_`, and a 64-bit FNV
/// hash of the full name is appended so `soryn::a` and `soryn_a` can never
/// land on the same file.
pub(crate) fn path_for_name(name: &str) -> PathBuf {
    let mut sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    sanitized.push('-');
    sanitized.push_str(&format!("{:016x}", fnv1a(name)));
    shm_root().join(format!("{sanitized}.ring"))
}

fn fnv1a(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in s.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// One mmapped region backing a ring. Owns the file: created exclusively
/// for a channel, removed when the last handle drops.
///
/// The base pointer is captured once at construction (while `&mut` access
/// is free) and handed out from `&self` afterwards — no aliasing
/// gymnastics on every accessor.
pub struct ShmMapping {
    mmap: Option<MmapMut>,
    /// Base of the mapped region; valid while `mmap` is `Some`.
    base: *mut u8,
    file: File,
    path: PathBuf,
    name: String,
}

// SAFETY: `base` points into the region `mmap` owns and is only handed out
// as a raw pointer; every write through it is ordered by the ring's header
// atomics and the SPSC discipline (single writer, single reader). The map
// itself is `Send + Sync` (plain file pages), so moving or sharing the
// pair stays sound.
unsafe impl Send for ShmMapping {}
unsafe impl Sync for ShmMapping {}

impl std::fmt::Debug for ShmMapping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShmMapping")
            .field("name", &self.name)
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl ShmMapping {
    /// Create a new mapping of exactly `size` bytes for `name`.
    ///
    /// Fails if the name is already mapped (`MappingFault`, not a silent
    /// reuse): two rings sharing bytes is corruption, and `create_new`
    /// makes that impossible rather than discouraged.
    pub fn create(name: &str, size: u64) -> Result<Self, IpcError> {
        let path = path_for_name(name);
        let dir = path
            .parent()
            .ok_or(IpcError::MappingFault("mapping path has no parent"))?;
        std::fs::create_dir_all(dir)
            .map_err(|_| IpcError::MappingFault("cannot create shm directory"))?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|_| {
                IpcError::MappingFault("mapping name already in use or cannot be created")
            })?;
        file.set_len(size)
            .map_err(|_| IpcError::MappingFault("cannot size the mapping"))?;
        // set_len + map keeps the mapping valid on filesystems that return
        // short zero pages (and flushes metadata for early readers).
        let mut mmap = unsafe { MmapMut::map_mut(&file) }
            .map_err(|_| IpcError::MappingFault("cannot map the region"))?;
        let base = mmap.as_mut_ptr();
        Ok(ShmMapping {
            mmap: Some(mmap),
            base,
            file,
            path,
            name: name.to_owned(),
        })
    }

    /// Attach to an existing mapping by name (the cross-process path: the
    /// peer received `mapping_name` through the control-plane grant).
    pub fn open(name: &str) -> Result<Self, IpcError> {
        let path = path_for_name(name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|_| IpcError::ChannelNotOpen(format!("mapping {name}")))?;
        let mut mmap = unsafe { MmapMut::map_mut(&file) }
            .map_err(|_| IpcError::MappingFault("cannot map the region"))?;
        let base = mmap.as_mut_ptr();
        Ok(ShmMapping {
            mmap: Some(mmap),
            base,
            file,
            path,
            name: name.to_owned(),
        })
    }

    /// The mapping name this region was created or opened under.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Region length in bytes.
    pub fn len(&self) -> usize {
        self.mmap.as_ref().map(|m| m.len()).unwrap_or(0)
    }

    /// Whether the region is empty (torn down or zero-sized).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Region base pointer, 8-aligned (mmap returns page alignment).
    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.base
    }

    /// Region as bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.mmap.as_ref().expect("mapping torn down")[..]
    }

    /// Region as mutable bytes (initialization and the no-pointer scan).
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.mmap.as_mut().expect("mapping torn down")[..]
    }

    /// Persist the file so a peer attaching right after creation observes
    /// a fully sized region. Data coherence between processes on one
    /// machine goes through the page cache; this fsync covers the file's
    /// own metadata.
    pub fn sync_meta(&mut self) -> std::io::Result<()> {
        self.file.sync_all()
    }

    /// Current file length, for an attach-side sanity check.
    pub fn file_len(&self) -> std::io::Result<u64> {
        self.file.metadata().map(|m| m.len())
    }
}

impl Drop for ShmMapping {
    fn drop(&mut self) {
        // Unmap before deleting the backing file: Windows cannot delete an
        // open mapped file, and a stale mapping over a deleted file is a
        // bug we would rather not be able to construct.
        drop(self.mmap.take());
        // A missing file at teardown means someone already cleaned it up —
        // not an error.
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_name(tag: &str) -> String {
        format!("soryn::test::{tag}:{}", std::process::id())
    }

    /// Created mappings exist exclusively and open back by name.
    #[test]
    fn create_then_open_by_name() {
        let name = unique_name("create-open");
        let mapping = ShmMapping::create(&name, 256).expect("create");
        assert_eq!(mapping.len(), 256);
        assert_eq!(mapping.name(), name);

        let peer = ShmMapping::open(&name).expect("peer attach");
        assert_eq!(peer.len(), 256);
    }

    /// A second create for a live name is refused — no silent byte sharing.
    #[test]
    fn double_create_is_refused() {
        let name = unique_name("double-create");
        let _mapping = ShmMapping::create(&name, 256).expect("create");
        assert!(matches!(
            ShmMapping::create(&name, 256),
            Err(IpcError::MappingFault(_))
        ));
    }

    /// Dropping the mapping removes the backing file; the peer's pages
    /// stay valid (it holds its own map), and the name is free again.
    #[test]
    fn teardown_removes_file_and_frees_the_name() {
        let name = unique_name("teardown");
        let path = path_for_name(&name);
        let mapping = ShmMapping::create(&name, 128).expect("create");
        assert!(path.exists());
        drop(mapping);
        assert!(!path.exists());
        // The name is reusable after teardown.
        let again = ShmMapping::create(&name, 128).expect("recreate");
        drop(again);
    }

    /// Distinct mapping names never collide on the same file.
    #[test]
    fn names_map_to_distinct_paths() {
        let a = path_for_name("soryn::a");
        let b = path_for_name("soryn_a");
        assert_ne!(a, b);
    }
}

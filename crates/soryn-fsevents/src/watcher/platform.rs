//! The platform side of the fallback watcher: builds real deps (USN
//! journal, filesystem probe, `ReadDirectoryChangesW` hint reader, file
//! checkpoint store) for a watch root on Windows; off-Windows assemblies
//! fail typed — the watcher is a Windows fallback and the product
//! degrades to the unavailable stub there (spec D3).
//!
//! CI honesty: this module is **compile-gated** on the msvc leg
//! (`cargo check -p soryn-fsevents`) and never runtime-tested in CI —
//! runtime verification is the owner's Windows VM gate. All decisions
//! the module feeds are pure and tested cross-platform
//! ([`crate::watcher::journal`], [`crate::watcher::coalesce`],
//! [`crate::watcher::reconcile`]).

use std::path::Path;

use crate::watcher::runtime::WatcherDeps;

/// The production deps factory, wired by [`crate::watcher::runtime::
/// WatcherSource::new`].
pub(crate) fn default_deps_factory(root: &Path) -> Result<WatcherDeps, String> {
    #[cfg(windows)]
    {
        windows_deps(root)
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        Err(
            "the user-mode fallback watcher requires Windows (USN change journal + \
             ReadDirectoryChangesW); off-Windows assemblies degrade typed"
                .to_owned(),
        )
    }
}

/// The default checkpoint directory: under the user's local app data.
#[cfg(windows)]
fn default_checkpoint_dir() -> Result<std::path::PathBuf, String> {
    let base = std::env::var("LOCALAPPDATA")
        .map_err(|_| "LOCALAPPDATA is not set; cannot place the checkpoint store".to_owned())?;
    Ok(std::path::PathBuf::from(base)
        .join("soryn")
        .join("fs-checkpoints"))
}

// ---------------------------------------------------------------------------
// Windows implementation — compile-gated, runtime-verified on the owner's VM.
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod windows {
    use std::os::windows::io::RawHandle;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use tokio::sync::mpsc;

    use crate::watcher::journal::{JournalError, JournalHeader, RawUsnRecord, UsnJournal};
    use crate::watcher::runtime::HintSignal;
    use crate::watcher::scan::{FilesystemProbe, ScannedEntry, ScannedTree};

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, GENERIC_READ, HANDLE, WAIT_EVENT, WAIT_OBJECT_0,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, ReadDirectoryChangesW, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Ioctl::{
        FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, READ_USN_JOURNAL_DATA_V1,
        USN_JOURNAL_DATA_V0, USN_RECORD_V2,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForMultipleObjects, INFINITE};
    use windows::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};

    // RDCW filter flags: everything (files, dirs, names).
    const FILE_NOTIFY_CHANGE_ALL: FILE_NOTIFY_CHANGE = FILE_NOTIFY_CHANGE(0x0000_0FFF);
    // FILE_NOTIFY_INFORMATION actions (documented, stable).
    const FILE_ACTION_ADDED: u32 = 0x0000_0001;
    const FILE_ACTION_REMOVED: u32 = 0x0000_0003;
    const FILE_ACTION_RENAMED_NEW_NAME: u32 = 0x0000_0005;
    // RENAME_OLD_NAME: dropped — the NEW_NAME record carries the name.
    const FILE_ACTION_RENAMED_OLD_NAME: u32 = 0x0000_0004;

    /// An owned kernel handle. `Send`/`Sync`: a raw `HANDLE` is just a
    /// token — kernel handles are process-wide and every use here is
    /// synchronized (the journal lives in one watch task; the hint
    /// thread owns its own handles; `CloseHandle` is atomic).
    pub(crate) struct OwnedHandle(RawHandle);

    // SAFETY: HANDLE is a process-wide token, not thread-affine; the
    // uses above synchronize access themselves.
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl OwnedHandle {
        fn as_handle(&self) -> HANDLE {
            HANDLE(self.0 as *mut _)
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // CloseHandle on a valid open handle cannot fail in a way
            // worth surfacing here; a leaked handle would be a bug, but
            // panicking in drop is worse. The Verifier pass on the owner
            // VM catches real leaks.
            let _ = unsafe { CloseHandle(self.as_handle()) };
        }
    }

    /// Wide-string helper: NUL-terminated UTF-16 for the W APIs.
    fn wide(path: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        wide
    }

    /// The volume device path for a watch root (`C:\Users\me` → `\\.\C:`).
    fn volume_device_path(root: &Path) -> Result<Vec<u16>, String> {
        let text = root
            .to_str()
            .ok_or_else(|| "watch root is not valid Unicode".to_owned())?;
        let bytes = text.as_bytes();
        if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
            return Err(format!(
                "watch root '{text}' is not on a drive letter volume (C:\\… expected)"
            ));
        }
        let mut device = format!("\\\\.\\{}", text[..2].to_uppercase());
        // Junctions/subst drives: the journal lives on the real volume —
        // opening the device by letter is the documented path.
        device.truncate(6);
        let mut wide: Vec<u16> = device.encode_utf16().collect();
        wide.push(0);
        Ok(wide)
    }

    fn last_os_error(context: &str) -> String {
        let error = std::io::Error::last_os_error();
        format!("{context}: {error}")
    }

    // ------------------------------------------------------------------
    // USN journal over the volume handle.
    // ------------------------------------------------------------------

    pub struct WindowsUsnJournal {
        volume: Arc<OwnedHandle>,
    }

    impl WindowsUsnJournal {
        pub fn new(root: &Path) -> Result<Self, String> {
            let device = volume_device_path(root)?;
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(device.as_ptr()),
                    GENERIC_READ.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    None,
                )
            }
            .map_err(|_| last_os_error("opening the volume for the USN journal"))?;
            Ok(Self {
                volume: Arc::new(OwnedHandle(handle.0 as RawHandle)),
            })
        }

        fn query_raw(&self) -> Result<USN_JOURNAL_DATA_V0, JournalError> {
            let mut data = USN_JOURNAL_DATA_V0::default();
            let mut returned = 0u32;
            unsafe {
                DeviceIoControl(
                    self.volume.as_handle(),
                    FSCTL_QUERY_USN_JOURNAL,
                    None,
                    0,
                    Some(&mut data as *mut _ as *mut _),
                    std::mem::size_of::<USN_JOURNAL_DATA_V0>() as u32,
                    Some(&mut returned),
                    None,
                )
            }
            .map_err(|_| JournalError::Io(last_os_error("FSCTL_QUERY_USN_JOURNAL")))?;
            Ok(data)
        }
    }

    impl UsnJournal for WindowsUsnJournal {
        fn query(&self) -> Result<JournalHeader, JournalError> {
            let data = self.query_raw()?;
            Ok(JournalHeader {
                journal_id: data.UsnJournalID,
                next_usn: data.NextUsn.max(0) as u64,
                first_usn: data.LowestValidUsn.max(0) as u64,
            })
        }

        fn read_after(&self, after_usn: u64) -> Result<Vec<RawUsnRecord>, JournalError> {
            // The read needs the live journal id; re-query (cheap, and it
            // keeps the trait impl self-contained).
            let journal = self.query_raw()?;
            let input = READ_USN_JOURNAL_DATA_V1 {
                StartUsn: after_usn as i64,
                ReasonMask: u32::MAX,
                ReturnOnlyOnClose: 0,
                Timeout: 0,
                BytesToWaitFor: 0, // return whatever is buffered now
                UsnJournalID: journal.UsnJournalID,
                MinMajorVersion: 2,
                MaxMajorVersion: 2,
            };
            let mut buffer = vec![0u8; 64 * 1024];
            let mut returned = 0u32;
            unsafe {
                DeviceIoControl(
                    self.volume.as_handle(),
                    FSCTL_READ_USN_JOURNAL,
                    Some(&input as *const _ as *const _),
                    std::mem::size_of::<READ_USN_JOURNAL_DATA_V1>() as u32,
                    Some(buffer.as_mut_ptr() as *mut _),
                    buffer.len() as u32,
                    Some(&mut returned),
                    None,
                )
            }
            .map_err(|_| JournalError::Io(last_os_error("FSCTL_READ_USN_JOURNAL")))?;

            // First 8 bytes: the journal's NextUsn after this read.
            // Then USN_RECORD_V2 records, back to back. All record bytes
            // are untrusted input — every read is bounds-checked (the
            // Project Zero minifilter-port lesson applies to journal
            // parsing too).
            let mut records = Vec::new();
            if returned < 8 {
                return Ok(records);
            }
            let mut offset = 8usize;
            let end = returned as usize;
            while offset + std::mem::size_of::<USN_RECORD_V2>() <= end {
                let record_length =
                    u32::from_le_bytes(buffer[offset..offset + 4].try_into().unwrap()) as usize;
                if record_length < std::mem::size_of::<USN_RECORD_V2>()
                    || offset + record_length > end
                {
                    break; // malformed tail: stop, never over-read
                }
                let major = u16::from_le_bytes(buffer[offset + 4..offset + 6].try_into().unwrap());
                if major != 2 && major != 3 {
                    // Unknown record version: skip forward, keep parsing.
                    offset += record_length;
                    continue;
                }
                let file_reference =
                    u64::from_le_bytes(buffer[offset + 8..offset + 16].try_into().unwrap());
                let parent_reference =
                    u64::from_le_bytes(buffer[offset + 16..offset + 24].try_into().unwrap());
                let usn = i64::from_le_bytes(buffer[offset + 24..offset + 32].try_into().unwrap());
                let timestamp =
                    u64::from_le_bytes(buffer[offset + 32..offset + 40].try_into().unwrap());
                let reason =
                    u32::from_le_bytes(buffer[offset + 40..offset + 44].try_into().unwrap());
                let name_length =
                    u16::from_le_bytes(buffer[offset + 56..offset + 58].try_into().unwrap())
                        as usize;
                let name_offset =
                    u16::from_le_bytes(buffer[offset + 58..offset + 60].try_into().unwrap())
                        as usize;
                let name_start = offset + name_offset;
                let name_end = name_start + name_length;
                let filename = if name_end <= record_length + offset && name_length % 2 == 0 {
                    String::from_utf16_lossy(
                        &buffer[name_start..name_end]
                            .chunks_exact(2)
                            .map(|pair| u16::from_le_bytes(pair.try_into().unwrap()))
                            .collect::<Vec<u16>>(),
                    )
                } else {
                    String::new()
                };
                records.push(RawUsnRecord {
                    usn: usn.max(0) as u64,
                    frn: file_reference,
                    parent_frn: parent_reference,
                    reason,
                    timestamp_filetime: timestamp,
                    filename,
                });
                offset += record_length;
            }
            Ok(records)
        }
    }

    // ------------------------------------------------------------------
    // Filesystem probe: bounded recursive walk with FRNs.
    // ------------------------------------------------------------------

    /// Walk bounds: a reconcile scan is bounded so a corrupt tree or a
    /// symlink loop cannot hang the watcher.
    const MAX_SCAN_DEPTH: usize = 64;
    const MAX_SCAN_ENTRIES: usize = 100_000;

    pub struct WindowsProbe {
        root: PathBuf,
    }

    impl WindowsProbe {
        pub fn new(root: &Path) -> Self {
            Self {
                root: root.to_path_buf(),
            }
        }

        fn frn_of(path: &Path) -> Option<u64> {
            let wide = wide(path);
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    0, // query-only: no data access desired
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    None,
                )
            }
            .ok()?;
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            let ok = unsafe { GetFileInformationByHandle(HANDLE(handle.0 as *mut _), &mut info) };
            let _ = unsafe { CloseHandle(HANDLE(handle.0 as *mut _)) };
            ok.ok()?;
            Some((info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64)
        }
    }

    impl FilesystemProbe for WindowsProbe {
        fn scan_root(&self) -> Result<ScannedTree, String> {
            let root_frn = Self::frn_of(&self.root)
                .ok_or_else(|| last_os_error("opening the watch root for its FRN"))?;
            let mut entries = Vec::new();
            walk(&self.root, root_frn, 0, &mut entries)?;
            Ok(ScannedTree { root_frn, entries })
        }
    }

    fn walk(
        dir: &Path,
        dir_frn: u64,
        depth: usize,
        entries: &mut Vec<ScannedEntry>,
    ) -> Result<(), String> {
        if depth > MAX_SCAN_DEPTH || entries.len() >= MAX_SCAN_ENTRIES {
            return Ok(()); // bounded: a deeper tree reconciles on the next scan
        }
        let reader = match std::fs::read_dir(dir) {
            Ok(reader) => reader,
            // Unreadable subtree (permissions, vanished mid-scan): skip —
            // the journal's authoritative records still apply.
            Err(_) => return Ok(()),
        };
        for entry in reader {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            let Ok(filename) = entry.file_name().into_string() else {
                continue;
            };
            let Some(frn) = WindowsProbe::frn_of(&path) else {
                continue;
            };
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            entries.push(ScannedEntry {
                frn,
                parent_frn: dir_frn,
                filename,
            });
            if is_dir {
                walk(&path, frn, depth + 1, entries)?;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // ReadDirectoryChangesW hint reader (latency hints only).
    // ------------------------------------------------------------------

    /// Spawn the RDCW reader thread for a watch root. The thread posts
    /// [`HintSignal`]s until the stop event fires; overflow and failure
    /// are reported as signals — the journal is the backbone either way.
    pub fn spawn_hint_reader(
        root: PathBuf,
        signals: mpsc::UnboundedSender<HintSignal>,
    ) -> Result<Arc<OwnedHandle>, String> {
        let dir_wide = wide(&root);
        let dir = unsafe {
            CreateFileW(
                PCWSTR(dir_wide.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                None,
            )
        }
        .map_err(|_| last_os_error("opening the watch root for ReadDirectoryChangesW"))?;

        let stop_event = unsafe { CreateEventW(None, true, false, None) }
            .map_err(|_| last_os_error("creating the hint-reader stop event"))?;
        let stop = Arc::new(OwnedHandle(stop_event.0 as RawHandle));

        // The thread owns the directory handle through `OwnedHandle` —
        // a raw HANDLE is not `Send`, the wrapper is.
        let dir = Arc::new(OwnedHandle(dir.0 as RawHandle));
        let stop_for_thread = Arc::clone(&stop);
        let dir_for_thread = Arc::clone(&dir);
        std::thread::Builder::new()
            .name("soryn-fs-hints".to_owned())
            .spawn(move || {
                hint_reader_loop(dir_for_thread, stop_for_thread, signals);
            })
            .map_err(|error| format!("spawning the hint reader: {error}"))?;
        Ok(stop)
    }

    fn hint_reader_loop(
        dir: Arc<OwnedHandle>,
        stop: Arc<OwnedHandle>,
        signals: mpsc::UnboundedSender<HintSignal>,
    ) {
        let mut buffer = vec![0u8; 64 * 1024];
        let mut overlapped = OVERLAPPED::default();
        let event = unsafe { CreateEventW(None, true, false, None) };
        let Ok(event) = event else {
            let _ = signals.send(HintSignal::Failed {
                detail: "creating the hint event failed".to_owned(),
            });
            return;
        };
        overlapped.hEvent = HANDLE(event.0 as *mut _);

        loop {
            let ok = unsafe {
                ReadDirectoryChangesW(
                    dir.as_handle(),
                    buffer.as_mut_ptr() as *mut _,
                    buffer.len() as u32,
                    true, // watch the subtree
                    FILE_NOTIFY_CHANGE_ALL,
                    None,
                    Some(&mut overlapped),
                    None,
                )
            };
            if ok.is_err() {
                let detail = last_os_error("ReadDirectoryChangesW");
                let _ = signals.send(HintSignal::Failed { detail });
                return;
            }

            // Wait: the read event or the stop event.
            let handles = [event, HANDLE(stop.0 as *mut _)];
            let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            if wait == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
                return; // stopped cleanly
            }
            if wait != WAIT_OBJECT_0 {
                let detail = last_os_error("waiting for the hint read");
                let _ = signals.send(HintSignal::Failed { detail });
                return;
            }

            let mut returned = 0u32;
            if unsafe { GetOverlappedResult(dir.as_handle(), &overlapped, &mut returned, false) }
                .is_err()
            {
                let detail = last_os_error("GetOverlappedResult on the hint read");
                let _ = signals.send(HintSignal::Failed { detail });
                return;
            }
            if returned == 0 {
                // The documented overflow shape: the internal buffer
                // overflowed and records were discarded — reconcile.
                let _ = signals.send(HintSignal::Overflow {
                    detail: "zero-byte completion (notification buffer overflow)".to_owned(),
                });
                continue;
            }

            // Parse FILE_NOTIFY_INFORMATION entries — untrusted input,
            // bounds-checked.
            let mut offset = 0usize;
            while offset + 12 <= returned as usize {
                let next =
                    u32::from_le_bytes(buffer[offset..offset + 4].try_into().unwrap()) as usize;
                let action = u32::from_le_bytes(buffer[offset + 4..offset + 8].try_into().unwrap());
                let name_length =
                    u32::from_le_bytes(buffer[offset + 8..offset + 12].try_into().unwrap())
                        as usize;
                let name_start = offset + 12;
                let name_end = name_start + name_length;
                if name_end > returned as usize {
                    break;
                }
                if action == FILE_ACTION_RENAMED_OLD_NAME {
                    // RENAME_OLD_NAME: dropped — the NEW_NAME record
                    // carries the surviving name.
                } else {
                    let path = String::from_utf16_lossy(
                        &buffer[name_start..name_end]
                            .chunks_exact(2)
                            .map(|pair| u16::from_le_bytes(pair.try_into().unwrap()))
                            .collect::<Vec<u16>>(),
                    );
                    let action_token = match action {
                        FILE_ACTION_ADDED => "created",
                        FILE_ACTION_REMOVED => "deleted",
                        FILE_ACTION_RENAMED_NEW_NAME => "renamed",
                        _ => "modified",
                    };
                    let _ = signals.send(HintSignal::Hint(crate::watcher::coalesce::Hint {
                        path,
                        action: action_token.to_owned(),
                    }));
                }
                if next == 0 {
                    break;
                }
                offset += next;
            }

            // The read event is auto-reset: the next wait blocks until
            // the next posted read completes.
        }
    }
}

#[cfg(windows)]
fn windows_deps(root: &Path) -> Result<WatcherDeps, String> {
    use crate::watcher::checkpoint::{CheckpointStore, FileCheckpointStore};
    use std::sync::Arc;

    let journal = windows::WindowsUsnJournal::new(root)?;
    let probe = windows::WindowsProbe::new(root);
    let (signals_tx, signals_rx) = tokio::sync::mpsc::unbounded_channel();
    let _reader = windows::spawn_hint_reader(root.to_path_buf(), signals_tx)?;

    let checkpoint_dir = default_checkpoint_dir()?;
    // Construction is infallible; a broken checkpoint dir costs one
    // full scan per start at read time — correct, just slower. Never
    // fail the watch for it.
    let checkpoints: Arc<dyn CheckpointStore> = Arc::new(FileCheckpointStore::new(checkpoint_dir));

    Ok(WatcherDeps {
        root: root.to_path_buf(),
        journal: Box::new(journal),
        probe: Box::new(probe),
        checkpoints,
        hints: signals_rx,
    })
}

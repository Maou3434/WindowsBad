//! High-speed unprivileged parallel directory crawler (`FindFirstFileExW` with
//! `FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`) and IOCP `ReadDirectoryChangesW` watcher.
//!
//! Explicitly reports partial-crawl diagnostics (access denied, vanished directories,
//! intentionally skipped reparse points, and unexpected enumeration failures) and handles worker
//! panics without poisoning locks or deadlocking shutdown.

use crate::mft::{
    RECORD_FLAG_HIDDEN, RECORD_FLAG_IS_DIR, RECORD_FLAG_REPARSE, RECORD_FLAG_SYSTEM,
    ntfs_filetime_to_unix_secs,
};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread::{self, JoinHandle};
use thiserror::Error;

/// Default IOCP notification ring buffer size for [`DirectoryWatcher`] (256 KiB).
pub const DEFAULT_WATCHER_BUFFER_BYTES: usize = 256 * 1024;
/// Minimum supported watcher buffer size (4 KiB).
pub const MIN_WATCHER_BUFFER_BYTES: usize = 4 * 1024;
/// Maximum supported watcher buffer size (4 MiB).
pub const MAX_WATCHER_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// Maximum number of individual skip diagnostic samples retained in memory per crawl.
const MAX_DIAGNOSTIC_SAMPLES: usize = 32;

/// Structured errors returned by [`crawl_directory_parallel`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CrawlError {
    #[error("crawl root path does not exist")]
    RootNotFound,
    #[error("crawl worker panicked ({count} worker(s) failed)")]
    WorkerPanicked { count: usize },
    #[error("crawl exceeded u32 entry slot capacity")]
    SlotCapacityExceeded,
    #[error("crawl I/O failure: {0}")]
    Io(String),
}

/// Structured errors returned by [`DirectoryWatcher`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum WatcherError {
    #[error("directory watcher requires Windows")]
    UnsupportedPlatform,
    #[error("invalid watcher buffer size {size} (must be {min}..={max})")]
    InvalidBufferSize { size: usize, min: usize, max: usize },
    #[error("failed to open directory handle for watching (os_error={os_error:?})")]
    OpenDirectoryFailed { os_error: Option<u32> },
    #[error("failed to create IOCP handle (os_error={os_error:?})")]
    CreateIocpFailed { os_error: Option<u32> },
}

/// Explicit completeness classification for an unprivileged directory crawl.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrawlCompleteness {
    /// Every reachable non-reparse directory was enumerated cleanly without I/O or permission skips.
    Complete,
    /// At least one directory could not be opened or fully enumerated (e.g. access denied, vanished).
    Partial,
}

/// Categorized reason why a directory or entry was skipped during traversal.
///
/// Reparse points (symlinks/junctions) are intentionally not descended into to prevent cycles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrawlSkipReason {
    AccessDenied,
    NotFound,
    ReparsePointSkipped,
    EnumerationFailed { os_error: Option<u32> },
}

/// Bounded diagnostic sample for a skipped directory during traversal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrawlSkipSample {
    pub reason: CrawlSkipReason,
    /// Leaf directory name only (avoids unnecessarily logging full sensitive user paths).
    pub leaf_name: String,
}

/// Structured completeness and skip diagnostics emitted by [`crawl_directory_parallel`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CrawlDiagnostics {
    pub skipped_access_denied: usize,
    pub skipped_not_found: usize,
    pub skipped_reparse_points: usize,
    pub skipped_other_errors: usize,
    pub samples: Vec<CrawlSkipSample>,
}

impl CrawlDiagnostics {
    /// Total count of directories that failed enumeration unexpectedly (excludes intentionally
    /// skipped reparse points).
    #[must_use]
    pub const fn unexpected_skip_count(&self) -> usize {
        self.skipped_access_denied + self.skipped_not_found + self.skipped_other_errors
    }

    /// Returns [`CrawlCompleteness::Complete`] only when zero unexpected skips occurred.
    #[must_use]
    pub const fn completeness(&self) -> CrawlCompleteness {
        if self.unexpected_skip_count() == 0 {
            CrawlCompleteness::Complete
        } else {
            CrawlCompleteness::Partial
        }
    }

    /// Convenience check for [`CrawlCompleteness::Complete`].
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        matches!(self.completeness(), CrawlCompleteness::Complete)
    }

    fn record_skip(&mut self, reason: CrawlSkipReason, dir: &Path) {
        match reason {
            CrawlSkipReason::AccessDenied => self.skipped_access_denied += 1,
            CrawlSkipReason::NotFound => self.skipped_not_found += 1,
            CrawlSkipReason::ReparsePointSkipped => self.skipped_reparse_points += 1,
            CrawlSkipReason::EnumerationFailed { .. } => self.skipped_other_errors += 1,
        }
        if self.samples.len() < MAX_DIAGNOSTIC_SAMPLES {
            let leaf_name = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "<root>".to_owned());
            self.samples.push(CrawlSkipSample { reason, leaf_name });
        }
    }
}

/// Single entry produced by [`crawl_directory_parallel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrawledEntry {
    pub parent_slot: u32,
    pub name: String,
    pub size: u64,
    pub mtime_unix_secs: u32,
    pub flags: u16,
}

/// Complete flat directory tree emitted by [`crawl_directory_parallel`].
#[derive(Clone, Debug)]
pub struct CrawledTree {
    pub root: PathBuf,
    pub entries: Vec<CrawledEntry>,
    pub skipped_dirs: usize,
    pub diagnostics: CrawlDiagnostics,
}

impl CrawledTree {
    /// Returns whether this crawl completed without unexpected skips or enumeration errors.
    #[must_use]
    pub const fn completeness(&self) -> CrawlCompleteness {
        self.diagnostics.completeness()
    }
}

/// Live filesystem watch event kind from `ReadDirectoryChangesW`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchEventKind {
    Added,
    Removed,
    Modified,
    RenamedOld,
    RenamedNew,
    /// Kernel notification buffer overflowed (`bytes_transferred == 0` or `ERROR_NOTIFY_ENUM_DIR`);
    /// consumer must invalidate the watched scope and reconcile via rescan.
    Overflow,
    /// Watcher encountered an I/O or handle error and stopped/needs restart.
    Error,
}

/// Live filesystem notification emitted by [`DirectoryWatcher`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryWatchEvent {
    pub kind: WatchEventKind,
    pub rel_path: String,
}

/// Crawls `root` in parallel without Admin privileges using `FindFirstFileExW`
/// (`FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`), intentionally skipping reparse-point
/// descent to prevent loops while explicitly reporting all permission/vanished/I/O skips.
pub fn crawl_directory_parallel(root: &Path, num_threads: usize) -> Result<CrawledTree, CrawlError> {
    if !root.exists() {
        return Err(CrawlError::RootNotFound);
    }
    let worker_count = num_threads.clamp(1, 32);

    struct PendingDir {
        parent_slot: u32,
        path: PathBuf,
    }

    struct SharedState {
        queue: Vec<PendingDir>,
        entries: Vec<CrawledEntry>,
        diagnostics: CrawlDiagnostics,
        capacity_exceeded: bool,
        done: bool,
    }

    let root_name = root
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_owned();

    let state = Arc::new((
        Mutex::new(SharedState {
            queue: vec![PendingDir {
                parent_slot: 0,
                path: root.to_path_buf(),
            }],
            entries: vec![CrawledEntry {
                parent_slot: u32::MAX,
                name: root_name,
                size: 0,
                mtime_unix_secs: 0,
                flags: RECORD_FLAG_IS_DIR,
            }],
            diagnostics: CrawlDiagnostics::default(),
            capacity_exceeded: false,
            done: false,
        }),
        Condvar::new(),
    ));
    let active_workers = Arc::new(AtomicUsize::new(0));
    let panicked_workers = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let state = Arc::clone(&state);
        let active = Arc::clone(&active_workers);
        let panicked = Arc::clone(&panicked_workers);
        handles.push(thread::spawn(move || {
            let mut local_entries: Vec<CrawledEntry> = Vec::with_capacity(256);
            let mut local_subdirs: Vec<(usize, PathBuf)> = Vec::with_capacity(32);
            let mut local_reparse_skips: Vec<PathBuf> = Vec::new();
            let mut holding_active = false;

            let outcome = catch_unwind(AssertUnwindSafe(|| loop {
                let task = {
                    let (lock, cvar) = &*state;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if guard.capacity_exceeded {
                            guard.done = true;
                            cvar.notify_all();
                            break None;
                        }
                        if let Some(dir) = guard.queue.pop() {
                            active.fetch_add(1, Ordering::AcqRel);
                            holding_active = true;
                            break Some(dir);
                        }
                        if guard.done || active.load(Ordering::Acquire) == 0 {
                            guard.done = true;
                            cvar.notify_all();
                            break None;
                        }
                        guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                };

                let Some(dir) = task else {
                    break;
                };

                local_entries.clear();
                local_subdirs.clear();
                local_reparse_skips.clear();
                let read_res = read_dir_fast(
                    &dir.path,
                    dir.parent_slot,
                    &mut local_entries,
                    &mut local_subdirs,
                    &mut local_reparse_skips,
                );

                {
                    let (lock, cvar) = &*state;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    for rp in local_reparse_skips.drain(..) {
                        guard
                            .diagnostics
                            .record_skip(CrawlSkipReason::ReparsePointSkipped, &rp);
                    }
                    match read_res {
                        Ok(()) => {
                            let base_slot = guard.entries.len();
                            let new_total = base_slot.saturating_add(local_entries.len());
                            if u32::try_from(new_total).is_err() || new_total >= u32::MAX as usize {
                                guard.capacity_exceeded = true;
                                guard.done = true;
                            } else {
                                guard.entries.append(&mut local_entries);
                                for (rel_idx, subpath) in local_subdirs.drain(..) {
                                    let slot_u32 = (base_slot + rel_idx) as u32;
                                    guard.queue.push(PendingDir {
                                        parent_slot: slot_u32,
                                        path: subpath,
                                    });
                                }
                            }
                        }
                        Err(reason) => {
                            guard.diagnostics.record_skip(reason, &dir.path);
                        }
                    }
                    active.fetch_sub(1, Ordering::AcqRel);
                    holding_active = false;
                    if guard.queue.is_empty() && active.load(Ordering::Acquire) == 0 {
                        guard.done = true;
                    }
                    cvar.notify_all();
                }
            }));

            if outcome.is_err() {
                panicked.fetch_add(1, Ordering::AcqRel);
                if holding_active {
                    active.fetch_sub(1, Ordering::AcqRel);
                }
                let (lock, cvar) = &*state;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                guard.done = true;
                cvar.notify_all();
            }
        }));
    }

    for h in handles {
        if h.join().is_err() {
            panicked_workers.fetch_add(1, Ordering::AcqRel);
        }
    }

    let panic_count = panicked_workers.load(Ordering::Acquire);
    if panic_count > 0 {
        return Err(CrawlError::WorkerPanicked { count: panic_count });
    }

    let (lock, _) = &*state;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if guard.capacity_exceeded {
        return Err(CrawlError::SlotCapacityExceeded);
    }
    let diagnostics = std::mem::take(&mut guard.diagnostics);
    let skipped_dirs = diagnostics.unexpected_skip_count();
    Ok(CrawledTree {
        root: root.to_path_buf(),
        entries: std::mem::take(&mut guard.entries),
        skipped_dirs,
        diagnostics,
    })
}

fn read_dir_fast(
    dir: &Path,
    parent_slot: u32,
    out_entries: &mut Vec<CrawledEntry>,
    out_subdirs: &mut Vec<(usize, PathBuf)>,
    out_reparse_skips: &mut Vec<PathBuf>,
) -> Result<(), CrawlSkipReason> {
    #[cfg(target_os = "windows")]
    {
        win_imp::read_dir_win32(
            dir,
            parent_slot,
            out_entries,
            out_subdirs,
            out_reparse_skips,
        )
    }
    #[cfg(not(target_os = "windows"))]
    {
        let rd = std::fs::read_dir(dir).map_err(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied => CrawlSkipReason::AccessDenied,
            std::io::ErrorKind::NotFound => CrawlSkipReason::NotFound,
            _ => CrawlSkipReason::EnumerationFailed {
                os_error: e.raw_os_error().map(|v| v as u32),
            },
        })?;
        for item_res in rd {
            let Ok(item) = item_res else {
                continue;
            };
            let name = item.file_name().to_string_lossy().into_owned();
            let Ok(ft) = item.file_type() else {
                continue;
            };
            let is_symlink = ft.is_symlink();
            let is_dir = ft.is_dir() && !is_symlink;
            let (size, mtime) = item
                .metadata()
                .map(|m| {
                    let t = m
                        .modified()
                        .ok()
                        .and_then(|st| st.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_secs().min(u32::MAX as u64) as u32);
                    (if is_dir { 0 } else { m.len() }, t)
                })
                .unwrap_or((0, 0));
            let rel_idx = out_entries.len();
            let mut flags = if is_dir { RECORD_FLAG_IS_DIR } else { 0 };
            if is_symlink {
                flags |= RECORD_FLAG_REPARSE;
                out_reparse_skips.push(dir.join(&name));
            }
            out_entries.push(CrawledEntry {
                parent_slot,
                name: name.clone(),
                size,
                mtime_unix_secs: mtime,
                flags,
            });
            if is_dir {
                out_subdirs.push((rel_idx, dir.join(name)));
            }
        }
        Ok(())
    }
}

/// Non-blocking `ReadDirectoryChangesW` watcher driven by an I/O completion port (`IOCP`).
pub struct DirectoryWatcher {
    stop_flag: Arc<AtomicBool>,
    #[cfg(target_os = "windows")]
    dir_handle_raw: usize,
    buffer_bytes: usize,
    thread: Option<JoinHandle<()>>,
}

impl DirectoryWatcher {
    /// Starts watching `root` recursively for filesystem changes with ~0% idle CPU and the default
    /// 256 KiB notification ring buffer.
    pub fn start(root: PathBuf, tx: Sender<DirectoryWatchEvent>) -> Result<Self, WatcherError> {
        Self::start_with_buffer_size(root, tx, DEFAULT_WATCHER_BUFFER_BYTES)
    }

    /// Starts watching `root` recursively with an explicit `buffer_bytes` notification buffer size
    /// (`MIN_WATCHER_BUFFER_BYTES..=MAX_WATCHER_BUFFER_BYTES`).
    pub fn start_with_buffer_size(
        root: PathBuf,
        tx: Sender<DirectoryWatchEvent>,
        buffer_bytes: usize,
    ) -> Result<Self, WatcherError> {
        if !(MIN_WATCHER_BUFFER_BYTES..=MAX_WATCHER_BUFFER_BYTES).contains(&buffer_bytes) {
            return Err(WatcherError::InvalidBufferSize {
                size: buffer_bytes,
                min: MIN_WATCHER_BUFFER_BYTES,
                max: MAX_WATCHER_BUFFER_BYTES,
            });
        }
        #[cfg(target_os = "windows")]
        {
            win_imp::start_watcher(root, tx, buffer_bytes)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (root, tx);
            Err(WatcherError::UnsupportedPlatform)
        }
    }

    /// Returns the configured notification buffer size in bytes.
    #[must_use]
    pub const fn buffer_bytes(&self) -> usize {
        self.buffer_bytes
    }

    /// Signals the background watcher thread to stop and joins it cleanly.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        #[cfg(target_os = "windows")]
        if self.dir_handle_raw != 0 {
            win_imp::cancel_handle_io(self.dir_handle_raw);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DirectoryWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use super::*;
    use std::ffi::OsString;
    use std::mem::MaybeUninit;
    use std::os::windows::ffi::OsStringExt;
    use std::ptr;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES,
        ERROR_NOTIFY_ENUM_DIR, ERROR_PATH_NOT_FOUND, GetLastError, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
        FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic,
        FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, OPEN_EXISTING,
        ReadDirectoryChangesW, WIN32_FIND_DATAW,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED,
    };

    fn map_win32_skip_reason(err: u32) -> CrawlSkipReason {
        if err == ERROR_ACCESS_DENIED {
            CrawlSkipReason::AccessDenied
        } else if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
            CrawlSkipReason::NotFound
        } else {
            CrawlSkipReason::EnumerationFailed {
                os_error: Some(err),
            }
        }
    }

    fn to_extended_pattern(dir: &Path) -> Vec<u16> {
        let s = dir.to_string_lossy();
        let trimmed = s.trim_end_matches(['\\', '/']);
        let full = if trimmed.starts_with(r"\\?\") || trimmed.starts_with(r"\\.\") {
            format!("{trimmed}\\*")
        } else if let Some(unc_tail) = trimmed.strip_prefix(r"\\") {
            format!(r"\\?\UNC\{unc_tail}\*")
        } else {
            format!(r"\\?\{trimmed}\*")
        };
        full.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn read_dir_win32(
        dir: &Path,
        parent_slot: u32,
        out_entries: &mut Vec<CrawledEntry>,
        out_subdirs: &mut Vec<(usize, PathBuf)>,
        out_reparse_skips: &mut Vec<PathBuf>,
    ) -> Result<(), CrawlSkipReason> {
        let pattern = to_extended_pattern(dir);
        let mut find_data: WIN32_FIND_DATAW = unsafe { MaybeUninit::zeroed().assume_init() };
        // SAFETY: `pattern` is NUL-terminated UTF-16 and `find_data` is valid writable memory.
        let handle = unsafe {
            FindFirstFileExW(
                pattern.as_ptr(),
                FindExInfoBasic,
                (&raw mut find_data).cast(),
                FindExSearchNameMatch,
                ptr::null(),
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            // SAFETY: Reads thread-local Win32 error code immediately after failed call.
            let err = unsafe { GetLastError() };
            if err == ERROR_NO_MORE_FILES {
                return Ok(());
            }
            return Err(map_win32_skip_reason(err));
        }

        let mut enum_err: Option<u32> = None;
        loop {
            let name_len = find_data
                .cFileName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(find_data.cFileName.len());
            let slice = &find_data.cFileName[..name_len];

            let is_dot = slice == [b'.' as u16] || slice == [b'.' as u16, b'.' as u16];
            if !is_dot && name_len > 0 {
                let name = OsString::from_wide(slice).to_string_lossy().into_owned();
                let attrs = find_data.dwFileAttributes;
                let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
                let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;

                let mut flags = if is_dir { RECORD_FLAG_IS_DIR } else { 0 };
                if (attrs & FILE_ATTRIBUTE_HIDDEN) != 0 {
                    flags |= RECORD_FLAG_HIDDEN;
                }
                if (attrs & FILE_ATTRIBUTE_SYSTEM) != 0 {
                    flags |= RECORD_FLAG_SYSTEM;
                }
                if is_reparse {
                    flags |= RECORD_FLAG_REPARSE;
                }

                let size = if is_dir {
                    0
                } else {
                    ((find_data.nFileSizeHigh as u64) << 32) | (find_data.nFileSizeLow as u64)
                };
                let ft = ((find_data.ftLastWriteTime.dwHighDateTime as u64) << 32)
                    | (find_data.ftLastWriteTime.dwLowDateTime as u64);
                let mtime_unix_secs = ntfs_filetime_to_unix_secs(ft);

                let rel_idx = out_entries.len();
                out_entries.push(CrawledEntry {
                    parent_slot,
                    name: name.clone(),
                    size,
                    mtime_unix_secs,
                    flags,
                });

                // Never descend into symlinks/junctions to prevent infinite directory cycles.
                if is_dir {
                    if is_reparse {
                        out_reparse_skips.push(dir.join(name));
                    } else {
                        out_subdirs.push((rel_idx, dir.join(name)));
                    }
                }
            }

            // SAFETY: `handle` is an open `FindFirstFileExW` search handle.
            if unsafe { FindNextFileW(handle, &raw mut find_data) } == 0 {
                // SAFETY: Reads thread-local Win32 error code immediately after failed call.
                let err = unsafe { GetLastError() };
                if err != ERROR_NO_MORE_FILES {
                    enum_err = Some(err);
                }
                break;
            }
        }

        // SAFETY: Closes search handle opened by `FindFirstFileExW`.
        unsafe {
            let _ = FindClose(handle);
        }

        if let Some(err) = enum_err {
            Err(map_win32_skip_reason(err))
        } else {
            Ok(())
        }
    }

    pub fn cancel_handle_io(handle_raw: usize) {
        let handle = handle_raw as windows_sys::Win32::Foundation::HANDLE;
        // SAFETY: Best-effort cancellation of pending overlapped `ReadDirectoryChangesW`.
        unsafe {
            let _ = CancelIoEx(handle, ptr::null());
        }
    }

    pub fn start_watcher(
        root: PathBuf,
        tx: Sender<DirectoryWatchEvent>,
        buffer_bytes: usize,
    ) -> Result<DirectoryWatcher, WatcherError> {
        let wide: Vec<u16> = root
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: Opens directory handle for overlapped change notifications.
        let dir_handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if dir_handle == INVALID_HANDLE_VALUE {
            // SAFETY: Thread-local Win32 error code.
            let err = unsafe { GetLastError() };
            return Err(WatcherError::OpenDirectoryFailed {
                os_error: Some(err),
            });
        }

        // SAFETY: Associates `dir_handle` with a dedicated I/O completion port.
        let iocp = unsafe { CreateIoCompletionPort(dir_handle, ptr::null_mut(), 1, 1) };
        if iocp.is_null() {
            // SAFETY: Thread-local Win32 error code + cleanup of `dir_handle`.
            let err = unsafe { GetLastError() };
            unsafe {
                let _ = CloseHandle(dir_handle);
            }
            return Err(WatcherError::CreateIocpFailed {
                os_error: Some(err),
            });
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let dir_raw = dir_handle as usize;
        let iocp_raw = iocp as usize;

        let thread = thread::spawn(move || {
            let dir_h = dir_raw as windows_sys::Win32::Foundation::HANDLE;
            let iocp_h = iocp_raw as windows_sys::Win32::Foundation::HANDLE;
            let mut buf = vec![0u8; buffer_bytes];
            let notify_mask = FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_SIZE
                | FILE_NOTIFY_CHANGE_LAST_WRITE;

            while !stop_bg.load(Ordering::Acquire) {
                let mut overlapped: OVERLAPPED = unsafe { MaybeUninit::zeroed().assume_init() };
                let mut bytes_dummy = 0u32;
                // SAFETY: `dir_h` is valid overlapped handle and `buf` lives across the queued wait.
                let issued = unsafe {
                    ReadDirectoryChangesW(
                        dir_h,
                        buf.as_mut_ptr().cast(),
                        buf.len() as u32,
                        1,
                        notify_mask,
                        &raw mut bytes_dummy,
                        &raw mut overlapped,
                        None,
                    )
                };
                if issued == 0 {
                    // SAFETY: Thread-local Win32 error code.
                    let err = unsafe { GetLastError() };
                    if !stop_bg.load(Ordering::Acquire) {
                        let kind = if err == ERROR_NOTIFY_ENUM_DIR {
                            WatchEventKind::Overflow
                        } else {
                            WatchEventKind::Error
                        };
                        let _ = tx.send(DirectoryWatchEvent {
                            kind,
                            rel_path: String::new(),
                        });
                    }
                    break;
                }

                loop {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let mut transferred = 0u32;
                    let mut key = 0usize;
                    let mut ov_ptr: *mut OVERLAPPED = ptr::null_mut();
                    // SAFETY: Waits on `iocp_h` with 250 ms timeout so stop requests wake promptly.
                    let ok = unsafe {
                        GetQueuedCompletionStatus(
                            iocp_h,
                            &raw mut transferred,
                            &raw mut key,
                            &raw mut ov_ptr,
                            250,
                        )
                    };
                    if ok != 0 {
                        if transferred == 0 {
                            let _ = tx.send(DirectoryWatchEvent {
                                kind: WatchEventKind::Overflow,
                                rel_path: String::new(),
                            });
                        } else {
                            parse_notify_buffer(&buf[..transferred as usize], &tx);
                        }
                        break;
                    } else if ov_ptr.is_null() {
                        // WAIT_TIMEOUT — check stop_bg and continue waiting.
                        continue;
                    } else {
                        // Overlapped operation completed with error (e.g. overflow or cancellation).
                        if !stop_bg.load(Ordering::Acquire) {
                            // SAFETY: Thread-local Win32 error code.
                            let err = unsafe { GetLastError() };
                            let kind = if err == ERROR_NOTIFY_ENUM_DIR {
                                WatchEventKind::Overflow
                            } else {
                                WatchEventKind::Error
                            };
                            let _ = tx.send(DirectoryWatchEvent {
                                kind,
                                rel_path: String::new(),
                            });
                        }
                        break;
                    }
                }
            }

            // SAFETY: Close both Win32 handles when the watcher thread exits.
            unsafe {
                let _ = CancelIoEx(dir_h, ptr::null());
                let _ = CloseHandle(iocp_h);
                let _ = CloseHandle(dir_h);
            }
        });

        Ok(DirectoryWatcher {
            stop_flag,
            dir_handle_raw: dir_raw,
            buffer_bytes,
            thread: Some(thread),
        })
    }

    fn parse_notify_buffer(buf: &[u8], tx: &Sender<DirectoryWatchEvent>) {
        let mut off = 0usize;
        while off + 12 <= buf.len() {
            // SAFETY: Bounds checked; `read_unaligned` handles arbitrary offsets.
            let info = unsafe {
                ptr::read_unaligned(buf[off..].as_ptr().cast::<FILE_NOTIFY_INFORMATION>())
            };
            let name_bytes = info.FileNameLength as usize;
            let name_start = off + 12;
            if name_start + name_bytes <= buf.len() {
                let units: Vec<u16> = buf[name_start..name_start + name_bytes]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let rel_path = OsString::from_wide(&units).to_string_lossy().into_owned();
                let kind = match info.Action {
                    FILE_ACTION_ADDED => WatchEventKind::Added,
                    FILE_ACTION_REMOVED => WatchEventKind::Removed,
                    FILE_ACTION_MODIFIED => WatchEventKind::Modified,
                    FILE_ACTION_RENAMED_OLD_NAME => WatchEventKind::RenamedOld,
                    FILE_ACTION_RENAMED_NEW_NAME => WatchEventKind::RenamedNew,
                    _ => WatchEventKind::Modified,
                };
                if tx.send(DirectoryWatchEvent { kind, rel_path }).is_err() {
                    return;
                }
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            off += info.NextEntryOffset as usize;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_crawler_indexes_workspace_crates_dir_completely() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let tree = crawl_directory_parallel(&manifest_dir, 4).expect("crawl should succeed");
        assert_eq!(tree.completeness(), CrawlCompleteness::Complete);
        assert_eq!(tree.skipped_dirs, 0);
        assert!(tree.entries.iter().any(|e| e.name == "Cargo.toml"));
        assert!(tree.entries.iter().any(|e| e.name == "fs_crawl.rs"));
    }

    #[test]
    fn crawler_reports_missing_root_and_partial_diagnostics_explicitly() {
        let missing = std::env::temp_dir().join("kanso_definitely_missing_crawl_root_991823");
        assert!(matches!(
            crawl_directory_parallel(&missing, 2),
            Err(CrawlError::RootNotFound)
        ));

        // Verify diagnostics distinguish intentional reparse skips from unexpected failures
        let mut diag = CrawlDiagnostics::default();
        diag.record_skip(CrawlSkipReason::ReparsePointSkipped, Path::new("symlink_dir"));
        assert_eq!(diag.completeness(), CrawlCompleteness::Complete);
        assert_eq!(diag.skipped_reparse_points, 1);

        diag.record_skip(CrawlSkipReason::AccessDenied, Path::new("System Volume Information"));
        assert_eq!(diag.completeness(), CrawlCompleteness::Partial);
        assert_eq!(diag.unexpected_skip_count(), 1);
        assert_eq!(diag.skipped_access_denied, 1);

        diag.record_skip(CrawlSkipReason::NotFound, Path::new("vanished_tmp"));
        assert_eq!(diag.unexpected_skip_count(), 2);
        assert_eq!(diag.skipped_not_found, 1);
    }

    #[test]
    fn read_dir_fast_reports_vanished_directory_as_not_found() {
        let missing = std::env::temp_dir().join("kanso_vanished_subdir_99812");
        let mut entries = Vec::new();
        let mut subdirs = Vec::new();
        let mut reparse = Vec::new();
        let err = read_dir_fast(&missing, 0, &mut entries, &mut subdirs, &mut reparse)
            .expect_err("missing dir must return NotFound");
        assert_eq!(err, CrawlSkipReason::NotFound);
    }

    #[test]
    fn watcher_validates_buffer_size_bounds() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let root = std::env::temp_dir();
        assert!(matches!(
            DirectoryWatcher::start_with_buffer_size(root.clone(), tx.clone(), 512),
            Err(WatcherError::InvalidBufferSize { .. })
        ));
        assert!(matches!(
            DirectoryWatcher::start_with_buffer_size(root, tx, MAX_WATCHER_BUFFER_BYTES + 1),
            Err(WatcherError::InvalidBufferSize { .. })
        ));
    }
}

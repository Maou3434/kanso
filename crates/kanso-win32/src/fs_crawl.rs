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
    #[error("crawl cancelled before completion")]
    Cancelled,
    #[error("crawl worker panicked ({count} worker(s) failed)")]
    WorkerPanicked { count: usize },
    #[error("crawl exceeded u32 entry slot capacity")]
    SlotCapacityExceeded,
    #[error("crawl I/O failure: {0}")]
    Io(String),
}

impl CrawlError {
    /// Returns `true` when retrying the crawl may succeed cleanly.
    #[must_use]
    pub const fn is_recoverable(&self) -> bool {
        matches!(
            self,
            Self::Cancelled | Self::Io(_) | Self::WorkerPanicked { .. }
        )
    }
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
    #[error("failed to spawn watcher thread: {0}")]
    SpawnThreadFailed(String),
}

impl WatcherError {
    /// Returns `true` when retrying watcher startup may succeed cleanly.
    #[must_use]
    pub const fn is_recoverable(&self) -> bool {
        matches!(
            self,
            Self::OpenDirectoryFailed { .. }
                | Self::CreateIocpFailed { .. }
                | Self::SpawnThreadFailed(_)
        )
    }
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

/// Compact 24-byte directory entry referencing UTF-8 name bytes inside [`CompactCrawledTree::name_slab`]
/// (zero per-entry heap `String` allocation).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactCrawledEntry {
    pub parent_slot: u32,
    pub name_offset: u32,
    pub name_len: u16,
    pub flags: u16,
    pub mtime_unix_secs: u32,
    pub size: u64,
}

/// Flat slab-backed directory tree emitted by [`crawl_directory_compact_cancellable`].
#[derive(Clone, Debug)]
pub struct CompactCrawledTree {
    pub root: PathBuf,
    pub name_slab: Vec<u8>,
    pub entries: Vec<CompactCrawledEntry>,
    pub skipped_dirs: usize,
    pub diagnostics: CrawlDiagnostics,
}

impl CompactCrawledTree {
    /// Returns the UTF-8 filename slice referenced by `entry`.
    #[inline]
    #[must_use]
    pub fn name_at(&self, entry: &CompactCrawledEntry) -> &str {
        let start = entry.name_offset as usize;
        let end = start.saturating_add(entry.name_len as usize);
        std::str::from_utf8(&self.name_slab[start..end]).unwrap_or("")
    }

    /// Returns total heap bytes owned by `entries` and `name_slab` (excluding allocator overhead).
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<CompactCrawledEntry>()
            + self.name_slab.capacity()
    }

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
pub fn crawl_directory_parallel(
    root: &Path,
    num_threads: usize,
) -> Result<CrawledTree, CrawlError> {
    let never_cancel = AtomicBool::new(false);
    crawl_directory_parallel_cancellable(root, num_threads, &never_cancel, &[])
}

/// Crawls `root` in parallel with cooperative cancellation (`cancel`) and optional lowercase
/// directory leaf names (`skip_dir_names`) excluded from recursive descent without being counted
/// as unexpected errors.
pub fn crawl_directory_parallel_cancellable(
    root: &Path,
    num_threads: usize,
    cancel: &AtomicBool,
    skip_dir_names: &[&str],
) -> Result<CrawledTree, CrawlError> {
    if cancel.load(Ordering::Acquire) {
        return Err(CrawlError::Cancelled);
    }
    if !root.exists() {
        return Err(CrawlError::RootNotFound);
    }
    let worker_count = num_threads.clamp(1, 32);
    let skip_set: Arc<Vec<String>> = Arc::new(
        skip_dir_names
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect(),
    );

    struct PendingDir {
        parent_slot: u32,
        path: PathBuf,
    }

    struct SharedState {
        queue: Vec<PendingDir>,
        entries: Vec<CrawledEntry>,
        diagnostics: CrawlDiagnostics,
        capacity_exceeded: bool,
        cancelled: bool,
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
            cancelled: false,
            done: false,
        }),
        Condvar::new(),
    ));
    let active_workers = Arc::new(AtomicUsize::new(0));
    let panicked_workers = Arc::new(AtomicUsize::new(0));

    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let state = Arc::clone(&state);
            let active = Arc::clone(&active_workers);
            let panicked = Arc::clone(&panicked_workers);
            let skip_set = Arc::clone(&skip_set);
            let spawn_res = thread::Builder::new()
                .name("kanso-fs-crawl".to_owned())
                .spawn_scoped(scope, move || {
                    let mut local_entries: Vec<CrawledEntry> = Vec::with_capacity(256);
                    let mut local_subdirs: Vec<(usize, PathBuf)> = Vec::with_capacity(32);
                    let mut local_reparse_skips: Vec<PathBuf> = Vec::new();
                    let mut holding_active = false;

                    let outcome = catch_unwind(AssertUnwindSafe(|| {
                        loop {
                            let task = {
                                let (lock, cvar) = &*state;
                                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                                loop {
                                    if cancel.load(Ordering::Acquire) {
                                        guard.cancelled = true;
                                        guard.done = true;
                                        cvar.notify_all();
                                        break None;
                                    }
                                    if guard.capacity_exceeded || guard.cancelled {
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
                                cancel,
                                &skip_set,
                                &mut local_entries,
                                &mut local_subdirs,
                                &mut local_reparse_skips,
                            );

                            {
                                let (lock, cvar) = &*state;
                                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                                if cancel.load(Ordering::Acquire) {
                                    guard.cancelled = true;
                                    guard.done = true;
                                    active.fetch_sub(1, Ordering::AcqRel);
                                    holding_active = false;
                                    cvar.notify_all();
                                    break;
                                }
                                for rp in local_reparse_skips.drain(..) {
                                    guard
                                        .diagnostics
                                        .record_skip(CrawlSkipReason::ReparsePointSkipped, &rp);
                                }
                                let mut pushed_subdirs = 0usize;
                                match read_res {
                                    Ok(false) => {
                                        guard.cancelled = true;
                                        guard.done = true;
                                    }
                                    Ok(true) => {
                                        let base_slot = guard.entries.len();
                                        let new_total =
                                            base_slot.saturating_add(local_entries.len());
                                        if u32::try_from(new_total).is_err()
                                            || new_total >= u32::MAX as usize
                                        {
                                            guard.capacity_exceeded = true;
                                            guard.done = true;
                                        } else {
                                            guard.entries.append(&mut local_entries);
                                            pushed_subdirs = local_subdirs.len();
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
                                if guard.done
                                    || guard.capacity_exceeded
                                    || guard.cancelled
                                    || pushed_subdirs > 1
                                {
                                    cvar.notify_all();
                                } else if pushed_subdirs == 1 {
                                    cvar.notify_one();
                                }
                            }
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
                });
            match spawn_res {
                Ok(h) => handles.push(h),
                Err(e) if handles.is_empty() => return Err(CrawlError::Io(e.to_string())),
                Err(_) => break,
            }
        }

        for h in handles {
            if h.join().is_err() {
                panicked_workers.fetch_add(1, Ordering::AcqRel);
            }
        }
        Ok(())
    })?;

    let panic_count = panicked_workers.load(Ordering::Acquire);
    if panic_count > 0 {
        return Err(CrawlError::WorkerPanicked { count: panic_count });
    }

    let (lock, _) = &*state;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if guard.cancelled || cancel.load(Ordering::Acquire) {
        return Err(CrawlError::Cancelled);
    }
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

/// Crawls `root` in parallel using a flat UTF-8 `name_slab` and 24-byte [`CompactCrawledEntry`]
/// records (avoiding per-entry heap `String` allocations across 1M+ file trees).
pub fn crawl_directory_compact_cancellable(
    root: &Path,
    num_threads: usize,
    cancel: &AtomicBool,
    skip_dir_names: &[&str],
) -> Result<CompactCrawledTree, CrawlError> {
    if cancel.load(Ordering::Acquire) {
        return Err(CrawlError::Cancelled);
    }
    if !root.exists() {
        return Err(CrawlError::RootNotFound);
    }
    let worker_count = num_threads.clamp(1, 32);
    let skip_set: Arc<Vec<String>> = Arc::new(
        skip_dir_names
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect(),
    );

    struct PendingDir {
        parent_slot: u32,
        path: PathBuf,
    }

    struct SharedState {
        queue: Vec<PendingDir>,
        name_slab: Vec<u8>,
        entries: Vec<CompactCrawledEntry>,
        diagnostics: CrawlDiagnostics,
        capacity_exceeded: bool,
        cancelled: bool,
        done: bool,
    }

    let root_name = root
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_owned();
    let root_bytes = root_name.as_bytes();
    let root_name_len =
        u16::try_from(root_bytes.len()).map_err(|_| CrawlError::SlotCapacityExceeded)?;

    let state = Arc::new((
        Mutex::new(SharedState {
            queue: vec![PendingDir {
                parent_slot: 0,
                path: root.to_path_buf(),
            }],
            name_slab: root_bytes.to_vec(),
            entries: vec![CompactCrawledEntry {
                parent_slot: u32::MAX,
                name_offset: 0,
                name_len: root_name_len,
                flags: RECORD_FLAG_IS_DIR,
                mtime_unix_secs: 0,
                size: 0,
            }],
            diagnostics: CrawlDiagnostics::default(),
            capacity_exceeded: false,
            cancelled: false,
            done: false,
        }),
        Condvar::new(),
    ));
    let active_workers = Arc::new(AtomicUsize::new(0));
    let panicked_workers = Arc::new(AtomicUsize::new(0));

    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let state = Arc::clone(&state);
            let active = Arc::clone(&active_workers);
            let panicked = Arc::clone(&panicked_workers);
            let skip_set = Arc::clone(&skip_set);
            let spawn_res = thread::Builder::new()
                .name("kanso-fs-crawl".to_owned())
                .spawn_scoped(scope, move || {
                    let mut local_entries: Vec<CompactCrawledEntry> = Vec::with_capacity(256);
                    let mut local_slab: Vec<u8> = Vec::with_capacity(4096);
                    let mut local_subdirs: Vec<(usize, PathBuf)> = Vec::with_capacity(32);
                    let mut local_reparse_skips: Vec<PathBuf> = Vec::new();
                    let mut holding_active = false;

                    let outcome = catch_unwind(AssertUnwindSafe(|| {
                        loop {
                            let task = {
                                let (lock, cvar) = &*state;
                                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                                loop {
                                    if cancel.load(Ordering::Acquire) {
                                        guard.cancelled = true;
                                        guard.done = true;
                                        cvar.notify_all();
                                        break None;
                                    }
                                    if guard.capacity_exceeded || guard.cancelled {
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
                            local_slab.clear();
                            local_subdirs.clear();
                            local_reparse_skips.clear();
                            let read_res = read_dir_compact(
                                &dir.path,
                                dir.parent_slot,
                                cancel,
                                &skip_set,
                                &mut local_entries,
                                &mut local_slab,
                                &mut local_subdirs,
                                &mut local_reparse_skips,
                            );

                            {
                                let (lock, cvar) = &*state;
                                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                                if cancel.load(Ordering::Acquire) {
                                    guard.cancelled = true;
                                    guard.done = true;
                                    active.fetch_sub(1, Ordering::AcqRel);
                                    holding_active = false;
                                    cvar.notify_all();
                                    break;
                                }
                                for rp in local_reparse_skips.drain(..) {
                                    guard
                                        .diagnostics
                                        .record_skip(CrawlSkipReason::ReparsePointSkipped, &rp);
                                }
                                let mut pushed_subdirs = 0usize;
                                match read_res {
                                    Ok(false) => {
                                        guard.cancelled = true;
                                        guard.done = true;
                                    }
                                    Ok(true) => {
                                        let base_slot = guard.entries.len();
                                        let new_total =
                                            base_slot.saturating_add(local_entries.len());
                                        let slab_base = guard.name_slab.len();
                                        let new_slab = slab_base.saturating_add(local_slab.len());
                                        if u32::try_from(new_total).is_err()
                                            || new_total >= u32::MAX as usize
                                            || u32::try_from(new_slab).is_err()
                                        {
                                            guard.capacity_exceeded = true;
                                            guard.done = true;
                                        } else {
                                            let base_off = slab_base as u32;
                                            guard.name_slab.extend_from_slice(&local_slab);
                                            guard.entries.reserve(local_entries.len());
                                            for mut e in local_entries.drain(..) {
                                                e.name_offset += base_off;
                                                guard.entries.push(e);
                                            }
                                            pushed_subdirs = local_subdirs.len();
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
                                if guard.done
                                    || guard.capacity_exceeded
                                    || guard.cancelled
                                    || pushed_subdirs > 1
                                {
                                    cvar.notify_all();
                                } else if pushed_subdirs == 1 {
                                    cvar.notify_one();
                                }
                            }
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
                });
            match spawn_res {
                Ok(h) => handles.push(h),
                Err(e) if handles.is_empty() => return Err(CrawlError::Io(e.to_string())),
                Err(_) => break,
            }
        }

        for h in handles {
            if h.join().is_err() {
                panicked_workers.fetch_add(1, Ordering::AcqRel);
            }
        }
        Ok(())
    })?;

    let panic_count = panicked_workers.load(Ordering::Acquire);
    if panic_count > 0 {
        return Err(CrawlError::WorkerPanicked { count: panic_count });
    }

    let (lock, _) = &*state;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if guard.cancelled || cancel.load(Ordering::Acquire) {
        return Err(CrawlError::Cancelled);
    }
    if guard.capacity_exceeded {
        return Err(CrawlError::SlotCapacityExceeded);
    }
    let diagnostics = std::mem::take(&mut guard.diagnostics);
    let skipped_dirs = diagnostics.unexpected_skip_count();
    let mut name_slab = std::mem::take(&mut guard.name_slab);
    let mut entries = std::mem::take(&mut guard.entries);
    name_slab.shrink_to_fit();
    entries.shrink_to_fit();
    Ok(CompactCrawledTree {
        root: root.to_path_buf(),
        name_slab,
        entries,
        skipped_dirs,
        diagnostics,
    })
}

#[allow(clippy::too_many_arguments)]
fn read_dir_compact(
    dir: &Path,
    parent_slot: u32,
    cancel: &AtomicBool,
    skip_dir_names: &[String],
    out_entries: &mut Vec<CompactCrawledEntry>,
    out_slab: &mut Vec<u8>,
    out_subdirs: &mut Vec<(usize, PathBuf)>,
    out_reparse_skips: &mut Vec<PathBuf>,
) -> Result<bool, CrawlSkipReason> {
    #[cfg(target_os = "windows")]
    {
        win_imp::read_dir_win32_compact(
            dir,
            parent_slot,
            cancel,
            skip_dir_names,
            out_entries,
            out_slab,
            out_subdirs,
            out_reparse_skips,
        )
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut temp = Vec::new();
        let res = read_dir_fast(
            dir,
            parent_slot,
            cancel,
            skip_dir_names,
            &mut temp,
            out_subdirs,
            out_reparse_skips,
        )?;
        for e in temp {
            let bytes = e.name.as_bytes();
            let Ok(name_len) = u16::try_from(bytes.len()) else {
                continue;
            };
            let Ok(name_offset) = u32::try_from(out_slab.len()) else {
                continue;
            };
            out_slab.extend_from_slice(bytes);
            out_entries.push(CompactCrawledEntry {
                parent_slot: e.parent_slot,
                name_offset,
                name_len,
                flags: e.flags,
                mtime_unix_secs: e.mtime_unix_secs,
                size: e.size,
            });
        }
        Ok(res)
    }
}

fn should_skip_dir_name(name: &str, skip_dir_names: &[String]) -> bool {
    if skip_dir_names.is_empty() {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    skip_dir_names.iter().any(|s| s == &lower)
}

/// Returns `Ok(true)` when directory finished reading, `Ok(false)` when cancelled cooperatively.
fn read_dir_fast(
    dir: &Path,
    parent_slot: u32,
    cancel: &AtomicBool,
    skip_dir_names: &[String],
    out_entries: &mut Vec<CrawledEntry>,
    out_subdirs: &mut Vec<(usize, PathBuf)>,
    out_reparse_skips: &mut Vec<PathBuf>,
) -> Result<bool, CrawlSkipReason> {
    #[cfg(target_os = "windows")]
    {
        win_imp::read_dir_win32(
            dir,
            parent_slot,
            cancel,
            skip_dir_names,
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
        for (i, item_res) in rd.enumerate() {
            if (i & 255) == 0 && cancel.load(Ordering::Acquire) {
                return Ok(false);
            }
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
            if is_dir && !should_skip_dir_name(&name, skip_dir_names) {
                out_subdirs.push((rel_idx, dir.join(name)));
            }
        }
        Ok(true)
    }
}

/// Non-blocking `ReadDirectoryChangesW` watcher driven by an I/O completion port (`IOCP`).
pub struct DirectoryWatcher {
    stop_flag: Arc<AtomicBool>,
    #[cfg(target_os = "windows")]
    dir_handle: Arc<Mutex<Option<usize>>>,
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
    ///
    /// Safe and idempotent to call multiple times (including automatically from `Drop`).
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        #[cfg(target_os = "windows")]
        {
            let guard = self.dir_handle.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(raw) = *guard {
                win_imp::cancel_handle_io(raw);
            }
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

/// Multiplexed `ReadDirectoryChangesW` watcher monitoring multiple root directories on **one**
/// IOCP handle and **one** background thread (vs. 1 thread + 256 KiB buffer per root).
pub struct MultiDirectoryWatcher {
    stop_flag: Arc<AtomicBool>,
    #[cfg(target_os = "windows")]
    dir_handles: Arc<Mutex<Vec<Option<usize>>>>,
    root_count: usize,
    buffer_bytes: usize,
    thread: Option<JoinHandle<()>>,
}

impl MultiDirectoryWatcher {
    /// Starts watching all `roots` on a single IOCP worker thread with `buffer_bytes` per root.
    ///
    /// Roots that fail to open are skipped gracefully; returns `Err` only if no root opens or
    /// buffer size validation fails.
    pub fn start(
        roots: Vec<PathBuf>,
        tx: Sender<(usize, DirectoryWatchEvent)>,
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
            win_imp::start_multi_watcher(roots, tx, buffer_bytes)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (roots, tx);
            Err(WatcherError::UnsupportedPlatform)
        }
    }

    #[must_use]
    pub const fn root_count(&self) -> usize {
        self.root_count
    }

    #[must_use]
    pub const fn buffer_bytes(&self) -> usize {
        self.buffer_bytes
    }

    /// Cancels all pending IRPs, wakes the single IOCP worker, and joins it cleanly.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        #[cfg(target_os = "windows")]
        {
            let guard = self.dir_handles.lock().unwrap_or_else(|e| e.into_inner());
            for raw_opt in guard.iter() {
                if let Some(raw) = *raw_opt {
                    win_imp::cancel_handle_io(raw);
                }
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for MultiDirectoryWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use super::*;
    use std::ffi::OsString;
    use std::mem::MaybeUninit;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::ptr;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES,
        ERROR_NOT_FOUND, ERROR_NOTIFY_ENUM_DIR, ERROR_PATH_NOT_FOUND, GetLastError,
        INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
        FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic, FindExSearchNameMatch,
        FindFirstFileExW, FindNextFileW, GetFullPathNameW, OPEN_EXISTING, ReadDirectoryChangesW,
        WIN32_FIND_DATAW,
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

    fn to_extended_wide_path(dir: &Path) -> Vec<u16> {
        let mut raw_wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
        // Resolve relative paths and normalize `/` -> `\` in UTF-16 without `to_string_lossy`
        // (preserving any unpaired UTF-16 surrogates cleanly).
        let already_prefixed =
            raw_wide.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16])
                || raw_wide.starts_with(&[b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16]);

        let resolved: Vec<u16> = if already_prefixed {
            raw_wide
        } else {
            raw_wide.push(0);
            // SAFETY: Querying required buffer length for `GetFullPathNameW` with NUL-terminated input.
            let needed =
                unsafe { GetFullPathNameW(raw_wide.as_ptr(), 0, ptr::null_mut(), ptr::null_mut()) };
            if needed > 0 {
                let mut buf = vec![0u16; needed as usize + 1];
                // SAFETY: `buf` has capacity `needed + 1` UTF-16 units.
                let written = unsafe {
                    GetFullPathNameW(
                        raw_wide.as_ptr(),
                        buf.len() as u32,
                        buf.as_mut_ptr(),
                        ptr::null_mut(),
                    )
                };
                if written > 0 && (written as usize) < buf.len() {
                    buf.truncate(written as usize);
                    buf
                } else {
                    raw_wide.pop();
                    raw_wide
                        .into_iter()
                        .map(|c| if c == b'/' as u16 { b'\\' as u16 } else { c })
                        .collect()
                }
            } else {
                raw_wide.pop();
                raw_wide
                    .into_iter()
                    .map(|c| if c == b'/' as u16 { b'\\' as u16 } else { c })
                    .collect()
            }
        };

        let mut trimmed = resolved.as_slice();
        while trimmed
            .last()
            .is_some_and(|&c| c == b'\\' as u16 || c == b'/' as u16)
        {
            trimmed = &trimmed[..trimmed.len() - 1];
        }

        let mut out = Vec::with_capacity(trimmed.len() + 12);
        let is_prefixed =
            trimmed.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16])
                || trimmed.starts_with(&[b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16]);
        if is_prefixed {
            out.extend_from_slice(trimmed);
        } else if let Some(unc_tail) = trimmed.strip_prefix(&[b'\\' as u16, b'\\' as u16]) {
            out.extend("\\\\?\\UNC\\".encode_utf16());
            out.extend_from_slice(unc_tail);
        } else {
            out.extend("\\\\?\\".encode_utf16());
            out.extend_from_slice(trimmed);
        }
        out
    }

    fn to_extended_pattern(dir: &Path) -> Vec<u16> {
        let mut out = to_extended_wide_path(dir);
        out.push(b'\\' as u16);
        out.push(b'*' as u16);
        out.push(0);
        out
    }

    pub(super) fn to_extended_wide_nul(dir: &Path) -> Vec<u16> {
        let mut out = to_extended_wide_path(dir);
        // `\\?\C:` opens the raw volume device instead of the root directory; append `\`.
        if out.last().copied() == Some(b':' as u16) {
            out.push(b'\\' as u16);
        }
        out.push(0);
        out
    }

    pub fn read_dir_win32(
        dir: &Path,
        parent_slot: u32,
        cancel: &AtomicBool,
        skip_dir_names: &[String],
        out_entries: &mut Vec<CrawledEntry>,
        out_subdirs: &mut Vec<(usize, PathBuf)>,
        out_reparse_skips: &mut Vec<PathBuf>,
    ) -> Result<bool, CrawlSkipReason> {
        let pattern = to_extended_pattern(dir);
        // SAFETY: `WIN32_FIND_DATAW` is a plain-old-data Win32 struct valid when zero-initialized.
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
                return Ok(true);
            }
            return Err(map_win32_skip_reason(err));
        }

        let mut enum_err: Option<u32> = None;
        let mut cancelled = false;
        let mut seen = 0usize;
        loop {
            if (seen & 255) == 0 && cancel.load(Ordering::Acquire) {
                cancelled = true;
                break;
            }
            seen += 1;

            let name_len = find_data
                .cFileName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(find_data.cFileName.len());
            let slice = &find_data.cFileName[..name_len];

            let is_dot = slice == [b'.' as u16] || slice == [b'.' as u16, b'.' as u16];
            if !is_dot && name_len > 0 {
                let os_name = OsString::from_wide(slice);
                let name = os_name.to_string_lossy().into_owned();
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

                // Never descend into symlinks/junctions to prevent infinite directory cycles,
                // and skip configured noise directory leaf names cleanly.
                if is_dir {
                    if is_reparse {
                        out_reparse_skips.push(dir.join(&os_name));
                    } else if !should_skip_dir_name(&name, skip_dir_names) {
                        out_subdirs.push((rel_idx, dir.join(&os_name)));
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

        if cancelled {
            Ok(false)
        } else if let Some(err) = enum_err {
            Err(map_win32_skip_reason(err))
        } else {
            Ok(true)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn read_dir_win32_compact(
        dir: &Path,
        parent_slot: u32,
        cancel: &AtomicBool,
        skip_dir_names: &[String],
        out_entries: &mut Vec<CompactCrawledEntry>,
        out_slab: &mut Vec<u8>,
        out_subdirs: &mut Vec<(usize, PathBuf)>,
        out_reparse_skips: &mut Vec<PathBuf>,
    ) -> Result<bool, CrawlSkipReason> {
        let pattern = to_extended_pattern(dir);
        // SAFETY: `WIN32_FIND_DATAW` is a POD Win32 struct valid when zero-initialized.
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
            // SAFETY: Thread-local Win32 error code immediately after failed call.
            let err = unsafe { GetLastError() };
            if err == ERROR_NO_MORE_FILES {
                return Ok(true);
            }
            return Err(map_win32_skip_reason(err));
        }

        let mut enum_err: Option<u32> = None;
        let mut cancelled = false;
        let mut seen = 0usize;
        let mut name_scratch = String::with_capacity(64);
        loop {
            if (seen & 255) == 0 && cancel.load(Ordering::Acquire) {
                cancelled = true;
                break;
            }
            seen += 1;

            let name_len_u16 = find_data
                .cFileName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(find_data.cFileName.len());
            let slice = &find_data.cFileName[..name_len_u16];
            let is_dot = slice == [b'.' as u16] || slice == [b'.' as u16, b'.' as u16];
            if !is_dot && name_len_u16 > 0 {
                name_scratch.clear();
                for ch in std::char::decode_utf16(slice.iter().copied()) {
                    name_scratch.push(ch.unwrap_or(std::char::REPLACEMENT_CHARACTER));
                }
                let bytes = name_scratch.as_bytes();
                if let (Ok(name_offset), Ok(name_len)) =
                    (u32::try_from(out_slab.len()), u16::try_from(bytes.len()))
                {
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
                    out_slab.extend_from_slice(bytes);
                    out_entries.push(CompactCrawledEntry {
                        parent_slot,
                        name_offset,
                        name_len,
                        flags,
                        mtime_unix_secs,
                        size,
                    });

                    if is_dir {
                        let os_name = OsString::from_wide(slice);
                        if is_reparse {
                            out_reparse_skips.push(dir.join(&os_name));
                        } else if !should_skip_dir_name(&name_scratch, skip_dir_names) {
                            out_subdirs.push((rel_idx, dir.join(&os_name)));
                        }
                    }
                }
            }

            // SAFETY: `handle` is an open `FindFirstFileExW` search handle.
            if unsafe { FindNextFileW(handle, &raw mut find_data) } == 0 {
                // SAFETY: Thread-local Win32 error code immediately after failed call.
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

        if cancelled {
            Ok(false)
        } else if let Some(err) = enum_err {
            Err(map_win32_skip_reason(err))
        } else {
            Ok(true)
        }
    }

    pub fn cancel_handle_io(handle_raw: usize) {
        let handle = handle_raw as windows_sys::Win32::Foundation::HANDLE;
        // SAFETY: Caller holds the `dir_handle` mutex guaranteeing `handle` is still open
        // and has not yet been closed by the watcher worker thread.
        unsafe {
            let _ = CancelIoEx(handle, ptr::null());
        }
    }

    pub(super) fn drain_pending_irp(
        dir_h: windows_sys::Win32::Foundation::HANDLE,
        iocp_h: windows_sys::Win32::Foundation::HANDLE,
        overlapped: &mut OVERLAPPED,
    ) {
        // SAFETY: `dir_h` is owned exclusively by this worker until after draining, and
        // `overlapped` remains at its stable heap address until its completion packet arrives.
        let cancel_ok = unsafe { CancelIoEx(dir_h, (&raw mut *overlapped).cast()) };
        if cancel_ok == 0 {
            // SAFETY: Thread-local Win32 error code immediately after failed `CancelIoEx`.
            let err = unsafe { GetLastError() };
            if err == ERROR_NOT_FOUND {
                let mut transferred = 0u32;
                let mut key = 0usize;
                let mut ov_ptr: *mut OVERLAPPED = ptr::null_mut();
                // SAFETY: Non-blocking drain in case the IRP completion packet was already queued.
                let _ = unsafe {
                    GetQueuedCompletionStatus(
                        iocp_h,
                        &raw mut transferred,
                        &raw mut key,
                        &raw mut ov_ptr,
                        0,
                    )
                };
                return;
            }
        }
        for _ in 0..40 {
            let mut transferred = 0u32;
            let mut key = 0usize;
            let mut ov_ptr: *mut OVERLAPPED = ptr::null_mut();
            // SAFETY: `iocp_h` is open and both `overlapped` and the watcher buffer outlive
            // this wait until a completion packet referencing the IRP is dequeued.
            let ok = unsafe {
                GetQueuedCompletionStatus(
                    iocp_h,
                    &raw mut transferred,
                    &raw mut key,
                    &raw mut ov_ptr,
                    250,
                )
            };
            if !ov_ptr.is_null() {
                return;
            }
            if ok == 0 {
                // SAFETY: Thread-local Win32 error code immediately after failed GQCS.
                let err = unsafe { GetLastError() };
                if err != WAIT_TIMEOUT {
                    return;
                }
            }
            // SAFETY: Re-issue cancellation in case of a kernel-side race while still pending.
            let retry_ok = unsafe { CancelIoEx(dir_h, (&raw mut *overlapped).cast()) };
            if retry_ok == 0 {
                // SAFETY: Thread-local Win32 error code immediately after failed `CancelIoEx`.
                if unsafe { GetLastError() } == ERROR_NOT_FOUND {
                    return;
                }
            }
        }
    }

    pub fn start_watcher(
        root: PathBuf,
        tx: Sender<DirectoryWatchEvent>,
        buffer_bytes: usize,
    ) -> Result<DirectoryWatcher, WatcherError> {
        let wide = to_extended_wide_nul(&root);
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
        let dir_handle_slot = Arc::new(Mutex::new(Some(dir_raw)));
        let dir_handle_bg = Arc::clone(&dir_handle_slot);
        let (armed_tx, armed_rx) = std::sync::mpsc::sync_channel::<()>(1);

        let thread = match thread::Builder::new()
            .name("kanso-dir-watcher".to_owned())
            .spawn(move || {
                let mut armed_tx = Some(armed_tx);
                let dir_h = dir_raw as windows_sys::Win32::Foundation::HANDLE;
                let iocp_h = iocp_raw as windows_sys::Win32::Foundation::HANDLE;
                // `ReadDirectoryChangesW` requires a DWORD-aligned (4-byte-aligned) notification buffer.
                let word_count = buffer_bytes.div_ceil(4);
                let mut buf = vec![0u32; word_count];
                let buf_byte_len = buf.len() * std::mem::size_of::<u32>();
                // Heap-allocate `OVERLAPPED` outside the loop so its address stays stable and
                // alive until any pending overlapped IRP has been cancelled and drained.
                // SAFETY: `OVERLAPPED` is a POD Win32 struct where all-zeroes is valid.
                let mut overlapped =
                    Box::new(unsafe { MaybeUninit::<OVERLAPPED>::zeroed().assume_init() });
                let mut irp_pending = false;
                let notify_mask = FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE;

                'outer: while !stop_bg.load(Ordering::Acquire) {
                    // SAFETY: `irp_pending` is false here, so zeroing `overlapped` cannot race with kernel I/O.
                    *overlapped = unsafe { MaybeUninit::<OVERLAPPED>::zeroed().assume_init() };
                    let mut bytes_dummy = 0u32;
                    let issued = {
                        let guard = dir_handle_bg.lock().unwrap_or_else(|e| e.into_inner());
                        if stop_bg.load(Ordering::Acquire) || guard.is_none() {
                            break 'outer;
                        }
                        // SAFETY: `dir_h` is valid while `guard` holds `Some`, and both `buf`
                        // (4-byte aligned `Vec<u32>`) and `overlapped` outlive the IRP until dequeued.
                        unsafe {
                            ReadDirectoryChangesW(
                                dir_h,
                                buf.as_mut_ptr().cast(),
                                buf_byte_len as u32,
                                1,
                                notify_mask,
                                &raw mut bytes_dummy,
                                (&raw mut *overlapped).cast(),
                                None,
                            )
                        }
                    };
                    if issued == 0 {
                        if let Some(tx_ready) = armed_tx.take() {
                            let _ = tx_ready.send(());
                        }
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
                        break 'outer;
                    }
                    irp_pending = true;
                    if let Some(tx_ready) = armed_tx.take() {
                        let _ = tx_ready.send(());
                    }

                    loop {
                        if stop_bg.load(Ordering::Acquire) {
                            break 'outer;
                        }
                        let mut transferred = 0u32;
                        let mut key = 0usize;
                        let mut ov_ptr: *mut OVERLAPPED = ptr::null_mut();
                        // SAFETY: Waits on `iocp_h` with 250 ms timeout so stop requests wake promptly;
                        // `buf` and `overlapped` stay alive across the wait.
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
                            irp_pending = false;
                            if transferred == 0 {
                                if tx
                                    .send(DirectoryWatchEvent {
                                        kind: WatchEventKind::Overflow,
                                        rel_path: String::new(),
                                    })
                                    .is_err()
                                {
                                    break 'outer;
                                }
                            } else {
                                let valid_len = (transferred as usize).min(buf_byte_len);
                                // SAFETY: `buf` is an initialized `Vec<u32>` of `buf_byte_len` bytes
                                // and no IRP is pending after GQCS returned completion.
                                let raw = unsafe {
                                    std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), valid_len)
                                };
                                if !parse_notify_buffer(raw, &tx) {
                                    break 'outer;
                                }
                            }
                            break;
                        } else if ov_ptr.is_null() {
                            // SAFETY: Thread-local Win32 error code immediately after failed GQCS.
                            let err = unsafe { GetLastError() };
                            if err == WAIT_TIMEOUT {
                                continue;
                            }
                            if !stop_bg.load(Ordering::Acquire) {
                                let _ = tx.send(DirectoryWatchEvent {
                                    kind: WatchEventKind::Error,
                                    rel_path: String::new(),
                                });
                            }
                            break 'outer;
                        } else {
                            // Overlapped operation completed with error (e.g. overflow, cancellation, or fatal I/O).
                            irp_pending = false;
                            if stop_bg.load(Ordering::Acquire) {
                                break 'outer;
                            }
                            // SAFETY: Thread-local Win32 error code immediately after failed GQCS.
                            let err = unsafe { GetLastError() };
                            if err == ERROR_NOTIFY_ENUM_DIR {
                                if tx
                                    .send(DirectoryWatchEvent {
                                        kind: WatchEventKind::Overflow,
                                        rel_path: String::new(),
                                    })
                                    .is_err()
                                {
                                    break 'outer;
                                }
                                break;
                            } else {
                                let _ = tx.send(DirectoryWatchEvent {
                                    kind: WatchEventKind::Error,
                                    rel_path: String::new(),
                                });
                                break 'outer;
                            }
                        }
                    }
                }

                if irp_pending {
                    drain_pending_irp(dir_h, iocp_h, &mut overlapped);
                }

                // Clear the shared handle under the mutex BEFORE closing `dir_h` so concurrent or
                // subsequent `stop()` calls never invoke `CancelIoEx` on a closed/recycled handle.
                {
                    let mut guard = dir_handle_bg.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = None;
                }

                drop(overlapped);
                drop(buf);
                // SAFETY: No overlapped IRP is pending and `dir_handle_bg` is `None`, so this
                // thread exclusively owns both handles.
                unsafe {
                    let _ = CloseHandle(iocp_h);
                    let _ = CloseHandle(dir_h);
                }
            }) {
            Ok(h) => h,
            Err(e) => {
                // SAFETY: Spawn failed before the worker took ownership of `iocp` and `dir_handle`.
                unsafe {
                    let _ = CloseHandle(iocp);
                    let _ = CloseHandle(dir_handle);
                }
                return Err(WatcherError::SpawnThreadFailed(e.to_string()));
            }
        };

        // Wait until the worker thread has armed its initial ReadDirectoryChangesW IRP
        // so callers never lose filesystem events created immediately after `start()` returns.
        let _ = armed_rx.recv_timeout(std::time::Duration::from_secs(2));

        Ok(DirectoryWatcher {
            stop_flag,
            dir_handle: dir_handle_slot,
            buffer_bytes,
            thread: Some(thread),
        })
    }

    pub fn start_multi_watcher(
        roots: Vec<PathBuf>,
        tx: Sender<(usize, DirectoryWatchEvent)>,
        buffer_bytes: usize,
    ) -> Result<MultiDirectoryWatcher, WatcherError> {
        struct SlotInit {
            root_idx: usize,
            dir_raw: usize,
            buf: Vec<u32>,
        }

        let mut iocp: windows_sys::Win32::Foundation::HANDLE = ptr::null_mut();
        let mut slot_inits: Vec<SlotInit> = Vec::with_capacity(roots.len());
        let word_count = buffer_bytes.div_ceil(4);

        for (idx, root) in roots.into_iter().enumerate() {
            let wide = to_extended_wide_nul(&root);
            // SAFETY: Opens directory handle for overlapped change notifications.
            let dir_h = unsafe {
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
            if dir_h == INVALID_HANDLE_VALUE {
                continue;
            }
            let key = idx + 1;
            // SAFETY: Creates or reuses a single IOCP handle across all opened directory handles.
            let port = unsafe { CreateIoCompletionPort(dir_h, iocp, key, 1) };
            if port.is_null() {
                unsafe {
                    let _ = CloseHandle(dir_h);
                }
                continue;
            }
            iocp = port;
            slot_inits.push(SlotInit {
                root_idx: idx,
                dir_raw: dir_h as usize,
                buf: vec![0u32; word_count],
            });
        }

        if slot_inits.is_empty() || iocp.is_null() {
            return Err(WatcherError::OpenDirectoryFailed { os_error: None });
        }

        let root_count = slot_inits.len();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let iocp_raw = iocp as usize;
        let dir_handles = Arc::new(Mutex::new(
            slot_inits
                .iter()
                .map(|s| Some(s.dir_raw))
                .collect::<Vec<_>>(),
        ));
        let handles_bg = Arc::clone(&dir_handles);
        let (armed_tx, armed_rx) = std::sync::mpsc::sync_channel::<()>(1);

        let err_handles: Vec<usize> = slot_inits.iter().map(|s| s.dir_raw).collect();
        let thread = match thread::Builder::new()
            .name("kanso-dir-watcher-multi".to_owned())
            .spawn(move || {
                struct OpenedSlot {
                    root_idx: usize,
                    dir_raw: usize,
                    buf: Vec<u32>,
                    overlapped: Box<OVERLAPPED>,
                    irp_pending: bool,
                }
                let mut slots: Vec<OpenedSlot> = slot_inits
                    .into_iter()
                    .map(|init| OpenedSlot {
                        root_idx: init.root_idx,
                        dir_raw: init.dir_raw,
                        buf: init.buf,
                        // SAFETY: `OVERLAPPED` is a POD Win32 struct valid when zeroed.
                        overlapped: Box::new(unsafe {
                            MaybeUninit::<OVERLAPPED>::zeroed().assume_init()
                        }),
                        irp_pending: false,
                    })
                    .collect();
                let iocp_h = iocp_raw as windows_sys::Win32::Foundation::HANDLE;
                let notify_mask = FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE;

                let issue_slot = |slot: &mut OpenedSlot, handles: &Mutex<Vec<Option<usize>>>| {
                    // SAFETY: `slot.irp_pending` is false here so zeroing `overlapped` is safe.
                    *slot.overlapped = unsafe { MaybeUninit::<OVERLAPPED>::zeroed().assume_init() };
                    let mut dummy = 0u32;
                    let dir_h = slot.dir_raw as windows_sys::Win32::Foundation::HANDLE;
                    let guard = handles.lock().unwrap_or_else(|e| e.into_inner());
                    if stop_bg.load(Ordering::Acquire) || guard.iter().all(Option::is_none) {
                        return false;
                    }
                    let buf_byte_len = slot.buf.len() * std::mem::size_of::<u32>();
                    // SAFETY: `dir_h` is valid and both `slot.buf` and `slot.overlapped` stay pinned
                    // at stable heap addresses until completion is dequeued from `iocp_h`.
                    let ok = unsafe {
                        ReadDirectoryChangesW(
                            dir_h,
                            slot.buf.as_mut_ptr().cast(),
                            buf_byte_len as u32,
                            1,
                            notify_mask,
                            &raw mut dummy,
                            (&raw mut *slot.overlapped).cast(),
                            None,
                        )
                    };
                    if ok != 0 {
                        slot.irp_pending = true;
                        true
                    } else {
                        false
                    }
                };

                let mut active = 0usize;
                for slot in &mut slots {
                    if issue_slot(slot, &handles_bg) {
                        active += 1;
                    } else if !stop_bg.load(Ordering::Acquire) {
                        let err = unsafe { GetLastError() };
                        let kind = if err == ERROR_NOTIFY_ENUM_DIR {
                            WatchEventKind::Overflow
                        } else {
                            WatchEventKind::Error
                        };
                        let _ = tx.send((
                            slot.root_idx,
                            DirectoryWatchEvent {
                                kind,
                                rel_path: String::new(),
                            },
                        ));
                    }
                }
                let _ = armed_tx.send(());

                while active > 0 && !stop_bg.load(Ordering::Acquire) {
                    let mut transferred = 0u32;
                    let mut key = 0usize;
                    let mut ov_ptr: *mut OVERLAPPED = ptr::null_mut();
                    // SAFETY: `iocp_h` is valid; waits up to 250 ms so stop requests wake promptly.
                    let ok = unsafe {
                        GetQueuedCompletionStatus(
                            iocp_h,
                            &raw mut transferred,
                            &raw mut key,
                            &raw mut ov_ptr,
                            250,
                        )
                    };
                    if ov_ptr.is_null() {
                        if ok == 0 && unsafe { GetLastError() } == WAIT_TIMEOUT {
                            continue;
                        }
                        break;
                    }
                    let Some(slot_pos) = key
                        .checked_sub(1)
                        .and_then(|rk| slots.iter().position(|s| s.root_idx == rk))
                    else {
                        continue;
                    };
                    let slot = &mut slots[slot_pos];
                    slot.irp_pending = false;

                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }

                    if ok != 0 {
                        let mut disconnected = false;
                        if transferred == 0 {
                            disconnected = tx
                                .send((
                                    slot.root_idx,
                                    DirectoryWatchEvent {
                                        kind: WatchEventKind::Overflow,
                                        rel_path: String::new(),
                                    },
                                ))
                                .is_err();
                        } else {
                            let buf_byte_len = slot.buf.len() * std::mem::size_of::<u32>();
                            let valid_len = (transferred as usize).min(buf_byte_len);
                            let raw = unsafe {
                                std::slice::from_raw_parts(
                                    slot.buf.as_ptr().cast::<u8>(),
                                    valid_len,
                                )
                            };
                            let (sub_tx, sub_rx) = std::sync::mpsc::channel();
                            let _ = parse_notify_buffer(raw, &sub_tx);
                            drop(sub_tx);
                            for ev in sub_rx {
                                if tx.send((slot.root_idx, ev)).is_err() {
                                    disconnected = true;
                                    break;
                                }
                            }
                        }
                        if disconnected {
                            break;
                        }
                        if !issue_slot(slot, &handles_bg) {
                            active = active.saturating_sub(1);
                        }
                    } else {
                        let err = unsafe { GetLastError() };
                        let kind = if err == ERROR_NOTIFY_ENUM_DIR {
                            WatchEventKind::Overflow
                        } else {
                            WatchEventKind::Error
                        };
                        if tx
                            .send((
                                slot.root_idx,
                                DirectoryWatchEvent {
                                    kind,
                                    rel_path: String::new(),
                                },
                            ))
                            .is_err()
                        {
                            break;
                        }
                        if kind == WatchEventKind::Overflow {
                            if !issue_slot(slot, &handles_bg) {
                                active = active.saturating_sub(1);
                            }
                        } else {
                            active = active.saturating_sub(1);
                        }
                    }
                }

                // Drain every still-pending IRP before clearing and closing handles.
                for slot in &mut slots {
                    if slot.irp_pending {
                        let dir_h = slot.dir_raw as windows_sys::Win32::Foundation::HANDLE;
                        drain_pending_irp(dir_h, iocp_h, &mut slot.overlapped);
                        slot.irp_pending = false;
                    }
                }
                {
                    let mut guard = handles_bg.lock().unwrap_or_else(|e| e.into_inner());
                    for entry in guard.iter_mut() {
                        *entry = None;
                    }
                }
                for slot in &slots {
                    let dir_h = slot.dir_raw as windows_sys::Win32::Foundation::HANDLE;
                    // SAFETY: All IRPs drained and shared handles cleared above.
                    unsafe {
                        let _ = CloseHandle(dir_h);
                    }
                }
                // SAFETY: All associated handles closed; closing IOCP last.
                unsafe {
                    let _ = CloseHandle(iocp_h);
                }
            }) {
            Ok(h) => h,
            Err(e) => {
                for dir_raw in err_handles {
                    let dir_h = dir_raw as windows_sys::Win32::Foundation::HANDLE;
                    unsafe {
                        let _ = CloseHandle(dir_h);
                    }
                }
                unsafe {
                    let _ = CloseHandle(iocp);
                }
                return Err(WatcherError::SpawnThreadFailed(e.to_string()));
            }
        };

        let _ = armed_rx.recv_timeout(std::time::Duration::from_secs(2));
        Ok(MultiDirectoryWatcher {
            stop_flag,
            dir_handles,
            root_count,
            buffer_bytes,
            thread: Some(thread),
        })
    }

    /// Parses raw `FILE_NOTIFY_INFORMATION` records from `buf` without `unsafe` pointer casts.
    ///
    /// Returns `false` if the receiver disconnected while sending an event.
    pub(super) fn parse_notify_buffer(buf: &[u8], tx: &Sender<DirectoryWatchEvent>) -> bool {
        let mut off = 0usize;
        while let Some(header_end) = off.checked_add(12) {
            if header_end > buf.len() {
                break;
            }
            let next_entry_offset =
                u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as usize;
            let action =
                u32::from_le_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]);
            let name_bytes =
                u32::from_le_bytes([buf[off + 8], buf[off + 9], buf[off + 10], buf[off + 11]])
                    as usize;

            let Some(name_end) = header_end.checked_add(name_bytes) else {
                break;
            };
            if name_end > buf.len() {
                break;
            }

            let units: Vec<u16> = buf[header_end..name_end]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let rel_path = OsString::from_wide(&units).to_string_lossy().into_owned();
            let kind = match action {
                FILE_ACTION_ADDED => WatchEventKind::Added,
                FILE_ACTION_REMOVED => WatchEventKind::Removed,
                FILE_ACTION_MODIFIED => WatchEventKind::Modified,
                FILE_ACTION_RENAMED_OLD_NAME => WatchEventKind::RenamedOld,
                FILE_ACTION_RENAMED_NEW_NAME => WatchEventKind::RenamedNew,
                _ => WatchEventKind::Modified,
            };
            if tx.send(DirectoryWatchEvent { kind, rel_path }).is_err() {
                return false;
            }

            if next_entry_offset == 0 {
                break;
            }
            let Some(next_off) = off.checked_add(next_entry_offset) else {
                break;
            };
            if next_off <= off || next_off > buf.len() {
                break;
            }
            off = next_off;
        }
        true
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
        diag.record_skip(
            CrawlSkipReason::ReparsePointSkipped,
            Path::new("symlink_dir"),
        );
        assert_eq!(diag.completeness(), CrawlCompleteness::Complete);
        assert_eq!(diag.skipped_reparse_points, 1);

        diag.record_skip(
            CrawlSkipReason::AccessDenied,
            Path::new("System Volume Information"),
        );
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
        let cancel = AtomicBool::new(false);
        let err = read_dir_fast(
            &missing,
            0,
            &cancel,
            &[],
            &mut entries,
            &mut subdirs,
            &mut reparse,
        )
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

    #[cfg(target_os = "windows")]
    #[test]
    fn parse_notify_buffer_handles_one_char_name_and_malformed_offsets() {
        // Exact 14-byte record: 12-byte header + 2-byte UTF-16 "a".
        let mut buf = Vec::with_capacity(14);
        buf.extend_from_slice(&0u32.to_le_bytes()); // NextEntryOffset
        buf.extend_from_slice(&1u32.to_le_bytes()); // FILE_ACTION_ADDED
        buf.extend_from_slice(&2u32.to_le_bytes()); // FileNameLength = 2 bytes
        buf.extend_from_slice(&(b'a' as u16).to_le_bytes());
        assert_eq!(buf.len(), 14);

        let (tx, rx) = std::sync::mpsc::channel();
        assert!(win_imp::parse_notify_buffer(&buf, &tx));
        let ev = rx.try_recv().expect("1-char filename event must be parsed");
        assert_eq!(ev.kind, WatchEventKind::Added);
        assert_eq!(ev.rel_path, "a");

        // Truncated header (< 12 bytes) and truncated/overflowing FileNameLength / NextEntryOffset.
        let mut bad = Vec::new();
        bad.extend_from_slice(&u32::MAX.to_le_bytes());
        bad.extend_from_slice(&1u32.to_le_bytes());
        bad.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(win_imp::parse_notify_buffer(&bad, &tx));
        assert!(rx.try_recv().is_err());

        // Chained valid entries followed by out-of-bounds NextEntryOffset.
        let mut chained = Vec::new();
        chained.extend_from_slice(&16u32.to_le_bytes()); // NextEntryOffset = 16 (aligned)
        chained.extend_from_slice(&1u32.to_le_bytes()); // Added
        chained.extend_from_slice(&2u32.to_le_bytes()); // "x"
        chained.extend_from_slice(&(b'x' as u16).to_le_bytes());
        chained.extend_from_slice(&[0, 0]); // 2 bytes alignment padding
        chained.extend_from_slice(&u32::MAX.to_le_bytes()); // Huge NextEntryOffset
        chained.extend_from_slice(&2u32.to_le_bytes()); // Removed
        chained.extend_from_slice(&2u32.to_le_bytes()); // "y"
        chained.extend_from_slice(&(b'y' as u16).to_le_bytes());
        assert!(win_imp::parse_notify_buffer(&chained, &tx));
        let first = rx.try_recv().expect("first chained entry");
        let second = rx.try_recv().expect("second chained entry");
        assert_eq!(
            (first.kind, first.rel_path.as_str()),
            (WatchEventKind::Added, "x")
        );
        assert_eq!(
            (second.kind, second.rel_path.as_str()),
            (WatchEventKind::Removed, "y")
        );

        // Receiver disconnect returns false cleanly.
        drop(rx);
        assert!(!win_imp::parse_notify_buffer(&buf, &tx));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn watcher_handles_one_char_file_and_idempotent_stop_then_drop() {
        let dir =
            std::env::temp_dir().join(format!("kanso_watcher_issue36_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = DirectoryWatcher::start(dir.clone(), tx).expect("start watcher");

        // Create a 1-character file ("a") to exercise exact 14-byte notify payloads.
        let file_a = dir.join("a");
        std::fs::write(&file_a, b"ok").expect("write 1-char file");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut saw_a = false;
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(100)) {
                if ev.rel_path.eq_ignore_ascii_case("a") {
                    saw_a = true;
                    break;
                }
            }
        }
        assert!(saw_a, "expected watcher event for 1-char file 'a'");

        // Explicit stop() followed by a second stop() and Drop must be strictly idempotent
        // and never touch a closed handle.
        watcher.stop();
        assert!(
            watcher
                .dir_handle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none(),
            "dir_handle must be cleared before CloseHandle on worker exit"
        );
        watcher.stop();
        drop(watcher);

        // Also verify worker exits cleanly when receiver drops and an event arrives.
        let (tx2, rx2) = std::sync::mpsc::channel();
        let mut watcher2 = DirectoryWatcher::start(dir.clone(), tx2).expect("start watcher2");
        drop(rx2);
        std::fs::write(dir.join("b"), b"disconnect").expect("write trigger file");
        std::thread::sleep(std::time::Duration::from_millis(100));
        watcher2.stop();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_crawler_handles_relative_and_forward_slash_paths() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fwd_path = PathBuf::from(manifest_dir.to_string_lossy().replace('\\', "/"));
        let tree_fwd = crawl_directory_parallel(&fwd_path, 2)
            .expect("crawl with forward-slash path must succeed");
        assert!(tree_fwd.entries.iter().any(|e| e.name == "Cargo.toml"));

        // Relative path "." must resolve cleanly via GetFullPathNameW instead of failing `\\?\.`.
        let tree_rel = crawl_directory_parallel(Path::new("."), 2)
            .expect("crawl with relative path '.' must succeed");
        assert!(!tree_rel.entries.is_empty());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn issue80_extended_wide_paths_preserve_drive_root_long_paths_and_surrogates() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        let drive_wide = win_imp::to_extended_wide_nul(Path::new("C:\\"));
        let drive_str = String::from_utf16_lossy(&drive_wide[..drive_wide.len() - 1]);
        assert_eq!(drive_str, r"\\?\C:\");

        // Unpaired UTF-16 surrogate must survive without U+FFFD replacement.
        let mut raw_units: Vec<u16> = r"\\?\C:\dir\".encode_utf16().collect();
        raw_units.push(0xD800);
        let os_path = PathBuf::from(OsString::from_wide(&raw_units));
        let converted = win_imp::to_extended_wide_nul(&os_path);
        assert_eq!(converted.last().copied(), Some(0));
        assert!(converted.contains(&0xD800));

        // Paths exceeding MAX_PATH (260 chars) get the `\\?\` extended-length prefix.
        let long_seg = "a".repeat(280);
        let long_path = PathBuf::from(format!(r"C:\{long_seg}"));
        let long_wide = win_imp::to_extended_wide_nul(&long_path);
        assert!(long_wide.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]));
        assert!(long_wide.len() > 280);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn issue80_watcher_handles_long_path_gt_max_path_and_aligned_buffer() {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let base = std::env::temp_dir().join(format!("kanso_long_watch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let _guard = TempDirGuard(base.clone());

        let seg = "long_segment_1234567890_abcdefghij";
        let mut deep = base;
        while deep.as_os_str().len() < 280 {
            deep = deep.join(seg);
        }
        assert!(deep.as_os_str().len() >= 280);

        // Use extended-length prefix for creating > MAX_PATH directories reliably on Windows.
        let ext_deep = PathBuf::from(format!(r"\\?\{}", deep.display()));
        std::fs::create_dir_all(&ext_deep).expect("create > MAX_PATH dir");

        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = DirectoryWatcher::start_with_buffer_size(
            deep.clone(),
            tx,
            MIN_WATCHER_BUFFER_BYTES + 3,
        )
        .expect("start watcher on > MAX_PATH dir with odd buffer size");
        std::fs::write(ext_deep.join("probe.txt"), b"ok").expect("write probe file");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut saw = false;
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(100)) {
                if ev.rel_path.contains("probe.txt") {
                    saw = true;
                    break;
                }
            }
        }
        watcher.stop();
        assert!(saw, "expected watcher event inside > MAX_PATH directory");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn issue80_drain_pending_irp_terminates_promptly_on_invalid_handles() {
        use std::mem::MaybeUninit;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::IO::OVERLAPPED;

        // SAFETY: Zeroed POD `OVERLAPPED` and invalid handles verify bounded error exit.
        let mut ov: OVERLAPPED = unsafe { MaybeUninit::zeroed().assume_init() };
        let start = std::time::Instant::now();
        win_imp::drain_pending_irp(INVALID_HANDLE_VALUE, std::ptr::null_mut(), &mut ov);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "drain_pending_irp must exit promptly on invalid handles"
        );
    }

    #[test]
    fn cancellable_crawler_aborts_immediately_and_skips_configured_dirs() {
        let cancel = AtomicBool::new(true);
        let res = crawl_directory_parallel_cancellable(Path::new("."), 2, &cancel, &[]);
        assert_eq!(res.err(), Some(CrawlError::Cancelled));

        let dir = std::env::temp_dir().join(format!(
            "kanso_crawl_skip_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("node_modules").join("pkg")).expect("mkdir node_modules");
        std::fs::create_dir_all(dir.join("src")).expect("mkdir src");
        std::fs::write(dir.join("node_modules").join("pkg").join("ignored.js"), "x")
            .expect("write ignored");
        std::fs::write(dir.join("src").join("kept.rs"), "fn ok() {}").expect("write kept");

        let never = AtomicBool::new(false);
        let tree = crawl_directory_parallel_cancellable(&dir, 2, &never, &["node_modules"])
            .expect("crawl with skip list");
        let _ = std::fs::remove_dir_all(&dir);

        assert!(tree.entries.iter().any(|e| e.name == "kept.rs"));
        assert!(!tree.entries.iter().any(|e| e.name == "ignored.js"));
        assert_eq!(tree.completeness(), CrawlCompleteness::Complete);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn issue131_multi_directory_watcher_multiplexes_two_roots_on_one_thread() {
        let base = std::env::temp_dir().join(format!(
            "kanso_multi_watch_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let root_a = base.join("a");
        let root_b = base.join("b");
        std::fs::create_dir_all(&root_a).expect("mkdir a");
        std::fs::create_dir_all(&root_b).expect("mkdir b");

        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher =
            MultiDirectoryWatcher::start(vec![root_a.clone(), root_b.clone()], tx, 64 * 1024)
                .expect("start MultiDirectoryWatcher");
        assert_eq!(watcher.root_count(), 2);

        std::fs::write(root_a.join("alpha.txt"), b"a").expect("write a");
        std::fs::write(root_b.join("beta.txt"), b"b").expect("write b");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut saw_a = false;
        let mut saw_b = false;
        while std::time::Instant::now() < deadline && !(saw_a && saw_b) {
            if let Ok((idx, ev)) = rx.recv_timeout(std::time::Duration::from_millis(100)) {
                if idx == 0 && ev.rel_path.contains("alpha.txt") {
                    saw_a = true;
                } else if idx == 1 && ev.rel_path.contains("beta.txt") {
                    saw_b = true;
                }
            }
        }
        watcher.stop();
        watcher.stop();
        drop(watcher);
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            saw_a && saw_b,
            "expected events from both roots (saw_a={saw_a}, saw_b={saw_b})"
        );
    }
}

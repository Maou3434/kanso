//! On-demand **Quick Search** overlay host and background `kanso-indexer` lifecycle service.
//!
//! ## Lifecycle Contract
//! - `SearchHost::open` creates a centered, focusable Liquid Glass popup (`OverlayWindow::new_interactive_popup`)
//!   with a clean pre-captured desktop backdrop strip (preventing self-capture loops when
//!   `hide_in_screenshots = false`). `renderer` is declared BEFORE `window` so COM targets release
//!   strictly before `DestroyWindow`.
//! - Dropping `SearchHost` releases window & GPU resources completely (`0 MB` idle GPU/HWND overhead).
//! - `SearchIndexService` starts lazily on first search open (0 threads, 0% CPU when unused),
//!   hydrates `%LOCALAPPDATA%\Kanso\file_index.bin`, refreshes via elevated `$MFT` / `$UsnJrnl`
//!   or unprivileged `DirectorySyncController` + IOCP `DirectoryWatcher`, persists atomically via
//!   `persist_index`, and runs keystroke queries with cooperative `AtomicU64` cancellation.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kanso_indexer::{
    DirectorySyncController, FileIndex, FsMetadataProvider, IndexMemoryBreakdown, IndexerMode,
    ParsedQuery, SearchMode, SearchSession, SortOrder, default_snapshot_path,
    index_all_ntfs_volumes, index_directories_cancellable, load_persisted_index, persist_index,
};
use kanso_taskbar::ReplacementTaskbarConfig;
use kanso_ui::layout::{LayoutResult, compute_layout_with_measure};
use kanso_ui::renderer::{D2dOverlayRenderer, SharedGpuContext};
use kanso_ui::window::OverlayWindow;
use kanso_win32::{
    DEFAULT_MAX_USN_POLL_EVENTS, DesktopStripCapturer, DirectoryWatchEvent, MonitorGeometry,
    MultiDirectoryWatcher, UsnJournalCheckpoint, WatchEventKind, enumerate_local_volumes,
    is_process_elevated, logical_cpu_count, poll_usn_journal_bounded, trim_process_working_set,
};

use crate::interaction::{QuickSearchInteractionState, QuickSearchItem, QuickSearchStatus};
use crate::search_view::{SEARCH_CANVAS_H_PT, SEARCH_CANVAS_W_PT, build_search_tree};
use crate::workers::WorkerMsg;

/// Initial IOCP ring buffer size per watched root (64 KiB; grows automatically on overflow).
const INITIAL_MULTI_WATCHER_BUFFER_BYTES: usize = 64 * 1024;
/// Quiet debounce window after overflow events before auto-rescanning.
const WATCH_DEBOUNCE: Duration = Duration::from_secs(5);
/// Minimum cooldown between consecutive automatic overflow-triggered full rescans.
const AUTO_RESCAN_COOLDOWN: Duration = Duration::from_secs(30);
/// Minimum interval between automatic background `file_index.bin` disk writes.
const AUTO_PERSIST_INTERVAL: Duration = Duration::from_secs(60);

/// Returns `true` for filesystem watch events that must NOT trigger a full index rescan:
/// - Anything inside Kanso's own data directory (`snapshot_path.parent()`), preventing the
///   catastrophic self-triggering 65 MB rewrite loop!
/// - Pure `WatchEventKind::Modified` events (only structural create/delete/rename/overflow matter).
/// - High-churn temp/browser/IDE cache subdirectories.
pub(crate) fn should_ignore_watch_event(
    root: &Path,
    snapshot_path: &Path,
    ev: &DirectoryWatchEvent,
) -> bool {
    match ev.kind {
        WatchEventKind::Overflow | WatchEventKind::Error => return false,
        WatchEventKind::Modified => return true,
        WatchEventKind::Added
        | WatchEventKind::Removed
        | WatchEventKind::RenamedOld
        | WatchEventKind::RenamedNew => {}
    }

    let rel_lower = ev.rel_path.replace('/', "\\").to_ascii_lowercase();
    if let Some(snap_dir) = snapshot_path.parent()
        && !snap_dir.as_os_str().is_empty()
    {
        let abs = root.join(&ev.rel_path);
        if abs.starts_with(snap_dir) {
            return true;
        }
        let snap_lower = snap_dir
            .to_string_lossy()
            .replace('/', "\\")
            .to_ascii_lowercase();
        let abs_lower = abs
            .to_string_lossy()
            .replace('/', "\\")
            .to_ascii_lowercase();
        if abs_lower.starts_with(&snap_lower) {
            return true;
        }
    }

    const NOISY_SEGMENTS: &[&str] = &[
        "appdata\\local\\kanso\\",
        "appdata\\local\\temp\\",
        "\\cache\\",
        "\\code cache\\",
        "\\gpucache\\",
        "\\crashpad\\",
        "\\service worker\\",
        "\\indexeddb\\",
        "\\webcache\\",
        "\\node_modules\\",
        "\\.git\\",
    ];
    let padded = format!("\\{rel_lower}\\");
    NOISY_SEGMENTS.iter().any(|seg| padded.contains(seg))
        || rel_lower.ends_with(".tmp")
        || rel_lower.contains(".kanso_snap_")
}

/// Reusable wake signal so manual Refresh and shutdown both interrupt background waits in `< 1 ms`.
#[derive(Clone)]
struct IndexWakeSignal {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl IndexWakeSignal {
    fn new() -> Self {
        Self {
            inner: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    fn wake(&self) {
        let (lock, cvar) = &*self.inner;
        let mut woken = lock.lock().unwrap_or_else(|e| e.into_inner());
        *woken = true;
        cvar.notify_all();
    }

    fn sleep_or_wake(&self, dur: Duration, running: &AtomicBool) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !running.load(Ordering::Acquire) {
            return false;
        }
        if *guard {
            *guard = false;
            return running.load(Ordering::Acquire);
        }
        let (mut g, _) = cvar
            .wait_timeout(guard, dur)
            .unwrap_or_else(|e| e.into_inner());
        *g = false;
        running.load(Ordering::Acquire)
    }
}

/// On-demand centered Liquid Glass Quick Search overlay; dropped to `0 MB` GPU RAM when dismissed.
pub(crate) struct SearchHost {
    /// Declared BEFORE `window` so D3D11/Direct2D/DirectComposition targets release before `DestroyWindow`.
    pub(crate) renderer: D2dOverlayRenderer,
    pub(crate) window: OverlayWindow,
    pub(crate) state: QuickSearchInteractionState,
    pub(crate) last_layout: LayoutResult,
    pub(crate) latest_query_gen: u64,
    pub(crate) dirty: bool,
    scale: f32,
}

impl SearchHost {
    /// Computes upper-center popup bounds in physical screen pixels clamped inside `monitor`.
    #[must_use]
    pub(crate) fn compute_bounds_px(monitor: MonitorGeometry) -> (i32, i32, i32, i32) {
        let scale = monitor.scale.max(1.0);
        let w_px = ((SEARCH_CANVAS_W_PT * scale).round() as i32)
            .min(monitor.width_px.max(64))
            .max(64);
        let h_px = ((SEARCH_CANVAS_H_PT * scale).round() as i32)
            .min(monitor.height_px.max(64))
            .max(64);
        let x_px = monitor.left_px + (monitor.width_px - w_px) / 2;
        let max_y = monitor.top_px + (monitor.height_px - h_px).max(0);
        let y_px = (monitor.top_px + ((monitor.height_px - h_px) as f32 * 0.28).round() as i32)
            .clamp(monitor.top_px, max_y);
        (x_px, y_px, w_px, h_px)
    }

    pub(crate) fn open(
        shared_gpu: SharedGpuContext,
        cfg: &ReplacementTaskbarConfig,
        monitor: MonitorGeometry,
        initial_status: QuickSearchStatus,
    ) -> Option<Self> {
        let scale = monitor.scale.max(1.0);
        let (x_px, y_px, w_px, h_px) = Self::compute_bounds_px(monitor);

        // Capture a clean desktop backdrop strip at 1/2 resolution BEFORE creating/showing the popup HWND
        // so `hide_in_screenshots == false` never creates a screen-capture feedback loop (Invariant #3).
        let bw = ((w_px as u32) / 2).clamp(256, 768);
        let bh = ((h_px as u32) / 2).clamp(192, 512);
        let mut capturer = DesktopStripCapturer::new();
        let mut backdrop_bgra = Vec::new();
        let has_backdrop =
            capturer.capture_bgra_into(x_px, y_px, w_px, h_px, bw, bh, &mut backdrop_bgra);

        let window = OverlayWindow::new_interactive_popup(
            "Kanso Quick Search",
            x_px,
            y_px,
            w_px,
            h_px,
            scale,
            cfg.hide_in_screenshots,
        )
        .ok()?;
        let mut renderer = D2dOverlayRenderer::new_with_shared(
            shared_gpu,
            window.hwnd(),
            w_px as u32,
            h_px as u32,
            scale,
            true,
        )
        .ok()?;
        if has_backdrop && !backdrop_bgra.is_empty() {
            renderer.upload_backdrop_bgra(bw, bh, &backdrop_bgra);
        }
        // Discard creation-time activation/focus messages so opening never self-dismisses.
        let _ = window.take_events();

        let state = QuickSearchInteractionState {
            index_status: initial_status,
            ..QuickSearchInteractionState::default()
        };
        Some(Self {
            renderer,
            window,
            state,
            last_layout: LayoutResult::default(),
            latest_query_gen: 0,
            dirty: true,
            scale,
        })
    }

    pub(crate) fn render_if_dirty(&mut self, cfg: &ReplacementTaskbarConfig) {
        if !self.dirty {
            return;
        }
        let tree = build_search_tree(cfg, &self.state);
        self.last_layout =
            compute_layout_with_measure(&tree, SEARCH_CANVAS_W_PT, SEARCH_CANVAS_H_PT, |s, st| {
                self.renderer.measure_text(s, st)
            });
        let region_rects = crate::bar_view::compute_window_region_rects(
            &self.last_layout,
            0.0,
            SEARCH_CANVAS_W_PT,
            SEARCH_CANVAS_H_PT,
        );
        self.window.set_interactive_regions(
            self.last_layout.interactive_rects.clone(),
            &region_rects,
            true,
        );
        let _ = self.renderer.render(
            &self.last_layout.commands,
            SEARCH_CANVAS_W_PT,
            SEARCH_CANVAS_H_PT,
        );
        self.dirty = false;
    }

    pub(crate) fn reposition(&mut self, cfg: &ReplacementTaskbarConfig, monitor: MonitorGeometry) {
        let scale = monitor.scale.max(1.0);
        let (x_px, y_px, w_px, h_px) = Self::compute_bounds_px(monitor);
        if !cfg.hide_in_screenshots {
            self.window.set_suppress_focus_lost(true);
            self.window.set_visible(false);
            std::thread::sleep(Duration::from_millis(20));
        }
        let bw = ((w_px as u32) / 2).clamp(256, 768);
        let bh = ((h_px as u32) / 2).clamp(192, 512);
        let mut capturer = DesktopStripCapturer::new();
        let mut backdrop_bgra = Vec::new();
        if capturer.capture_bgra_into(x_px, y_px, w_px, h_px, bw, bh, &mut backdrop_bgra)
            && !backdrop_bgra.is_empty()
        {
            self.renderer.upload_backdrop_bgra(bw, bh, &backdrop_bgra);
        }
        self.window.set_bounds(x_px, y_px, w_px, h_px, scale);
        let _ = self.renderer.resize(w_px as u32, h_px as u32, scale);
        if !cfg.hide_in_screenshots {
            self.window.focus();
            self.window.clear_pending_focus_lost();
            self.window.set_suppress_focus_lost(false);
        }
        self.scale = scale;
        let _ = self.scale;
        self.dirty = true;
    }
}

enum IndexControl {
    Refresh,
    WakeFromHibernate,
    UpdateOptions {
        exclude_dev_caches: bool,
        hibernate_secs: u32,
    },
}

enum QueryWorkerMsg {
    Query(u64, String),
    ClearCache,
}

enum IndexState {
    Empty,
    Volume(FileIndex),
    Directory(DirectorySyncController),
}

impl IndexState {
    fn as_index(&self) -> Option<&FileIndex> {
        match self {
            Self::Empty => None,
            Self::Volume(idx) => Some(idx),
            Self::Directory(ctrl) => Some(ctrl.index()),
        }
    }

    fn as_index_mut(&mut self) -> Option<&mut FileIndex> {
        match self {
            Self::Empty => None,
            Self::Volume(idx) => Some(idx),
            Self::Directory(ctrl) => Some(ctrl.index_mut()),
        }
    }

    fn len(&self) -> usize {
        self.as_index().map_or(0, FileIndex::len)
    }
}

/// Lazy background `kanso-indexer` lifecycle and cooperative query engine.
pub(crate) struct SearchIndexService {
    index: Arc<RwLock<IndexState>>,
    query_gen: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
    cancel_crawl: Arc<AtomicBool>,
    overlay_open: Arc<AtomicBool>,
    wake: IndexWakeSignal,
    query_tx: Option<mpsc::Sender<QueryWorkerMsg>>,
    ctrl_tx: Option<mpsc::Sender<IndexControl>>,
    query_handle: Option<JoinHandle<()>>,
    index_handle: Option<JoinHandle<()>>,
}

fn default_system_drive() -> char {
    std::env::var("SystemDrive")
        .ok()
        .and_then(|s| s.chars().next())
        .filter(|c| c.is_ascii_alphabetic())
        .map_or('C', |c| c.to_ascii_uppercase())
}

/// High-churn cache/build directory leaf names excluded from unprivileged crawls to cut
/// snapshot size and avoid thrashing on browser/IDE/package-manager caches.
const USER_NOISE_SKIP_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    "cache",
    "code cache",
    "gpucache",
    "crashpad",
    "temp",
    "tmp",
    "service worker",
    "indexeddb",
    "webcache",
    "packages",
];

/// Additional developer/build cache directory leaf names skipped when `search_exclude_dev_caches` is enabled.
const DEV_CACHE_SKIP_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    "cache",
    "code cache",
    "gpucache",
    "crashpad",
    "temp",
    "tmp",
    "service worker",
    "indexeddb",
    "webcache",
    "packages",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".cargo",
    ".rustup",
    ".gradle",
    ".nuget",
    ".npm",
    ".cache",
    "site-packages",
];
fn default_user_search_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.exists() {
            return;
        }
        let key = p.to_string_lossy().to_ascii_lowercase();
        if !roots
            .iter()
            .any(|existing| existing.to_string_lossy().to_ascii_lowercase() == key)
        {
            roots.push(p);
        }
    };

    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.trim().is_empty()
    {
        push_unique(PathBuf::from(profile));
    } else {
        push_unique(PathBuf::from("C:\\Users"));
    }

    // System-wide Start Menu shortcuts so installed Windows apps appear in unprivileged search.
    let program_data =
        std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".to_owned());
    push_unique(
        PathBuf::from(program_data)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs"),
    );

    // Top-level user project/data folders on the system drive (e.g. C:\ML_Projects, C:\Projects).
    let sys_drive_root = PathBuf::from(format!("{}:\\", default_system_drive()));
    const EXCLUDED_SYSTEM_DIRS: &[&str] = &[
        "windows",
        "program files",
        "program files (x86)",
        "programdata",
        "users",
        "$recycle.bin",
        "system volume information",
        "recovery",
        "perflogs",
        "intel",
        "amd",
        "nvidia",
        "msocache",
        "onedrivetemp",
        "inetpub",
        "config.msi",
        "documents and settings",
    ];
    if let Ok(rd) = std::fs::read_dir(&sys_drive_root) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !entry
                .file_type()
                .is_ok_and(|ft| ft.is_dir() && !ft.is_symlink())
            {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !name.is_empty()
                && !name.starts_with('$')
                && !EXCLUDED_SYSTEM_DIRS.contains(&name.as_str())
            {
                push_unique(path);
            }
        }
    }

    if roots.is_empty() {
        roots.push(PathBuf::from("C:\\Users"));
    }
    roots
}

fn default_ntfs_drives() -> Vec<char> {
    let mut drives: Vec<char> = enumerate_local_volumes()
        .into_iter()
        .filter(|v| v.is_fixed && v.is_ntfs)
        .map(|v| v.letter.to_ascii_uppercase())
        .collect();
    if drives.is_empty() {
        drives.push(default_system_drive());
    }
    drives.sort_unstable();
    drives.dedup();
    drives
}

fn spawn_query_worker(
    hwnd_raw: isize,
    worker_tx: mpsc::Sender<WorkerMsg>,
    index: Arc<RwLock<IndexState>>,
    query_gen: Arc<AtomicU64>,
    query_rx: mpsc::Receiver<QueryWorkerMsg>,
) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("kanso-search-query".to_owned())
        .spawn(move || {
            let mut session = SearchSession::with_workers(2);
            while let Ok(first) = query_rx.recv() {
                let mut clear_requested = false;
                let mut latest_query: Option<(u64, String)> = None;
                match first {
                    QueryWorkerMsg::ClearCache => clear_requested = true,
                    QueryWorkerMsg::Query(g, q) => latest_query = Some((g, q)),
                }
                // Drain superseded keystrokes immediately so fast typing skips obsolete scans.
                while let Ok(msg) = query_rx.try_recv() {
                    match msg {
                        QueryWorkerMsg::ClearCache => {
                            clear_requested = true;
                            latest_query = None;
                        }
                        QueryWorkerMsg::Query(g, q) => {
                            clear_requested = false;
                            latest_query = Some((g, q));
                        }
                    }
                }
                if clear_requested {
                    session.release_cache_memory();
                    continue;
                }
                let Some((req_gen, query)) = latest_query else {
                    continue;
                };
                if query_gen.load(Ordering::Acquire) != req_gen {
                    continue;
                }
                if query.trim().is_empty() {
                    session.release_cache_memory();
                    let _ = worker_tx.send(WorkerMsg::SearchResults {
                        generation: req_gen,
                        results: Vec::new(),
                        total_matches: 0,
                        elapsed_us: 0,
                    });
                    OverlayWindow::post_wake(hwnd_raw);
                    continue;
                }
                let now_secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs().min(u32::MAX as u64) as u32);
                let parsed = ParsedQuery::parse(&query, now_secs);
                let needs_meta = parsed.size_filter.is_some() || parsed.mtime_filter.is_some();

                let needs_refresh = needs_meta
                    && index
                        .read()
                        .ok()
                        .and_then(|g| g.as_index().map(FileIndex::stale_metadata_count))
                        .is_some_and(|c| c > 0);

                let report = if needs_refresh {
                    let Ok(mut guard) = index.write() else {
                        continue;
                    };
                    let Some(idx) = guard.as_index_mut() else {
                        continue;
                    };
                    let provider = FsMetadataProvider;
                    session.search_fresh(
                        idx,
                        &query,
                        SearchMode::Auto,
                        SortOrder::Relevance,
                        100,
                        Some((&query_gen, req_gen)),
                        &provider,
                    )
                } else {
                    let Ok(guard) = index.read() else {
                        continue;
                    };
                    let Some(idx) = guard.as_index() else {
                        continue;
                    };
                    session.search(
                        idx,
                        &query,
                        SearchMode::Auto,
                        SortOrder::Relevance,
                        100,
                        Some((&query_gen, req_gen)),
                    )
                };
                if report.cancelled || query_gen.load(Ordering::Acquire) != req_gen {
                    continue;
                }
                let results: Vec<QuickSearchItem> = report
                    .results
                    .into_iter()
                    .map(|r| QuickSearchItem {
                        name: r.name,
                        full_path: r.full_path,
                        size: r.size,
                        mtime_unix_secs: r.mtime_unix_secs,
                        is_dir: r.is_dir,
                    })
                    .collect();
                let _ = worker_tx.send(WorkerMsg::SearchResults {
                    generation: req_gen,
                    results,
                    total_matches: report.total_matches,
                    elapsed_us: report.elapsed_us,
                });
                OverlayWindow::post_wake(hwnd_raw);
            }
        })
        .ok()
}

impl SearchIndexService {
    /// Starts the background search & index lifecycle threads using default user-space paths.
    #[must_use]
    pub(crate) fn start(
        hwnd_raw: isize,
        worker_tx: mpsc::Sender<WorkerMsg>,
        exclude_dev_caches: bool,
        hibernate_secs: u32,
    ) -> Self {
        let snapshot_path = default_snapshot_path();
        let elevated = is_process_elevated();
        let drives = default_ntfs_drives();
        let roots = default_user_search_roots();
        let skip_dirs = if exclude_dev_caches {
            DEV_CACHE_SKIP_DIRS
        } else {
            USER_NOISE_SKIP_DIRS
        };
        Self::start_inner(
            hwnd_raw,
            worker_tx,
            snapshot_path,
            elevated,
            drives,
            roots,
            skip_dirs,
            hibernate_secs,
        )
    }

    #[cfg(test)]
    pub(crate) fn start_for_test(
        hwnd_raw: isize,
        worker_tx: mpsc::Sender<WorkerMsg>,
        snapshot_path: PathBuf,
        root: PathBuf,
    ) -> Self {
        Self::start_inner(
            hwnd_raw,
            worker_tx,
            snapshot_path,
            false,
            vec!['C'],
            vec![root],
            &[],
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_inner(
        hwnd_raw: isize,
        worker_tx: mpsc::Sender<WorkerMsg>,
        snapshot_path: PathBuf,
        elevated: bool,
        drives: Vec<char>,
        roots: Vec<PathBuf>,
        skip_dirs: &'static [&'static str],
        initial_hibernate_secs: u32,
    ) -> Self {
        let index = Arc::new(RwLock::new(IndexState::Empty));
        let query_gen = Arc::new(AtomicU64::new(0));
        let running = Arc::new(AtomicBool::new(true));
        let cancel_crawl = Arc::new(AtomicBool::new(false));
        let overlay_open = Arc::new(AtomicBool::new(true));
        let wake = IndexWakeSignal::new();
        let (query_tx, query_rx) = mpsc::channel::<QueryWorkerMsg>();
        let (ctrl_tx, ctrl_rx) = mpsc::channel::<IndexControl>();

        let query_handle = spawn_query_worker(
            hwnd_raw,
            worker_tx.clone(),
            Arc::clone(&index),
            Arc::clone(&query_gen),
            query_rx,
        );

        let idx_store = Arc::clone(&index);
        let run_flag = Arc::clone(&running);
        let cancel_flag = Arc::clone(&cancel_crawl);
        let open_flag = Arc::clone(&overlay_open);
        let sig = wake.clone();
        let index_handle = std::thread::Builder::new()
            .name("kanso-search-indexer".to_owned())
            .spawn(move || {
                let notify = |status: QuickSearchStatus| {
                    let _ = worker_tx.send(WorkerMsg::SearchIndexStatus(status));
                    OverlayWindow::post_wake(hwnd_raw);
                };

                // Step A: Warm-hydrate persisted snapshot for immediate search results.
                if let Ok(hydrated) = load_persisted_index(&snapshot_path) {
                    let entries = hydrated.len();
                    if let Ok(mut w) = idx_store.write() {
                        *w = IndexState::Volume(hydrated);
                    }
                    trim_process_working_set();
                    notify(QuickSearchStatus::Refreshing {
                        indexed_entries: entries,
                        backend: "snapshot".to_owned(),
                    });
                } else {
                    notify(QuickSearchStatus::Warming);
                }

                if !run_flag.load(Ordering::Acquire) {
                    return;
                }

                // Step B: Elevated $MFT + USN journal polling across fixed NTFS drives,
                // or unprivileged multi-root crawl + shared IOCP watcher.
                if elevated {
                    run_elevated_lifecycle(
                        &drives,
                        &snapshot_path,
                        &idx_store,
                        &run_flag,
                        &open_flag,
                        initial_hibernate_secs,
                        &sig,
                        &ctrl_rx,
                        &notify,
                    );
                } else {
                    run_directory_lifecycle(
                        roots,
                        skip_dirs,
                        &snapshot_path,
                        &idx_store,
                        &run_flag,
                        &cancel_flag,
                        &open_flag,
                        initial_hibernate_secs,
                        &sig,
                        &ctrl_rx,
                        &notify,
                    );
                }
            })
            .ok();

        Self {
            index,
            query_gen,
            running,
            cancel_crawl,
            overlay_open,
            wake,
            query_tx: Some(query_tx),
            ctrl_tx: Some(ctrl_tx),
            query_handle,
            index_handle,
        }
    }

    /// Cancels any in-flight scan and queues a fresh keystroke query, returning its generation.
    pub(crate) fn submit_query(&self, query: String) -> u64 {
        let next_gen = self.query_gen.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(ref tx) = self.query_tx {
            let _ = tx.send(QueryWorkerMsg::Query(next_gen, query));
        }
        next_gen
    }

    /// Notifies the service that Quick Search opened (wakes and re-hydrates if hibernated).
    pub(crate) fn on_overlay_opened(&self) {
        self.overlay_open.store(true, Ordering::Release);
        if let Some(ref tx) = self.ctrl_tx {
            let _ = tx.send(IndexControl::WakeFromHibernate);
        }
        self.wake.wake();
    }

    /// Releases `SearchSession::last_matches` capacity immediately on dismiss and starts the
    /// optional idle-hibernation timer.
    pub(crate) fn on_overlay_dismissed(&self) {
        self.overlay_open.store(false, Ordering::Release);
        self.query_gen.fetch_add(1, Ordering::AcqRel);
        if let Some(ref tx) = self.query_tx {
            let _ = tx.send(QueryWorkerMsg::ClearCache);
        }
        self.wake.wake();
        trim_process_working_set();
    }

    /// Updates optional Quick Search exclusion and idle-hibernation preferences live.
    pub(crate) fn update_options(&self, exclude_dev_caches: bool, hibernate_secs: u32) {
        if let Some(ref tx) = self.ctrl_tx {
            let _ = tx.send(IndexControl::UpdateOptions {
                exclude_dev_caches,
                hibernate_secs,
            });
        }
        self.wake.wake();
    }

    /// Returns exact SoA RAM breakdown of the currently loaded index (`None` if unloaded/hibernated).
    #[must_use]
    pub(crate) fn memory_breakdown(&self) -> Option<IndexMemoryBreakdown> {
        self.index
            .read()
            .ok()
            .and_then(|g| g.as_index().map(FileIndex::memory_breakdown))
    }

    /// Requests a background refresh / re-crawl of the active index scope.
    pub(crate) fn request_refresh(&self) {
        if let Some(ref tx) = self.ctrl_tx {
            let _ = tx.send(IndexControl::Refresh);
        }
        self.wake.wake();
    }

    #[cfg(test)]
    pub(crate) fn current_query_gen(&self) -> u64 {
        self.query_gen.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn has_loaded_index(&self) -> bool {
        self.index
            .read()
            .ok()
            .is_some_and(|g| g.as_index().is_some())
    }

    /// Signals background indexer & query threads to exit (aborting any in-flight crawl) and joins them cleanly.
    pub(crate) fn shutdown(&mut self) {
        self.running.store(false, Ordering::Release);
        self.cancel_crawl.store(true, Ordering::Release);
        self.query_gen.fetch_add(1, Ordering::AcqRel);
        self.wake.wake();
        self.query_tx.take();
        self.ctrl_tx.take();
        if let Some(h) = self.query_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.index_handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for SearchIndexService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_elevated_lifecycle(
    drives: &[char],
    snapshot_path: &Path,
    idx_store: &Arc<RwLock<IndexState>>,
    running: &AtomicBool,
    overlay_open: &AtomicBool,
    initial_hibernate_secs: u32,
    wake: &IndexWakeSignal,
    ctrl_rx: &mpsc::Receiver<IndexControl>,
    notify: &dyn Fn(QuickSearchStatus),
) {
    let build = || -> Option<(String, bool, Vec<(usize, char, UsnJournalCheckpoint)>)> {
        match index_all_ntfs_volumes(drives, IndexerMode::Auto) {
            Ok((idx, info)) => {
                let _ = persist_index(&idx, snapshot_path);
                let cps: Vec<(usize, char, UsnJournalCheckpoint)> = idx
                    .volumes()
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.journal_id != 0)
                    .map(|(vi, v)| {
                        (
                            vi,
                            v.drive_letter,
                            UsnJournalCheckpoint {
                                journal_id: v.journal_id,
                                first_usn: v.first_usn,
                                next_usn: v.last_usn,
                            },
                        )
                    })
                    .collect();
                let entries = idx.len();
                let backend = info.backend_used.to_owned();
                let complete = info.is_complete;
                if let Ok(mut w) = idx_store.write() {
                    *w = IndexState::Volume(idx);
                }
                trim_process_working_set();
                notify(QuickSearchStatus::Ready {
                    indexed_entries: entries,
                    backend: backend.clone(),
                    complete,
                });
                Some((backend, complete, cps))
            }
            Err(err) => {
                notify(QuickSearchStatus::Error(err.to_string()));
                None
            }
        }
    };

    let (mut backend, mut complete, mut checkpoints) = match build() {
        Some(res) => res,
        None => ("mft".to_owned(), false, Vec::new()),
    };
    let mut dirty_events = 0usize;
    let mut last_persist = Instant::now();
    let mut hibernate_secs = initial_hibernate_secs;
    let mut closed_since: Option<Instant> = None;
    let mut hibernated = false;

    while running.load(Ordering::Acquire) {
        if !wake.sleep_or_wake(Duration::from_secs(5), running) {
            break;
        }
        let mut force_refresh = false;
        let mut wake_from_hibernate = false;
        while let Ok(ctrl) = ctrl_rx.try_recv() {
            match ctrl {
                IndexControl::Refresh => force_refresh = true,
                IndexControl::WakeFromHibernate => wake_from_hibernate = true,
                IndexControl::UpdateOptions {
                    hibernate_secs: hs, ..
                } => {
                    hibernate_secs = hs;
                }
            }
        }

        if overlay_open.load(Ordering::Acquire) {
            closed_since = None;
            if hibernated || wake_from_hibernate {
                hibernated = false;
                if let Ok(hydrated) = load_persisted_index(snapshot_path) {
                    let entries = hydrated.len();
                    if let Ok(mut w) = idx_store.write() {
                        *w = IndexState::Volume(hydrated);
                    }
                    trim_process_working_set();
                    notify(QuickSearchStatus::Ready {
                        indexed_entries: entries,
                        backend: backend.clone(),
                        complete,
                    });
                } else {
                    force_refresh = true;
                }
            }
        } else if hibernate_secs > 0 && !hibernated {
            let since = *closed_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(u64::from(hibernate_secs)) {
                if let Ok(mut w) = idx_store.write() {
                    if dirty_events > 0
                        && let Some(idx) = w.as_index()
                    {
                        let _ = persist_index(idx, snapshot_path);
                        dirty_events = 0;
                    }
                    *w = IndexState::Empty;
                }
                hibernated = true;
                trim_process_working_set();
                continue;
            }
        }
        if hibernated && !force_refresh {
            continue;
        }
        if force_refresh {
            hibernated = false;
            let entries = idx_store.read().ok().map_or(0, |g| g.len());
            notify(QuickSearchStatus::Refreshing {
                indexed_entries: entries,
                backend: backend.clone(),
            });
            if let Some((b, c, cps)) = build() {
                backend = b;
                complete = c;
                checkpoints = cps;
                dirty_events = 0;
                last_persist = Instant::now();
            }
            continue;
        }

        let mut need_rescan = false;
        let mut any_updated = false;
        for (vi, drive, cp) in &mut checkpoints {
            match poll_usn_journal_bounded(*drive, cp, DEFAULT_MAX_USN_POLL_EVENTS) {
                Ok(batch) if !batch.events.is_empty() => {
                    let count = batch.events.len();
                    if let Ok(mut w) = idx_store.write()
                        && let Some(idx) = w.as_index_mut()
                    {
                        idx.apply_usn_events(*vi, &batch.events);
                        cp.next_usn = batch.next_usn;
                        dirty_events += count;
                        any_updated = true;
                    }
                }
                Ok(_) => {}
                Err(err) if err.requires_full_rescan() => {
                    need_rescan = true;
                    break;
                }
                Err(_) => {
                    cp.journal_id = 0;
                }
            }
        }
        checkpoints.retain(|(_, _, cp)| cp.journal_id != 0);

        if need_rescan {
            let entries = idx_store.read().ok().map_or(0, |g| g.len());
            notify(QuickSearchStatus::Refreshing {
                indexed_entries: entries,
                backend: backend.clone(),
            });
            if let Some((b, c, new_cps)) = build() {
                backend = b;
                complete = c;
                checkpoints = new_cps;
                dirty_events = 0;
                last_persist = Instant::now();
            }
        } else if any_updated
            && let Ok(r) = idx_store.read()
            && let Some(idx) = r.as_index()
        {
            if dirty_events >= 64 && last_persist.elapsed() >= AUTO_PERSIST_INTERVAL {
                let _ = persist_index(idx, snapshot_path);
                dirty_events = 0;
                last_persist = Instant::now();
            }
            notify(QuickSearchStatus::Ready {
                indexed_entries: idx.len(),
                backend: backend.clone(),
                complete,
            });
        }
    }
}

fn start_multi_root_watcher(
    roots: &[PathBuf],
    watch_tx: &mpsc::Sender<(usize, DirectoryWatchEvent)>,
    buffer_bytes: usize,
) -> Option<MultiDirectoryWatcher> {
    if roots.is_empty() {
        return None;
    }
    MultiDirectoryWatcher::start(roots.to_vec(), watch_tx.clone(), buffer_bytes).ok()
}

#[allow(clippy::too_many_arguments)]
fn run_directory_lifecycle(
    roots: Vec<PathBuf>,
    initial_skip_dirs: &'static [&'static str],
    snapshot_path: &Path,
    idx_store: &Arc<RwLock<IndexState>>,
    running: &AtomicBool,
    cancel_crawl: &AtomicBool,
    overlay_open: &AtomicBool,
    initial_hibernate_secs: u32,
    wake: &IndexWakeSignal,
    ctrl_rx: &mpsc::Receiver<IndexControl>,
    notify: &dyn Fn(QuickSearchStatus),
) {
    let primary_root = roots
        .first()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("C:\\Users"));
    let threads = logical_cpu_count().clamp(2, 4);
    let mut backend = "parallel-findfirstex-large-fetch".to_owned();
    let mut has_ctrl = false;
    let mut last_rescan = Instant::now();
    let mut last_persist = Instant::now();
    let mut skip_dirs = initial_skip_dirs;
    let mut hibernate_secs = initial_hibernate_secs;
    let mut closed_since: Option<Instant> = None;
    let mut hibernated = false;

    let try_initial_build = |skip: &'static [&'static str],
                             notify: &dyn Fn(QuickSearchStatus),
                             backend: &mut String,
                             last_rescan: &mut Instant,
                             last_persist: &mut Instant|
     -> bool {
        match index_directories_cancellable(&roots, Some(threads), cancel_crawl, skip) {
            Ok((fresh, info)) => {
                let ctrl = DirectorySyncController::from_parts(primary_root.clone(), fresh, &info);
                let _ = persist_index(ctrl.index(), snapshot_path);
                *backend = info.backend_used.to_owned();
                let initial_len = ctrl.index().len();
                if let Ok(mut w) = idx_store.write() {
                    *w = IndexState::Directory(ctrl);
                }
                *last_rescan = Instant::now();
                *last_persist = Instant::now();
                trim_process_working_set();
                notify(QuickSearchStatus::Ready {
                    indexed_entries: initial_len,
                    backend: backend.clone(),
                    complete: info.is_complete,
                });
                true
            }
            Err(kanso_indexer::IndexerError::Crawl(kanso_win32::CrawlError::Cancelled)) => false,
            Err(err) => {
                notify(QuickSearchStatus::Error(err.to_string()));
                false
            }
        }
    };

    if try_initial_build(
        skip_dirs,
        notify,
        &mut backend,
        &mut last_rescan,
        &mut last_persist,
    ) {
        has_ctrl = true;
    }

    let (watch_tx, watch_rx) = mpsc::channel::<(usize, DirectoryWatchEvent)>();
    let mut watcher = if has_ctrl {
        start_multi_root_watcher(&roots, &watch_tx, INITIAL_MULTI_WATCHER_BUFFER_BYTES)
    } else {
        None
    };

    let mut pending_overflow_rescan = false;
    let mut last_overflow_at: Option<Instant> = None;
    let mut restart_watcher = false;
    let mut dirty_incremental = 0usize;
    let provider = FsMetadataProvider;

    while running.load(Ordering::Acquire) {
        if !wake.sleep_or_wake(Duration::from_millis(750), running) {
            break;
        }
        let mut force_refresh = false;
        let mut wake_from_hibernate = false;
        while let Ok(ctrl) = ctrl_rx.try_recv() {
            match ctrl {
                IndexControl::Refresh => force_refresh = true,
                IndexControl::WakeFromHibernate => wake_from_hibernate = true,
                IndexControl::UpdateOptions {
                    exclude_dev_caches,
                    hibernate_secs: hs,
                } => {
                    hibernate_secs = hs;
                    let next_skip = if exclude_dev_caches {
                        DEV_CACHE_SKIP_DIRS
                    } else {
                        USER_NOISE_SKIP_DIRS
                    };
                    if next_skip.len() != skip_dirs.len() {
                        skip_dirs = next_skip;
                        force_refresh = true;
                    }
                }
            }
        }

        if overlay_open.load(Ordering::Acquire) {
            closed_since = None;
            if hibernated || wake_from_hibernate {
                hibernated = false;
                if let Ok(hydrated) = load_persisted_index(snapshot_path) {
                    let entries = hydrated.len();
                    if let Ok(mut w) = idx_store.write() {
                        *w = IndexState::Volume(hydrated);
                    }
                    has_ctrl = false;
                    trim_process_working_set();
                    notify(QuickSearchStatus::Ready {
                        indexed_entries: entries,
                        backend: backend.clone(),
                        complete: true,
                    });
                } else {
                    force_refresh = true;
                }
            }
        } else if hibernate_secs > 0 && !hibernated {
            let since = *closed_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(u64::from(hibernate_secs)) {
                if let Ok(mut w) = idx_store.write() {
                    if dirty_incremental > 0
                        && let Some(idx) = w.as_index()
                    {
                        let _ = persist_index(idx, snapshot_path);
                        dirty_incremental = 0;
                    }
                    *w = IndexState::Empty;
                }
                if let Some(mut mw) = watcher.take() {
                    mw.stop();
                }
                hibernated = true;
                has_ctrl = false;
                trim_process_working_set();
                continue;
            }
        }

        let mut queued_events = Vec::new();
        while let Ok((root_idx, ev)) = watch_rx.try_recv() {
            let root = roots.get(root_idx).unwrap_or(&primary_root);
            if !should_ignore_watch_event(root, snapshot_path, &ev) {
                queued_events.push((root.clone(), ev));
            }
        }

        if !queued_events.is_empty() && has_ctrl && !hibernated {
            let mut inc_applied = 0usize;
            if let Ok(mut w) = idx_store.write()
                && let IndexState::Directory(ref mut ctrl) = *w
            {
                for (root, ev) in queued_events {
                    match ctrl.apply_watch_event_incremental(&root, ev, &provider) {
                        kanso_indexer::WatchAction::None => {
                            inc_applied += 1;
                        }
                        kanso_indexer::WatchAction::ScheduleRescan {
                            restart_watcher: rw,
                        } => {
                            pending_overflow_rescan = true;
                            last_overflow_at = Some(Instant::now());
                            restart_watcher |= rw;
                        }
                    }
                }
            }
            if inc_applied > 0 {
                dirty_incremental += inc_applied;
                if dirty_incremental >= 64 && last_persist.elapsed() >= AUTO_PERSIST_INTERVAL {
                    if let Ok(r) = idx_store.read()
                        && let Some(idx) = r.as_index()
                    {
                        let _ = persist_index(idx, snapshot_path);
                        last_persist = Instant::now();
                        dirty_incremental = 0;
                    }
                }
            }
        }

        let debounce_ready = pending_overflow_rescan
            && last_overflow_at.is_some_and(|t| t.elapsed() >= WATCH_DEBOUNCE)
            && last_rescan.elapsed() >= AUTO_RESCAN_COOLDOWN;

        if !(force_refresh || debounce_ready) || !running.load(Ordering::Acquire) {
            continue;
        }

        hibernated = false;
        pending_overflow_rescan = false;
        last_overflow_at = None;

        if !has_ctrl {
            if try_initial_build(
                skip_dirs,
                notify,
                &mut backend,
                &mut last_rescan,
                &mut last_persist,
            ) {
                has_ctrl = true;
                watcher =
                    start_multi_root_watcher(&roots, &watch_tx, INITIAL_MULTI_WATCHER_BUFFER_BYTES);
                dirty_incremental = 0;
            }
            continue;
        }

        let current_len = idx_store.read().ok().map_or(0, |g| g.len());
        notify(QuickSearchStatus::Refreshing {
            indexed_entries: current_len,
            backend: backend.clone(),
        });
        if let Ok(mut w) = idx_store.write()
            && let IndexState::Directory(ref mut ctrl) = *w
        {
            ctrl.begin_reconciliation();
        }

        match index_directories_cancellable(&roots, Some(threads), cancel_crawl, skip_dirs) {
            Ok((fresh, reconciled)) => {
                let mut recommended_buf = None;
                let mut reconciled_len = 0usize;
                let should_persist =
                    force_refresh || last_persist.elapsed() >= AUTO_PERSIST_INTERVAL;
                if let Ok(mut w) = idx_store.write()
                    && let IndexState::Directory(ref mut ctrl) = *w
                {
                    ctrl.finish_reconciliation(fresh, &reconciled);
                    if should_persist {
                        let _ = persist_index(ctrl.index(), snapshot_path);
                        last_persist = Instant::now();
                        dirty_incremental = 0;
                    }
                    reconciled_len = ctrl.index().len();
                    if restart_watcher {
                        recommended_buf = Some(ctrl.recommended_watcher_buffer_bytes());
                    }
                }
                last_rescan = Instant::now();
                restart_watcher = false;
                while let Ok((root_idx, ev)) = watch_rx.try_recv() {
                    let root = roots.get(root_idx).unwrap_or(&primary_root);
                    if !should_ignore_watch_event(root, snapshot_path, &ev) {
                        pending_overflow_rescan = true;
                        last_overflow_at = Some(Instant::now());
                    }
                }
                trim_process_working_set();
                notify(QuickSearchStatus::Ready {
                    indexed_entries: reconciled_len,
                    backend: backend.clone(),
                    complete: reconciled.is_complete,
                });
                if let Some(buf) = recommended_buf {
                    if let Some(mut mw) = watcher.take() {
                        mw.stop();
                    }
                    watcher = start_multi_root_watcher(&roots, &watch_tx, buf);
                }
            }
            Err(err) => {
                let len_now = idx_store.read().ok().map_or(0, |g| g.len());
                if let Ok(mut w) = idx_store.write()
                    && let IndexState::Directory(ref mut ctrl) = *w
                {
                    ctrl.abort_reconciliation();
                }
                if !matches!(
                    err,
                    kanso_indexer::IndexerError::Crawl(kanso_win32::CrawlError::Cancelled)
                ) {
                    notify(QuickSearchStatus::Ready {
                        indexed_entries: len_now,
                        backend: backend.clone(),
                        complete: false,
                    });
                }
            }
        }
    }

    if let Some(mut mw) = watcher.take() {
        mw.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Instant;

    struct TempSearchDir(PathBuf);

    impl TempSearchDir {
        fn new(tag: &str) -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "kanso_search_host_{tag}_{}_{nonce}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp search dir");
            Self(path)
        }
    }

    impl Drop for TempSearchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn search_service_indexes_persists_filters_cancels_and_joins_cleanly() {
        let dir = TempSearchDir::new("svc");
        let root = dir.0.join("workspace");
        let snap = dir.0.join("file_index.bin");
        fs::create_dir_all(root.join("alpha_dir")).expect("create subdir");
        fs::write(root.join("alpha_dir").join("config.rs"), "fn main() {}").expect("write rs");
        fs::write(root.join("alpha_dir").join("notes.txt"), "hello").expect("write txt");
        fs::write(root.join("exclude_me.rs"), "// skip").expect("write exclude");

        let (tx, rx) = mpsc::channel();
        let mut svc = SearchIndexService::start_for_test(0, tx, snap.clone(), root);

        // Wait until background crawl finishes and persists snapshot.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ready = false;
        while Instant::now() < deadline {
            if let Ok(WorkerMsg::SearchIndexStatus(QuickSearchStatus::Ready { .. })) =
                rx.recv_timeout(Duration::from_millis(50))
            {
                ready = true;
                break;
            }
        }
        assert!(ready, "SearchIndexService must reach Ready state");
        assert!(snap.exists(), "snapshot file must be persisted atomically");
        let reloaded = load_persisted_index(&snap).expect("load persisted snapshot");
        assert!(reloaded.len() >= 4);

        // Structured filter query: ext:rs !exclude
        let qgen = svc.submit_query("ext:rs !exclude".to_owned());
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut matched = None;
        while Instant::now() < deadline {
            if let Ok(WorkerMsg::SearchResults {
                generation,
                results,
                ..
            }) = rx.recv_timeout(Duration::from_millis(50))
                && generation == qgen
            {
                matched = Some(results);
                break;
            }
        }
        let results = matched.expect("expected SearchResults for structured query");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "config.rs");

        // Cooperative cancellation: submitting a newer generation invalidates the older one.
        let old_gen = svc.submit_query("config".to_owned());
        let new_gen = svc.submit_query("type:dir".to_owned());
        assert!(new_gen > old_gen);
        assert_eq!(svc.current_query_gen(), new_gen);

        let mut dir_results = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(WorkerMsg::SearchResults {
                generation,
                results,
                ..
            }) = rx.recv_timeout(Duration::from_millis(50))
                && generation == new_gen
            {
                dir_results = Some(results);
                break;
            }
        }
        let dirs = dir_results.expect("expected SearchResults for type:dir");
        assert!(dirs.iter().any(|r| r.is_dir && r.name == "alpha_dir"));
        assert!(svc.has_loaded_index());

        svc.shutdown();
    }

    #[test]
    fn search_host_opens_renders_and_drops_without_posting_quit() {
        let cfg = ReplacementTaskbarConfig::default();
        let offscreen_mon = MonitorGeometry {
            left_px: -32_000,
            top_px: -32_000,
            width_pt: 1280.0,
            height_pt: 720.0,
            scale: 1.0,
            width_px: 1280,
            height_px: 720,
        };
        let shared_gpu = SharedGpuContext::new().expect("SharedGpuContext");
        let mut host =
            SearchHost::open(shared_gpu, &cfg, offscreen_mon, QuickSearchStatus::Warming)
                .expect("open SearchHost");
        host.render_if_dirty(&cfg);
        assert!(!host.dirty);
        assert!(!host.last_layout.interactive_rects.is_empty());
        drop(host);
    }

    #[test]
    fn search_host_reposition_without_capture_exclusion_does_not_emit_focus_lost() {
        let mut cfg = ReplacementTaskbarConfig::default();
        cfg.hide_in_screenshots = false;
        let offscreen_mon = MonitorGeometry {
            left_px: -32_000,
            top_px: -32_000,
            width_pt: 1280.0,
            height_pt: 720.0,
            scale: 1.0,
            width_px: 1280,
            height_px: 720,
        };
        let shared_gpu = SharedGpuContext::new().expect("SharedGpuContext");
        let mut host =
            SearchHost::open(shared_gpu, &cfg, offscreen_mon, QuickSearchStatus::Warming)
                .expect("open SearchHost");
        let _ = host.window.take_events();
        host.reposition(&cfg, offscreen_mon);
        let events = host.window.take_events();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, kanso_ui::window::OverlayEvent::FocusLost)),
            "reposition must suppress FocusLost when hide_in_screenshots is false, got {events:?}"
        );
    }

    #[test]
    fn watch_filter_ignores_snapshot_dir_modified_and_cache_noise() {
        let root = Path::new(r"C:\Users\Demo");
        let snap = Path::new(r"C:\Users\Demo\AppData\Local\Kanso\file_index.bin");

        assert!(should_ignore_watch_event(
            root,
            snap,
            &DirectoryWatchEvent {
                kind: WatchEventKind::Added,
                rel_path: r"AppData\Local\Kanso\.kanso_snap_123.tmp".to_owned(),
            }
        ));
        assert!(should_ignore_watch_event(
            root,
            snap,
            &DirectoryWatchEvent {
                kind: WatchEventKind::RenamedNew,
                rel_path: r"AppData\Local\Kanso\file_index.bin".to_owned(),
            }
        ));
        assert!(should_ignore_watch_event(
            root,
            snap,
            &DirectoryWatchEvent {
                kind: WatchEventKind::Modified,
                rel_path: r"Documents\notes.txt".to_owned(),
            }
        ));
        assert!(should_ignore_watch_event(
            root,
            snap,
            &DirectoryWatchEvent {
                kind: WatchEventKind::Added,
                rel_path: r"AppData\Local\Temp\scratch.dat".to_owned(),
            }
        ));
        assert!(!should_ignore_watch_event(
            root,
            snap,
            &DirectoryWatchEvent {
                kind: WatchEventKind::Added,
                rel_path: r"Documents\report.pdf".to_owned(),
            }
        ));
        assert!(!should_ignore_watch_event(
            root,
            snap,
            &DirectoryWatchEvent {
                kind: WatchEventKind::Overflow,
                rel_path: String::new(),
            }
        ));
    }

    #[test]
    fn snapshot_inside_watched_root_does_not_loop_rescans_and_recovers_on_refresh() {
        let dir = TempSearchDir::new("noloop");
        let root = dir.0.join("user_home");
        let snap_dir = root.join("AppData").join("Local").join("Kanso");
        let snap = snap_dir.join("file_index.bin");
        fs::create_dir_all(&snap_dir).expect("create snap dir inside root");
        fs::write(root.join("doc.txt"), "hello").expect("write doc");

        let (tx, rx) = mpsc::channel();
        let mut svc = SearchIndexService::start_for_test(0, tx, snap.clone(), root);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ready_count = 0usize;
        while Instant::now() < deadline {
            if let Ok(WorkerMsg::SearchIndexStatus(QuickSearchStatus::Ready { .. })) =
                rx.recv_timeout(Duration::from_millis(50))
            {
                ready_count += 1;
                break;
            }
        }
        assert_eq!(ready_count, 1);

        // Wait 1.6s (more than 2 old 750ms ticks) and verify ZERO self-triggered rescans occur!
        let settle = Instant::now() + Duration::from_millis(1600);
        while Instant::now() < settle {
            if let Ok(WorkerMsg::SearchIndexStatus(QuickSearchStatus::Refreshing { .. })) =
                rx.recv_timeout(Duration::from_millis(50))
            {
                panic!("snapshot write inside watched root must NEVER self-trigger a rescan!");
            }
        }

        // Manual refresh must wake promptly and reach Ready.
        svc.request_refresh();
        let refresh_deadline = Instant::now() + Duration::from_secs(3);
        let mut refreshed_ready = false;
        while Instant::now() < refresh_deadline {
            if let Ok(WorkerMsg::SearchIndexStatus(QuickSearchStatus::Ready { .. })) =
                rx.recv_timeout(Duration::from_millis(50))
            {
                refreshed_ready = true;
                break;
            }
        }
        assert!(
            refreshed_ready,
            "manual refresh must wake and complete promptly"
        );
        svc.shutdown();
    }

    #[test]
    fn default_user_search_roots_includes_profile_and_excludes_os_dirs() {
        let roots = default_user_search_roots();
        assert!(!roots.is_empty());
        for r in &roots {
            let low = r.to_string_lossy().to_ascii_lowercase();
            assert!(!low.ends_with("\\windows"), "must exclude C:\\Windows");
            assert!(
                !low.ends_with("\\program files"),
                "must exclude C:\\Program Files"
            );
            assert!(
                !low.ends_with("\\$recycle.bin"),
                "must exclude $Recycle.Bin"
            );
        }
    }
}

//! Background worker threads, shell synchronization, and shutdown coordination for **Kanso Daemon**.
//!
//! ## Lifecycle Contract
//! - Every worker thread (`ShellSyncWorker`, desktop poller, media worker, backdrop capturer,
//!   auto-hide monitor) shares a [`ShutdownSignal`] (`AtomicBool` + `Condvar`) so shutdown wakes
//!   threads immediately without polling timeouts.
//! - [`shutdown_workers_before_restore`] joins every worker handle BEFORE calling native taskbar
//!   restoration so no late worker can re-hide `Shell_TrayWnd` or overwrite `SPI_SETWORKAREA`.
//! - [`ShellSyncWorker::drop`] is idempotent and joins its thread cleanly on unwind or exit.
//! - Invariant #8: desktop enumeration uses `enumerate_taskbar_windows_excluding`, never
//!   `enumerate_taskbar_windows`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use kanso_notch::{MediaTrackInfo, NotchConfig, cursor_in_notch_trigger_zone};
use kanso_taskbar::{
    AutoHideController, AutoHideTransition, BackdropPacer, BarPosition, ReplacementTaskbarConfig,
    TaskbarEntry, apply_custom_order, merge_taskbar_entries, stabilize_unpinned_order,
};
use kanso_ui::window::OverlayWindow;
use kanso_win32::{
    DesktopStripCapturer, MasterAudioState, MediaCommand, MediaSessionPoller, MediaSnapshot,
    MonitorGeometry, SystemMetricsSnapshot, SystemTelemetrySampler, discover_pinned_shortcuts,
    enumerate_taskbar_windows_excluding, extract_app_icon_rgba, extract_file_icon_rgba,
    init_com_apartment, init_com_mta, read_master_audio_state, shell,
};

use crate::interaction::{QuickSearchItem, QuickSearchStatus};
use crate::notch_host::NotchHost;

pub(crate) struct BackdropFrame {
    pub(crate) generation: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bgra: Vec<u8>,
}

pub(crate) enum WorkerMsg {
    EntriesUpdated(Vec<TaskbarEntry>),
    IconReady {
        key: String,
        rgba: Vec<u8>,
    },
    TelemetryUpdated(SystemMetricsSnapshot),
    AudioUpdated(MasterAudioState),
    MediaUpdated(MediaTrackInfo, Option<Vec<u8>>),
    FullscreenChanged(bool),
    ToggleNotch,
    ToggleQuickSearch,
    SearchIndexStatus(QuickSearchStatus),
    SearchResults {
        generation: u64,
        results: Vec<QuickSearchItem>,
        total_matches: usize,
        elapsed_us: u64,
    },
    AutoHideChanged(bool),
}

pub(crate) fn snapshot_to_track_info(snap: MediaSnapshot) -> (MediaTrackInfo, Option<Vec<u8>>) {
    let has_artwork = snap.thumbnail_rgba.is_some();
    (
        MediaTrackInfo {
            title: snap.title,
            artist: snap.artist,
            app_name: snap.app_name,
            is_playing: snap.is_playing,
            has_session: snap.has_session,
            has_artwork,
        },
        snap.thumbnail_rgba,
    )
}

pub(crate) fn sync_shell_visibility_and_work_area(cfg: &ReplacementTaskbarConfig) {
    if cfg.hide_native_taskbar {
        shell::hide_native_taskbar(cfg.include_secondary_monitors);
    } else {
        shell::restore_native_taskbar_if_modified();
    }

    if cfg.effective_reserve_work_area() {
        let _ = shell::reserve_work_area(
            cfg.position == BarPosition::Bottom,
            cfg.reserved_height_pt(),
        );
    } else if cfg.hide_native_taskbar {
        // Auto-hide or reserve_work_area=false while native taskbar is hidden:
        // expand work area to the full monitor instead of restoring the native taskbar's slot.
        let _ = shell::expand_work_area_to_full_monitor();
    }
}

/// Wakeable shutdown coordinator shared across daemon background workers so clean exit
/// interrupts sleeping workers immediately and allows joining them before restoring the shell.
#[derive(Clone)]
pub(crate) struct ShutdownSignal {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl ShutdownSignal {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    pub(crate) fn signal(&self) {
        let (lock, cvar) = &*self.inner;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        cvar.notify_all();
    }

    /// Sleeps up to `dur` or wakes immediately on shutdown. Returns `true` while still running.
    pub(crate) fn sleep_or_exit(&self, dur: Duration) -> bool {
        let (lock, cvar) = &*self.inner;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return false;
        }
        let (guard, _) = cvar
            .wait_timeout(guard, dur)
            .unwrap_or_else(|e| e.into_inner());
        !*guard
    }
}

/// Visible travel distance (in logical points) for auto-hide slide animations.
///
/// Uses the visible bar footprint (`reserved_height_pt() + 8.0`) instead of `canvas_height_pt()`
/// so the 40 pt tooltip headroom never creates an off-screen dead-zone or opposite easing curves
/// between Reveal and Hide.
pub(crate) fn compute_auto_hide_slide_dist(cfg: &ReplacementTaskbarConfig) -> f32 {
    cfg.reserved_height_pt() + 8.0
}

/// Computes the frame delta time for spring integration. When transitioning out of kernel-blocked
/// idle (`!was_animating`), seeds frame 0 with a nominal 60 Hz step (`1/60 s`) so stale sleep
/// time never causes a 33 ms first-frame jump on Reveal.
pub(crate) fn compute_animation_dt(was_animating: bool, raw_dt_sec: f32) -> f32 {
    if !was_animating {
        1.0 / 60.0
    } else {
        raw_dt_sec.clamp(0.001, 0.033)
    }
}

/// Saturating decrement for `hold_open_count` so unbalanced release paths can never underflow
/// to `usize::MAX` and permanently wedge auto-hide open.
pub(crate) fn decrement_hold_open(counter: &AtomicUsize) {
    let _ = counter.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
        Some(v.saturating_sub(1))
    });
}

/// Applies buffered `EntriesUpdated` snapshots once a press/drag finishes, preserving any
/// custom order changes made during the drag instead of silently dropping poller updates.
pub(crate) fn reconcile_pending_entries(
    is_dragging: bool,
    entries: &mut Vec<TaskbarEntry>,
    pending_entries: &mut Option<Vec<TaskbarEntry>>,
    custom_order: &[String],
) -> bool {
    if is_dragging {
        return false;
    }
    if let Some(mut next) = pending_entries.take() {
        apply_custom_order(&mut next, custom_order);
        *entries = next;
        return true;
    }
    false
}

/// Sequences `WDA_EXCLUDEFROMCAPTURE` toggles against the backdrop capturer gate so Invariant #3
/// has zero TOCTOU window in either direction:
/// - `false -> true`: apply `WDA_EXCLUDEFROMCAPTURE` FIRST, then allow captures.
/// - `true -> false`: disallow captures and drain any in-flight capture via `capture_gate` FIRST,
///   then clear `WDA_EXCLUDEFROMCAPTURE` (`WDA_NONE`).
pub(crate) fn sequence_screenshot_exclusion_toggle(
    hide_in_screenshots: bool,
    capture_allowed: &AtomicBool,
    capture_gate: &Mutex<()>,
    mut set_window_exclusion: impl FnMut(bool),
    mut publish_config: impl FnMut(),
) {
    if hide_in_screenshots {
        set_window_exclusion(true);
        publish_config();
        capture_allowed.store(true, Ordering::Release);
    } else {
        capture_allowed.store(false, Ordering::Release);
        publish_config();
        // Wait for any in-flight `GetDC`/`BitBlt` to finish while `WDA_EXCLUDEFROMCAPTURE` is still on.
        let _drain = capture_gate.lock().unwrap_or_else(|e| e.into_inner());
        drop(_drain);
        set_window_exclusion(false);
    }
}

/// Returns `true` when `AutoHideTransition::Reveal` may safely pre-capture the desktop strip
/// behind the taskbar overlay (either screenshot exclusion is active, or the taskbar HWND is
/// physically confirmed hidden).
pub(crate) const fn can_precapture_on_reveal(
    capture_allowed: bool,
    bar_hwnd_visible: bool,
) -> bool {
    capture_allowed || !bar_hwnd_visible
}

/// Synchronizes physical taskbar overlay HWND visibility with `bar_hwnd_visible` under
/// `capture_gate` so background `Reveal` pre-capture never races `ShowWindow` when `WDA_NONE` is set:
/// - `false -> true`: mark visible under `capture_gate` BEFORE calling `ShowWindow(SW_SHOWNOACTIVATE)`.
/// - `true -> false`: hide and flush DWM FIRST, then clear visible under `capture_gate`.
pub(crate) fn sync_bar_hwnd_visibility(
    visible: bool,
    bar_hwnd_visible: &AtomicBool,
    capture_gate: &Mutex<()>,
    mut apply_visible: impl FnMut(bool),
    mut flush_after_hide: impl FnMut(),
) {
    if bar_hwnd_visible.load(Ordering::Acquire) == visible {
        return;
    }
    if visible {
        {
            let _cap_guard = capture_gate.lock().unwrap_or_else(|e| e.into_inner());
            bar_hwnd_visible.store(true, Ordering::Release);
        }
        apply_visible(true);
    } else {
        apply_visible(false);
        flush_after_hide();
        let _cap_guard = capture_gate.lock().unwrap_or_else(|e| e.into_inner());
        bar_hwnd_visible.store(false, Ordering::Release);
    }
}

/// Joins all daemon background workers cleanly before running the shell-restoration callback
/// so no worker thread can re-hide `Shell_TrayWnd` or re-apply `SPI_SETWORKAREA` after exit.
pub(crate) fn shutdown_workers_before_restore(
    running: &AtomicBool,
    shutdown: &ShutdownSignal,
    worker_handles: Vec<std::thread::JoinHandle<()>>,
    restore_fn: impl FnOnce(),
) {
    running.store(false, Ordering::Release);
    shutdown.signal();
    for handle in worker_handles {
        let _ = handle.join();
    }
    restore_fn();
}

/// Coalescing background worker that executes `SPI_SETWORKAREA` + `SPIF_SENDCHANGE` off the UI
/// thread so switching layouts, edges, or dragging sliders in Studio never stalls rendering.
pub(crate) struct ShellSyncWorker {
    pending: Arc<(Mutex<Option<(ReplacementTaskbarConfig, bool)>>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ShellSyncWorker {
    pub(crate) fn spawn(running: Arc<AtomicBool>) -> Self {
        let pending = Arc::new((
            Mutex::new(None::<(ReplacementTaskbarConfig, bool)>),
            Condvar::new(),
        ));
        let shared = pending.clone();
        let handle = std::thread::Builder::new()
            .name("kanso-shell-sync".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*shared;
                loop {
                    let job = {
                        let Ok(mut guard) = lock.lock() else {
                            break;
                        };
                        while guard.is_none() && running.load(Ordering::Acquire) {
                            match cvar.wait(guard) {
                                Ok(g) => guard = g,
                                Err(_) => return,
                            }
                        }
                        if !running.load(Ordering::Acquire) {
                            break;
                        }
                        guard.take()
                    };
                    if let Some((cfg, invalidate_cache)) = job {
                        if invalidate_cache {
                            shell::invalidate_work_area_cache();
                        }
                        sync_shell_visibility_and_work_area(&cfg);
                    }
                }
            })
            .ok();
        Self { pending, handle }
    }

    pub(crate) fn request(&self, cfg: &ReplacementTaskbarConfig, invalidate_cache: bool) {
        let (lock, cvar) = &*self.pending;
        if let Ok(mut guard) = lock.lock() {
            let prev_invalidate = guard.as_ref().is_some_and(|(_, inv)| *inv);
            *guard = Some((cfg.clone(), invalidate_cache || prev_invalidate));
            cvar.notify_one();
        }
    }

    pub(crate) fn wake_for_exit(&self) {
        let (lock, cvar) = &*self.pending;
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
            cvar.notify_all();
        }
    }

    pub(crate) fn shutdown(&mut self) {
        self.wake_for_exit();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub(crate) fn compute_overlay_bounds_px(
    cfg: &ReplacementTaskbarConfig,
    monitor: MonitorGeometry,
) -> (i32, i32, i32, i32, f32, f32) {
    let canvas_h_pt = cfg.canvas_height_pt().ceil();
    let canvas_h_px = ((canvas_h_pt * monitor.scale).round() as i32).max(24);
    let y_px = match cfg.position {
        BarPosition::Bottom => monitor.top_px + monitor.height_px - canvas_h_px,
        BarPosition::Top => monitor.top_px,
    };
    (
        monitor.left_px,
        y_px,
        monitor.width_px.max(1),
        canvas_h_px,
        monitor.width_pt,
        canvas_h_pt,
    )
}

pub(crate) fn capture_strip_into(
    capturer: &mut DesktopStripCapturer,
    cfg: &ReplacementTaskbarConfig,
    monitor: MonitorGeometry,
    shared_backdrop: &Arc<Mutex<BackdropFrame>>,
    scratch: &mut Vec<u8>,
    gen_counter: &AtomicU64,
) -> bool {
    let (_, strip_y_px, width_px, height_px, _, _) = compute_overlay_bounds_px(cfg, monitor);
    let dst_w = (width_px as u32 / 2).clamp(384, 1024);
    let dst_h = (height_px as u32 / 2).clamp(32, 128);

    if capturer.capture_bgra_into(
        monitor.left_px,
        strip_y_px,
        width_px,
        height_px,
        dst_w,
        dst_h,
        scratch,
    ) {
        let next_gen = gen_counter.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut guard) = shared_backdrop.lock() {
            guard.generation = next_gen;
            guard.width = dst_w;
            guard.height = dst_h;
            guard.bgra.clear();
            guard.bgra.extend_from_slice(scratch);
        }
        return true;
    }
    false
}

/// Maximum icon keys cached by `kanso-desktop-poller` (kept strictly below `renderer::MAX_ICON_CACHE = 256`
/// so evicted renderer icons are automatically re-extracted and never get stuck on letter badges).
const MAX_POLLER_ICON_CACHE: usize = 200;

/// Zero-allocation fingerprint of visible taskbar entries for 250 ms change detection.
pub(crate) fn entry_signature_hash(entries: &[TaskbarEntry]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    entries.len().hash(&mut hasher);
    for e in entries {
        e.id.hash(&mut hasher);
        e.tooltip.hash(&mut hasher);
        e.icon_key.hash(&mut hasher);
        e.is_focused.hash(&mut hasher);
        e.is_minimized.hash(&mut hasher);
        e.windows.len().hash(&mut hasher);
        for w in &e.windows {
            w.hwnd.hash(&mut hasher);
            w.title.hash(&mut hasher);
            w.is_focused.hash(&mut hasher);
            w.is_minimized.hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// Returns `true` when any user-visible telemetry readout changed between two snapshots.
pub(crate) fn telemetry_visibly_changed(
    prev: &SystemMetricsSnapshot,
    next: &SystemMetricsSnapshot,
) -> bool {
    (prev.cpu_usage_pct.round() as i32) != (next.cpu_usage_pct.round() as i32)
        || prev.memory_load_pct != next.memory_load_pct
        || prev.clock_hm != next.clock_hm
        || prev.date_short != next.date_short
        || prev.battery_pct != next.battery_pct
        || prev.battery_charging != next.battery_charging
}

#[cfg(test)]
pub(crate) fn entry_signature(
    entries: &[TaskbarEntry],
) -> Vec<(String, String, bool, bool, usize)> {
    entries
        .iter()
        .map(|e| {
            (
                e.id.clone(),
                e.tooltip.clone(),
                e.is_focused,
                e.is_minimized,
                e.windows.len(),
            )
        })
        .collect()
}

fn pinned_taskbar_dir_mtime() -> Option<std::time::SystemTime> {
    let appdata = std::env::var("APPDATA").ok()?;
    let dir = std::path::Path::new(&appdata)
        .join("Microsoft")
        .join("Internet Explorer")
        .join("Quick Launch")
        .join("User Pinned")
        .join("TaskBar");
    std::fs::metadata(dir).ok()?.modified().ok()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_desktop_poller(
    hwnd_raw: isize,
    excluded_hwnds: Vec<isize>,
    tx: mpsc::Sender<WorkerMsg>,
    shared_config: Arc<Mutex<ReplacementTaskbarConfig>>,
    shared_order: Arc<Mutex<Vec<String>>>,
    shared_entries: Arc<Mutex<Vec<TaskbarEntry>>>,
    is_dragging: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    shutdown: ShutdownSignal,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("kanso-desktop-poller".to_owned())
        .spawn(move || {
            init_com_apartment();
            let mut sampler = SystemTelemetrySampler::new();
            let mut pinned = discover_pinned_shortcuts();
            let mut last_pinned_mtime = pinned_taskbar_dir_mtime();
            let mut prev_entry_ids: Vec<String> = Vec::new();
            let mut extracted_icons: HashSet<String> = HashSet::new();
            let mut extracted_icon_order: VecDeque<String> = VecDeque::new();
            // Negatively cache failed icon lookups (key -> tick of failure) so broken/iconless
            // shortcuts don't hammer SendMessageTimeoutW/SHGetFileInfoW 4x/sec forever.
            let mut failed_icons: HashMap<String, u32> = HashMap::new();
            let mut last_sig_hash: Option<u64> = None;
            let mut last_telemetry: Option<SystemMetricsSnapshot> = None;
            let mut last_audio: Option<MasterAudioState> = None;
            let mut last_fullscreen = false;
            let mut tick: u32 = 0;

            while running.load(Ordering::Acquire) {
                let cfg = shared_config.lock().map(|g| g.clone()).unwrap_or_default();
                if cfg.hide_native_taskbar {
                    shell::keep_native_taskbar_hidden(cfg.include_secondary_monitors);
                }

                if tick.is_multiple_of(8) {
                    let cur_mtime = pinned_taskbar_dir_mtime();
                    if cur_mtime != last_pinned_mtime || tick.is_multiple_of(40) {
                        last_pinned_mtime = cur_mtime;
                        pinned = discover_pinned_shortcuts();
                    }
                }

                let windows = enumerate_taskbar_windows_excluding(&excluded_hwnds);
                let mut entries = merge_taskbar_entries(&pinned, &windows, cfg.show_pinned_apps);
                stabilize_unpinned_order(&mut entries, &prev_entry_ids);
                if let Ok(order) = shared_order.lock() {
                    apply_custom_order(&mut entries, &order);
                }
                prev_entry_ids.clear();
                prev_entry_ids.extend(entries.iter().map(|e| e.id.clone()));

                let sig_hash = entry_signature_hash(&entries);
                let entries_changed = last_sig_hash != Some(sig_hash);
                if entries_changed {
                    // Window/process set changed: allow previously failed icons to retry and prune
                    // stale `hwnd:*` icon keys from closed windows.
                    failed_icons.clear();
                    let live_keys: HashSet<&str> =
                        entries.iter().map(|e| e.icon_key.as_str()).collect();
                    let mut kept_order = VecDeque::with_capacity(extracted_icon_order.len());
                    while let Some(k) = extracted_icon_order.pop_front() {
                        if k.starts_with("hwnd:") && !live_keys.contains(k.as_str()) {
                            extracted_icons.remove(&k);
                        } else {
                            kept_order.push_back(k);
                        }
                    }
                    extracted_icon_order = kept_order;
                }

                let mut woke = false;
                for entry in &entries {
                    if entry.icon_key.is_empty() || extracted_icons.contains(&entry.icon_key) {
                        continue;
                    }
                    if let Some(&failed_tick) = failed_icons.get(&entry.icon_key)
                        && tick.wrapping_sub(failed_tick) < 120
                    {
                        continue;
                    }
                    let rgba_opt = if let Some(ref lnk) = entry.launch_path
                        && entry.icon_key == *lnk
                    {
                        extract_file_icon_rgba(lnk)
                    } else if let Some(win) = entry.windows.first() {
                        extract_app_icon_rgba(win.hwnd, &win.exe_path, win.app_id.as_deref())
                    } else if let Some(ref lnk) = entry.launch_path {
                        extract_file_icon_rgba(lnk)
                    } else {
                        extract_file_icon_rgba(&entry.icon_key)
                    };
                    if let Some(rgba) = rgba_opt {
                        failed_icons.remove(&entry.icon_key);
                        if extracted_icons.insert(entry.icon_key.clone()) {
                            extracted_icon_order.push_back(entry.icon_key.clone());
                            while extracted_icons.len() > MAX_POLLER_ICON_CACHE {
                                if let Some(evicted) = extracted_icon_order.pop_front() {
                                    extracted_icons.remove(&evicted);
                                } else {
                                    break;
                                }
                            }
                        }
                        let _ = tx.send(WorkerMsg::IconReady {
                            key: entry.icon_key.clone(),
                            rgba,
                        });
                        woke = true;
                    } else {
                        failed_icons.insert(entry.icon_key.clone(), tick);
                    }
                }

                if entries_changed {
                    last_sig_hash = Some(sig_hash);
                    if !is_dragging.load(Ordering::Acquire)
                        && let Ok(mut guard) = shared_entries.lock()
                    {
                        *guard = entries.clone();
                    }
                    let _ = tx.send(WorkerMsg::EntriesUpdated(entries));
                    woke = true;
                }

                if tick.is_multiple_of(4) {
                    let snap = sampler.sample_live();
                    let changed = last_telemetry
                        .as_ref()
                        .is_none_or(|prev| telemetry_visibly_changed(prev, &snap));
                    if changed {
                        last_telemetry = Some(snap.clone());
                        let _ = tx.send(WorkerMsg::TelemetryUpdated(snap));
                        woke = true;
                    }
                }

                let audio = read_master_audio_state();
                if audio.available && last_audio != Some(audio) {
                    last_audio = Some(audio);
                    let _ = tx.send(WorkerMsg::AudioUpdated(audio));
                    woke = true;
                }

                if tick.is_multiple_of(2) {
                    let fs = shell::is_fullscreen_app_active();
                    if fs != last_fullscreen {
                        last_fullscreen = fs;
                        let _ = tx.send(WorkerMsg::FullscreenChanged(fs));
                        woke = true;
                    }
                }

                if woke {
                    OverlayWindow::post_wake(hwnd_raw);
                }

                tick = tick.wrapping_add(1);
                if !shutdown.sleep_or_exit(Duration::from_millis(250)) {
                    break;
                }
            }
        })
        .ok()
}

/// Dedicated WinRT GSMTC media worker thread so cross-process COM IPC never stalls
/// `kanso-desktop-poller` and transport commands reuse one persistent worker instead of
/// spawning a new OS thread per click.
pub(crate) fn spawn_media_worker(
    hwnd_raw: isize,
    tx: mpsc::Sender<WorkerMsg>,
    cmd_rx: mpsc::Receiver<MediaCommand>,
    media_enabled: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("kanso-media-worker".to_owned())
        .spawn(move || {
            init_com_mta();
            let mut poller = MediaSessionPoller::new();
            let mut last_media = MediaTrackInfo::default();

            while running.load(Ordering::Acquire) {
                let active = media_enabled.load(Ordering::Acquire);
                match cmd_rx.recv_timeout(Duration::from_millis(if active { 500 } else { 750 })) {
                    Ok(cmd) => {
                        poller.execute_command(cmd);
                        while let Ok(extra) = cmd_rx.try_recv() {
                            poller.execute_command(extra);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                if !running.load(Ordering::Acquire) {
                    break;
                }
                if !media_enabled.load(Ordering::Acquire) {
                    if last_media.has_session {
                        last_media = MediaTrackInfo::default();
                        let _ = tx.send(WorkerMsg::MediaUpdated(last_media.clone(), None));
                        OverlayWindow::post_wake(hwnd_raw);
                    }
                    continue;
                }
                let (next, art) = snapshot_to_track_info(poller.poll());
                if next != last_media {
                    last_media = next.clone();
                    let _ = tx.send(WorkerMsg::MediaUpdated(next, art));
                    OverlayWindow::post_wake(hwnd_raw);
                }
            }
        })
        .ok()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_backdrop_capturer(
    hwnd_raw: isize,
    shared_config: Arc<Mutex<ReplacementTaskbarConfig>>,
    shared_notch_config: Arc<Mutex<NotchConfig>>,
    auto_hide_revealed: Arc<AtomicBool>,
    notch_glass_visible: Arc<AtomicBool>,
    capture_allowed: Arc<AtomicBool>,
    capture_gate: Arc<Mutex<()>>,
    shared_backdrop: Arc<Mutex<BackdropFrame>>,
    backdrop_gen: Arc<AtomicU64>,
    shared_notch_backdrop: Arc<Mutex<BackdropFrame>>,
    notch_backdrop_gen: Arc<AtomicU64>,
    display_gen: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
    shutdown: ShutdownSignal,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("kanso-backdrop-capturer".to_owned())
        .spawn(move || {
            // Dedicated capturers prevent alternating taskbar/notch dimensions from thrashing
            // `CreateDIBSection` twice per capture cycle.
            let mut bar_capturer = DesktopStripCapturer::new();
            let mut notch_capturer = DesktopStripCapturer::new();
            let mut last_bgra: Vec<u8> = Vec::new();
            let mut last_notch_bgra: Vec<u8> = Vec::new();
            let mut last_display_gen = display_gen.load(Ordering::Acquire);
            let started = Instant::now();
            let mut pacer = BackdropPacer::new(0);

            while running.load(Ordering::Acquire) {
                let cur_display_gen = display_gen.load(Ordering::Acquire);
                if cur_display_gen != last_display_gen {
                    last_display_gen = cur_display_gen;
                    bar_capturer.invalidate();
                    notch_capturer.invalidate();
                    last_bgra.clear();
                    last_notch_bgra.clear();
                }

                let cfg = shared_config.lock().map(|g| g.clone()).unwrap_or_default();

                // Invariant #3: pause continuous capture whenever overlays are visible in screenshots
                // to prevent feedback loops.
                if !cfg.hide_in_screenshots || !capture_allowed.load(Ordering::Acquire) {
                    if !shutdown.sleep_or_exit(Duration::from_millis(100)) {
                        break;
                    }
                    continue;
                }

                let capture_bar = !cfg.auto_hide || auto_hide_revealed.load(Ordering::Acquire);
                let capture_notch = notch_glass_visible.load(Ordering::Acquire);

                if !capture_bar && !capture_notch {
                    last_bgra.clear();
                    last_notch_bgra.clear();
                    if !shutdown.sleep_or_exit(Duration::from_millis(100)) {
                        break;
                    }
                    continue;
                }

                let monitor = shell::primary_monitor_geometry();
                let now_ms = started.elapsed().as_millis() as u64;
                let mut captured_any = false;

                {
                    let _cap_guard = capture_gate.lock().unwrap_or_else(|e| e.into_inner());
                    if !capture_allowed.load(Ordering::Acquire) {
                        continue;
                    }

                    if capture_bar
                        && capture_strip_into(
                            &mut bar_capturer,
                            &cfg,
                            monitor,
                            &shared_backdrop,
                            &mut last_bgra,
                            &backdrop_gen,
                        )
                    {
                        captured_any = true;
                    } else if !capture_bar {
                        last_bgra.clear();
                    }

                    if capture_notch {
                        let notch_cfg = shared_notch_config
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_default();
                        let (nx, ny, nw, nh, _, _) =
                            NotchHost::compute_bounds_px(&notch_cfg, monitor);
                        let dst_w = (nw as u32 / 2).clamp(160, 512);
                        let dst_h = (nh as u32 / 2).clamp(64, 192);
                        if notch_capturer.capture_bgra_into(
                            nx,
                            ny,
                            nw,
                            nh,
                            dst_w,
                            dst_h,
                            &mut last_notch_bgra,
                        ) {
                            let next_gen = notch_backdrop_gen.fetch_add(1, Ordering::AcqRel) + 1;
                            if let Ok(mut guard) = shared_notch_backdrop.lock() {
                                guard.generation = next_gen;
                                guard.width = dst_w;
                                guard.height = dst_h;
                                guard.bgra.clear();
                                guard.bgra.extend_from_slice(&last_notch_bgra);
                            }
                            captured_any = true;
                        }
                    } else {
                        last_notch_bgra.clear();
                    }
                }

                if captured_any {
                    pacer.record_activity(now_ms, shell::foreground_window_id());
                    OverlayWindow::post_wake(hwnd_raw);
                }

                let sleep_ms = pacer
                    .next_sleep_ms(started.elapsed().as_millis() as u64)
                    .max(8);
                let mut slept = 0u64;
                while slept < sleep_ms && running.load(Ordering::Acquire) {
                    let step = (sleep_ms - slept).min(24);
                    if !shutdown.sleep_or_exit(Duration::from_millis(step)) {
                        break;
                    }
                    slept += step;
                    let fg = shell::foreground_window_id();
                    if pacer.fg_changed(fg) {
                        pacer.record_activity(started.elapsed().as_millis() as u64, fg);
                        break;
                    }
                }
            }
        })
        .ok()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_auto_hide_monitor(
    hwnd_raw: isize,
    tx: mpsc::Sender<WorkerMsg>,
    shared_config: Arc<Mutex<ReplacementTaskbarConfig>>,
    shared_notch_config: Arc<Mutex<NotchConfig>>,
    auto_hide_revealed: Arc<AtomicBool>,
    bar_hwnd_visible: Arc<AtomicBool>,
    hold_open_count: Arc<AtomicUsize>,
    capture_allowed: Arc<AtomicBool>,
    capture_gate: Arc<Mutex<()>>,
    shared_backdrop: Arc<Mutex<BackdropFrame>>,
    backdrop_gen: Arc<AtomicU64>,
    display_gen: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
    shutdown: ShutdownSignal,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("kanso-auto-hide".to_owned())
        .spawn(move || {
            let started = Instant::now();
            let mut ctrl = AutoHideController::new(auto_hide_revealed.load(Ordering::Acquire));
            let mut reveal_capturer = DesktopStripCapturer::new();
            let mut reveal_scratch = Vec::new();
            let mut last_display_gen = display_gen.load(Ordering::Acquire);
            let mut notch_in_trigger = false;

            while running.load(Ordering::Acquire) {
                let cur_display_gen = display_gen.load(Ordering::Acquire);
                if cur_display_gen != last_display_gen {
                    last_display_gen = cur_display_gen;
                    reveal_capturer.invalidate();
                    reveal_scratch.clear();
                }

                let cfg = shared_config.lock().map(|g| g.clone()).unwrap_or_default();
                let notch_cfg = shared_notch_config
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                let notch_watch = notch_cfg.enabled
                    && notch_cfg.auto_hide
                    && notch_cfg.expand_on_hover
                    && cfg.position != BarPosition::Top;

                if !cfg.auto_hide && !notch_watch {
                    notch_in_trigger = false;
                    let _ = ctrl.step(
                        false,
                        cfg.position,
                        None,
                        MonitorGeometry::default(),
                        cfg.reserved_height_pt(),
                        false,
                        started.elapsed().as_millis() as u64,
                    );
                    if !auto_hide_revealed.swap(true, Ordering::AcqRel) {
                        let _ = tx.send(WorkerMsg::AutoHideChanged(true));
                        OverlayWindow::post_wake(hwnd_raw);
                    }
                    if !shutdown.sleep_or_exit(Duration::from_millis(120)) {
                        break;
                    }
                    continue;
                }

                let cursor = shell::cursor_position_px();
                let monitor = shell::primary_monitor_geometry();

                if notch_watch {
                    let hit = cursor_in_notch_trigger_zone(
                        cursor,
                        monitor.left_px,
                        monitor.top_px,
                        monitor.width_px,
                        monitor.scale,
                        notch_cfg.width_scale,
                    );
                    if hit || notch_in_trigger {
                        notch_in_trigger = hit;
                        OverlayWindow::post_wake(hwnd_raw);
                    }
                } else {
                    notch_in_trigger = false;
                }

                let now_ms = started.elapsed().as_millis() as u64;
                if !cfg.auto_hide {
                    // Always step `AutoHideController` with `enabled = false` so its internal
                    // `is_revealed` stays synchronized across auto-hide OFF -> ON toggles.
                    let _ = ctrl.step(
                        false,
                        cfg.position,
                        cursor,
                        monitor,
                        cfg.reserved_height_pt(),
                        false,
                        now_ms,
                    );
                    if !auto_hide_revealed.swap(true, Ordering::AcqRel) {
                        let _ = tx.send(WorkerMsg::AutoHideChanged(true));
                        OverlayWindow::post_wake(hwnd_raw);
                    }
                    if !shutdown.sleep_or_exit(Duration::from_millis(32)) {
                        break;
                    }
                    continue;
                }

                let hold = hold_open_count.load(Ordering::Acquire) > 0
                    || shell::is_windows_shell_flyout_open();

                match ctrl.step(
                    cfg.auto_hide,
                    cfg.position,
                    cursor,
                    monitor,
                    cfg.reserved_height_pt(),
                    hold,
                    now_ms,
                ) {
                    AutoHideTransition::Reveal => {
                        // Invariant #3: pre-capture clean desktop pixels before revealing the bar,
                        // synchronized with `capture_gate` so we never race `WDA_NONE`.
                        {
                            let _cap_guard = capture_gate.lock().unwrap_or_else(|e| e.into_inner());
                            if can_precapture_on_reveal(
                                capture_allowed.load(Ordering::Acquire),
                                bar_hwnd_visible.load(Ordering::Acquire),
                            ) {
                                reveal_scratch.clear();
                                let _ = capture_strip_into(
                                    &mut reveal_capturer,
                                    &cfg,
                                    monitor,
                                    &shared_backdrop,
                                    &mut reveal_scratch,
                                    &backdrop_gen,
                                );
                            }
                        }
                        auto_hide_revealed.store(true, Ordering::Release);
                        let _ = tx.send(WorkerMsg::AutoHideChanged(true));
                        OverlayWindow::post_wake(hwnd_raw);
                    }
                    AutoHideTransition::Hide => {
                        auto_hide_revealed.store(false, Ordering::Release);
                        let _ = tx.send(WorkerMsg::AutoHideChanged(false));
                        OverlayWindow::post_wake(hwnd_raw);
                    }
                    AutoHideTransition::Unchanged => {}
                }

                if !shutdown.sleep_or_exit(Duration::from_millis(16)) {
                    break;
                }
            }
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_signal_is_idempotent_and_wakes_immediately() {
        let sig = Arc::new(ShutdownSignal::new());
        let sig2 = sig.clone();
        let h = std::thread::spawn(move || sig2.sleep_or_exit(Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(10));
        sig.signal();
        sig.signal();
        assert!(!h.join().expect("join sleeper"));
        assert!(!sig.sleep_or_exit(Duration::from_secs(10)));
    }

    #[test]
    fn shell_sync_worker_shutdown_and_drop_are_idempotent() {
        let running = Arc::new(AtomicBool::new(true));
        let mut worker = ShellSyncWorker::spawn(running.clone());
        worker.wake_for_exit();
        running.store(false, Ordering::Release);
        worker.shutdown();
        worker.shutdown();
        drop(worker);
    }
}

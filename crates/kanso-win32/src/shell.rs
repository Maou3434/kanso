//! Zero-registry Windows native taskbar visibility and desktop work-area control.
//!
//! Uses purely in-memory Win32 calls:
//! - `ShowWindow(Shell_TrayWnd, SW_HIDE / SW_SHOW)`
//! - `SystemParametersInfoW(SPI_SETWORKAREA, ..., SPIF_SENDCHANGE)` (never `SPIF_UPDATEINIFILE`)
//! - In-process `SetConsoleCtrlHandler` + panic hook for normal termination, `Ctrl+C`/console
//!   close, and Rust panics.
//! - Optional passive out-of-process watchdog ([`run_watchdog_wait`]) coordinated via a named
//!   [`CleanExitSignal`] event and the single-instance mutex to recover after forced termination
//!   (`TerminateProcess` / Task Manager End Task) or native crashes without creating competing
//!   shell controllers.
//!
//! Note: In-process handlers cannot execute after forced termination, native crashes, or power
//! loss; and an out-of-process watchdog cannot recover if the entire process tree is killed or
//! `explorer.exe` is unavailable. In those cases, run `kanso-daemon.exe --restore` (or reboot,
//! since Kanso performs zero Windows Registry writes).

use thiserror::Error;

/// Structured error type for zero-registry Win32 shell visibility and work-area transitions.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ShellError {
    #[error("shell control requires Windows")]
    UnsupportedPlatform,
    #[error("failed to query display monitor geometry")]
    MonitorQueryFailed,
    #[error("native Windows taskbar handle was not found")]
    TaskbarNotFound,
    #[error("system rejected in-memory work-area update")]
    WorkAreaUpdateRejected,
    #[error("failed to restore shell state during {operation}")]
    RestoreFailed { operation: &'static str },
}

impl ShellError {
    /// Returns `true` when callers can retry, fall back, or reconcile without terminating.
    #[must_use]
    pub const fn is_recoverable(&self) -> bool {
        matches!(
            self,
            Self::TaskbarNotFound | Self::WorkAreaUpdateRejected | Self::MonitorQueryFailed
        )
    }
}

/// Checked wrapper around [`hide_native_taskbar`] returning [`ShellError`] on failure.
pub fn try_hide_native_taskbar(include_secondary: bool) -> Result<usize, ShellError> {
    #[cfg(target_os = "windows")]
    {
        let hidden = hide_native_taskbar(include_secondary);
        if hidden > 0 {
            Ok(hidden)
        } else {
            Err(ShellError::TaskbarNotFound)
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = include_secondary;
        Err(ShellError::UnsupportedPlatform)
    }
}

/// Checked wrapper around [`reserve_work_area`] returning [`ShellError`] on failure.
pub fn try_reserve_work_area(bottom_edge: bool, reserve_pt: f32) -> Result<(), ShellError> {
    #[cfg(target_os = "windows")]
    {
        if reserve_work_area(bottom_edge, reserve_pt) {
            Ok(())
        } else {
            Err(ShellError::WorkAreaUpdateRejected)
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (bottom_edge, reserve_pt);
        Err(ShellError::UnsupportedPlatform)
    }
}

/// Checked wrapper around [`expand_work_area_to_full_monitor`] returning [`ShellError`] on failure.
pub fn try_expand_work_area_to_full_monitor() -> Result<(), ShellError> {
    #[cfg(target_os = "windows")]
    {
        if expand_work_area_to_full_monitor() {
            Ok(())
        } else {
            Err(ShellError::WorkAreaUpdateRejected)
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(ShellError::UnsupportedPlatform)
    }
}

/// Physical and logical geometry of a single display monitor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonitorGeometry {
    pub left_px: i32,
    pub top_px: i32,
    pub width_pt: f32,
    pub height_pt: f32,
    pub scale: f32,
    pub width_px: i32,
    pub height_px: i32,
}

impl Default for MonitorGeometry {
    fn default() -> Self {
        Self {
            left_px: 0,
            top_px: 0,
            width_pt: 1920.0,
            height_pt: 1080.0,
            scale: 1.0,
            width_px: 1920,
            height_px: 1080,
        }
    }
}

/// Complete physical-pixel and per-monitor DPI snapshot for a single display.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonitorDescriptor {
    /// Stable handle identifier (`HMONITOR` cast to `isize` on Windows, or synthetic ID in tests).
    pub id: isize,
    /// Full physical monitor rectangle `[left, top, right, bottom]` (may include negative coords).
    pub bounds_px: [i32; 4],
    /// Current physical work area `[left, top, right, bottom]` excluding docked shell bars.
    pub work_area_px: [i32; 4],
    /// Effective DPI for this monitor (e.g. `96` = 100%, `120` = 125%, `144` = 150%).
    pub dpi: u32,
    /// Effective DPI scale factor (`dpi / 96.0`, clamped to `>= 0.5`).
    pub scale: f32,
    /// `true` when this monitor is the OS primary display (`MONITORINFOF_PRIMARY`).
    pub is_primary: bool,
}

impl MonitorDescriptor {
    /// Converts this descriptor into a [`MonitorGeometry`] using the monitor's own effective scale.
    #[must_use]
    pub fn geometry(&self) -> MonitorGeometry {
        let [l, t, r, b] = self.bounds_px;
        let width_px = r.saturating_sub(l).max(1);
        let height_px = b.saturating_sub(t).max(1);
        let scale = if self.scale.is_finite() {
            self.scale.max(0.5)
        } else {
            1.0
        };
        MonitorGeometry {
            left_px: l,
            top_px: t,
            width_pt: width_px as f32 / scale,
            height_pt: height_px as f32 / scale,
            scale,
            width_px,
            height_px,
        }
    }

    /// Returns `true` when physical screen coordinate `(x, y)` lies inside `[left, right) × [top, bottom)`.
    #[must_use]
    pub const fn contains_point_px(&self, x: i32, y: i32) -> bool {
        let [l, t, r, b] = self.bounds_px;
        x >= l && x < r && y >= t && y < b
    }
}

/// Summary of display hot-plug, primary-switch, geometry, and per-monitor DPI changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisplayTopologyChange {
    pub added_ids: Vec<isize>,
    pub removed_ids: Vec<isize>,
    pub primary_changed: bool,
    pub dpi_changed_ids: Vec<isize>,
    pub geometry_changed_ids: Vec<isize>,
}

impl DisplayTopologyChange {
    /// Returns `true` if any display change requires re-syncing overlay placement or work area.
    #[must_use]
    pub fn requires_shell_resync(&self) -> bool {
        !self.added_ids.is_empty()
            || !self.removed_ids.is_empty()
            || self.primary_changed
            || !self.dpi_changed_ids.is_empty()
            || !self.geometry_changed_ids.is_empty()
    }
}

/// Selects the primary display from `monitors` (preferring `is_primary`, then the display
/// containing `(0, 0)`, then the first entry).
#[must_use]
pub fn resolve_primary_monitor(monitors: &[MonitorDescriptor]) -> Option<MonitorDescriptor> {
    monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.iter().find(|m| m.contains_point_px(0, 0)))
        .or_else(|| monitors.first())
        .copied()
}

/// Computes a deterministic [`DisplayTopologyChange`] between two monitor snapshots.
#[must_use]
pub fn diff_display_topologies(
    prev: &[MonitorDescriptor],
    next: &[MonitorDescriptor],
) -> DisplayTopologyChange {
    use std::collections::BTreeMap;

    let prev_map: BTreeMap<isize, &MonitorDescriptor> = prev.iter().map(|m| (m.id, m)).collect();
    let next_map: BTreeMap<isize, &MonitorDescriptor> = next.iter().map(|m| (m.id, m)).collect();

    let mut change = DisplayTopologyChange {
        primary_changed: resolve_primary_monitor(prev).map(|m| m.id)
            != resolve_primary_monitor(next).map(|m| m.id),
        ..DisplayTopologyChange::default()
    };

    for (&id, nm) in &next_map {
        match prev_map.get(&id) {
            None => change.added_ids.push(id),
            Some(pm) => {
                if pm.dpi != nm.dpi {
                    change.dpi_changed_ids.push(id);
                }
                if pm.bounds_px != nm.bounds_px || pm.work_area_px != nm.work_area_px {
                    change.geometry_changed_ids.push(id);
                }
            }
        }
    }
    for &id in prev_map.keys() {
        if !next_map.contains_key(&id) {
            change.removed_ids.push(id);
        }
    }
    change
}

/// Computes the physical-pixel taskbar overlay rectangle `[left, top, right, bottom]` strictly
/// inside `monitor.bounds_px`, scaling `canvas_height_pt` by that monitor's own effective DPI.
#[must_use]
pub fn compute_taskbar_rect_for_monitor(
    monitor: &MonitorDescriptor,
    bottom_edge: bool,
    canvas_height_pt: f32,
) -> [i32; 4] {
    let [l, t, r, b] = monitor.bounds_px;
    let total_h = b.saturating_sub(t).max(1);
    let scale = if monitor.scale.is_finite() {
        monitor.scale.max(0.5)
    } else {
        1.0
    };
    let raw_h = if canvas_height_pt.is_finite() {
        (canvas_height_pt.max(0.0) * scale).round() as i32
    } else {
        0
    };
    let h = raw_h.clamp(1, total_h);
    if bottom_edge {
        [l, b.saturating_sub(h), r, b]
    } else {
        [l, t, r, t.saturating_add(h)]
    }
}

/// Computes the physical-pixel work area `[left, top, right, bottom]` inside `monitor.bounds_px`
/// reserving `reserve_pt` scaled by that monitor's own effective DPI.
#[must_use]
pub fn compute_work_area_for_monitor(
    monitor: &MonitorDescriptor,
    bottom_edge: bool,
    reserve_pt: f32,
) -> [i32; 4] {
    let scale = if monitor.scale.is_finite() {
        monitor.scale.max(0.5)
    } else {
        1.0
    };
    let reserve_px = if reserve_pt.is_finite() {
        (reserve_pt.max(0.0) * scale).round() as i32
    } else {
        0
    };
    compute_reserved_work_area(monitor.bounds_px, bottom_edge, reserve_px)
}

/// Enumerates all active display monitors with their bounds, work areas, and effective per-monitor DPI.
#[must_use]
pub fn enumerate_monitors() -> Vec<MonitorDescriptor> {
    #[cfg(target_os = "windows")]
    {
        win_imp::enumerate_monitors()
    }
    #[cfg(not(target_os = "windows"))]
    {
        vec![MonitorDescriptor {
            id: 1,
            bounds_px: [0, 0, 1920, 1080],
            work_area_px: [0, 0, 1920, 1080],
            dpi: 96,
            scale: 1.0,
            is_primary: true,
        }]
    }
}

/// Computes a screen work-area `[left, top, right, bottom]` inside `monitor` `[l, t, r, b]`
/// reserving `reserve_px` on either the bottom or top edge.
#[must_use]
pub fn compute_reserved_work_area(
    monitor: [i32; 4],
    bottom_edge: bool,
    reserve_px: i32,
) -> [i32; 4] {
    let [l, t, r, b] = monitor;
    let total_h = b.saturating_sub(t).max(1);
    let clamped = reserve_px.clamp(0, total_h / 3);
    if bottom_edge {
        [l, t, r, b.saturating_sub(clamped)]
    } else {
        [l, t.saturating_add(clamped), r, b]
    }
}

/// Returns primary monitor dimensions in logical points and physical pixels.
#[must_use]
pub fn primary_monitor_geometry() -> MonitorGeometry {
    #[cfg(target_os = "windows")]
    {
        win_imp::primary_monitor_geometry()
    }
    #[cfg(not(target_os = "windows"))]
    {
        MonitorGeometry::default()
    }
}

/// Hides the native Windows taskbar (`Shell_TrayWnd`, and optionally `Shell_SecondaryTrayWnd`).
/// Returns the number of windows hidden.
pub fn hide_native_taskbar(include_secondary: bool) -> usize {
    #[cfg(target_os = "windows")]
    {
        win_imp::hide_native_taskbar(include_secondary)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = include_secondary;
        0
    }
}

/// Ensures the native Windows taskbar stays hidden if Explorer re-shows it.
pub fn keep_native_taskbar_hidden(include_secondary: bool) {
    #[cfg(target_os = "windows")]
    {
        win_imp::keep_native_taskbar_hidden(include_secondary);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = include_secondary;
    }
}

/// Reserves `reserve_pt` along the primary monitor's bottom or top edge via in-memory `SPI_SETWORKAREA`.
pub fn reserve_work_area(bottom_edge: bool, reserve_pt: f32) -> bool {
    #[cfg(target_os = "windows")]
    {
        win_imp::reserve_work_area(bottom_edge, reserve_pt)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (bottom_edge, reserve_pt);
        false
    }
}

/// Expands the desktop work area to the full primary monitor bounds (`rcMonitor`) while
/// preserving the original work area for clean restoration on exit.
///
/// Used when the native Windows taskbar is hidden and Kanso is in auto-hide (or non-reserving)
/// mode so maximized windows reach the screen edge instead of stopping above the invisible
/// native taskbar's old slot.
pub fn expand_work_area_to_full_monitor() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_imp::expand_work_area_to_full_monitor()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Clears the cached last-applied work-area rect so the next work-area call always re-applies
/// (used after `WM_DISPLAYCHANGE`, `WM_DPICHANGED`, or `TaskbarCreated`).
pub fn invalidate_work_area_cache() {
    #[cfg(target_os = "windows")]
    {
        win_imp::invalidate_work_area_cache();
    }
}

/// Restores the original screen work area captured before [`reserve_work_area`],
/// forcing recalculation from `Shell_TrayWnd` if no saved work area matches.
pub fn restore_work_area() {
    #[cfg(target_os = "windows")]
    {
        win_imp::restore_work_area_inner(true);
    }
}

/// Restores the original screen work area only if Kanso previously modified or captured it.
pub fn restore_work_area_if_modified() {
    #[cfg(target_os = "windows")]
    {
        win_imp::restore_work_area_inner(false);
    }
}

/// Shows the native Windows taskbar and restores the desktop work area cleanly.
pub fn restore_native_taskbar_now() {
    #[cfg(target_os = "windows")]
    {
        win_imp::restore_native_taskbar_inner(true);
    }
}

/// Restores the native Windows taskbar and/or screen work area only if Kanso previously
/// hid the taskbar or modified the work area (used by in-process cleanup and runtime toggles).
pub fn restore_native_taskbar_if_modified() {
    #[cfg(target_os = "windows")]
    {
        win_imp::restore_native_taskbar_inner(false);
    }
}

/// Enables Per-Monitor V2 DPI awareness so Win32 monitor rectangles and `GetCursorPos` share true physical pixels.
pub fn init_dpi_awareness() {
    #[cfg(target_os = "windows")]
    {
        win_imp::init_dpi_awareness();
    }
}

/// Returns `true` when `stem` (case-insensitive) belongs to a Windows 11 Start / Search / Shell flyout host.
#[must_use]
pub fn is_shell_flyout_exe_stem(stem: &str) -> bool {
    let trimmed = stem.trim();
    trimmed.eq_ignore_ascii_case("startmenuexperiencehost")
        || trimmed.eq_ignore_ascii_case("searchhost")
        || trimmed.eq_ignore_ascii_case("searchapp")
        || trimmed.eq_ignore_ascii_case("shellexperiencehost")
}

/// Returns `true` while the Windows Start Menu, Search, Quick Settings, or Notification flyout
/// is currently open and uncloaked in the foreground.
#[must_use]
pub fn is_windows_shell_flyout_open() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_imp::is_windows_shell_flyout_open()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Returns `true` when the active foreground window covers the entire **primary** monitor
/// (e.g., borderless fullscreen game or fullscreen video player), excluding the Windows desktop
/// (`Progman` / `WorkerW`) and normal captioned maximized windows (`WS_CAPTION`).
#[must_use]
pub fn is_fullscreen_app_active() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_imp::is_fullscreen_app_active()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Returns the current foreground `HWND` identifier (`0` if unavailable), used to wake glass
/// capture immediately on Alt-Tab and window switches.
#[must_use]
pub fn foreground_window_id() -> isize {
    #[cfg(target_os = "windows")]
    {
        win_imp::foreground_window_id()
    }
    #[cfg(not(target_os = "windows"))]
    {
        0
    }
}

/// Returns the current global cursor position in physical screen pixels (`GetCursorPos`).
#[must_use]
pub fn cursor_position_px() -> Option<(i32, i32)> {
    #[cfg(target_os = "windows")]
    {
        win_imp::cursor_position_px()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Outcome returned by [`run_watchdog_wait`] after monitoring a parent daemon process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchdogOutcome {
    /// The parent signaled clean exit (normal quit, `WM_ENDSESSION`, `Ctrl+C`, or panic hook);
    /// the watchdog exited without touching the shell.
    ParentExitedCleanly,
    /// The parent terminated abnormally without signaling clean exit; the watchdog acquired
    /// exclusive shell ownership and executed recovery once.
    RecoveredAfterAbnormalExit,
    /// The parent exited abnormally, but another daemon instance already holds the single-instance
    /// mutex; recovery was skipped to prevent competing shell controllers.
    SkippedCompetingController,
    /// Invalid empty synchronization object names were supplied.
    InvalidConfiguration,
}

/// Process-owned manual-reset kernel event used to tell a passive watchdog whether the daemon
/// completed in-process taskbar restoration before exiting.
///
/// Dropping [`CleanExitSignal`] without calling [`Self::mark_clean_exit`] leaves the event
/// unsignaled, allowing a watching process to detect forced termination (`TerminateProcess`)
/// or unrecoverable native crashes.
pub struct CleanExitSignal {
    #[cfg(target_os = "windows")]
    handle: isize,
}

impl CleanExitSignal {
    /// Creates a new unsignaled manual-reset named kernel event (e.g. `Local\KansoCleanExit_<pid>`).
    #[must_use]
    pub fn create(name: &str) -> Option<Self> {
        #[cfg(target_os = "windows")]
        {
            win_imp::create_clean_exit_signal(name).map(|handle| Self { handle })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = name;
            None
        }
    }

    /// Marks that the owning process has completed taskbar restoration and is exiting cleanly.
    pub fn mark_clean_exit(&self) {
        #[cfg(target_os = "windows")]
        {
            win_imp::signal_clean_exit_handle(self.handle);
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for CleanExitSignal {
    fn drop(&mut self) {
        win_imp::close_handle_raw(self.handle);
    }
}

/// Exclusive named-mutex guard used by the watchdog and integration tests to guarantee
/// at most one active shell controller at any time.
pub struct ShellControllerLock {
    #[cfg(target_os = "windows")]
    handle: isize,
    #[cfg(target_os = "windows")]
    name: String,
}

impl ShellControllerLock {
    /// Attempts to acquire a named local Win32 mutex without blocking.
    /// Returns `None` if another process already owns the mutex or this process already holds it.
    #[must_use]
    pub fn try_acquire(name: &str) -> Option<Self> {
        #[cfg(target_os = "windows")]
        {
            win_imp::try_acquire_named_mutex(name).map(|handle| Self {
                handle,
                name: name.to_owned(),
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = name;
            None
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for ShellControllerLock {
    fn drop(&mut self) {
        win_imp::release_and_close_named_mutex(self.handle, &self.name);
    }
}

/// Registers the current daemon's [`CleanExitSignal`] so process-exit hooks (`Ctrl+C`, panic,
/// and normal shutdown via [`mark_process_clean_exit`]) notify the passive watchdog cleanly.
pub fn register_process_clean_exit_signal(signal: CleanExitSignal) {
    #[cfg(target_os = "windows")]
    {
        win_imp::register_process_clean_exit_signal(signal);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = signal;
    }
}

/// Signals the registered process [`CleanExitSignal`] after taskbar restoration completes on a
/// clean exit path. Must NOT be called when merely toggling `hide_native_taskbar = false` at runtime.
pub fn mark_process_clean_exit() {
    #[cfg(target_os = "windows")]
    {
        win_imp::mark_process_clean_exit();
    }
}

/// Blocks passively (`0%` CPU via kernel wait) until either `parent_pid` terminates or
/// `clean_event_name` is signaled.
///
/// If the parent exits without signaling `clean_event_name`, this function acquires
/// `instance_mutex_name` exclusively before invoking `on_recover` and marks `clean_event_name`
/// so neither a newly launched daemon nor a concurrent watchdog can race or double-restore.
pub fn run_watchdog_wait<F: FnOnce()>(
    parent_pid: u32,
    clean_event_name: &str,
    instance_mutex_name: &str,
    on_recover: F,
) -> WatchdogOutcome {
    #[cfg(target_os = "windows")]
    {
        win_imp::run_watchdog_wait(
            parent_pid,
            clean_event_name,
            instance_mutex_name,
            on_recover,
        )
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (
            parent_pid,
            clean_event_name,
            instance_mutex_name,
            on_recover,
        );
        WatchdogOutcome::InvalidConfiguration
    }
}

/// Installs in-process `SetConsoleCtrlHandler` (`Ctrl+C`, `Ctrl+Break`, console close) and
/// Rust panic hooks that invoke [`restore_native_taskbar_now`] and [`mark_process_clean_exit`].
///
/// These hooks cover console interruption and unwinding Rust panics, but **cannot** execute
/// after forced termination (`TerminateProcess`), native crashes (`abort`/SEH), or power loss;
/// pair with [`run_watchdog_wait`] and `--restore` for out-of-process recovery.
pub fn install_emergency_restore_hooks() {
    #[cfg(target_os = "windows")]
    {
        win_imp::install_emergency_restore_hooks();
    }
}

/// Installs `SetConsoleCtrlHandler` and panic hooks using a custom restore callback.
///
/// Primarily intended for isolated Windows integration tests that verify real console-control
/// and panic-hook delivery without mutating the user's live desktop taskbar.
pub fn install_emergency_restore_hooks_with(on_restore: fn()) {
    #[cfg(target_os = "windows")]
    {
        win_imp::install_emergency_restore_hooks_with(on_restore);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = on_restore;
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use super::*;
    use std::cell::Cell;
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::mem::{MaybeUninit, size_of};
    use std::path::Path;
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, Once, OnceLock};
    use std::thread::ThreadId;
    use windows_sys::Win32::Foundation::{
        BOOL, CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, HWND, LPARAM, POINT, RECT,
        WAIT_ABANDONED, WAIT_FAILED, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
        MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
    };
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, OpenProcess,
        PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        QueryFullProcessImageNameW, ReleaseMutex, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
        WaitForMultipleObjects, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForSystem,
        MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, FindWindowW, GWL_STYLE, GetClassNameW, GetCursorPos, GetForegroundWindow,
        GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, SPI_SETWORKAREA,
        SPIF_SENDCHANGE, SW_HIDE, SW_SHOWNOACTIVATE, ShowWindow, SystemParametersInfoW, WS_CAPTION,
    };

    const SHELL_TRAY_WND: &[u16] = &[
        b'S' as u16,
        b'h' as u16,
        b'e' as u16,
        b'l' as u16,
        b'l' as u16,
        b'_' as u16,
        b'T' as u16,
        b'r' as u16,
        b'a' as u16,
        b'y' as u16,
        b'W' as u16,
        b'n' as u16,
        b'd' as u16,
        0,
    ];

    const SHELL_SECONDARY_TRAY_WND: &[u16] = &[
        b'S' as u16,
        b'h' as u16,
        b'e' as u16,
        b'l' as u16,
        b'l' as u16,
        b'_' as u16,
        b'S' as u16,
        b'e' as u16,
        b'c' as u16,
        b'o' as u16,
        b'n' as u16,
        b'd' as u16,
        b'a' as u16,
        b'r' as u16,
        b'y' as u16,
        b'T' as u16,
        b'r' as u16,
        b'a' as u16,
        b'y' as u16,
        b'W' as u16,
        b'n' as u16,
        b'd' as u16,
        0,
    ];

    #[derive(Default)]
    struct SavedShellState {
        original_work_area: Option<[i32; 4]>,
        original_monitor_bounds: Option<[i32; 4]>,
        last_applied_work_area: Option<[i32; 4]>,
        native_hidden: bool,
        work_area_modified: bool,
    }

    static SAVED: Mutex<SavedShellState> = Mutex::new(SavedShellState {
        original_work_area: None,
        original_monitor_bounds: None,
        last_applied_work_area: None,
        native_hidden: false,
        work_area_modified: false,
    });

    fn discover_taskbars(include_secondary: bool) -> Vec<HWND> {
        let mut hwnds = Vec::new();
        // SAFETY: Null-terminated UTF-16 class name.
        let primary = unsafe { FindWindowW(SHELL_TRAY_WND.as_ptr(), null_mut()) };
        if !primary.is_null() {
            hwnds.push(primary);
        }
        if include_secondary {
            let mut cur: HWND = null_mut();
            loop {
                // SAFETY: Enumerating top-level windows matching secondary tray class.
                let next = unsafe {
                    FindWindowExW(
                        null_mut(),
                        cur,
                        SHELL_SECONDARY_TRAY_WND.as_ptr(),
                        null_mut(),
                    )
                };
                if next.is_null() {
                    break;
                }
                hwnds.push(next);
                cur = next;
            }
        }
        hwnds
    }

    const MONITORINFOF_PRIMARY: u32 = 1;

    unsafe extern "system" fn enum_monitor_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // SAFETY: `lparam` points to the stack-allocated `Vec<MonitorDescriptor>` passed to
        // `EnumDisplayMonitors`, which invokes this callback synchronously on the same thread.
        unsafe {
            let out = &mut *(lparam as *mut Vec<MonitorDescriptor>);
            let mut info: MONITORINFO = MaybeUninit::zeroed().assume_init();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &raw mut info) != 0 {
                let mut dpi_x: u32 = 0;
                let mut dpi_y: u32 = 0;
                let hr = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y);
                let dpi = if hr == 0 && dpi_x > 0 {
                    dpi_x
                } else {
                    let sys = GetDpiForSystem();
                    if sys > 0 { sys } else { 96 }
                };
                let scale = (dpi as f32 / 96.0).max(0.5);
                out.push(MonitorDescriptor {
                    id: hmon as isize,
                    bounds_px: [
                        info.rcMonitor.left,
                        info.rcMonitor.top,
                        info.rcMonitor.right,
                        info.rcMonitor.bottom,
                    ],
                    work_area_px: [
                        info.rcWork.left,
                        info.rcWork.top,
                        info.rcWork.right,
                        info.rcWork.bottom,
                    ],
                    dpi,
                    scale,
                    is_primary: (info.dwFlags & MONITORINFOF_PRIMARY) != 0,
                });
            }
        }
        1
    }

    pub fn enumerate_monitors() -> Vec<MonitorDescriptor> {
        let mut monitors: Vec<MonitorDescriptor> = Vec::new();
        // SAFETY: `monitors` outlives the synchronous `EnumDisplayMonitors` call.
        unsafe {
            let _ = EnumDisplayMonitors(
                null_mut(),
                std::ptr::null(),
                Some(enum_monitor_proc),
                (&raw mut monitors) as LPARAM,
            );
        }
        monitors
    }

    fn query_primary_monitor_info() -> Option<(MONITORINFO, f32)> {
        // SAFETY: Standard Win32 `MonitorFromPoint` + `GetMonitorInfoW` query.
        unsafe {
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            if hmon.is_null() {
                return None;
            }
            let mut info: MONITORINFO = MaybeUninit::zeroed().assume_init();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &raw mut info) == 0 {
                return None;
            }
            let dpi = GetDpiForSystem();
            let scale = if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 };
            Some((info, scale))
        }
    }

    pub fn init_dpi_awareness() {
        static DPI_INIT: Once = Once::new();
        DPI_INIT.call_once(|| {
            // SAFETY: Opts this process into Per-Monitor V2 DPI awareness cleanly before
            // window, monitor, or cursor queries.
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
        });
    }

    pub fn is_windows_shell_flyout_open() -> bool {
        thread_local! {
            // Cache `(hwnd, pid, is_flyout)` so recycled HWNDs for a different process cannot hit stale cache.
            static LAST_FG: Cell<(isize, u32, bool)> = const { Cell::new((0, 0, false)) };
        }

        // SAFETY: Querying foreground handle, visibility, and DWM cloaking flag on a live HWND.
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_null() || unsafe { IsWindowVisible(fg) } == 0 {
            return false;
        }

        let mut cloaked: u32 = 0;
        // SAFETY: `DWMWA_CLOAKED` writes one `u32` into `cloaked`.
        let hr = unsafe {
            DwmGetWindowAttribute(
                fg,
                DWMWA_CLOAKED as u32,
                (&raw mut cloaked).cast::<c_void>(),
                size_of::<u32>() as u32,
            )
        };
        if hr >= 0 && cloaked != 0 {
            return false;
        }

        let mut pid: u32 = 0;
        // SAFETY: `fg` is a valid foreground window handle.
        unsafe {
            GetWindowThreadProcessId(fg, &raw mut pid);
        }

        let fg_key = fg as isize;
        if let Some(cached) = LAST_FG.with(|cell| {
            let (last_hwnd, last_pid, is_flyout) = cell.get();
            (last_hwnd == fg_key && last_pid == pid && pid != 0).then_some(is_flyout)
        }) {
            return cached;
        }

        let mut is_flyout = false;
        if pid != 0 {
            // SAFETY: Requesting limited info strictly to read the executable image path.
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if !handle.is_null() {
                let mut buf = [0u16; 512];
                let mut len = buf.len() as u32;
                // SAFETY: `buf` is a writable UTF-16 buffer of length `len`.
                let ok = unsafe {
                    QueryFullProcessImageNameW(
                        handle,
                        PROCESS_NAME_WIN32,
                        buf.as_mut_ptr(),
                        &raw mut len,
                    )
                };
                // SAFETY: Valid process handle opened above.
                unsafe {
                    CloseHandle(handle);
                }
                if ok != 0 && len > 0 {
                    let path_str = String::from_utf16_lossy(&buf[..len as usize]);
                    if let Some(stem) = Path::new(&path_str).file_stem().and_then(|s| s.to_str()) {
                        is_flyout = is_shell_flyout_exe_stem(stem);
                    }
                }
            }
        }

        LAST_FG.with(|cell| cell.set((fg_key, pid, is_flyout)));
        is_flyout
    }

    pub fn is_fullscreen_app_active() -> bool {
        // SAFETY: Querying foreground HWND class name, style, DWM cloaking, window rect, and primary monitor bounds.
        unsafe {
            let fg = GetForegroundWindow();
            if fg.is_null() || IsWindowVisible(fg) == 0 {
                return false;
            }
            let mut cloaked: u32 = 0;
            let hr = DwmGetWindowAttribute(
                fg,
                DWMWA_CLOAKED as u32,
                (&raw mut cloaked).cast::<c_void>(),
                size_of::<u32>() as u32,
            );
            if hr >= 0 && cloaked != 0 {
                return false;
            }
            let mut cls = [0u16; 64];
            let len = GetClassNameW(fg, cls.as_mut_ptr(), cls.len() as i32);
            if len > 0 {
                let name = String::from_utf16_lossy(&cls[..len as usize]);
                if name == "Progman"
                    || name == "WorkerW"
                    || name == "Shell_TrayWnd"
                    || name == "Shell_SecondaryTrayWnd"
                    || name == "KansoOverlayWindowClass"
                {
                    return false;
                }
            }
            // Normal maximized desktop windows (Chrome, VS Code, Explorer) still have WS_CAPTION;
            // only borderless/captionless windows covering the primary monitor count as fullscreen.
            let style = GetWindowLongW(fg, GWL_STYLE) as u32;
            if (style & WS_CAPTION) == WS_CAPTION {
                return false;
            }
            let primary_hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let fg_hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
            if primary_hmon.is_null() || fg_hmon != primary_hmon {
                return false;
            }
            let mut wr = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(fg, &raw mut wr) == 0 {
                return false;
            }
            let mut info: MONITORINFO = MaybeUninit::zeroed().assume_init();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(primary_hmon, &raw mut info) == 0 {
                return false;
            }
            wr.left <= info.rcMonitor.left
                && wr.top <= info.rcMonitor.top
                && wr.right >= info.rcMonitor.right
                && wr.bottom >= info.rcMonitor.bottom
        }
    }

    pub fn foreground_window_id() -> isize {
        // SAFETY: Querying current foreground HWND integer handle has no pointer dereferences.
        unsafe { GetForegroundWindow() as isize }
    }

    pub fn cursor_position_px() -> Option<(i32, i32)> {
        let mut pt = POINT { x: 0, y: 0 };
        // SAFETY: `pt` is a stack-allocated valid `POINT` struct filled by `GetCursorPos`.
        if unsafe { GetCursorPos(&raw mut pt) } != 0 {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }

    pub fn primary_monitor_geometry() -> MonitorGeometry {
        let Some((info, scale)) = query_primary_monitor_info() else {
            return MonitorGeometry::default();
        };
        let width_px = (info.rcMonitor.right - info.rcMonitor.left).max(1);
        let height_px = (info.rcMonitor.bottom - info.rcMonitor.top).max(1);
        MonitorGeometry {
            left_px: info.rcMonitor.left,
            top_px: info.rcMonitor.top,
            width_pt: width_px as f32 / scale,
            height_pt: height_px as f32 / scale,
            scale,
            width_px,
            height_px,
        }
    }

    pub fn hide_native_taskbar(include_secondary: bool) -> usize {
        let hwnds = discover_taskbars(include_secondary);
        let mut count = 0usize;
        for hwnd in hwnds {
            // SAFETY: Valid `Shell_TrayWnd` / `Shell_SecondaryTrayWnd` handle.
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
            count += 1;
        }
        if count > 0 {
            let mut guard = SAVED.lock().unwrap_or_else(|e| e.into_inner());
            guard.native_hidden = true;
        }
        count
    }

    pub fn keep_native_taskbar_hidden(include_secondary: bool) {
        let hwnds = discover_taskbars(include_secondary);
        for hwnd in hwnds {
            // SAFETY: Valid HWND. Only re-hide if Explorer made it visible again.
            unsafe {
                if IsWindowVisible(hwnd) != 0 {
                    ShowWindow(hwnd, SW_HIDE);
                }
            }
        }
    }

    pub fn invalidate_work_area_cache() {
        let mut guard = SAVED.lock().unwrap_or_else(|e| e.into_inner());
        guard.last_applied_work_area = None;
        // If display resolution changed, drop stale original work area so exit recovery computes
        // live monitor bounds minus the docked native taskbar instead of shrinking the desktop.
        if let Some((info, _)) = query_primary_monitor_info() {
            let cur_mon = [
                info.rcMonitor.left,
                info.rcMonitor.top,
                info.rcMonitor.right,
                info.rcMonitor.bottom,
            ];
            if guard
                .original_monitor_bounds
                .is_some_and(|orig_mon| orig_mon != cur_mon)
            {
                guard.original_work_area = None;
                guard.original_monitor_bounds = Some(cur_mon);
            }
        }
    }

    fn set_work_area(bounds: [i32; 4], force: bool) -> bool {
        if !force {
            let guard = SAVED.lock().unwrap_or_else(|e| e.into_inner());
            if !should_apply_work_area(guard.last_applied_work_area, bounds) {
                return true;
            }
        }
        let mut rect = RECT {
            left: bounds[0],
            top: bounds[1],
            right: bounds[2],
            bottom: bounds[3],
        };
        // CRITICAL: Only `SPIF_SENDCHANGE`, never `SPIF_UPDATEINIFILE` (never writes to registry).
        // SAFETY: `rect` points to a valid `RECT` for `SPI_SETWORKAREA`.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_SETWORKAREA,
                0,
                (&raw mut rect).cast::<c_void>(),
                SPIF_SENDCHANGE,
            ) != 0
        };
        if ok {
            let mut guard = SAVED.lock().unwrap_or_else(|e| e.into_inner());
            guard.last_applied_work_area = Some(bounds);
        }
        ok
    }

    fn capture_original_work_area_if_needed(info: &MONITORINFO) {
        let mut guard = SAVED.lock().unwrap_or_else(|e| e.into_inner());
        if guard.original_work_area.is_none() {
            guard.original_work_area = Some([
                info.rcWork.left,
                info.rcWork.top,
                info.rcWork.right,
                info.rcWork.bottom,
            ]);
            guard.original_monitor_bounds = Some([
                info.rcMonitor.left,
                info.rcMonitor.top,
                info.rcMonitor.right,
                info.rcMonitor.bottom,
            ]);
        }
    }

    pub fn reserve_work_area(bottom_edge: bool, reserve_pt: f32) -> bool {
        let Some((info, scale)) = query_primary_monitor_info() else {
            return false;
        };
        capture_original_work_area_if_needed(&info);

        let monitor_bounds = [
            info.rcMonitor.left,
            info.rcMonitor.top,
            info.rcMonitor.right,
            info.rcMonitor.bottom,
        ];
        let reserve_px = (reserve_pt * scale).round() as i32;
        let target = compute_reserved_work_area(monitor_bounds, bottom_edge, reserve_px);
        let ok = set_work_area(target, false);
        if ok {
            let mut guard = SAVED.lock().unwrap_or_else(|e| e.into_inner());
            guard.work_area_modified = true;
        }
        ok
    }

    pub fn expand_work_area_to_full_monitor() -> bool {
        let Some((info, _)) = query_primary_monitor_info() else {
            return false;
        };
        capture_original_work_area_if_needed(&info);

        let full_bounds = [
            info.rcMonitor.left,
            info.rcMonitor.top,
            info.rcMonitor.right,
            info.rcMonitor.bottom,
        ];
        let ok = set_work_area(full_bounds, false);
        if ok {
            let mut guard = SAVED.lock().unwrap_or_else(|e| e.into_inner());
            guard.work_area_modified = true;
        }
        ok
    }

    pub fn restore_work_area_inner(force_recalculate: bool) {
        let (work_area_modified, saved_work, saved_mon) = {
            let mut guard = SAVED.lock().unwrap_or_else(|e| e.into_inner());
            if !should_restore_work_area(
                guard.work_area_modified,
                guard.original_work_area,
                force_recalculate,
            ) {
                return;
            }
            let saved_work = guard.original_work_area.take();
            let saved_mon = guard.original_monitor_bounds.take();
            guard.work_area_modified = false;
            guard.last_applied_work_area = None;
            (true, saved_work, saved_mon)
        };
        let _ = work_area_modified;
        init_dpi_awareness();

        let cur_info = query_primary_monitor_info();
        let cur_mon = cur_info.map(|(info, _)| {
            [
                info.rcMonitor.left,
                info.rcMonitor.top,
                info.rcMonitor.right,
                info.rcMonitor.bottom,
            ]
        });

        let saved_matches_current_mon = match (saved_work, saved_mon, cur_mon) {
            (Some(orig), Some(orig_mon), Some(cm)) if orig_mon == cm => Some(orig),
            (Some(orig), None, _) => Some(orig),
            _ => None,
        };

        if let Some(orig) = saved_matches_current_mon {
            let _ = set_work_area(orig, true);
        } else if let Some(mon) = cur_mon {
            // Standalone recovery (`--restore`) or post-resolution-change exit: carve whichever
            // monitor edge (bottom, top, left, or right) native `Shell_TrayWnd` occupies.
            // SAFETY: Null-terminated UTF-16 class name for `Shell_TrayWnd`.
            let tray = unsafe { FindWindowW(SHELL_TRAY_WND.as_ptr(), null_mut()) };
            if !tray.is_null() {
                let mut tray_rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                // SAFETY: `tray` is a valid HWND and `tray_rect` is writable stack memory.
                if unsafe { GetWindowRect(tray, &raw mut tray_rect) } != 0 {
                    let recovered = compute_work_area_excluding_tray(
                        mon,
                        [
                            tray_rect.left,
                            tray_rect.top,
                            tray_rect.right,
                            tray_rect.bottom,
                        ],
                    );
                    let _ = set_work_area(recovered, true);
                }
            }
        }
    }

    pub fn restore_native_taskbar_inner(force_recalculate: bool) {
        let (was_hidden, should_wa) = {
            let guard = SAVED.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.native_hidden,
                should_restore_work_area(
                    guard.work_area_modified,
                    guard.original_work_area,
                    force_recalculate,
                ),
            )
        };
        if !force_recalculate && !was_hidden && !should_wa {
            return;
        }
        if force_recalculate || was_hidden {
            init_dpi_awareness();
            let hwnds = discover_taskbars(true);
            for hwnd in hwnds {
                // SAFETY: Re-show native taskbar without stealing focus.
                unsafe {
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
            let mut guard = SAVED.lock().unwrap_or_else(|e| e.into_inner());
            guard.native_hidden = false;
            guard.last_applied_work_area = None;
        }
        restore_work_area_inner(force_recalculate);
    }

    static CLEAN_EXIT_SIGNAL: Mutex<Option<CleanExitSignal>> = Mutex::new(None);
    static EMERGENCY_RESTORE_FN: AtomicUsize = AtomicUsize::new(0);
    static HOOK_INSTALLER_THREAD: Mutex<Option<ThreadId>> = Mutex::new(None);
    static HELD_MUTEXES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

    fn held_mutexes() -> &'static Mutex<HashSet<String>> {
        HELD_MUTEXES.get_or_init(|| Mutex::new(HashSet::new()))
    }

    fn encode_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn create_clean_exit_signal(name: &str) -> Option<isize> {
        if name.is_empty() {
            return None;
        }
        let wide = encode_wide_nul(name);
        // SAFETY: Creating a manual-reset, initially unsignaled named Win32 event with valid NUL-terminated UTF-16 name.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, wide.as_ptr()) };
        if handle.is_null() {
            None
        } else {
            Some(handle as isize)
        }
    }

    pub fn signal_clean_exit_handle(handle_raw: isize) {
        if handle_raw == 0 {
            return;
        }
        // SAFETY: `handle_raw` is an open Win32 event handle owned by `CleanExitSignal`.
        unsafe {
            SetEvent(handle_raw as HANDLE);
        }
    }

    pub fn close_handle_raw(handle_raw: isize) {
        if handle_raw == 0 {
            return;
        }
        // SAFETY: Closing an owned Win32 kernel handle on drop.
        unsafe {
            CloseHandle(handle_raw as HANDLE);
        }
    }

    pub fn try_acquire_named_mutex(name: &str) -> Option<isize> {
        if name.is_empty() {
            return None;
        }
        // Prevent same-thread recursive Win32 mutex acquisition inside the same process.
        {
            let mut held = held_mutexes().lock().unwrap_or_else(|e| e.into_inner());
            if !held.insert(name.to_owned()) {
                return None;
            }
        }
        let release_tracking = || {
            let mut held = held_mutexes().lock().unwrap_or_else(|e| e.into_inner());
            held.remove(name);
        };
        let wide = encode_wide_nul(name);
        // SAFETY: Creating/opening a named local mutex and acquiring true Win32 mutex ownership
        // with a zero-timeout wait (`WAIT_OBJECT_0` or `WAIT_ABANDONED`).
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
            if handle.is_null() {
                release_tracking();
                return None;
            }
            let wait_res = WaitForSingleObject(handle, 0);
            if wait_res == WAIT_OBJECT_0 || wait_res == WAIT_ABANDONED {
                Some(handle as isize)
            } else {
                CloseHandle(handle);
                release_tracking();
                None
            }
        }
    }

    pub fn release_and_close_named_mutex(handle_raw: isize, name: &str) {
        if handle_raw != 0 {
            // SAFETY: Releasing mutex ownership held by this thread and closing the owned handle.
            unsafe {
                let handle = handle_raw as HANDLE;
                let _ = ReleaseMutex(handle);
                CloseHandle(handle);
            }
        }
        let mut held = held_mutexes().lock().unwrap_or_else(|e| e.into_inner());
        held.remove(name);
    }

    pub fn register_process_clean_exit_signal(signal: CleanExitSignal) {
        let mut guard = CLEAN_EXIT_SIGNAL.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(signal);
    }

    pub fn mark_process_clean_exit() {
        let guard = CLEAN_EXIT_SIGNAL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref sig) = *guard {
            sig.mark_clean_exit();
        }
    }

    fn is_event_signaled(event_handle: HANDLE) -> bool {
        if event_handle.is_null() {
            return false;
        }
        // SAFETY: Zero-timeout poll on a valid Win32 event handle opened with `SYNCHRONIZATION_SYNCHRONIZE`.
        unsafe { WaitForSingleObject(event_handle, 0) == WAIT_OBJECT_0 }
    }

    pub fn run_watchdog_wait<F: FnOnce()>(
        parent_pid: u32,
        clean_event_name: &str,
        instance_mutex_name: &str,
        on_recover: F,
    ) -> WatchdogOutcome {
        if parent_pid == 0
            || parent_pid == std::process::id()
            || clean_event_name.is_empty()
            || clean_event_name.contains('\0')
            || instance_mutex_name.is_empty()
            || instance_mutex_name.contains('\0')
        {
            return WatchdogOutcome::InvalidConfiguration;
        }

        struct HandleGuard(HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: Closing owned kernel handle opened in `run_watchdog_wait`.
                    unsafe {
                        CloseHandle(self.0);
                    }
                }
            }
        }

        // Open `clean_event` FIRST so a fast clean exit (where the parent already destroyed the
        // event) or a missing event never falls through to spurious recovery or opens a recycled PID.
        let event_wide = encode_wide_nul(clean_event_name);
        // SAFETY: Opening the parent's named clean-exit event for synchronization and signaling.
        let clean_event: HANDLE = unsafe {
            OpenEventW(
                SYNCHRONIZATION_SYNCHRONIZE | EVENT_MODIFY_STATE,
                0,
                event_wide.as_ptr(),
            )
        };
        if clean_event.is_null() {
            return WatchdogOutcome::ParentExitedCleanly;
        }
        let _clean_guard = HandleGuard(clean_event);

        if is_event_signaled(clean_event) {
            return WatchdogOutcome::ParentExitedCleanly;
        }

        // SAFETY: Opening the parent process handle with `PROCESS_SYNCHRONIZE` to wait for exit.
        let parent_handle: HANDLE = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent_pid) };
        let _parent_guard = HandleGuard(parent_handle);

        if !parent_handle.is_null() {
            let handles = [parent_handle, clean_event];
            // SAFETY: Waiting passively on two valid kernel handles (`parent_handle`, `clean_event`).
            let wait_res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            if wait_res == WAIT_FAILED {
                return WatchdogOutcome::InvalidConfiguration;
            }
            if wait_res == WAIT_OBJECT_0 + 1 || is_event_signaled(clean_event) {
                return WatchdogOutcome::ParentExitedCleanly;
            }
        } else {
            // SAFETY: Reading the error code from the immediately preceding `OpenProcess` failure.
            let err = unsafe { GetLastError() };
            if err == ERROR_ACCESS_DENIED {
                return WatchdogOutcome::InvalidConfiguration;
            }
            if is_event_signaled(clean_event) {
                return WatchdogOutcome::ParentExitedCleanly;
            }
        }

        // Parent has terminated without signaling clean exit. Acquire exclusive shell ownership
        // before mutating the taskbar so we never race a newly started daemon or sibling watchdog.
        let Some(_lock) = ShellControllerLock::try_acquire(instance_mutex_name) else {
            return WatchdogOutcome::SkippedCompetingController;
        };

        // Re-check clean-exit signal inside the exclusive critical section so two concurrent
        // watchdogs or a late clean-exit signal can never double-restore.
        if is_event_signaled(clean_event) {
            return WatchdogOutcome::ParentExitedCleanly;
        }
        // SAFETY: Marking the session event handled under the exclusive mutex before releasing it.
        unsafe {
            SetEvent(clean_event);
        }

        on_recover();
        WatchdogOutcome::RecoveredAfterAbnormalExit
    }

    fn run_registered_emergency_restore() {
        let ptr = EMERGENCY_RESTORE_FN.load(Ordering::Acquire);
        if ptr != 0 {
            // SAFETY: `ptr` was stored from a valid `fn()` pointer in `install_emergency_restore_hooks_with`.
            let callback: fn() = unsafe { std::mem::transmute(ptr) };
            callback();
        } else {
            restore_native_taskbar_if_modified();
        }
        mark_process_clean_exit();
    }

    unsafe extern "system" fn console_ctrl_handler(_ctrl_type: u32) -> BOOL {
        run_registered_emergency_restore();
        0 // Pass through to default termination after restoring taskbar
    }

    fn restore_native_taskbar_callback() {
        restore_native_taskbar_if_modified();
    }

    pub fn install_emergency_restore_hooks() {
        install_emergency_restore_hooks_with(restore_native_taskbar_callback);
    }

    pub fn install_emergency_restore_hooks_with(on_restore: fn()) {
        EMERGENCY_RESTORE_FN.store(on_restore as usize, Ordering::Release);
        {
            let mut tid = HOOK_INSTALLER_THREAD
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *tid = Some(std::thread::current().id());
        }
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            // SAFETY: Static extern "system" handler valid for the lifetime of the process.
            unsafe {
                SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
            }
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                // Only run emergency restore + disarm the watchdog when the installer (main UI)
                // thread panics, so a non-fatal background worker panic cannot disarm recovery.
                let is_installer = {
                    let tid = HOOK_INSTALLER_THREAD
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    *tid == Some(std::thread::current().id())
                };
                if is_installer {
                    run_registered_emergency_restore();
                }
                prev(info);
            }));
        });
    }
}

/// Pure helper: computes a recovered work-area `[l, t, r, b]` by carving whichever edge
/// (bottom, top, left, or right) the native `Shell_TrayWnd` rectangle occupies on `monitor`.
#[must_use]
pub fn compute_work_area_excluding_tray(monitor: [i32; 4], tray: [i32; 4]) -> [i32; 4] {
    let [ml, mt, mr, mb] = monitor;
    let [tl, tt, tr, tb] = tray;
    let mon_w = mr.saturating_sub(ml).max(1);
    let mon_h = mb.saturating_sub(mt).max(1);
    let tray_w = tr.saturating_sub(tl).max(0);
    let tray_h = tb.saturating_sub(tt).max(0);

    if tray_w >= tray_h {
        // Horizontal taskbar (top or bottom).
        let clamped_h = tray_h.clamp(0, mon_h / 3);
        let dist_top = tt.abs_diff(mt);
        let dist_bottom = mb.abs_diff(tb);
        if dist_top < dist_bottom {
            [ml, mt.saturating_add(clamped_h), mr, mb]
        } else {
            [ml, mt, mr, mb.saturating_sub(clamped_h)]
        }
    } else {
        // Vertical taskbar (left or right).
        let clamped_w = tray_w.clamp(0, mon_w / 3);
        let dist_left = tl.abs_diff(ml);
        let dist_right = mr.abs_diff(tr);
        if dist_left < dist_right {
            [ml.saturating_add(clamped_w), mt, mr, mb]
        } else {
            [ml, mt, mr.saturating_sub(clamped_w), mb]
        }
    }
}

/// Returns `true` when work-area restoration should invoke `SPI_SETWORKAREA`.
///
/// In-process cleanup (`force_recalculate == false`) skips desktop mutation if Kanso
/// never modified the work area and never saved original work-area bounds.
#[must_use]
pub const fn should_restore_work_area(
    work_area_modified: bool,
    original_work_area: Option<[i32; 4]>,
    force_recalculate: bool,
) -> bool {
    force_recalculate || work_area_modified || original_work_area.is_some()
}

/// Pure helper: returns `true` only when `target` differs from `last_applied`, avoiding
/// redundant `SPI_SETWORKAREA` + `SPIF_SENDCHANGE` broadcasts.
#[must_use]
pub fn should_apply_work_area(last_applied: Option<[i32; 4]>, target: [i32; 4]) -> bool {
    last_applied != Some(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_area_excluding_tray_handles_all_four_docked_edges() {
        let mon = [0, 0, 1920, 1080];
        assert_eq!(
            compute_work_area_excluding_tray(mon, [0, 1032, 1920, 1080]),
            [0, 0, 1920, 1032]
        );
        assert_eq!(
            compute_work_area_excluding_tray(mon, [0, 0, 1920, 48]),
            [0, 48, 1920, 1080]
        );
        assert_eq!(
            compute_work_area_excluding_tray(mon, [0, 0, 64, 1080]),
            [64, 0, 1920, 1080]
        );
        assert_eq!(
            compute_work_area_excluding_tray(mon, [1856, 0, 1920, 1080]),
            [0, 0, 1856, 1080]
        );
    }

    #[test]
    fn reserved_work_area_carves_bottom_or_top_edge() {
        let mon = [0, 0, 1920, 1080];
        assert_eq!(
            compute_reserved_work_area(mon, true, 56),
            [0, 0, 1920, 1024]
        );
        assert_eq!(
            compute_reserved_work_area(mon, false, 56),
            [0, 56, 1920, 1080]
        );
        // Clamps absurd values to 1/3 of screen height
        assert_eq!(
            compute_reserved_work_area(mon, true, 900),
            [0, 0, 1920, 720]
        );
    }

    #[test]
    fn deduplicates_identical_work_area_targets() {
        let target = [0, 0, 1920, 1024];
        assert!(should_apply_work_area(None, target));
        assert!(!should_apply_work_area(Some(target), target));
        assert!(should_apply_work_area(Some(target), [0, 0, 1920, 1080]));
    }

    #[test]
    fn recognizes_windows_shell_flyout_process_stems() {
        assert!(is_shell_flyout_exe_stem("StartMenuExperienceHost"));
        assert!(is_shell_flyout_exe_stem("SearchHost"));
        assert!(is_shell_flyout_exe_stem("searchapp"));
        assert!(is_shell_flyout_exe_stem("ShellExperienceHost"));
        assert!(!is_shell_flyout_exe_stem("explorer"));
        assert!(!is_shell_flyout_exe_stem("chrome"));
        assert!(!is_shell_flyout_exe_stem(""));
    }

    #[test]
    fn issue62_dpi_init_is_idempotent_and_hidpi_work_area_carves_physical_pixels() {
        init_dpi_awareness();
        init_dpi_awareness();
        let mon = primary_monitor_geometry();
        assert!(mon.width_px > 0 && mon.height_px > 0);
        assert!(mon.scale >= 0.5 && mon.scale <= 8.0);
        // Physical 2560×1440 @ 150% taskbar (72 px) must carve physical pixels, not 96-DPI coords.
        assert_eq!(
            compute_work_area_excluding_tray([0, 0, 2560, 1440], [0, 1368, 2560, 1440]),
            [0, 0, 2560, 1368]
        );
    }

    #[test]
    fn issue83_should_restore_work_area_skips_unmodified_in_process_cleanup() {
        assert!(!should_restore_work_area(false, None, false));
        assert!(should_restore_work_area(true, None, false));
        assert!(should_restore_work_area(
            false,
            Some([0, 0, 1920, 1032]),
            false
        ));
        assert!(should_restore_work_area(
            true,
            Some([0, 0, 1920, 1032]),
            false
        ));
        // Forced recovery (`--restore` / `--watchdog`) always recalculates.
        assert!(should_restore_work_area(false, None, true));
    }

    #[test]
    fn issue83_compute_work_area_excluding_tray_handles_extreme_i32_bounds_without_overflow() {
        let mon = [i32::MIN, i32::MIN, i32::MAX, i32::MAX];
        // Bottom extreme horizontal tray
        assert_eq!(
            compute_work_area_excluding_tray(mon, [i32::MIN, i32::MAX - 40, i32::MAX, i32::MAX]),
            [i32::MIN, i32::MIN, i32::MAX, i32::MAX - 40]
        );
        // Top extreme horizontal tray
        assert_eq!(
            compute_work_area_excluding_tray(mon, [i32::MIN, i32::MIN, i32::MAX, i32::MIN + 40]),
            [i32::MIN, i32::MIN + 40, i32::MAX, i32::MAX]
        );
        // Left extreme vertical tray
        assert_eq!(
            compute_work_area_excluding_tray(mon, [i32::MIN, i32::MIN, i32::MIN + 60, i32::MAX]),
            [i32::MIN + 60, i32::MIN, i32::MAX, i32::MAX]
        );
        // Right extreme vertical tray
        assert_eq!(
            compute_work_area_excluding_tray(mon, [i32::MAX - 60, i32::MIN, i32::MAX, i32::MAX]),
            [i32::MIN, i32::MIN, i32::MAX - 60, i32::MAX]
        );
        // Opposite-edge extreme coordinates that previously overflowed `(a - b).abs()`.
        let _ = compute_work_area_excluding_tray(mon, [i32::MAX, i32::MAX, i32::MIN, i32::MIN]);
        let _ = compute_work_area_excluding_tray(
            [i32::MIN, i32::MIN, 0, 0],
            [i32::MAX - 10, i32::MAX - 10, i32::MAX, i32::MAX],
        );
    }

    #[test]
    fn shell_diagnostic_types_omit_sensitive_user_strings() {
        let outcome = WatchdogOutcome::RecoveredAfterAbnormalExit;
        let geom = MonitorGeometry::default();
        let combined = format!("{outcome:?} {geom:?}");
        assert!(!combined.contains("C:\\"));
        assert!(!combined.contains("Users"));
        assert!(combined.contains("RecoveredAfterAbnormalExit"));
        assert!(combined.contains("width_px"));
    }

    #[test]
    fn issue21_mixed_dpi_monitors_placement_and_work_area() {
        let primary = MonitorDescriptor {
            id: 10,
            bounds_px: [0, 0, 1920, 1080],
            work_area_px: [0, 0, 1920, 1080],
            dpi: 96,
            scale: 1.0,
            is_primary: true,
        };
        let right_4k = MonitorDescriptor {
            id: 20,
            bounds_px: [1920, 0, 5760, 2160],
            work_area_px: [1920, 0, 5760, 2160],
            dpi: 144,
            scale: 1.5,
            is_primary: false,
        };
        let left_neg = MonitorDescriptor {
            id: 30,
            bounds_px: [-2560, -200, 0, 1240],
            work_area_px: [-2560, -200, 0, 1240],
            dpi: 120,
            scale: 1.25,
            is_primary: false,
        };

        assert_eq!(right_4k.geometry().width_pt, 2560.0);
        assert_eq!(right_4k.geometry().height_pt, 1440.0);
        assert_eq!(left_neg.geometry().width_pt, 2048.0);
        assert!(left_neg.contains_point_px(-100, 0));
        assert!(!left_neg.contains_point_px(0, 0));
        assert!(primary.contains_point_px(0, 0));

        // Bottom taskbar placement on secondary 150% display (80 pt * 1.5 = 120 px)
        let right_bar_bottom = compute_taskbar_rect_for_monitor(&right_4k, true, 80.0);
        assert_eq!(right_bar_bottom, [1920, 2040, 5760, 2160]);
        assert!(right_bar_bottom[0] >= primary.bounds_px[2]);

        // Top taskbar placement on negative-coordinate 125% secondary display (64 pt * 1.25 = 80 px)
        let left_bar_top = compute_taskbar_rect_for_monitor(&left_neg, false, 64.0);
        assert_eq!(left_bar_top, [-2560, -200, 0, -120]);
        assert!(left_bar_top[2] <= primary.bounds_px[0]);

        // Work area reservation uses each monitor's own DPI
        assert_eq!(
            compute_work_area_for_monitor(&right_4k, true, 60.0),
            [1920, 0, 5760, 2070]
        );
        assert_eq!(
            compute_work_area_for_monitor(&left_neg, false, 48.0),
            [-2560, -140, 0, 1240]
        );
    }

    #[test]
    fn issue21_topology_diff_handles_hotplug_dpi_and_primary_change() {
        let m1 = MonitorDescriptor {
            id: 1,
            bounds_px: [0, 0, 1920, 1080],
            work_area_px: [0, 0, 1920, 1080],
            dpi: 96,
            scale: 1.0,
            is_primary: true,
        };
        let m2 = MonitorDescriptor {
            id: 2,
            bounds_px: [1920, 0, 4480, 1440],
            work_area_px: [1920, 0, 4480, 1440],
            dpi: 120,
            scale: 1.25,
            is_primary: false,
        };
        let m3 = MonitorDescriptor {
            id: 3,
            bounds_px: [-1920, 0, 0, 1080],
            work_area_px: [-1920, 0, 0, 1080],
            dpi: 96,
            scale: 1.0,
            is_primary: false,
        };

        // Unchanged topology requires no resync.
        let same = diff_display_topologies(&[m1, m2], &[m1, m2]);
        assert!(!same.requires_shell_resync());

        // Add m3 + remove m2.
        let plug = diff_display_topologies(&[m1, m2], &[m1, m3]);
        assert_eq!(plug.added_ids, vec![3]);
        assert_eq!(plug.removed_ids, vec![2]);
        assert!(!plug.primary_changed);
        assert!(plug.requires_shell_resync());

        // Primary switch + DPI change on m2.
        let mut m1_sec = m1;
        m1_sec.is_primary = false;
        let mut m2_prim_hidpi = m2;
        m2_prim_hidpi.is_primary = true;
        m2_prim_hidpi.dpi = 144;
        m2_prim_hidpi.scale = 1.5;

        let swapped = diff_display_topologies(&[m1, m2], &[m1_sec, m2_prim_hidpi]);
        assert!(swapped.primary_changed);
        assert_eq!(swapped.dpi_changed_ids, vec![2]);
        assert_eq!(
            resolve_primary_monitor(&[m1_sec, m2_prim_hidpi]).map(|m| m.id),
            Some(2)
        );
    }

    #[test]
    fn issue21_live_windows_enumerate_monitors_matches_primary_bounds() {
        init_dpi_awareness();
        let monitors = enumerate_monitors();
        assert!(!monitors.is_empty(), "expected at least one live display");
        for m in &monitors {
            let g = m.geometry();
            assert!(g.width_px > 0 && g.height_px > 0);
            assert!((0.5..=5.0).contains(&m.scale));
            assert!(m.dpi >= 48);
        }
        let prim = resolve_primary_monitor(&monitors).expect("primary monitor");
        let geom = primary_monitor_geometry();
        assert_eq!(prim.geometry().width_px, geom.width_px);
        assert_eq!(prim.geometry().height_px, geom.height_px);
    }

    #[test]
    fn issue33_shell_error_classifies_recoverable_vs_fatal_without_sensitive_paths() {
        assert!(ShellError::TaskbarNotFound.is_recoverable());
        assert!(ShellError::WorkAreaUpdateRejected.is_recoverable());
        assert!(ShellError::MonitorQueryFailed.is_recoverable());
        assert!(!ShellError::UnsupportedPlatform.is_recoverable());
        assert!(
            !ShellError::RestoreFailed {
                operation: "work_area"
            }
            .is_recoverable()
        );
        for err in [
            ShellError::UnsupportedPlatform,
            ShellError::MonitorQueryFailed,
            ShellError::TaskbarNotFound,
            ShellError::WorkAreaUpdateRejected,
            ShellError::RestoreFailed {
                operation: "work_area",
            },
        ] {
            let msg = err.to_string();
            assert!(!msg.is_empty());
            assert!(!msg.contains("C:\\"));
        }
    }
}

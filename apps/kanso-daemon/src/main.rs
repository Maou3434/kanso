//! **Kanso Daemon** — Ultra-lightweight native Windows 10/11 desktop customization shell
//! powered by Direct3D 11 + Direct2D + DirectWrite + DirectComposition (`kanso-ui`)
//! and pure in-memory Win32 APIs (`kanso-win32`, zero Windows Registry writes).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bar_view;
mod interaction;
mod notch_view;
mod settings_store;
mod studio_view;

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use interaction::{
    NotchCommand, NotchInteractionState, QuickSettingKind, StudioInteractionState, TaskbarCommand,
    TaskbarInteractionState,
};
use kanso_notch::{
    MediaTrackInfo, NotchConfig, NotchController, NotchHudEvent, NotchMode, NotchSurface,
    cursor_in_expanded_notch, cursor_in_notch_trigger_zone,
};
use kanso_taskbar::{
    AutoHideController, AutoHideTransition, BackdropPacer, BarLayout, BarPosition, BarTheme,
    EntryAction, GlassStyle, ReplacementTaskbarConfig, TaskbarEntry, apply_custom_order,
    load_custom_order, merge_taskbar_entries, reorder_entry, resolve_entry_activation,
    save_custom_order,
};
use kanso_ui::Spring;
use kanso_ui::layout::{LayoutResult, compute_layout_with_measure};
use kanso_ui::renderer::D2dOverlayRenderer;
use kanso_ui::window::{AppWindow, AppWindowEvent, MenuItem, OverlayEvent, OverlayWindow};
use kanso_win32::{
    DesktopStripCapturer, ICON_EXPORT_SIZE, MasterAudioState, MediaCommand, MediaSessionPoller,
    MediaSnapshot, MonitorGeometry, SystemMetricsSnapshot, SystemTelemetrySampler, actions,
    discover_pinned_shortcuts, enumerate_taskbar_windows_excluding, extract_file_icon_rgba,
    extract_window_icon_rgba, hotkeys, init_com_apartment, init_com_mta, read_master_audio_state,
    set_master_volume_scalar, shell,
};
use studio_view::{StudioTab, build_studio_tree};

const DAEMON_INSTANCE_MUTEX: &str = "Local\\KansoDaemonSingleInstance";
const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;

// Minimal tray escape menu command IDs (full settings live in Kanso Studio)
const CMD_TRAY_OPEN_STUDIO: u32 = 1001;
const CMD_TRAY_RESTORE_QUIT: u32 = 1099;

// Per-icon dock context menu command IDs
const CMD_ENTRY_FOCUS: u32 = 2001;
const CMD_ENTRY_MINIMIZE: u32 = 2002;
const CMD_ENTRY_LAUNCH: u32 = 2003;
const CMD_ENTRY_CLOSE: u32 = 2004;
const CMD_ENTRY_MOVE_LEFT: u32 = 2005;
const CMD_ENTRY_MOVE_RIGHT: u32 = 2006;

/// On-demand **Kanso Studio** window state; dropped completely (`0 MB` idle RAM) when closed.
struct StudioHost {
    /// Declared BEFORE `window` so D3D11/Direct2D/DirectComposition targets release before `DestroyWindow`.
    renderer: D2dOverlayRenderer,
    window: AppWindow,
    state: StudioInteractionState,
    width_pt: f32,
    height_pt: f32,
    scale: f32,
    last_layout: LayoutResult,
    dirty: bool,
}

const STUDIO_MIN_WIDTH_PT: f32 = 760.0;
const STUDIO_MIN_HEIGHT_PT: f32 = 480.0;

impl StudioHost {
    fn open(cfg: &ReplacementTaskbarConfig, monitor: MonitorGeometry) -> Option<Self> {
        let initial_scale = monitor.scale.max(1.0);
        let dark = cfg.theme != BarTheme::DaylightGlass;
        let window = AppWindow::new("Kanso Studio", 940.0, 640.0, initial_scale, dark).ok()?;
        window.set_min_client_size_pt(STUDIO_MIN_WIDTH_PT, STUDIO_MIN_HEIGHT_PT);
        let scale = window.scale();
        let (w_px, h_px) = window.client_size_px();
        let renderer = D2dOverlayRenderer::new(window.hwnd(), w_px, h_px, scale).ok()?;
        Some(Self {
            window,
            renderer,
            state: StudioInteractionState::default(),
            width_pt: (w_px as f32 / scale).max(1.0),
            height_pt: (h_px as f32 / scale).max(1.0),
            scale,
            last_layout: LayoutResult::default(),
            dirty: true,
        })
    }

    fn render_if_dirty(
        &mut self,
        cfg: &ReplacementTaskbarConfig,
        notch: &NotchConfig,
        monitor_info: &str,
    ) {
        if !self.dirty {
            return;
        }
        let tree = build_studio_tree(
            self.state.active_tab,
            cfg,
            notch,
            self.state.hovered_id.as_deref(),
            &self.state.status_line,
            monitor_info,
            self.width_pt,
            self.height_pt,
        );
        self.last_layout =
            compute_layout_with_measure(&tree, self.width_pt, self.height_pt, |s, st| {
                self.renderer.measure_text(s, st)
            });
        let _ = self
            .renderer
            .render(&self.last_layout.commands, self.width_pt, self.height_pt);
        self.dirty = false;
    }
}

/// Top-center morphing **Kanso Notch** overlay host (NotchPixel + MacBook Island).
struct NotchHost {
    /// Declared BEFORE `window` so D3D11/Direct2D/DirectComposition targets release before `DestroyWindow`.
    renderer: D2dOverlayRenderer,
    window: OverlayWindow,
    controller: NotchController,
    input: NotchInteractionState,
    spring_w: Spring,
    spring_h: Spring,
    spring_r: Spring,
    spring_expand: Spring,
    eq_phase: f32,
    canvas_w_pt: f32,
    canvas_h_pt: f32,
    last_bounds: (i32, i32, i32, i32, i32),
    last_layout: LayoutResult,
    backdrop_capturer: DesktopStripCapturer,
    backdrop_scratch: Vec<u8>,
    has_glass_backdrop: bool,
    dirty: bool,
    repaint_dirty: bool,
}

impl NotchHost {
    fn compute_bounds_px(
        cfg: &NotchConfig,
        monitor: MonitorGeometry,
    ) -> (i32, i32, i32, i32, f32, f32) {
        let (cw, ch) = cfg.canvas_size_pt();
        let w_px = ((cw * monitor.scale).round() as i32).max(64);
        let h_px = ((ch * monitor.scale).round() as i32).max(32);
        let x_px = monitor.left_px + ((monitor.width_px - w_px) / 2);
        let y_px = monitor.top_px;
        (x_px, y_px, w_px, h_px, cw, ch)
    }

    fn new(
        cfg: &NotchConfig,
        bar_cfg: &ReplacementTaskbarConfig,
        monitor: MonitorGeometry,
    ) -> Option<Self> {
        let (x, y, w, h, cw, ch) = Self::compute_bounds_px(cfg, monitor);
        let window = OverlayWindow::new_secondary(
            "Kanso Notch",
            x,
            y,
            w,
            h,
            monitor.scale,
            bar_cfg.hide_in_screenshots,
        )
        .ok()?;
        let renderer =
            D2dOverlayRenderer::new(window.hwnd(), w as u32, h as u32, monitor.scale).ok()?;
        let init_mode = if !cfg.enabled || bar_cfg.position == BarPosition::Top {
            NotchMode::Hidden
        } else if cfg.auto_hide {
            NotchMode::MinimalIndicator
        } else {
            NotchMode::CompactIdle
        };
        let init_dims = cfg.dimensions_for(init_mode);
        let scale_i = (monitor.scale * 100.0).round() as i32;
        let mut host = Self {
            window,
            renderer,
            controller: NotchController::new(),
            input: NotchInteractionState::default(),
            spring_w: Spring::snappy(init_dims.width_pt),
            spring_h: Spring::snappy(init_dims.height_pt),
            spring_r: Spring::snappy(init_dims.radius_pt),
            spring_expand: Spring::snappy(0.0),
            eq_phase: 0.0,
            canvas_w_pt: cw,
            canvas_h_pt: ch,
            last_bounds: (x, y, w, h, scale_i),
            last_layout: LayoutResult::default(),
            backdrop_capturer: DesktopStripCapturer::new(),
            backdrop_scratch: Vec::new(),
            has_glass_backdrop: false,
            dirty: true,
            repaint_dirty: false,
        };
        if init_mode == NotchMode::Hidden {
            host.window.set_visible(false);
        }
        if cfg.auto_hide || init_mode == NotchMode::Hidden {
            host.window.set_interactive_regions(Vec::new(), &[], false);
        }
        host.capture_backdrop_if_glass(cfg, bar_cfg, monitor);
        Some(host)
    }

    /// Captures a clean top-center backdrop strip for Liquid Glass mode while enforcing
    /// Invariant #3 (never captures the notch into its own backdrop when screenshot visibility is on).
    fn capture_backdrop_if_glass(
        &mut self,
        cfg: &NotchConfig,
        bar_cfg: &ReplacementTaskbarConfig,
        monitor: MonitorGeometry,
    ) {
        if !cfg.enabled
            || cfg.surface != NotchSurface::LiquidGlass
            || bar_cfg.position == BarPosition::Top
        {
            self.has_glass_backdrop = false;
            return;
        }
        let need_hide = !bar_cfg.hide_in_screenshots;
        if need_hide {
            self.window.set_visible(false);
            std::thread::sleep(Duration::from_millis(20));
        }
        let (x, y, w, h, _, _) = Self::compute_bounds_px(cfg, monitor);
        let dst_w = (w as u32 / 2).clamp(160, 512);
        let dst_h = (h as u32 / 2).clamp(64, 192);
        self.backdrop_scratch.clear();
        if self.backdrop_capturer.capture_bgra_into(
            x,
            y,
            w,
            h,
            dst_w,
            dst_h,
            &mut self.backdrop_scratch,
        ) {
            self.renderer
                .upload_backdrop_bgra(dst_w, dst_h, &self.backdrop_scratch);
            self.has_glass_backdrop = true;
            self.repaint_dirty = true;
        }
        if need_hide && self.controller.mode() != NotchMode::Hidden {
            self.window.set_visible(true);
        }
    }

    /// Repositions the notch overlay if its physical bounds or scale changed.
    ///
    /// Returns `true` when bounds actually changed (and `capture_backdrop_if_glass` already ran).
    fn reposition(
        &mut self,
        cfg: &NotchConfig,
        bar_cfg: &ReplacementTaskbarConfig,
        monitor: MonitorGeometry,
    ) -> bool {
        let (x, y, w, h, cw, ch) = Self::compute_bounds_px(cfg, monitor);
        let scale_i = (monitor.scale * 100.0).round() as i32;
        let next = (x, y, w, h, scale_i);
        if next == self.last_bounds {
            return false;
        }
        let (_, _, pw, ph, pscale) = self.last_bounds;
        let size_or_scale_changed = (w, h, scale_i) != (pw, ph, pscale);
        self.canvas_w_pt = cw;
        self.canvas_h_pt = ch;
        self.window.set_bounds(x, y, w, h, monitor.scale);
        let resize_ok = if size_or_scale_changed {
            self.renderer
                .resize(w as u32, h as u32, monitor.scale)
                .is_ok()
        } else {
            true
        };
        if resize_ok {
            self.last_bounds = next;
        }
        self.capture_backdrop_if_glass(cfg, bar_cfg, monitor);
        self.dirty = true;
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn step_and_render(
        &mut self,
        cfg: &NotchConfig,
        bar_cfg: &ReplacementTaskbarConfig,
        media: &MediaTrackInfo,
        telemetry: &SystemMetricsSnapshot,
        audio: MasterAudioState,
        fullscreen_active: bool,
        notch_glass_visible: &AtomicBool,
        dt_sec: f32,
        now_ms: u64,
    ) -> bool {
        let top_edge_occupied = bar_cfg.position == BarPosition::Top;
        let prev_mode = self.controller.mode();
        let effective_hover = if cfg.auto_hide {
            let cursor = shell::cursor_position_px();
            let mon = shell::primary_monitor_geometry();
            if prev_mode == NotchMode::Expanded {
                self.input.hovered_surface
                    || cursor_in_expanded_notch(
                        cursor,
                        mon.left_px,
                        mon.top_px,
                        mon.width_px,
                        mon.scale,
                        cfg,
                    )
            } else {
                cursor_in_notch_trigger_zone(
                    cursor,
                    mon.left_px,
                    mon.top_px,
                    mon.width_px,
                    mon.scale,
                    cfg.width_scale,
                )
            }
        } else {
            self.input.hovered_surface
        };

        let mode_changed = self.controller.step(
            cfg,
            effective_hover,
            media.is_active(),
            fullscreen_active,
            top_edge_occupied,
            now_ms,
        );
        let mode = self.controller.mode();
        let glass_now_visible = cfg.enabled
            && cfg.surface == NotchSurface::LiquidGlass
            && mode != NotchMode::Hidden
            && mode != NotchMode::MinimalIndicator;
        let was_glass_visible = notch_glass_visible.swap(glass_now_visible, Ordering::AcqRel);
        if glass_now_visible && !was_glass_visible {
            // Invariant #3: pre-capture a clean top-center desktop strip before revealing Liquid Glass.
            self.capture_backdrop_if_glass(cfg, bar_cfg, shell::primary_monitor_geometry());
        }

        let target = cfg.dimensions_for_slide(mode, self.controller.active_slide());
        self.spring_w.set_target(target.width_pt);
        self.spring_h.set_target(target.height_pt);
        self.spring_r.set_target(target.radius_pt);
        self.spring_expand
            .set_target(if mode == NotchMode::Expanded {
                1.0
            } else {
                0.0
            });

        let anim_w = self.spring_w.step(dt_sec);
        let anim_h = self.spring_h.step(dt_sec);
        let anim_r = self.spring_r.step(dt_sec);
        let anim_e = self.spring_expand.step(dt_sec);
        let animating = anim_w || anim_h || anim_r || anim_e;

        let visible = mode != NotchMode::Hidden || self.spring_h.value >= 1.5;
        let allow_input = visible
            && mode != NotchMode::Hidden
            && mode != NotchMode::MinimalIndicator
            && mode != NotchMode::HudPill
            && (!cfg.auto_hide || self.spring_expand.value >= 0.35);

        // Win32 omits WM_MOUSELEAVE for hidden or WS_EX_TRANSPARENT HWNDs; reset pointer state
        // whenever the notch hides or becomes click-through so hover/press never gets stuck.
        if (!visible || !allow_input) && self.input.reset_pointer_state() {
            self.dirty = true;
        }

        if visible
            && mode != NotchMode::MinimalIndicator
            && cfg.show_media
            && media.is_active()
            && media.is_playing
        {
            self.eq_phase = (self.eq_phase + dt_sec * 6.5) % std::f32::consts::TAU;
            self.dirty = true;
        }
        if mode_changed || animating {
            self.dirty = true;
        }

        if self.dirty {
            if !visible {
                let _ = self.input.reset_pointer_state();
                self.window.set_interactive_regions(Vec::new(), &[], false);
                self.window.set_visible(false);
                self.dirty = false;
                self.repaint_dirty = false;
                return false;
            }
            self.window.set_visible(true);
            let tree = notch_view::build_notch_tree(
                cfg,
                bar_cfg,
                media,
                telemetry,
                audio,
                self.controller.active_slide(),
                self.controller.active_hud(),
                self.input.hovered_id.as_deref(),
                self.spring_w.value,
                self.spring_h.value,
                self.spring_r.value,
                self.spring_expand.value,
                self.eq_phase,
                self.canvas_w_pt,
                self.canvas_h_pt,
            );
            self.last_layout =
                compute_layout_with_measure(&tree, self.canvas_w_pt, self.canvas_h_pt, |s, st| {
                    self.renderer.measure_text(s, st)
                });

            // In MinimalIndicator mode (or while collapsing), stay 100% click-through via
            // WS_EX_TRANSPARENT so Chrome tabs and window titlebars are never blocked.
            if allow_input {
                const PAD: f32 = 10.0;
                let region_rects: Vec<kanso_ui::Rect> = bar_view::collapse_contained_rects(
                    self.last_layout
                        .interactive_rects
                        .iter()
                        .map(|r| {
                            let x1 = (r.x - PAD).max(0.0);
                            let y1 = (r.y - PAD).max(0.0);
                            let x2 = (r.x + r.w + PAD).min(self.canvas_w_pt);
                            let y2 = (r.y + r.h + PAD).min(self.canvas_h_pt);
                            kanso_ui::Rect::new(x1, y1, (x2 - x1).max(0.0), (y2 - y1).max(0.0))
                        })
                        .collect(),
                );
                self.window.set_interactive_regions(
                    self.last_layout.interactive_rects.clone(),
                    &region_rects,
                    true,
                );
            } else {
                self.window.set_interactive_regions(Vec::new(), &[], false);
            }

            let _ = self.renderer.render(
                &self.last_layout.commands,
                self.canvas_w_pt,
                self.canvas_h_pt,
            );
            self.dirty = false;
            self.repaint_dirty = false;
        } else if self.repaint_dirty {
            if visible {
                let _ = self.renderer.render(
                    &self.last_layout.commands,
                    self.canvas_w_pt,
                    self.canvas_h_pt,
                );
            }
            self.repaint_dirty = false;
        }

        animating
    }
}

struct BackdropFrame {
    generation: u64,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

enum WorkerMsg {
    EntriesUpdated(Vec<TaskbarEntry>),
    IconReady { key: String, rgba: Vec<u8> },
    TelemetryUpdated(SystemMetricsSnapshot),
    AudioUpdated(MasterAudioState),
    MediaUpdated(MediaTrackInfo, Option<Vec<u8>>),
    FullscreenChanged(bool),
    ToggleNotch,
    AutoHideChanged(bool),
}

fn snapshot_to_track_info(snap: MediaSnapshot) -> (MediaTrackInfo, Option<Vec<u8>>) {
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

fn execute_resolved_action(action: EntryAction) {
    match action {
        EntryAction::FocusOrToggle(hwnd) => actions::focus_or_toggle_window(hwnd),
        EntryAction::Focus(hwnd) => actions::focus_window(hwnd),
        EntryAction::Launch(path) => actions::launch_shortcut(&path),
        EntryAction::None => {}
    }
}

fn sync_shell_visibility_and_work_area(cfg: &ReplacementTaskbarConfig) {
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
struct ShutdownSignal {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl ShutdownSignal {
    fn new() -> Self {
        Self {
            inner: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    fn signal(&self) {
        let (lock, cvar) = &*self.inner;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        cvar.notify_all();
    }

    /// Sleeps up to `dur` or wakes immediately on shutdown. Returns `true` while still running.
    fn sleep_or_exit(&self, dur: Duration) -> bool {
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
fn compute_auto_hide_slide_dist(cfg: &ReplacementTaskbarConfig) -> f32 {
    cfg.reserved_height_pt() + 8.0
}

/// Computes the frame delta time for spring integration. When transitioning out of kernel-blocked
/// idle (`!was_animating`), seeds frame 0 with a nominal 60 Hz step (`1/60 s`) so stale sleep
/// time never causes a 33 ms first-frame jump on Reveal.
fn compute_animation_dt(was_animating: bool, raw_dt_sec: f32) -> f32 {
    if !was_animating {
        1.0 / 60.0
    } else {
        raw_dt_sec.clamp(0.001, 0.033)
    }
}

/// Saturating decrement for `hold_open_count` so unbalanced release paths can never underflow
/// to `usize::MAX` and permanently wedge auto-hide open.
fn decrement_hold_open(counter: &AtomicUsize) {
    let _ = counter.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
        Some(v.saturating_sub(1))
    });
}

/// Applies buffered `EntriesUpdated` snapshots once a press/drag finishes, preserving any
/// custom order changes made during the drag instead of silently dropping poller updates.
fn reconcile_pending_entries(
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
fn sequence_screenshot_exclusion_toggle(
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
const fn can_precapture_on_reveal(capture_allowed: bool, bar_hwnd_visible: bool) -> bool {
    capture_allowed || !bar_hwnd_visible
}

/// Synchronizes physical taskbar overlay HWND visibility with `bar_hwnd_visible` under
/// `capture_gate` so background `Reveal` pre-capture never races `ShowWindow` when `WDA_NONE` is set:
/// - `false -> true`: mark visible under `capture_gate` BEFORE calling `ShowWindow(SW_SHOWNOACTIVATE)`.
/// - `true -> false`: hide and flush DWM FIRST, then clear visible under `capture_gate`.
fn sync_bar_hwnd_visibility(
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
fn shutdown_workers_before_restore(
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
struct ShellSyncWorker {
    pending: Arc<(Mutex<Option<(ReplacementTaskbarConfig, bool)>>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ShellSyncWorker {
    fn spawn(running: Arc<AtomicBool>) -> Self {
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

    fn request(&self, cfg: &ReplacementTaskbarConfig, invalidate_cache: bool) {
        let (lock, cvar) = &*self.pending;
        if let Ok(mut guard) = lock.lock() {
            let prev_invalidate = guard.as_ref().is_some_and(|(_, inv)| *inv);
            *guard = Some((cfg.clone(), invalidate_cache || prev_invalidate));
            cvar.notify_one();
        }
    }

    fn wake_for_exit(&self) {
        let (lock, cvar) = &*self.pending;
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
            cvar.notify_all();
        }
    }

    fn shutdown(&mut self) {
        self.wake_for_exit();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn compute_overlay_bounds_px(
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

fn capture_strip_into(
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

/// Zero-allocation fingerprint of visible taskbar entries for 250 ms change detection.
fn entry_signature_hash(entries: &[TaskbarEntry]) -> u64 {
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
            w.is_focused.hash(&mut hasher);
            w.is_minimized.hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// Returns `true` when any user-visible telemetry readout changed between two snapshots.
fn telemetry_visibly_changed(prev: &SystemMetricsSnapshot, next: &SystemMetricsSnapshot) -> bool {
    (prev.cpu_usage_pct.round() as i32) != (next.cpu_usage_pct.round() as i32)
        || prev.memory_load_pct != next.memory_load_pct
        || prev.clock_hm != next.clock_hm
        || prev.date_short != next.date_short
        || prev.battery_pct != next.battery_pct
        || prev.battery_charging != next.battery_charging
}

/// Returns `true` when the settled Notch requires a 33 ms idle timer wake (active hover/collapse
/// countdown, unpinned hover-expanded pointer tracking, or live playing media equalizer).
///
/// Pinned expanded Notches with no active playing media return `false` so the daemon enters
/// `INFINITE` kernel sleep (`0%` idle CPU).
fn notch_needs_idle_timer(
    notch_cfg: &NotchConfig,
    controller: &NotchController,
    media_info: &MediaTrackInfo,
) -> bool {
    let mode = controller.mode();
    let equalizer_active = notch_cfg.enabled
        && notch_cfg.show_media
        && media_info.is_active()
        && media_info.is_playing
        && mode != NotchMode::Hidden
        && mode != NotchMode::MinimalIndicator;
    let unpinned_expanded = mode == NotchMode::Expanded && !controller.is_pinned_expanded();
    controller.has_pending_timer() || unpinned_expanded || equalizer_active
}

#[cfg(test)]
fn entry_signature(entries: &[TaskbarEntry]) -> Vec<(String, String, bool, bool, usize)> {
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

#[allow(clippy::too_many_arguments)]
fn spawn_desktop_poller(
    hwnd_raw: isize,
    excluded_hwnds: Vec<isize>,
    tx: mpsc::Sender<WorkerMsg>,
    shared_config: Arc<Mutex<ReplacementTaskbarConfig>>,
    shared_order: Arc<Mutex<Vec<String>>>,
    shared_entries: Arc<Mutex<Vec<TaskbarEntry>>>,
    running: Arc<AtomicBool>,
    shutdown: ShutdownSignal,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("kanso-desktop-poller".to_owned())
        .spawn(move || {
            init_com_apartment();
            let mut sampler = SystemTelemetrySampler::new();
            let mut pinned = discover_pinned_shortcuts();
            let mut extracted_icons: HashSet<String> = HashSet::new();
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

                if tick.is_multiple_of(40) {
                    pinned = discover_pinned_shortcuts();
                }

                let windows = enumerate_taskbar_windows_excluding(&excluded_hwnds);
                let mut entries = merge_taskbar_entries(&pinned, &windows, cfg.show_pinned_apps);
                if let Ok(order) = shared_order.lock() {
                    apply_custom_order(&mut entries, &order);
                }

                let sig_hash = entry_signature_hash(&entries);
                let entries_changed = last_sig_hash != Some(sig_hash);
                if entries_changed {
                    // Window/process set changed: allow previously failed icons to retry.
                    failed_icons.clear();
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
                    let rgba_opt = if let Some(win) = entry.windows.first() {
                        extract_window_icon_rgba(win.hwnd, &win.exe_path)
                    } else if let Some(ref lnk) = entry.launch_path {
                        extract_file_icon_rgba(lnk)
                    } else {
                        extract_file_icon_rgba(&entry.icon_key)
                    };
                    if let Some(rgba) = rgba_opt {
                        failed_icons.remove(&entry.icon_key);
                        extracted_icons.insert(entry.icon_key.clone());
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
                    if let Ok(mut guard) = shared_entries.lock() {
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
fn spawn_media_worker(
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
fn spawn_backdrop_capturer(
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
fn spawn_auto_hide_monitor(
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

fn build_tray_context_menu() -> Vec<MenuItem> {
    vec![
        MenuItem::Action {
            id: CMD_TRAY_OPEN_STUDIO,
            label: "Open Kanso Studio...".to_owned(),
            checked: false,
        },
        MenuItem::Separator,
        MenuItem::Action {
            id: CMD_TRAY_RESTORE_QUIT,
            label: "Restore Windows Taskbar & Quit".to_owned(),
            checked: false,
        },
    ]
}

/// Returns the preferred target window for an entry's context menu (focused window first,
/// falling back to the first live window).
fn active_window_for_entry(entry: &TaskbarEntry) -> Option<&kanso_win32::DesktopWindow> {
    entry
        .windows
        .iter()
        .find(|w| w.is_focused)
        .or_else(|| entry.windows.first())
}

/// Returns the launchable path for "Open New Window" (pinned `.lnk` or active window's `.exe`).
fn launch_target_for_entry(entry: &TaskbarEntry) -> Option<&str> {
    if let Some(ref p) = entry.launch_path
        && !p.trim().is_empty()
    {
        return Some(p.as_str());
    }
    active_window_for_entry(entry)
        .map(|w| w.exe_path.as_str())
        .filter(|p| !p.trim().is_empty())
}

fn build_entry_context_menu(entry: &TaskbarEntry, idx: usize, total: usize) -> Vec<MenuItem> {
    let mut items = Vec::new();
    if !entry.windows.is_empty() {
        items.push(MenuItem::Action {
            id: CMD_ENTRY_FOCUS,
            label: format!("Focus / Toggle {}", entry.label),
            checked: false,
        });
        items.push(MenuItem::Action {
            id: CMD_ENTRY_MINIMIZE,
            label: "Minimize".to_owned(),
            checked: false,
        });
        if launch_target_for_entry(entry).is_some() {
            items.push(MenuItem::Action {
                id: CMD_ENTRY_LAUNCH,
                label: "Open New Window".to_owned(),
                checked: false,
            });
        }
        items.push(MenuItem::Separator);
        items.push(MenuItem::Action {
            id: CMD_ENTRY_CLOSE,
            label: "Close Window".to_owned(),
            checked: false,
        });
    } else if launch_target_for_entry(entry).is_some() {
        items.push(MenuItem::Action {
            id: CMD_ENTRY_LAUNCH,
            label: format!("Open {}", entry.label),
            checked: false,
        });
    }

    if total > 1 {
        items.push(MenuItem::Separator);
        if idx > 0 {
            items.push(MenuItem::Action {
                id: CMD_ENTRY_MOVE_LEFT,
                label: "Move Left".to_owned(),
                checked: false,
            });
        }
        if idx + 1 < total {
            items.push(MenuItem::Action {
                id: CMD_ENTRY_MOVE_RIGHT,
                label: "Move Right".to_owned(),
                checked: false,
            });
        }
    }
    items
}

const WATCHDOG_CLEAN_EVENT_PREFIX: &str = "Local\\KansoDaemonCleanExit_";

#[derive(Clone, Debug, PartialEq)]
struct ParsedCliArgs {
    config: ReplacementTaskbarConfig,
    restore: bool,
    no_notch: bool,
    no_watchdog: bool,
    open_studio: bool,
    watchdog_requested: bool,
    watchdog: Option<(u32, String)>,
}

fn is_valid_watchdog_args(pid: u32, event_name: &str, self_pid: u32) -> bool {
    pid > 0
        && pid != self_pid
        && !event_name.contains('\0')
        && event_name.starts_with(WATCHDOG_CLEAN_EVENT_PREFIX)
        && event_name.len() > WATCHDOG_CLEAN_EVENT_PREFIX.len()
}

#[cfg(test)]
fn parse_cli_args<'a>(args: impl IntoIterator<Item = &'a str>) -> ParsedCliArgs {
    parse_cli_args_onto(ReplacementTaskbarConfig::default(), args)
}

fn parse_cli_args_onto<'a>(
    mut cfg: ReplacementTaskbarConfig,
    args: impl IntoIterator<Item = &'a str>,
) -> ParsedCliArgs {
    let mut restore = false;
    let mut no_notch = false;
    let mut no_watchdog = false;
    let mut open_studio = false;
    let mut watchdog_requested = false;
    let mut watchdog: Option<(u32, String)> = None;
    let list: Vec<&'a str> = args.into_iter().collect();
    let mut i = 0usize;
    while i < list.len() {
        match list[i] {
            "--restore" => restore = true,
            "--no-notch" => no_notch = true,
            "--no-watchdog" => no_watchdog = true,
            "--settings" => open_studio = true,
            "--watchdog" => {
                watchdog_requested = true;
                if i + 2 < list.len() {
                    if let Ok(pid) = list[i + 1].parse::<u32>()
                        && is_valid_watchdog_args(pid, list[i + 2], std::process::id())
                    {
                        watchdog = Some((pid, list[i + 2].to_owned()));
                    } else {
                        watchdog = None;
                    }
                    i += 2;
                } else {
                    watchdog = None;
                    i = list.len();
                }
            }
            "--auto-hide" => cfg.auto_hide = true,
            "--show-in-screenshots" => cfg.hide_in_screenshots = false,
            "--top" => cfg.position = BarPosition::Top,
            "--layout" if i + 1 < list.len() => {
                i += 1;
                cfg.layout = match list[i] {
                    "dock" | "floating" => BarLayout::FloatingDock,
                    "full" => BarLayout::FullBar,
                    _ => BarLayout::SplitIslands,
                };
            }
            "--glass" if i + 1 < list.len() => {
                i += 1;
                let style = match list[i] {
                    "frozen" => GlassStyle::FrozenGlass,
                    "prism" => GlassStyle::CrystalPrism,
                    "smoked" => GlassStyle::SmokedGlass,
                    _ => GlassStyle::LiquidGlass,
                };
                cfg.select_glass_style(style);
            }
            "--theme" if i + 1 < list.len() => {
                i += 1;
                cfg.theme = match list[i] {
                    "midnight" => BarTheme::MidnightFrost,
                    "emerald" => BarTheme::EmeraldCarbon,
                    "daylight" | "light" => BarTheme::DaylightGlass,
                    _ => BarTheme::ObsidianGlass,
                };
            }
            _ => {}
        }
        i += 1;
    }
    ParsedCliArgs {
        config: cfg,
        restore,
        no_notch,
        no_watchdog,
        open_studio,
        watchdog_requested,
        watchdog,
    }
}

/// Spawns a passive out-of-process watchdog (`--watchdog <pid> <clean_event>`) that blocks in the
/// Windows kernel (`0%` CPU) and restores the native taskbar if this daemon terminates abnormally
/// (e.g. `TerminateProcess` / Task Manager End Task / native crash) without creating competing
/// shell controllers.
fn spawn_recovery_watchdog() {
    let pid = std::process::id();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let event_name = format!("{WATCHDOG_CLEAN_EVENT_PREFIX}{pid}_{nonce}");
    let Some(signal) = shell::CleanExitSignal::create(&event_name) else {
        return;
    };
    shell::register_process_clean_exit_signal(signal);

    if let Ok(exe) = std::env::current_exe() {
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["--watchdog", &pid.to_string(), &event_name]);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW_FLAG);
        }
        let _ = cmd.spawn();
    }
}

#[cfg(test)]
fn parse_config_from_args<'a>(args: impl IntoIterator<Item = &'a str>) -> ReplacementTaskbarConfig {
    parse_cli_args(args).config
}

fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let (saved_bar, mut notch_cfg) = settings_store::load_settings();
    let cli = parse_cli_args_onto(saved_bar, raw_args.iter().map(String::as_str));

    // Invariant #2: Initialize Per-Monitor V2 DPI awareness before `--watchdog`, `--restore`,
    // or any monitor/cursor/work-area query so HiDPI displays always use physical pixels.
    shell::init_dpi_awareness();

    if cli.watchdog_requested {
        let Some((parent_pid, clean_event_name)) = cli.watchdog else {
            eprintln!("Invalid --watchdog arguments.");
            std::process::exit(2);
        };
        let _ = shell::run_watchdog_wait(
            parent_pid,
            &clean_event_name,
            DAEMON_INSTANCE_MUTEX,
            shell::restore_native_taskbar_now,
        );
        return;
    }

    if cli.restore {
        shell::restore_native_taskbar_now();
        println!("Restored native Windows taskbar and screen work area.");
        return;
    }

    let Some(_single_instance) = shell::ShellControllerLock::try_acquire(DAEMON_INSTANCE_MUTEX)
    else {
        return;
    };

    shell::install_emergency_restore_hooks();
    if !cli.no_watchdog {
        spawn_recovery_watchdog();
    }

    let mut cfg = cli.config;
    if cli.no_notch {
        notch_cfg.enabled = false;
    }
    let open_studio_now = cli.open_studio;
    let monitor = shell::primary_monitor_geometry();

    let shared_config = Arc::new(Mutex::new(cfg.clone()));
    let shared_notch_config = Arc::new(Mutex::new(notch_cfg.clone()));
    let shared_order = Arc::new(Mutex::new(load_custom_order()));
    let shared_entries = Arc::new(Mutex::new(Vec::<TaskbarEntry>::new()));
    let hotkeys_enabled = Arc::new(AtomicBool::new(cfg.enable_win_number_shortcuts));
    let notch_hotkey_enabled = Arc::new(AtomicBool::new(
        notch_cfg.enabled && notch_cfg.enable_win_a_shortcut && cfg.position != BarPosition::Top,
    ));
    let notch_media_enabled = Arc::new(AtomicBool::new(
        notch_cfg.enabled && notch_cfg.show_media && cfg.position != BarPosition::Top,
    ));
    let notch_glass_visible = Arc::new(AtomicBool::new(false));
    let auto_hide_revealed = Arc::new(AtomicBool::new(!cfg.auto_hide));
    let bar_hwnd_visible = Arc::new(AtomicBool::new(true));
    let capture_allowed = Arc::new(AtomicBool::new(cfg.hide_in_screenshots));
    let capture_gate = Arc::new(Mutex::new(()));
    let hold_open_count = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(AtomicBool::new(true));
    let display_gen = Arc::new(AtomicU64::new(0));
    let backdrop_gen = Arc::new(AtomicU64::new(0));
    let shared_backdrop = Arc::new(Mutex::new(BackdropFrame {
        generation: 0,
        width: 0,
        height: 0,
        bgra: Vec::new(),
    }));
    let notch_backdrop_gen = Arc::new(AtomicU64::new(0));
    let shared_notch_backdrop = Arc::new(Mutex::new(BackdropFrame {
        generation: 0,
        width: 0,
        height: 0,
        bgra: Vec::new(),
    }));

    // Hide the native Windows taskbar BEFORE capturing the initial clean desktop strip so
    // `--show-in-screenshots` never freezes an image of `Shell_TrayWnd` behind our glass.
    sync_shell_visibility_and_work_area(&cfg);
    if cfg.hide_native_taskbar {
        std::thread::sleep(Duration::from_millis(40));
    }
    {
        let mut init_cap = DesktopStripCapturer::new();
        let mut scratch = Vec::new();
        let _ = capture_strip_into(
            &mut init_cap,
            &cfg,
            monitor,
            &shared_backdrop,
            &mut scratch,
            &backdrop_gen,
        );
    }

    let (x_px, y_px, w_px, h_px, mut canvas_w_pt, mut canvas_h_pt) =
        compute_overlay_bounds_px(&cfg, monitor);
    let mut last_overlay_bounds = (
        x_px,
        y_px,
        w_px,
        h_px,
        (monitor.scale * 100.0).round() as i32,
    );

    let mut window = match OverlayWindow::new(
        "Kanso Taskbar",
        x_px,
        y_px,
        w_px,
        h_px,
        monitor.scale,
        cfg.hide_in_screenshots,
    ) {
        Ok(w) => w,
        Err(_) => {
            shell::restore_native_taskbar_if_modified();
            shell::mark_process_clean_exit();
            return;
        }
    };

    let mut renderer =
        match D2dOverlayRenderer::new(window.hwnd(), w_px as u32, h_px as u32, monitor.scale) {
            Ok(r) => r,
            Err(_) => {
                shell::restore_native_taskbar_if_modified();
                shell::mark_process_clean_exit();
                return;
            }
        };

    let entries_for_hook = shared_entries.clone();
    hotkeys::start_win_number_hook(hotkeys_enabled.clone(), move |hk| {
        let act = entries_for_hook.lock().ok().and_then(|list| {
            list.get(hk.slot_index)
                .map(|entry| resolve_entry_activation(entry, hk.new_instance))
        });
        if let Some(a) = act {
            execute_resolved_action(a);
        }
    });

    let shutdown = ShutdownSignal::new();
    let shell_sync = ShellSyncWorker::spawn(running.clone());
    let (tx, rx) = mpsc::channel::<WorkerMsg>();
    let (media_cmd_tx, media_cmd_rx) = mpsc::channel::<MediaCommand>();
    let hwnd_raw = window.hwnd_raw();
    let mut notch = NotchHost::new(&notch_cfg, &cfg, monitor);

    let mut excluded_hwnds = vec![hwnd_raw];
    if let Some(ref n) = notch {
        excluded_hwnds.push(n.window.hwnd_raw());
    }

    let notch_tx = tx.clone();
    hotkeys::set_notch_toggle_handler(notch_hotkey_enabled.clone(), move || {
        let _ = notch_tx.send(WorkerMsg::ToggleNotch);
        OverlayWindow::post_wake(hwnd_raw);
    });

    let mut worker_handles = Vec::new();
    if let Some(h) = spawn_desktop_poller(
        hwnd_raw,
        excluded_hwnds,
        tx.clone(),
        shared_config.clone(),
        shared_order.clone(),
        shared_entries.clone(),
        running.clone(),
        shutdown.clone(),
    ) {
        worker_handles.push(h);
    }
    if let Some(h) = spawn_media_worker(
        hwnd_raw,
        tx.clone(),
        media_cmd_rx,
        notch_media_enabled.clone(),
        running.clone(),
    ) {
        worker_handles.push(h);
    }
    if let Some(h) = spawn_backdrop_capturer(
        hwnd_raw,
        shared_config.clone(),
        shared_notch_config.clone(),
        auto_hide_revealed.clone(),
        notch_glass_visible.clone(),
        capture_allowed.clone(),
        capture_gate.clone(),
        shared_backdrop.clone(),
        backdrop_gen.clone(),
        shared_notch_backdrop.clone(),
        notch_backdrop_gen.clone(),
        display_gen.clone(),
        running.clone(),
        shutdown.clone(),
    ) {
        worker_handles.push(h);
    }
    if let Some(h) = spawn_auto_hide_monitor(
        hwnd_raw,
        tx,
        shared_config.clone(),
        shared_notch_config.clone(),
        auto_hide_revealed.clone(),
        bar_hwnd_visible.clone(),
        hold_open_count.clone(),
        capture_allowed.clone(),
        capture_gate.clone(),
        shared_backdrop.clone(),
        backdrop_gen.clone(),
        display_gen.clone(),
        running.clone(),
        shutdown.clone(),
    ) {
        worker_handles.push(h);
    }

    // RAII guard ensures ALL background workers stop and join BEFORE unhooking the keyboard
    // hook, restoring the native taskbar, and signaling clean exit — on both normal exit and
    // any unwinding panic in the main UI loop.
    struct DaemonShutdownGuard {
        running: Arc<AtomicBool>,
        shutdown: ShutdownSignal,
        media_cmd_tx: Option<mpsc::Sender<MediaCommand>>,
        shell_sync: ShellSyncWorker,
        worker_handles: Vec<std::thread::JoinHandle<()>>,
    }
    impl Drop for DaemonShutdownGuard {
        fn drop(&mut self) {
            self.running.store(false, Ordering::Release);
            self.shutdown.signal();
            self.media_cmd_tx.take();
            self.shell_sync.shutdown();
            let handles = std::mem::take(&mut self.worker_handles);
            shutdown_workers_before_restore(&self.running, &self.shutdown, handles, || {
                // Invariant #4: unhook keyboard hook strictly on process exit, then restore native
                // taskbar and notify the passive watchdog so it exits cleanly without touching the shell.
                hotkeys::stop_win_number_hook();
                shell::restore_native_taskbar_if_modified();
                shell::mark_process_clean_exit();
            });
        }
    }
    let shutdown_guard = DaemonShutdownGuard {
        running,
        shutdown,
        media_cmd_tx: Some(media_cmd_tx),
        shell_sync,
        worker_handles,
    };

    let mut entries: Vec<TaskbarEntry> = Vec::new();
    let mut pending_entries: Option<Vec<TaskbarEntry>> = None;
    let mut telemetry = SystemMetricsSnapshot::deterministic_default();
    let mut audio_state = MasterAudioState::default();
    let mut media_info = MediaTrackInfo::default();
    let mut fullscreen_active = false;
    let mut bar_input = TaskbarInteractionState::default();
    let mut bar_visible = !cfg.auto_hide;
    // Start at 0.0 so the taskbar smoothly springs out from the screen edge on startup & auto-hide.
    let mut reveal_spring = Spring::snappy(0.0);
    reveal_spring.set_target(if bar_visible { 1.0 } else { 0.0 });
    let loop_started = Instant::now();
    let mut last_frame_time = loop_started;
    let mut uploaded_backdrop_gen = 0u64;
    let mut uploaded_notch_backdrop_gen = 0u64;
    let mut dirty = true;
    let mut repaint_dirty = false;
    let mut settings_dirty = false;
    let mut last_bar_interactive = false;
    let mut animating = reveal_spring.is_animating();
    let mut notch_animating = false;
    let mut studio: Option<StudioHost> = if open_studio_now {
        StudioHost::open(&cfg, monitor)
    } else {
        None
    };
    let mut monitor_info = format!(
        "{} × {} @ {:.0}%",
        monitor.width_px,
        monitor.height_px,
        monitor.scale * 100.0
    );
    let mut last_layout = compute_layout_with_measure(
        &bar_view::build_taskbar_tree(
            &cfg,
            &entries,
            &telemetry,
            None,
            None,
            true,
            canvas_w_pt,
            canvas_h_pt,
        ),
        canvas_w_pt,
        canvas_h_pt,
        |s, st| renderer.measure_text(s, st),
    );

    'main_loop: loop {
        // Block in the OS kernel at 0% idle CPU when settled; wake immediately on any input,
        // shell event, or worker `WM_KANSO_WAKE`. Use 6 ms pacing only while spring-animating.
        // Invariant #7: check sibling Studio & Notch HWNDs before blocking in wait_for_events.
        let studio_needs_pump = studio
            .as_ref()
            .is_some_and(|s| s.dirty || s.window.has_events());
        let notch_needs_pump = notch
            .as_ref()
            .is_some_and(|n| n.dirty || n.repaint_dirty || n.window.has_events());
        let notch_needs_timer = notch
            .as_ref()
            .is_some_and(|n| notch_needs_idle_timer(&notch_cfg, &n.controller, &media_info));
        // While animating, pump messages non-blockingly so DXGI VSync `Present(1)` paces both
        // Reveal and Hide identically without double-waiting on Windows' ~15.6 ms timer quantum.
        let events = if dirty
            || repaint_dirty
            || animating
            || notch_animating
            || studio_needs_pump
            || notch_needs_pump
        {
            window.poll_events()
        } else {
            let timeout = if notch_needs_timer { Some(33) } else { None };
            window.wait_for_events(timeout)
        };

        let now = Instant::now();
        let raw_dt_sec = now.duration_since(last_frame_time).as_secs_f32();
        last_frame_time = now;
        let dt_sec = compute_animation_dt(animating || notch_animating, raw_dt_sec);

        while let Ok(msg) = rx.try_recv() {
            match msg {
                WorkerMsg::EntriesUpdated(next) => {
                    if bar_input.is_dragging() {
                        // Buffer rather than drop so window open/close/focus updates arriving
                        // during any click or drag are applied immediately upon release.
                        pending_entries = Some(next);
                    } else {
                        entries = next;
                        pending_entries = None;
                        dirty = true;
                    }
                }
                WorkerMsg::IconReady { key, rgba } => {
                    if !renderer.has_icon(&key) {
                        renderer.upload_icon_rgba(key, ICON_EXPORT_SIZE, &rgba);
                        repaint_dirty = true;
                    }
                }
                WorkerMsg::TelemetryUpdated(snap) => {
                    telemetry = snap;
                    dirty = true;
                    if let Some(ref mut n) = notch
                        && n.controller.mode() != NotchMode::Hidden
                        && n.controller.mode() != NotchMode::MinimalIndicator
                    {
                        n.dirty = true;
                    }
                }
                WorkerMsg::AudioUpdated(next_audio) => {
                    let prev_ready = audio_state.available;
                    let changed = prev_ready
                        && (audio_state.volume_pct != next_audio.volume_pct
                            || audio_state.muted != next_audio.muted);
                    audio_state = next_audio;
                    if let Some(ref mut n) = notch {
                        if changed && n.controller.mode() != NotchMode::Expanded {
                            let now_ms = loop_started.elapsed().as_millis() as u64;
                            n.controller.trigger_hud(
                                NotchHudEvent::Volume {
                                    pct: next_audio.volume_pct,
                                    muted: next_audio.muted,
                                },
                                now_ms,
                            );
                        }
                        if changed || n.controller.mode() == NotchMode::Expanded {
                            n.dirty = true;
                        }
                    }
                }
                WorkerMsg::MediaUpdated(next_media, art_rgba) => {
                    let track_changed = next_media.is_active()
                        && next_media.is_playing
                        && next_media.title != media_info.title;
                    media_info = next_media;
                    if let Some(ref mut n) = notch {
                        if let Some(rgba) = art_rgba {
                            n.renderer.upload_icon_rgba(
                                "notch-album-art".to_owned(),
                                ICON_EXPORT_SIZE,
                                &rgba,
                            );
                        }
                        if track_changed && n.controller.mode() != NotchMode::Expanded {
                            let now_ms = loop_started.elapsed().as_millis() as u64;
                            n.controller.trigger_hud(
                                NotchHudEvent::TrackChanged {
                                    title: media_info.title.clone(),
                                    artist: media_info.artist.clone(),
                                },
                                now_ms,
                            );
                        }
                        n.dirty = true;
                    }
                }
                WorkerMsg::FullscreenChanged(fs) => {
                    fullscreen_active = fs;
                    if let Some(ref mut n) = notch {
                        n.dirty = true;
                    }
                }
                WorkerMsg::ToggleNotch => {
                    if notch_cfg.enabled
                        && cfg.position != BarPosition::Top
                        && let Some(ref mut n) = notch
                    {
                        n.controller.toggle_quick_controls();
                        n.dirty = true;
                    }
                }
                WorkerMsg::AutoHideChanged(revealed) => {
                    if bar_visible != revealed {
                        bar_visible = revealed;
                        reveal_spring.set_target(if bar_visible { 1.0 } else { 0.0 });
                        if !bar_visible {
                            bar_input.hovered_id = None;
                        }
                        dirty = true;
                    }
                }
            }
        }

        // Upload new backdrop pixels into D3D11 if generation advanced (repaint-only, no layout rebuild!).
        if let Ok(bd) = shared_backdrop.lock()
            && bd.generation != uploaded_backdrop_gen
            && bd.width > 0
            && bd.height > 0
        {
            renderer.upload_backdrop_bgra(bd.width, bd.height, &bd.bgra);
            uploaded_backdrop_gen = bd.generation;
            repaint_dirty = true;
        }
        if let Some(ref mut n) = notch
            && let Ok(nbd) = shared_notch_backdrop.lock()
            && nbd.generation != uploaded_notch_backdrop_gen
            && nbd.width > 0
            && nbd.height > 0
        {
            n.renderer
                .upload_backdrop_bgra(nbd.width, nbd.height, &nbd.bgra);
            uploaded_notch_backdrop_gen = nbd.generation;
            n.repaint_dirty = true;
        }

        for ev in events {
            match ev {
                OverlayEvent::Quit => break 'main_loop,
                OverlayEvent::Wake => {}
                OverlayEvent::CaptureLost => {
                    let cmds = bar_input.handle_capture_lost();
                    apply_bar_commands(
                        &cmds,
                        &cfg,
                        &entries,
                        &shared_order,
                        &shared_entries,
                        &hold_open_count,
                        &mut studio,
                        &mut dirty,
                    );
                }
                OverlayEvent::DisplayChanged => {
                    display_gen.fetch_add(1, Ordering::AcqRel);
                    let _ = renderer.handle_display_change();
                    reposition_overlay_and_recapture(
                        &cfg,
                        &window,
                        &mut renderer,
                        &shared_backdrop,
                        &backdrop_gen,
                        &mut uploaded_backdrop_gen,
                        &mut canvas_w_pt,
                        &mut canvas_h_pt,
                        &mut last_overlay_bounds,
                        bar_visible,
                        &bar_hwnd_visible,
                        &capture_gate,
                    );
                    let m = shell::primary_monitor_geometry();
                    monitor_info =
                        format!("{} × {} @ {:.0}%", m.width_px, m.height_px, m.scale * 100.0);
                    if let Some(ref mut n) = notch {
                        n.backdrop_capturer.invalidate();
                        let _ = n.renderer.handle_display_change();
                        n.reposition(&notch_cfg, &cfg, m);
                    }
                    if let Some(ref mut st) = studio {
                        let _ = st.renderer.handle_display_change();
                        st.dirty = true;
                    }
                    shutdown_guard.shell_sync.request(&cfg, true);
                    dirty = true;
                }
                OverlayEvent::TaskbarCreated => {
                    window.reinstall_tray_icon();
                    shutdown_guard.shell_sync.request(&cfg, true);
                    dirty = true;
                }
                OverlayEvent::MouseLeave => {
                    let cmds = bar_input.handle_mouse_leave();
                    apply_bar_commands(
                        &cmds,
                        &cfg,
                        &entries,
                        &shared_order,
                        &shared_entries,
                        &hold_open_count,
                        &mut studio,
                        &mut dirty,
                    );
                }
                OverlayEvent::MouseMove { x_pt, y_pt } => {
                    let cmds = if let Ok(mut order) = shared_order.lock() {
                        bar_input.handle_mouse_move(
                            x_pt,
                            y_pt,
                            &cfg,
                            canvas_w_pt,
                            &last_layout,
                            &mut entries,
                            &mut order,
                        )
                    } else {
                        Vec::new()
                    };
                    apply_bar_commands(
                        &cmds,
                        &cfg,
                        &entries,
                        &shared_order,
                        &shared_entries,
                        &hold_open_count,
                        &mut studio,
                        &mut dirty,
                    );
                }
                OverlayEvent::LeftDown { x_pt, y_pt } => {
                    let cmds = bar_input.handle_left_down(x_pt, y_pt, &last_layout, &entries);
                    apply_bar_commands(
                        &cmds,
                        &cfg,
                        &entries,
                        &shared_order,
                        &shared_entries,
                        &hold_open_count,
                        &mut studio,
                        &mut dirty,
                    );
                }
                OverlayEvent::LeftUp { x_pt, y_pt } => {
                    let cmds = bar_input.handle_left_up(x_pt, y_pt, &last_layout, &entries);
                    apply_bar_commands(
                        &cmds,
                        &cfg,
                        &entries,
                        &shared_order,
                        &shared_entries,
                        &hold_open_count,
                        &mut studio,
                        &mut dirty,
                    );
                }
                OverlayEvent::RightClick {
                    x_pt,
                    y_pt,
                    screen_x,
                    screen_y,
                } => {
                    // Right-clicking a dock icon opens its per-app menu; settings live exclusively in Kanso Studio.
                    let picked_entry = last_layout
                        .hit_test(x_pt, y_pt)
                        .and_then(|h| h.id.strip_prefix("entry:"))
                        .and_then(|id| entries.iter().enumerate().find(|(_, e)| e.id == id))
                        .map(|(idx, e)| (idx, e.clone()));

                    if let Some((idx, entry)) = picked_entry {
                        hold_open_count.fetch_add(1, Ordering::AcqRel);
                        let max_vis = bar_view::max_visible_entries(canvas_w_pt, &cfg);
                        let visible_total = entries.len().min(max_vis);
                        let menu = build_entry_context_menu(&entry, idx, visible_total);
                        let picked = window.show_popup_menu(&menu, screen_x, screen_y);
                        decrement_hold_open(&hold_open_count);
                        let hwnd = active_window_for_entry(&entry).map(|w| w.hwnd);
                        match picked {
                            Some(CMD_ENTRY_FOCUS) => {
                                if let Some(h) = hwnd {
                                    actions::focus_or_toggle_window(h);
                                }
                            }
                            Some(CMD_ENTRY_MINIMIZE) => {
                                if let Some(h) = hwnd {
                                    actions::minimize_window(h);
                                }
                            }
                            Some(CMD_ENTRY_CLOSE) => {
                                if let Some(h) = hwnd {
                                    actions::close_window(h);
                                }
                            }
                            Some(CMD_ENTRY_LAUNCH) => {
                                if let Some(p) = launch_target_for_entry(&entry) {
                                    actions::launch_shortcut(p);
                                }
                            }
                            Some(CMD_ENTRY_MOVE_LEFT) => {
                                if let Some(pos) = entries.iter().position(|e| e.id == entry.id)
                                    && pos > 0
                                    && let Ok(mut order) = shared_order.lock()
                                    && reorder_entry(&mut entries, &mut order, pos, pos - 1)
                                {
                                    save_custom_order(&order);
                                    if let Ok(mut guard) = shared_entries.lock() {
                                        *guard = entries.clone();
                                    }
                                    dirty = true;
                                }
                            }
                            Some(CMD_ENTRY_MOVE_RIGHT) => {
                                let max_vis = bar_view::max_visible_entries(canvas_w_pt, &cfg);
                                let visible_total = entries.len().min(max_vis);
                                if let Some(pos) = entries.iter().position(|e| e.id == entry.id)
                                    && pos + 1 < visible_total
                                    && let Ok(mut order) = shared_order.lock()
                                    && reorder_entry(&mut entries, &mut order, pos, pos + 1)
                                {
                                    save_custom_order(&order);
                                    if let Ok(mut guard) = shared_entries.lock() {
                                        *guard = entries.clone();
                                    }
                                    dirty = true;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                OverlayEvent::TrayRightClick { screen_x, screen_y } => {
                    let menu = build_tray_context_menu();
                    match window.show_popup_menu(&menu, screen_x, screen_y) {
                        Some(CMD_TRAY_OPEN_STUDIO) => {
                            if let Some(ref st) = studio {
                                st.window.focus();
                            } else {
                                studio = StudioHost::open(&cfg, shell::primary_monitor_geometry());
                            }
                        }
                        Some(CMD_TRAY_RESTORE_QUIT) => break 'main_loop,
                        _ => {}
                    }
                }
                OverlayEvent::TrayLeftClick => {
                    if let Some(ref st) = studio {
                        st.window.focus();
                    } else {
                        studio = StudioHost::open(&cfg, shell::primary_monitor_geometry());
                    }
                }
            }
        }

        // Flush any `EntriesUpdated` snapshot buffered while an icon press/drag was active.
        if !bar_input.is_dragging() && pending_entries.is_some() {
            let order_snap = shared_order.lock().map(|g| g.clone()).unwrap_or_default();
            if reconcile_pending_entries(
                bar_input.is_dragging(),
                &mut entries,
                &mut pending_entries,
                &order_snap,
            ) {
                if let Ok(mut guard) = shared_entries.lock() {
                    *guard = entries.clone();
                }
                dirty = true;
            }
        }

        // Process Kanso Notch overlay events using pure-Rust NotchInteractionState.
        let mut open_studio_from_notch = false;
        if let Some(ref mut n) = notch {
            let notch_events = n.window.take_events();
            for nev in notch_events {
                match nev {
                    OverlayEvent::MouseMove { x_pt, y_pt } => {
                        let (moved_dirty, cmd_opt) =
                            n.input.handle_mouse_move(x_pt, y_pt, &n.last_layout);
                        if let Some(NotchCommand::SetVolumePct(pct)) = cmd_opt {
                            audio_state.volume_pct = pct;
                            audio_state.muted = false;
                            audio_state.available = true;
                            let _ = set_master_volume_scalar(f32::from(pct) / 100.0);
                        }
                        if moved_dirty {
                            n.dirty = true;
                        }
                    }
                    OverlayEvent::MouseLeave => {
                        if n.input.handle_mouse_leave() {
                            n.dirty = true;
                        }
                    }
                    OverlayEvent::CaptureLost => {
                        let _ = n.input.handle_capture_lost();
                    }
                    OverlayEvent::LeftDown { x_pt, y_pt } => {
                        if let Some(NotchCommand::SetVolumePct(pct)) =
                            n.input.handle_left_down(x_pt, y_pt, &n.last_layout)
                        {
                            audio_state.volume_pct = pct;
                            audio_state.muted = false;
                            audio_state.available = true;
                            let _ = set_master_volume_scalar(f32::from(pct) / 100.0);
                            n.dirty = true;
                        }
                    }
                    OverlayEvent::LeftUp { x_pt, y_pt } => {
                        if let Some(cmd) = n.input.handle_left_up(x_pt, y_pt, &n.last_layout) {
                            match cmd {
                                NotchCommand::MediaTogglePlayPause => {
                                    if let Some(ref mtx) = shutdown_guard.media_cmd_tx {
                                        let _ = mtx.send(MediaCommand::TogglePlayPause);
                                    }
                                }
                                NotchCommand::MediaNext => {
                                    if let Some(ref mtx) = shutdown_guard.media_cmd_tx {
                                        let _ = mtx.send(MediaCommand::Next);
                                    }
                                }
                                NotchCommand::MediaPrev => {
                                    if let Some(ref mtx) = shutdown_guard.media_cmd_tx {
                                        let _ = mtx.send(MediaCommand::Prev);
                                    }
                                }
                                NotchCommand::ToggleMute => actions::toggle_volume_mute(),
                                NotchCommand::VolumeDown => actions::volume_down(),
                                NotchCommand::VolumeUp => actions::volume_up(),
                                NotchCommand::SetVolumePct(pct) => {
                                    audio_state.volume_pct = pct;
                                    audio_state.muted = false;
                                    audio_state.available = true;
                                    let _ = set_master_volume_scalar(f32::from(pct) / 100.0);
                                    n.dirty = true;
                                }
                                NotchCommand::SelectSlide(slide) => {
                                    n.controller.set_slide(slide);
                                    n.dirty = true;
                                }
                                NotchCommand::OpenQuickSetting(kind) => {
                                    if let Some(uri) = kind.settings_uri() {
                                        actions::open_settings_uri(uri);
                                    } else if kind == QuickSettingKind::Project {
                                        actions::open_project_flyout();
                                    }
                                    n.controller.collapse();
                                    n.dirty = true;
                                }
                                NotchCommand::OpenStudioNotchTab => {
                                    open_studio_from_notch = true;
                                }
                                NotchCommand::TogglePinned => {
                                    n.controller.toggle_pinned();
                                    n.dirty = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if open_studio_from_notch {
            if let Some(ref mut st) = studio {
                st.state.active_tab = StudioTab::Notch;
                st.dirty = true;
                st.window.focus();
            } else if let Some(mut st) = StudioHost::open(&cfg, shell::primary_monitor_geometry()) {
                st.state.active_tab = StudioTab::Notch;
                st.dirty = true;
                studio = Some(st);
            }
        }

        // Process dedicated Kanso Studio window events (and drop Studio to 0 MB when closed).
        let mut close_studio_now = false;
        let mut quit_from_studio = false;
        if let Some(ref mut st) = studio {
            let studio_events = st.window.take_events();
            for sev in studio_events {
                match sev {
                    AppWindowEvent::CloseRequested => {
                        close_studio_now = true;
                    }
                    AppWindowEvent::Resized {
                        width_px,
                        height_px,
                    } => {
                        st.width_pt = (width_px as f32 / st.scale).max(1.0);
                        st.height_pt = (height_px as f32 / st.scale).max(1.0);
                        let _ = st.renderer.resize(width_px, height_px, st.scale);
                        st.dirty = true;
                    }
                    AppWindowEvent::DpiChanged { scale } => {
                        st.scale = scale;
                        let (w_px, h_px) = st.window.client_size_px();
                        st.width_pt = (w_px as f32 / scale).max(1.0);
                        st.height_pt = (h_px as f32 / scale).max(1.0);
                        let _ = st.renderer.resize(w_px, h_px, scale);
                        st.dirty = true;
                    }
                    AppWindowEvent::MouseLeave => {
                        if st.state.handle_mouse_leave() {
                            st.dirty = true;
                        }
                    }
                    AppWindowEvent::CaptureLost => {
                        let _ = st.state.handle_capture_lost();
                    }
                    AppWindowEvent::MouseMove { x_pt, y_pt }
                    | AppWindowEvent::LeftDown { x_pt, y_pt }
                    | AppWindowEvent::LeftUp { x_pt, y_pt } => {
                        let (act_opt, st_dirty) = match sev {
                            AppWindowEvent::MouseMove { .. } => st.state.handle_mouse_move(
                                x_pt,
                                y_pt,
                                &mut cfg,
                                &mut notch_cfg,
                                &st.last_layout,
                            ),
                            AppWindowEvent::LeftDown { .. } => st.state.handle_left_down(
                                x_pt,
                                y_pt,
                                &mut cfg,
                                &mut notch_cfg,
                                &st.last_layout,
                            ),
                            AppWindowEvent::LeftUp { .. } => st.state.handle_left_up(
                                x_pt,
                                y_pt,
                                &mut cfg,
                                &mut notch_cfg,
                                &st.last_layout,
                            ),
                            _ => unreachable!(),
                        };
                        if st_dirty {
                            st.dirty = true;
                        }
                        if let Some(act) = act_opt {
                            let mut ctx = StudioEffectCtx {
                                cfg: &cfg,
                                notch_cfg: &notch_cfg,
                                window: &window,
                                renderer: &mut renderer,
                                notch: notch.as_mut(),
                                shell_sync: &shutdown_guard.shell_sync,
                                shared_config: &shared_config,
                                shared_notch_config: &shared_notch_config,
                                shared_order: &shared_order,
                                shared_backdrop: &shared_backdrop,
                                backdrop_gen: &backdrop_gen,
                                uploaded_backdrop_gen: &mut uploaded_backdrop_gen,
                                hotkeys_enabled: &hotkeys_enabled,
                                notch_hotkey_enabled: &notch_hotkey_enabled,
                                notch_media_enabled: &notch_media_enabled,
                                auto_hide_revealed: &auto_hide_revealed,
                                bar_hwnd_visible: &bar_hwnd_visible,
                                capture_allowed: &capture_allowed,
                                capture_gate: &capture_gate,
                                bar_visible: &mut bar_visible,
                                canvas_w_pt: &mut canvas_w_pt,
                                canvas_h_pt: &mut canvas_h_pt,
                                last_overlay_bounds: &mut last_overlay_bounds,
                                studio: st,
                                bar_dirty: &mut dirty,
                                close_studio_now: &mut close_studio_now,
                                quit_from_studio: &mut quit_from_studio,
                            };
                            apply_studio_side_effects(&act, &mut ctx);
                            if act.config_changed || act.notch_changed {
                                settings_dirty = true;
                            }
                        }
                    }
                }
            }
            if settings_dirty && st.state.dragging_slider.is_none() {
                settings_store::save_settings(&cfg, &notch_cfg);
                settings_dirty = false;
            }
            if !close_studio_now && !quit_from_studio {
                st.render_if_dirty(&cfg, &notch_cfg, &monitor_info);
            }
        }
        if settings_dirty && (close_studio_now || quit_from_studio) {
            settings_store::save_settings(&cfg, &notch_cfg);
            settings_dirty = false;
        }
        if quit_from_studio {
            break 'main_loop;
        }
        if close_studio_now {
            studio = None;
        }

        let now_ms = loop_started.elapsed().as_millis() as u64;
        notch_animating = if let Some(ref mut n) = notch {
            n.step_and_render(
                &notch_cfg,
                &cfg,
                &media_info,
                &telemetry,
                audio_state,
                fullscreen_active,
                &notch_glass_visible,
                dt_sec,
                now_ms,
            )
        } else {
            false
        };

        reveal_spring.set_reveal_target(bar_visible);
        animating = reveal_spring.step(dt_sec);
        if !bar_visible && reveal_spring.value <= 0.005 {
            reveal_spring.value = 0.0;
            reveal_spring.velocity = 0.0;
            animating = false;
            repaint_dirty = true;
        } else if animating {
            repaint_dirty = true;
        }

        if dirty || repaint_dirty {
            let progress = reveal_spring.value.clamp(0.0, 1.0);
            let visible_for_draw = progress > 0.005 || bar_visible;
            if !visible_for_draw {
                window.set_interactive_regions(Vec::new(), &[], false);
                sync_bar_hwnd_visibility(
                    false,
                    &bar_hwnd_visible,
                    &capture_gate,
                    |v| window.set_visible(v),
                    || {
                        if !capture_allowed.load(Ordering::Acquire) {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    },
                );
                last_bar_interactive = false;
                dirty = false;
                repaint_dirty = false;
                continue;
            }
            sync_bar_hwnd_visibility(
                true,
                &bar_hwnd_visible,
                &capture_gate,
                |v| window.set_visible(v),
                || {},
            );

            let layout_rebuilt = dirty;
            if dirty {
                let drag_id = bar_input.active_drag_entry_id();
                let tree = bar_view::build_taskbar_tree(
                    &cfg,
                    &entries,
                    &telemetry,
                    bar_input.hovered_id.as_deref(),
                    drag_id,
                    visible_for_draw,
                    canvas_w_pt,
                    canvas_h_pt,
                );
                last_layout =
                    compute_layout_with_measure(&tree, canvas_w_pt, canvas_h_pt, |s, st| {
                        renderer.measure_text(s, st)
                    });
            }

            let slide_dist = compute_auto_hide_slide_dist(&cfg);
            let y_offset_pt = match cfg.position {
                BarPosition::Bottom => (1.0 - progress) * slide_dist,
                BarPosition::Top => -(1.0 - progress) * slide_dist,
            };

            let should_be_interactive = progress >= 0.85;
            if layout_rebuilt || should_be_interactive != last_bar_interactive || animating {
                if should_be_interactive {
                    let region_rects = bar_view::compute_window_region_rects(
                        &last_layout,
                        y_offset_pt,
                        canvas_w_pt,
                        canvas_h_pt,
                    );
                    window.set_interactive_regions(
                        last_layout.interactive_rects.clone(),
                        &region_rects,
                        true,
                    );
                } else {
                    // While sliding in/out, stay 100% click-through and unclipped so animation is smooth.
                    window.set_interactive_regions(Vec::new(), &[], false);
                }
                last_bar_interactive = should_be_interactive;
            }

            let global_opacity = progress.clamp(0.0, 1.0);
            let _ = renderer.render_with_transform(
                &last_layout.commands,
                canvas_w_pt,
                canvas_h_pt,
                y_offset_pt,
                global_opacity,
            );
            dirty = false;
            repaint_dirty = false;
        }
    }

    drop(shutdown_guard);
}

#[allow(clippy::too_many_arguments)]
fn apply_bar_commands(
    cmds: &[TaskbarCommand],
    cfg: &ReplacementTaskbarConfig,
    entries: &[TaskbarEntry],
    shared_order: &Arc<Mutex<Vec<String>>>,
    shared_entries: &Arc<Mutex<Vec<TaskbarEntry>>>,
    hold_open_count: &Arc<AtomicUsize>,
    studio: &mut Option<StudioHost>,
    dirty: &mut bool,
) {
    for cmd in cmds {
        match cmd {
            TaskbarCommand::HoldOpenInc => {
                hold_open_count.fetch_add(1, Ordering::AcqRel);
            }
            TaskbarCommand::HoldOpenDec => {
                decrement_hold_open(hold_open_count);
            }
            TaskbarCommand::MarkDirty => {
                *dirty = true;
            }
            TaskbarCommand::SyncSharedEntries => {
                if let Ok(mut guard) = shared_entries.lock() {
                    *guard = entries.to_vec();
                }
            }
            TaskbarCommand::SaveCustomOrder => {
                if let Ok(order) = shared_order.lock() {
                    save_custom_order(&order);
                }
            }
            TaskbarCommand::ActivateEntry(action) => {
                execute_resolved_action(action.clone());
            }
            TaskbarCommand::OpenStartMenu => actions::open_start_menu(),
            TaskbarCommand::OpenSearch => actions::open_search(),
            TaskbarCommand::OpenTaskView => actions::open_task_view(),
            TaskbarCommand::OpenQuickSettings => actions::open_quick_settings(),
            TaskbarCommand::OpenNotifications => actions::open_notifications(),
            TaskbarCommand::OpenOrFocusStudio => {
                if let Some(st) = studio.as_ref() {
                    st.window.focus();
                } else {
                    *studio = StudioHost::open(cfg, shell::primary_monitor_geometry());
                }
            }
            TaskbarCommand::ShowDesktop => actions::show_desktop(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn reposition_overlay_and_recapture(
    cfg: &ReplacementTaskbarConfig,
    window: &OverlayWindow,
    renderer: &mut D2dOverlayRenderer,
    shared_backdrop: &Arc<Mutex<BackdropFrame>>,
    backdrop_gen: &AtomicU64,
    uploaded_backdrop_gen: &mut u64,
    canvas_w_pt: &mut f32,
    canvas_h_pt: &mut f32,
    last_overlay_bounds: &mut (i32, i32, i32, i32, i32),
    bar_visible: bool,
    bar_hwnd_visible: &AtomicBool,
    capture_gate: &Mutex<()>,
) {
    let monitor = shell::primary_monitor_geometry();
    let (x, y, w, h, cw, ch) = compute_overlay_bounds_px(cfg, monitor);
    let scale_i = (monitor.scale * 100.0).round() as i32;
    let next_bounds = (x, y, w, h, scale_i);
    if next_bounds == *last_overlay_bounds {
        return;
    }
    let (_, _, prev_w, prev_h, prev_scale_i) = *last_overlay_bounds;
    let size_or_scale_changed = (w, h, scale_i) != (prev_w, prev_h, prev_scale_i);
    *canvas_w_pt = cw;
    *canvas_h_pt = ch;

    let resize_ok = if !cfg.hide_in_screenshots {
        // Keep `bar_hwnd_visible == true` under `capture_gate` across the temporary hide/re-show
        // so background `Reveal` pre-capture cannot race the reposition sequence.
        {
            let _cap_guard = capture_gate.lock().unwrap_or_else(|e| e.into_inner());
            bar_hwnd_visible.store(true, Ordering::Release);
        }
        // Hide overlay briefly before recapturing the new edge strip so it never captures itself,
        // and reposition + resize BEFORE showing again so the bar never flashes at the old edge.
        window.set_visible(false);
        std::thread::sleep(Duration::from_millis(25));
        let mut cap = DesktopStripCapturer::new();
        let mut scratch = Vec::new();
        if capture_strip_into(
            &mut cap,
            cfg,
            monitor,
            shared_backdrop,
            &mut scratch,
            backdrop_gen,
        ) && let Ok(bd) = shared_backdrop.lock()
            && bd.width > 0
            && bd.height > 0
        {
            renderer.upload_backdrop_bgra(bd.width, bd.height, &bd.bgra);
            *uploaded_backdrop_gen = bd.generation;
        }
        window.set_bounds(x, y, w, h, monitor.scale);
        let ok = if size_or_scale_changed {
            renderer.resize(w as u32, h as u32, monitor.scale).is_ok()
        } else {
            true
        };
        if bar_visible {
            window.set_visible(true);
        } else {
            let _cap_guard = capture_gate.lock().unwrap_or_else(|e| e.into_inner());
            bar_hwnd_visible.store(false, Ordering::Release);
        }
        ok
    } else {
        window.set_bounds(x, y, w, h, monitor.scale);
        if size_or_scale_changed {
            renderer.resize(w as u32, h as u32, monitor.scale).is_ok()
        } else {
            true
        }
    };
    if resize_ok {
        *last_overlay_bounds = next_bounds;
    }
}

/// Borrowed daemon state bundle for applying [`studio_view::StudioAction`] side effects.
struct StudioEffectCtx<'a> {
    cfg: &'a ReplacementTaskbarConfig,
    notch_cfg: &'a NotchConfig,
    window: &'a OverlayWindow,
    renderer: &'a mut D2dOverlayRenderer,
    notch: Option<&'a mut NotchHost>,
    shell_sync: &'a ShellSyncWorker,
    shared_config: &'a Arc<Mutex<ReplacementTaskbarConfig>>,
    shared_notch_config: &'a Arc<Mutex<NotchConfig>>,
    shared_order: &'a Arc<Mutex<Vec<String>>>,
    shared_backdrop: &'a Arc<Mutex<BackdropFrame>>,
    backdrop_gen: &'a AtomicU64,
    uploaded_backdrop_gen: &'a mut u64,
    hotkeys_enabled: &'a Arc<AtomicBool>,
    notch_hotkey_enabled: &'a Arc<AtomicBool>,
    notch_media_enabled: &'a Arc<AtomicBool>,
    auto_hide_revealed: &'a Arc<AtomicBool>,
    bar_hwnd_visible: &'a Arc<AtomicBool>,
    capture_allowed: &'a Arc<AtomicBool>,
    capture_gate: &'a Arc<Mutex<()>>,
    bar_visible: &'a mut bool,
    canvas_w_pt: &'a mut f32,
    canvas_h_pt: &'a mut f32,
    last_overlay_bounds: &'a mut (i32, i32, i32, i32, i32),
    studio: &'a mut StudioHost,
    bar_dirty: &'a mut bool,
    close_studio_now: &'a mut bool,
    quit_from_studio: &'a mut bool,
}

/// Returns `true` when editing taskbar glass/theme settings must also repaint the Dynamic Notch
/// (because `NotchSurface::LiquidGlass` derives its optical parameters from `bar_cfg`).
fn should_dirty_notch_on_bar_config_change(config_changed: bool, notch_cfg: &NotchConfig) -> bool {
    config_changed && notch_cfg.enabled && notch_cfg.surface == NotchSurface::LiquidGlass
}

fn sync_notch_side_effects(ctx: &mut StudioEffectCtx<'_>) {
    let notch_active = ctx.notch_cfg.enabled && ctx.cfg.position != BarPosition::Top;
    ctx.notch_hotkey_enabled.store(
        notch_active && ctx.notch_cfg.enable_win_a_shortcut,
        Ordering::Release,
    );
    ctx.notch_media_enabled
        .store(notch_active && ctx.notch_cfg.show_media, Ordering::Release);
    if let Ok(mut guard) = ctx.shared_notch_config.lock() {
        *guard = ctx.notch_cfg.clone();
    }
    if let Some(ref mut n) = ctx.notch {
        let mon = shell::primary_monitor_geometry();
        if !notch_active {
            n.controller.collapse();
        }
        if !notch_active || ctx.notch_cfg.surface != NotchSurface::LiquidGlass {
            n.has_glass_backdrop = false;
        }
        let repositioned = n.reposition(ctx.notch_cfg, ctx.cfg, mon);
        if !repositioned
            && !n.has_glass_backdrop
            && notch_active
            && ctx.notch_cfg.surface == NotchSurface::LiquidGlass
        {
            n.capture_backdrop_if_glass(ctx.notch_cfg, ctx.cfg, mon);
        }
        n.dirty = true;
    }
}

fn apply_studio_side_effects(act: &studio_view::StudioAction, ctx: &mut StudioEffectCtx<'_>) {
    if let Some(ref msg) = act.status_message {
        ctx.studio.state.status_line = msg.clone();
    }
    if act.restore_and_quit {
        *ctx.quit_from_studio = true;
        return;
    }
    if act.close_studio {
        *ctx.close_studio_now = true;
        return;
    }
    if act.reset_order
        && let Ok(mut order) = ctx.shared_order.lock()
    {
        order.clear();
        save_custom_order(&order);
        *ctx.bar_dirty = true;
    }
    if act.tab_changed || act.config_changed || act.notch_changed || act.reset_order {
        ctx.studio.dirty = true;
    }
    if act.notch_changed || act.reposition {
        sync_notch_side_effects(ctx);
    }
    if !act.config_changed {
        return;
    }
    if act.screenshots_changed {
        let window = ctx.window;
        let notch = &mut ctx.notch;
        let shared_config = ctx.shared_config;
        let cfg = ctx.cfg;
        sequence_screenshot_exclusion_toggle(
            cfg.hide_in_screenshots,
            ctx.capture_allowed,
            ctx.capture_gate,
            |exclude| {
                window.set_exclude_from_capture(exclude);
                if let Some(ref mut n) = *notch {
                    n.window.set_exclude_from_capture(exclude);
                }
            },
            || {
                if let Ok(mut guard) = shared_config.lock() {
                    *guard = cfg.clone();
                }
            },
        );
    } else if let Ok(mut guard) = ctx.shared_config.lock() {
        *guard = ctx.cfg.clone();
    }
    if !ctx.cfg.auto_hide {
        *ctx.bar_visible = true;
        ctx.auto_hide_revealed.store(true, Ordering::Release);
    }
    if act.hotkeys_changed {
        ctx.hotkeys_enabled
            .store(ctx.cfg.enable_win_number_shortcuts, Ordering::Release);
    }
    if act.theme_changed {
        ctx.studio
            .window
            .set_dark_titlebar(ctx.cfg.theme != BarTheme::DaylightGlass);
        if let Some(ref mut n) = ctx.notch {
            n.dirty = true;
        }
    } else if should_dirty_notch_on_bar_config_change(act.config_changed, ctx.notch_cfg)
        && let Some(ref mut n) = ctx.notch
    {
        n.dirty = true;
    }
    if act.sync_shell {
        ctx.shell_sync.request(ctx.cfg, false);
    }
    if act.reposition {
        reposition_overlay_and_recapture(
            ctx.cfg,
            ctx.window,
            ctx.renderer,
            ctx.shared_backdrop,
            ctx.backdrop_gen,
            ctx.uploaded_backdrop_gen,
            ctx.canvas_w_pt,
            ctx.canvas_h_pt,
            ctx.last_overlay_bounds,
            *ctx.bar_visible,
            ctx.bar_hwnd_visible,
            ctx.capture_gate,
        );
    }
    *ctx.bar_dirty = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanso_taskbar::sample_taskbar_entries;

    #[test]
    fn parse_config_from_args_handles_all_cli_flags_and_trailing_incomplete_flags() {
        let cfg = parse_config_from_args([
            "--auto-hide",
            "--show-in-screenshots",
            "--top",
            "--layout",
            "dock",
            "--glass",
            "prism",
            "--theme",
            "daylight",
        ]);
        assert!(cfg.auto_hide);
        assert!(!cfg.hide_in_screenshots);
        assert_eq!(cfg.position, BarPosition::Top);
        assert_eq!(cfg.layout, BarLayout::FloatingDock);
        assert_eq!(cfg.glass_style, GlassStyle::CrystalPrism);
        assert_eq!(cfg.theme, BarTheme::DaylightGlass);

        // Trailing flag without value and unknown flags must not panic
        let fallback = parse_config_from_args([
            "--unknown-flag",
            "--layout",
            "full",
            "--theme",
            "midnight",
            "--glass",
        ]);
        assert_eq!(fallback.layout, BarLayout::FullBar);
        assert_eq!(fallback.theme, BarTheme::MidnightFrost);
        assert_eq!(fallback.glass_style, GlassStyle::LiquidGlass);
    }

    #[test]
    fn compute_overlay_bounds_px_respects_edges_dpi_and_multi_monitor_offsets() {
        let mut cfg = ReplacementTaskbarConfig::default();
        let mon = MonitorGeometry {
            left_px: -1920,
            top_px: 120,
            width_pt: 1280.0,
            height_pt: 720.0,
            scale: 1.5,
            width_px: 1920,
            height_px: 1080,
        };

        cfg.position = BarPosition::Bottom;
        let (x_b, y_b, w_b, h_b, cw_b, ch_b) = compute_overlay_bounds_px(&cfg, mon);
        assert_eq!(x_b, -1920);
        assert_eq!(w_b, 1920);
        assert_eq!(y_b + h_b, mon.top_px + mon.height_px);
        assert!((cw_b - 1280.0).abs() < 1e-4);
        assert!((ch_b - cfg.canvas_height_pt().ceil()).abs() < 1e-4);

        cfg.position = BarPosition::Top;
        let (x_t, y_t, w_t, h_t, _, _) = compute_overlay_bounds_px(&cfg, mon);
        assert_eq!(x_t, -1920);
        assert_eq!(y_t, 120);
        assert_eq!(w_t, 1920);
        assert_eq!(h_t, h_b);
    }

    #[test]
    fn context_menu_builders_and_entry_signature_cover_all_states() {
        let tray = build_tray_context_menu();
        assert!(tray.iter().any(
            |item| matches!(item, MenuItem::Action { id, .. } if *id == CMD_TRAY_OPEN_STUDIO)
        ));
        assert!(tray.iter().any(
            |item| matches!(item, MenuItem::Action { id, .. } if *id == CMD_TRAY_RESTORE_QUIT)
        ));

        let mut entries = sample_taskbar_entries();
        assert!(entries.len() >= 3);

        // Middle running entry has Focus, Minimize, optional Launch, Close, Move Left & Move Right
        let mid = build_entry_context_menu(&entries[1], 1, entries.len());
        let mid_ids: Vec<u32> = mid
            .iter()
            .filter_map(|m| match m {
                MenuItem::Action { id, .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert!(mid_ids.contains(&CMD_ENTRY_FOCUS));
        assert!(mid_ids.contains(&CMD_ENTRY_MINIMIZE));
        assert!(mid_ids.contains(&CMD_ENTRY_CLOSE));
        assert!(mid_ids.contains(&CMD_ENTRY_MOVE_LEFT));
        assert!(mid_ids.contains(&CMD_ENTRY_MOVE_RIGHT));

        // First entry has no Move Left; last entry has no Move Right
        let first = build_entry_context_menu(&entries[0], 0, entries.len());
        assert!(
            !first
                .iter()
                .any(|m| matches!(m, MenuItem::Action { id, .. } if *id == CMD_ENTRY_MOVE_LEFT))
        );

        let last = build_entry_context_menu(
            &entries[entries.len() - 1],
            entries.len() - 1,
            entries.len(),
        );
        assert!(
            !last
                .iter()
                .any(|m| matches!(m, MenuItem::Action { id, .. } if *id == CMD_ENTRY_MOVE_RIGHT))
        );

        // Pinned-only entry has Launch instead of Focus/Minimize/Close
        entries[0].windows.clear();
        entries[0].launch_path = Some("C:\\Apps\\Pinned.lnk".to_owned());
        let pinned_menu = build_entry_context_menu(&entries[0], 0, entries.len());
        assert!(
            pinned_menu
                .iter()
                .any(|m| matches!(m, MenuItem::Action { id, .. } if *id == CMD_ENTRY_LAUNCH))
        );
        assert!(
            !pinned_menu
                .iter()
                .any(|m| matches!(m, MenuItem::Action { id, .. } if *id == CMD_ENTRY_CLOSE))
        );

        // entry_signature and zero-alloc entry_signature_hash change when focus/tooltip changes
        let sig_before = entry_signature(&entries);
        let hash_before = entry_signature_hash(&entries);
        entries[1].is_focused = !entries[1].is_focused;
        let sig_after = entry_signature(&entries);
        let hash_after = entry_signature_hash(&entries);
        assert_ne!(sig_before, sig_after);
        assert_ne!(hash_before, hash_after);

        // telemetry_visibly_changed ignores sub-percent CPU jitter and detects visible changes
        let base = SystemMetricsSnapshot::deterministic_default();
        let mut sub_jitter = base.clone();
        sub_jitter.cpu_usage_pct += 0.2;
        assert!(!telemetry_visibly_changed(&base, &sub_jitter));

        let mut ram_change = base.clone();
        ram_change.memory_load_pct = ram_change.memory_load_pct.wrapping_add(1);
        assert!(telemetry_visibly_changed(&base, &ram_change));
    }

    #[test]
    fn clean_shutdown_joins_workers_before_taskbar_restore() {
        let running = Arc::new(AtomicBool::new(true));
        let shutdown = ShutdownSignal::new();
        let restored = Arc::new(AtomicBool::new(false));
        let mutated_after_restore = Arc::new(AtomicBool::new(false));
        let worker_ticks = Arc::new(AtomicUsize::new(0));

        // Simulate a shell-mutating poller worker that sleeps via `ShutdownSignal` and would
        // flag an error if it ever executed after `restore_fn` ran.
        let r_flag = running.clone();
        let s_sig = shutdown.clone();
        let rest_clone = restored.clone();
        let err_clone = mutated_after_restore.clone();
        let ticks_clone = worker_ticks.clone();
        let worker = std::thread::spawn(move || {
            while r_flag.load(Ordering::Acquire) {
                ticks_clone.fetch_add(1, Ordering::AcqRel);
                if rest_clone.load(Ordering::Acquire) {
                    err_clone.store(true, Ordering::Release);
                }
                // Intentionally long sleep: shutdown must wake it immediately instead of waiting 5s.
                if !s_sig.sleep_or_exit(Duration::from_secs(5)) {
                    break;
                }
            }
            if rest_clone.load(Ordering::Acquire) {
                err_clone.store(true, Ordering::Release);
            }
        });

        // Wait until worker has executed at least one tick and entered sleep_or_exit.
        while worker_ticks.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(15));

        let started = Instant::now();
        let rest_for_cb = restored.clone();
        shutdown_workers_before_restore(&running, &shutdown, vec![worker], move || {
            rest_for_cb.store(true, Ordering::Release);
        });
        let elapsed = started.elapsed();

        assert!(
            restored.load(Ordering::Acquire),
            "restore callback must execute"
        );
        assert!(
            !mutated_after_restore.load(Ordering::Acquire),
            "no worker thread may run after taskbar restoration"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "shutdown must wake sleeping workers immediately, took {elapsed:?}"
        );
    }

    #[test]
    fn issue47_auto_hide_toggle_pending_entries_hold_open_and_screenshot_order() {
        // 1. Auto-hide OFF -> ON synchronization: stepping with enabled=false while hidden
        // updates internal `is_revealed = true`, so toggling back ON hides properly.
        let mon = MonitorGeometry::default();
        let mut ctrl = AutoHideController::new(false);
        assert_eq!(
            ctrl.step(
                false,
                BarPosition::Bottom,
                Some((500, 400)),
                mon,
                56.0,
                false,
                0
            ),
            AutoHideTransition::Reveal
        );
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Bottom,
                Some((500, 400)),
                mon,
                56.0,
                false,
                100
            ),
            AutoHideTransition::Unchanged
        );
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Bottom,
                Some((500, 400)),
                mon,
                56.0,
                false,
                400
            ),
            AutoHideTransition::Hide
        );

        // 2. Buffered EntriesUpdated during drag is preserved and custom-ordered on release.
        let mut entries = sample_taskbar_entries();
        let mut updated = entries.clone();
        updated.push(TaskbarEntry {
            id: "exe:newapp".to_owned(),
            label: "NewApp".to_owned(),
            tooltip: "NewApp".to_owned(),
            icon_key: "C:\\newapp.exe".to_owned(),
            launch_path: None,
            accent_hue: 0.0,
            is_focused: true,
            is_minimized: false,
            windows: Vec::new(),
        });
        let mut pending = Some(updated);
        let custom_order = vec!["exe:newapp".to_owned()];
        assert!(!reconcile_pending_entries(
            true,
            &mut entries,
            &mut pending,
            &custom_order
        ));
        assert!(pending.is_some());
        assert!(reconcile_pending_entries(
            false,
            &mut entries,
            &mut pending,
            &custom_order
        ));
        assert!(pending.is_none());
        assert_eq!(entries[0].id, "exe:newapp");

        // 3. Saturating hold_open decrement never underflows below 0.
        let hold = AtomicUsize::new(0);
        decrement_hold_open(&hold);
        assert_eq!(hold.load(Ordering::Acquire), 0);
        hold.store(2, Ordering::Release);
        decrement_hold_open(&hold);
        assert_eq!(hold.load(Ordering::Acquire), 1);

        // 4. Screenshot-exclusion toggle order: false -> true sets WDA_EXCLUDEFROMCAPTURE before
        // enabling captures; true -> false disables captures before clearing WDA_EXCLUDEFROMCAPTURE.
        let capture_allowed = AtomicBool::new(false);
        let capture_gate = Mutex::new(());
        let trace = std::cell::RefCell::new(Vec::new());
        sequence_screenshot_exclusion_toggle(
            true,
            &capture_allowed,
            &capture_gate,
            |ex| {
                trace.borrow_mut().push((
                    "set_exclude",
                    ex,
                    capture_allowed.load(Ordering::Acquire),
                ))
            },
            || {
                trace
                    .borrow_mut()
                    .push(("publish", true, capture_allowed.load(Ordering::Acquire)))
            },
        );
        assert_eq!(
            *trace.borrow(),
            vec![("set_exclude", true, false), ("publish", true, false)]
        );
        assert!(capture_allowed.load(Ordering::Acquire));

        trace.borrow_mut().clear();
        sequence_screenshot_exclusion_toggle(
            false,
            &capture_allowed,
            &capture_gate,
            |ex| {
                trace.borrow_mut().push((
                    "set_exclude",
                    ex,
                    capture_allowed.load(Ordering::Acquire),
                ))
            },
            || {
                trace
                    .borrow_mut()
                    .push(("publish", false, capture_allowed.load(Ordering::Acquire)))
            },
        );
        assert_eq!(
            *trace.borrow(),
            vec![("publish", false, false), ("set_exclude", false, false)]
        );
        assert!(!capture_allowed.load(Ordering::Acquire));
    }

    #[test]
    fn issue3_auto_hide_slide_distance_idle_dt_and_symmetric_travel() {
        let cfg = ReplacementTaskbarConfig::default();
        let slide_dist = compute_auto_hide_slide_dist(&cfg);
        assert!(
            slide_dist < cfg.canvas_height_pt(),
            "slide_dist ({slide_dist}) must exclude tooltip headroom (< canvas_height_pt {})",
            cfg.canvas_height_pt()
        );
        assert!((slide_dist - (cfg.reserved_height_pt() + 8.0)).abs() < 1e-4);

        // Idle -> animating transition seeds nominal 60 Hz dt instead of stale 33 ms jump.
        let idle_dt = compute_animation_dt(false, 4.5);
        assert!((idle_dt - (1.0 / 60.0)).abs() < 1e-5);
        // Active animation clamps normal elapsed dt cleanly.
        assert!((compute_animation_dt(true, 0.016) - 0.016).abs() < 1e-5);
        assert!((compute_animation_dt(true, 0.25) - 0.033).abs() < 1e-5);
    }

    #[test]
    fn issue49_unified_cli_parsing_and_context_menu_active_window_resolution() {
        // `--theme --no-notch` must consume `--no-notch` as the value of `--theme`, NOT disable Notch.
        let cli_leak = parse_cli_args(["--theme", "--no-notch"]);
        assert!(!cli_leak.no_notch);
        assert!(!cli_leak.restore);
        assert!(!cli_leak.open_studio);

        let cli_full = parse_cli_args(["--no-notch", "--settings", "--restore", "--top"]);
        assert!(cli_full.no_notch);
        assert!(cli_full.open_studio);
        assert!(cli_full.restore);
        assert_eq!(cli_full.config.position, BarPosition::Top);

        // Context menu targets the focused window (not blindly windows[0]) and offers Open New Window
        // for unpinned running apps with an `exe_path`.
        let entry = TaskbarEntry {
            id: "exe:code".to_owned(),
            label: "Code".to_owned(),
            tooltip: "Code".to_owned(),
            icon_key: "C:\\Code.exe".to_owned(),
            launch_path: None,
            accent_hue: 210.0,
            is_focused: true,
            is_minimized: false,
            windows: vec![
                kanso_win32::DesktopWindow {
                    hwnd: 1001,
                    pid: 10,
                    title: "Old Window".to_owned(),
                    exe_path: "C:\\Code.exe".to_owned(),
                    exe_stem: "code".to_owned(),
                    is_focused: false,
                    is_minimized: false,
                },
                kanso_win32::DesktopWindow {
                    hwnd: 2002,
                    pid: 10,
                    title: "Active Window".to_owned(),
                    exe_path: "C:\\Code.exe".to_owned(),
                    exe_stem: "code".to_owned(),
                    is_focused: true,
                    is_minimized: false,
                },
            ],
        };
        assert_eq!(active_window_for_entry(&entry).map(|w| w.hwnd), Some(2002));
        assert_eq!(launch_target_for_entry(&entry), Some("C:\\Code.exe"));
        let menu = build_entry_context_menu(&entry, 0, 1);
        assert!(
            menu.iter()
                .any(|m| matches!(m, MenuItem::Action { id, .. } if *id == CMD_ENTRY_LAUNCH))
        );
    }

    #[test]
    fn issue20_watchdog_cli_flags_parse_safely_and_reject_zero_pid() {
        let non_self_pid = std::process::id().wrapping_add(1).max(1);
        let non_self_str = non_self_pid.to_string();
        let valid_ev = format!("{WATCHDOG_CLEAN_EVENT_PREFIX}{non_self_pid}_1");
        let valid = parse_cli_args(["--watchdog", &non_self_str, &valid_ev]);
        assert!(valid.watchdog_requested);
        assert_eq!(valid.watchdog, Some((non_self_pid, valid_ev)));
        assert!(!valid.restore);
        assert!(!valid.no_watchdog);

        // Malformed invocations must fail closed (`watchdog_requested == true`, `watchdog == None`)
        // so `--watchdog` never falls through into normal daemon startup.
        let self_pid_str = std::process::id().to_string();
        let invalid_cases: Vec<Vec<&str>> = vec![
            vec!["--watchdog"],
            vec!["--watchdog", &non_self_str],
            vec!["--watchdog", "0", "Local\\KansoDaemonCleanExit_0_1"],
            vec![
                "--watchdog",
                &self_pid_str,
                "Local\\KansoDaemonCleanExit_self_1",
            ],
            vec!["--watchdog", &non_self_str, "Local\\KansoClean_4242"],
            vec![
                "--watchdog",
                &non_self_str,
                "Global\\KansoDaemonCleanExit_4242_1",
            ],
            vec!["--watchdog", &non_self_str, "Local\\KansoDaemonCleanExit_"],
            vec![
                "--watchdog",
                &non_self_str,
                "Local\\KansoDaemonCleanExit_4242\0bad",
            ],
        ];
        for args in invalid_cases {
            let parsed = parse_cli_args(args.iter().copied());
            assert!(
                parsed.watchdog_requested,
                "expected watchdog_requested=true for {args:?}"
            );
            assert_eq!(parsed.watchdog, None, "expected rejection for {args:?}");
        }
        assert!(parse_cli_args(["--no-watchdog"]).no_watchdog);
    }

    #[test]
    fn pinned_expanded_notch_without_playing_media_enters_infinite_idle_wait() {
        let cfg = NotchConfig::default();
        let idle_media = MediaTrackInfo::default();
        let paused_media = MediaTrackInfo {
            has_session: true,
            title: "Paused Track".to_owned(),
            artist: "Artist".to_owned(),
            is_playing: false,
            ..Default::default()
        };
        let playing_media = MediaTrackInfo {
            has_session: true,
            title: "Playing Track".to_owned(),
            artist: "Artist".to_owned(),
            is_playing: true,
            ..Default::default()
        };

        let mut ctrl = NotchController::new();
        // Resting MinimalIndicator with no media -> INFINITE wait (false).
        ctrl.step(&cfg, false, false, false, false, 0);
        assert!(!notch_needs_idle_timer(&cfg, &ctrl, &idle_media));

        // Pinned expanded with no media or paused media -> INFINITE wait (false).
        ctrl.toggle_pinned();
        ctrl.step(&cfg, false, false, false, false, 10);
        assert_eq!(ctrl.mode(), NotchMode::Expanded);
        assert!(ctrl.is_pinned_expanded());
        assert!(!notch_needs_idle_timer(&cfg, &ctrl, &idle_media));
        assert!(!notch_needs_idle_timer(&cfg, &ctrl, &paused_media));

        // Pinned expanded WITH actively playing media -> needs equalizer timer (true).
        assert!(notch_needs_idle_timer(&cfg, &ctrl, &playing_media));

        // Dismissing back to resting -> INFINITE wait again (false).
        ctrl.toggle_pinned();
        ctrl.step(&cfg, false, false, false, false, 20);
        assert!(!notch_needs_idle_timer(&cfg, &ctrl, &idle_media));

        // Unpinned hover-expand countdown -> needs timer (true).
        ctrl.step(&cfg, true, false, false, false, 100);
        assert!(ctrl.has_pending_timer());
        assert!(notch_needs_idle_timer(&cfg, &ctrl, &idle_media));

        // Unpinned hover-expanded -> needs timer to track pointer leave / collapse (true).
        ctrl.step(&cfg, true, false, false, false, 250);
        assert_eq!(ctrl.mode(), NotchMode::Expanded);
        assert!(!ctrl.is_pinned_expanded());
        assert!(notch_needs_idle_timer(&cfg, &ctrl, &idle_media));

        // After pointer leaves and collapse delay finishes -> INFINITE wait (false).
        ctrl.step(&cfg, false, false, false, false, 300);
        assert!(notch_needs_idle_timer(&cfg, &ctrl, &idle_media));
        ctrl.step(&cfg, false, false, false, false, 600);
        assert_ne!(ctrl.mode(), NotchMode::Expanded);
        assert!(!notch_needs_idle_timer(&cfg, &ctrl, &idle_media));
    }

    #[test]
    fn cli_flags_no_notch_settings_and_restore_compose_cleanly() {
        let parsed = parse_cli_args(["--no-notch", "--settings", "--restore", "--top"]);
        assert!(parsed.no_notch);
        assert!(parsed.open_studio);
        assert!(parsed.restore);
        assert_eq!(parsed.config.position, BarPosition::Top);

        let settings_only = parse_cli_args(["--settings"]);
        assert!(settings_only.open_studio);
        assert!(!settings_only.no_notch);
        assert!(!settings_only.restore);

        let empty = parse_cli_args(std::iter::empty());
        assert!(!empty.open_studio && !empty.no_notch && !empty.restore && !empty.no_watchdog);
    }

    #[test]
    fn issue86_bar_glass_edits_dirty_enabled_liquid_glass_notch_only() {
        let mut notch = NotchConfig {
            enabled: true,
            surface: NotchSurface::LiquidGlass,
            ..NotchConfig::default()
        };
        assert!(should_dirty_notch_on_bar_config_change(true, &notch));
        assert!(!should_dirty_notch_on_bar_config_change(false, &notch));

        notch.surface = NotchSurface::Obsidian;
        assert!(!should_dirty_notch_on_bar_config_change(true, &notch));

        notch.surface = NotchSurface::LiquidGlass;
        notch.enabled = false;
        assert!(!should_dirty_notch_on_bar_config_change(true, &notch));
    }

    #[test]
    fn render_visual_notch_and_taskbar_glass_parity_snapshot() {
        let screen_w = 1280usize;
        let screen_h = 400usize;
        // Build a vivid synthetic desktop wallpaper (BGRA8) with distinct color bands so
        // glass transparency and Snell refraction are clearly visible and measurable.
        let mut wallpaper = vec![0u8; screen_w * screen_h * 4];
        for y in 0..screen_h {
            for x in 0..screen_w {
                let fx = x as f32 / screen_w as f32;
                let fy = y as f32 / screen_h as f32;
                let wave = ((fx * 18.0 + fy * 8.0).sin() * 0.5 + 0.5) * 70.0;
                let r = (38.0 + fx * 175.0 + wave * 0.5).clamp(0.0, 255.0) as u8;
                let g = (52.0 + (1.0 - fy) * 140.0 + wave * 0.7).clamp(0.0, 255.0) as u8;
                let b = (110.0 + (1.0 - fx) * 125.0).clamp(0.0, 255.0) as u8;
                let idx = (y * screen_w + x) * 4;
                wallpaper[idx] = b;
                wallpaper[idx + 1] = g;
                wallpaper[idx + 2] = r;
                wallpaper[idx + 3] = 255;
            }
        }

        let crop_bgra = |rx: usize, ry: usize, rw: usize, rh: usize| -> Vec<u8> {
            let mut sub = Vec::with_capacity(rw * rh * 4);
            for y in ry..(ry + rh) {
                let start = (y * screen_w + rx) * 4;
                sub.extend_from_slice(&wallpaper[start..start + rw * 4]);
            }
            sub
        };

        let bar_cfg = ReplacementTaskbarConfig::default();
        let notch_cfg = NotchConfig::default();
        let telemetry = SystemMetricsSnapshot::deterministic_default();
        let entries = sample_taskbar_entries();
        let media = MediaTrackInfo {
            title: "Midnight City".to_owned(),
            artist: "M83".to_owned(),
            app_name: "Spotify".to_owned(),
            is_playing: true,
            has_session: true,
            has_artwork: false,
        };

        // 1. Render Expanded Notch at top center using real D3D11 + Direct2D + HLSL Liquid Glass.
        let (ncw_f, nch_f) = notch_cfg.canvas_size_pt();
        let (nw, nh) = (ncw_f.round() as usize, nch_f.round() as usize);
        let nx = (screen_w - nw) / 2;
        let n_win = OverlayWindow::new_secondary(
            "Kanso Notch Visual Snap",
            -32_000,
            -32_000,
            nw as i32,
            nh as i32,
            1.0,
            true,
        )
        .expect("notch snap window");
        let mut n_ren =
            D2dOverlayRenderer::new(n_win.hwnd(), nw as u32, nh as u32, 1.0).expect("notch ren");
        let n_bd = crop_bgra(nx, 0, nw, nh);
        n_ren.upload_backdrop_bgra(nw as u32, nh as u32, &n_bd);
        // 1a. Render Hidden MinimalIndicator at top edge (y = 0) using real HLSL Liquid Glass.
        let min_dims = notch_cfg.dimensions_for(NotchMode::MinimalIndicator);
        let min_tree = notch_view::build_notch_tree(
            &notch_cfg,
            &bar_cfg,
            &media,
            &telemetry,
            MasterAudioState {
                volume_pct: 68,
                muted: false,
                available: true,
            },
            kanso_notch::NotchSlide::MediaHub,
            None,
            None,
            min_dims.width_pt,
            min_dims.height_pt,
            min_dims.radius_pt,
            0.0,
            0.0,
            ncw_f,
            nch_f,
        );
        let min_layout =
            compute_layout_with_measure(&min_tree, ncw_f, nch_f, |s, st| n_ren.measure_text(s, st));
        let (_, _, min_pixels) = n_ren
            .render_and_capture_bgra(&min_layout.commands, ncw_f, nch_f)
            .expect("capture minimal indicator");

        // 1b. Render Expanded Quick Controls Slide at y = 26 using real HLSL Liquid Glass.
        let exp_y = 26usize;
        let exp_bd = crop_bgra(nx, exp_y, nw, nh);
        n_ren.upload_backdrop_bgra(nw as u32, nh as u32, &exp_bd);
        let exp = notch_cfg
            .dimensions_for_slide(NotchMode::Expanded, kanso_notch::NotchSlide::QuickControls);
        let n_tree = notch_view::build_notch_tree(
            &notch_cfg,
            &bar_cfg,
            &media,
            &telemetry,
            MasterAudioState {
                volume_pct: 68,
                muted: false,
                available: true,
            },
            kanso_notch::NotchSlide::QuickControls,
            None,
            Some("notch-qs-wifi"),
            exp.width_pt,
            exp.height_pt,
            exp.radius_pt,
            1.0,
            0.6,
            ncw_f,
            nch_f,
        );
        let n_layout =
            compute_layout_with_measure(&n_tree, ncw_f, nch_f, |s, st| n_ren.measure_text(s, st));
        let (_, _, n_pixels) = n_ren
            .render_and_capture_bgra(&n_layout.commands, ncw_f, nch_f)
            .expect("capture notch");

        // 2. Render Taskbar at bottom using real D3D11 + Direct2D + HLSL Liquid Glass.
        let bh_f = bar_cfg.canvas_height_pt();
        let (bw, bh) = (screen_w, bh_f.round() as usize);
        let by = screen_h - bh;
        let b_win = OverlayWindow::new_secondary(
            "Kanso Bar Visual Snap",
            -32_000,
            -32_000,
            bw as i32,
            bh as i32,
            1.0,
            true,
        )
        .expect("bar snap window");
        let mut b_ren =
            D2dOverlayRenderer::new(b_win.hwnd(), bw as u32, bh as u32, 1.0).expect("bar ren");
        let b_bd = crop_bgra(0, by, bw, bh);
        b_ren.upload_backdrop_bgra(bw as u32, bh as u32, &b_bd);
        let b_tree = bar_view::build_taskbar_tree(
            &bar_cfg, &entries, &telemetry, None, None, true, bw as f32, bh_f,
        );
        let b_layout = compute_layout_with_measure(&b_tree, bw as f32, bh_f, |s, st| {
            b_ren.measure_text(s, st)
        });
        let (_, _, b_pixels) = b_ren
            .render_and_capture_bgra(&b_layout.commands, bw as f32, bh_f)
            .expect("capture bar");

        // Premultiplied-BGRA over-composite helper.
        let mut composite = wallpaper.clone();
        let mut blend_over = |ox: usize, oy: usize, ow: usize, oh: usize, src: &[u8]| {
            for y in 0..oh {
                for x in 0..ow {
                    let si = (y * ow + x) * 4;
                    let sa = u16::from(src[si + 3]);
                    if sa == 0 {
                        continue;
                    }
                    let inv = 255 - sa;
                    let di = ((oy + y) * screen_w + (ox + x)) * 4;
                    for c in 0..3 {
                        let out_c = u16::from(src[si + c])
                            + (u16::from(composite[di + c]) * inv + 127) / 255;
                        composite[di + c] = out_c.min(255) as u8;
                    }
                    composite[di + 3] = 255;
                }
            }
        };
        blend_over(nx, 0, nw, nh, &min_pixels);
        blend_over(nx, exp_y, nw, nh, &n_pixels);
        blend_over(0, by, bw, bh, &b_pixels);

        // Verify the Notch interior is genuinely translucent glass (transmitting colorful backdrop
        // luminance well above opaque Obsidian's ~10/255 black!).
        let sample_px = (((exp_y + 100) * screen_w) + (screen_w / 2 + 60)) * 4;
        let notch_luma = (u16::from(composite[sample_px])
            + u16::from(composite[sample_px + 1])
            + u16::from(composite[sample_px + 2]))
            / 3;
        assert!(
            notch_luma > 60,
            "expected translucent Liquid Glass notch transmitting wallpaper, got luma={notch_luma}"
        );

        // Optionally export 32-bit BMP when KANSO_VISUAL_SNAP_BMP is set for visual inspection.
        if let Ok(out_bmp) = std::env::var("KANSO_VISUAL_SNAP_BMP") {
            let img_bytes = (screen_w * screen_h * 4) as u32;
            let file_size = 54 + img_bytes;
            let mut bmp = Vec::with_capacity(file_size as usize);
            bmp.extend_from_slice(b"BM");
            bmp.extend_from_slice(&file_size.to_le_bytes());
            bmp.extend_from_slice(&0u32.to_le_bytes());
            bmp.extend_from_slice(&54u32.to_le_bytes());
            bmp.extend_from_slice(&40u32.to_le_bytes());
            bmp.extend_from_slice(&(screen_w as i32).to_le_bytes());
            bmp.extend_from_slice(&(-(screen_h as i32)).to_le_bytes()); // top-down
            bmp.extend_from_slice(&1u16.to_le_bytes());
            bmp.extend_from_slice(&32u16.to_le_bytes());
            bmp.extend_from_slice(&0u32.to_le_bytes());
            bmp.extend_from_slice(&img_bytes.to_le_bytes());
            bmp.extend_from_slice(&[0u8; 16]);
            bmp.extend_from_slice(&composite);
            std::fs::write(out_bmp, bmp).expect("write visual snapshot bmp");
        }
    }

    #[test]
    fn issue63_reveal_precapture_gates_on_physical_hwnd_visibility() {
        // Mid-hide-animation with `WDA_NONE` (`capture_allowed == false`, HWND still visible)
        // must skip pre-capture to prevent self-capture feedback loops.
        assert!(!can_precapture_on_reveal(false, true));
        assert!(can_precapture_on_reveal(false, false));
        assert!(can_precapture_on_reveal(true, true));
        assert!(can_precapture_on_reveal(true, false));

        // Verify synchronization order on show/hide transitions and no-op on redundant state.
        let bar_hwnd_visible = AtomicBool::new(true);
        let capture_gate = Mutex::new(());
        let trace = std::cell::RefCell::new(Vec::new());

        // Redundant show is a strict no-op.
        sync_bar_hwnd_visibility(
            true,
            &bar_hwnd_visible,
            &capture_gate,
            |v| {
                trace
                    .borrow_mut()
                    .push(("apply", v, bar_hwnd_visible.load(Ordering::Acquire)))
            },
            || {
                trace
                    .borrow_mut()
                    .push(("flush", false, bar_hwnd_visible.load(Ordering::Acquire)))
            },
        );
        assert!(trace.borrow().is_empty());

        // Hide must call apply(false) and flush BEFORE clearing `bar_hwnd_visible`.
        sync_bar_hwnd_visibility(
            false,
            &bar_hwnd_visible,
            &capture_gate,
            |v| {
                trace
                    .borrow_mut()
                    .push(("apply", v, bar_hwnd_visible.load(Ordering::Acquire)))
            },
            || {
                trace
                    .borrow_mut()
                    .push(("flush", false, bar_hwnd_visible.load(Ordering::Acquire)))
            },
        );
        assert_eq!(
            *trace.borrow(),
            vec![("apply", false, true), ("flush", false, true)]
        );
        assert!(!bar_hwnd_visible.load(Ordering::Acquire));

        // Show must publish `bar_hwnd_visible = true` BEFORE calling apply(true).
        trace.borrow_mut().clear();
        sync_bar_hwnd_visibility(
            true,
            &bar_hwnd_visible,
            &capture_gate,
            |v| {
                trace
                    .borrow_mut()
                    .push(("apply", v, bar_hwnd_visible.load(Ordering::Acquire)))
            },
            || {
                trace
                    .borrow_mut()
                    .push(("flush", false, bar_hwnd_visible.load(Ordering::Acquire)))
            },
        );
        assert_eq!(*trace.borrow(), vec![("apply", true, true)]);
        assert!(bar_hwnd_visible.load(Ordering::Acquire));
    }

    #[test]
    fn issue65_entry_signature_hash_detects_per_window_hwnd_focus_minimize_and_icon_changes() {
        let mk_win =
            |hwnd: isize, is_focused: bool, is_minimized: bool| kanso_win32::DesktopWindow {
                hwnd,
                pid: 100,
                title: "PowerShell".to_owned(),
                exe_path: "C:\\pwsh.exe".to_owned(),
                exe_stem: "pwsh".to_owned(),
                is_focused,
                is_minimized,
            };
        let base_multi = vec![TaskbarEntry {
            id: "exe:pwsh".to_owned(),
            label: "Pwsh".to_owned(),
            tooltip: "PowerShell".to_owned(),
            icon_key: "C:\\pwsh.exe".to_owned(),
            launch_path: None,
            accent_hue: 210.0,
            is_focused: true,
            is_minimized: false,
            windows: vec![mk_win(1001, true, false), mk_win(1002, false, false)],
        }];
        let h_base = entry_signature_hash(&base_multi);

        // 1. Swapping focus between two identically titled windows must change the hash.
        let mut swapped_focus = base_multi.clone();
        swapped_focus[0].windows[0].is_focused = false;
        swapped_focus[0].windows[1].is_focused = true;
        assert_ne!(h_base, entry_signature_hash(&swapped_focus));

        // 2. Minimizing one of two windows (while entry.is_minimized stays false) must change hash.
        let mut one_minimized = base_multi.clone();
        one_minimized[0].windows[1].is_minimized = true;
        assert_ne!(h_base, entry_signature_hash(&one_minimized));

        // 3. Changing entry.icon_key must change the hash.
        let mut icon_changed = base_multi.clone();
        icon_changed[0].icon_key = "C:\\alt\\pwsh.exe".to_owned();
        assert_ne!(h_base, entry_signature_hash(&icon_changed));

        // 4. Replacing a single window's HWND with identical id/title/count (e.g., Studio reopen)
        // must change the hash so shared_entries never retains a destroyed HWND.
        let studio_old = vec![TaskbarEntry {
            id: "exe:kanso-daemon".to_owned(),
            label: "Kanso Studio".to_owned(),
            tooltip: "Kanso Studio".to_owned(),
            icon_key: "kanso-studio".to_owned(),
            launch_path: None,
            accent_hue: 210.0,
            is_focused: true,
            is_minimized: false,
            windows: vec![mk_win(5001, true, false)],
        }];
        let mut studio_new = studio_old.clone();
        studio_new[0].windows[0].hwnd = 5002;
        assert_ne!(
            entry_signature_hash(&studio_old),
            entry_signature_hash(&studio_new)
        );
    }
}

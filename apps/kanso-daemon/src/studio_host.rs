//! On-demand **Kanso Studio** settings & diagnostics window host.
//!
//! ## Lifecycle Contract
//! - `StudioHost::open` creates the two-pane native `AppWindow` and dedicated D3D11/Direct2D renderer
//!   on demand; `renderer` is declared BEFORE `window` so COM targets release before `DestroyWindow`.
//! - Dropping `StudioHost` releases window & GPU resources completely (`0 MB` idle overhead).
//! - `apply_studio_side_effects` applies config mutations, persists `settings.conf`, notifies workers,
//!   and sequences screenshot-exclusion and auto-hide transitions safely.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use kanso_notch::{NotchConfig, NotchSurface};
use kanso_taskbar::{BarPosition, BarTheme, ReplacementTaskbarConfig, save_custom_order};
use kanso_ui::layout::{LayoutResult, compute_layout_with_measure};
use kanso_ui::renderer::{D2dOverlayRenderer, SharedGpuContext};
use kanso_ui::window::{AppWindow, OverlayWindow};
use kanso_win32::{MonitorGeometry, shell};

use crate::interaction::StudioInteractionState;
use crate::notch_host::NotchHost;
use crate::reposition_overlay_and_recapture;
use crate::search_host::{SearchHost, SearchIndexService};
use crate::studio_view::{self, MemoryDiagnostics, build_studio_tree_with_diagnostics};
use crate::workers::{BackdropFrame, ShellSyncWorker, sequence_screenshot_exclusion_toggle};

/// On-demand **Kanso Studio** window state; dropped completely (`0 MB` idle RAM) when closed.
pub(crate) struct StudioHost {
    /// Declared BEFORE `window` so D3D11/Direct2D/DirectComposition targets release before `DestroyWindow`.
    pub(crate) renderer: D2dOverlayRenderer,
    pub(crate) window: AppWindow,
    pub(crate) state: StudioInteractionState,
    pub(crate) width_pt: f32,
    pub(crate) height_pt: f32,
    pub(crate) scale: f32,
    pub(crate) last_layout: LayoutResult,
    pub(crate) dirty: bool,
}

pub(crate) const STUDIO_MIN_WIDTH_PT: f32 = 760.0;
pub(crate) const STUDIO_MIN_HEIGHT_PT: f32 = 480.0;

impl StudioHost {
    pub(crate) fn open(
        shared_gpu: SharedGpuContext,
        cfg: &ReplacementTaskbarConfig,
        monitor: MonitorGeometry,
    ) -> Option<Self> {
        let initial_scale = monitor.scale.max(1.0);
        let dark = cfg.theme != BarTheme::DaylightGlass;
        let window = AppWindow::new("Kanso Studio", 940.0, 640.0, initial_scale, dark).ok()?;
        window.set_min_client_size_pt(STUDIO_MIN_WIDTH_PT, STUDIO_MIN_HEIGHT_PT);
        let scale = window.scale();
        let (w_px, h_px) = window.client_size_px();
        // Studio renders opaque solid/rounded cards with no GlassPill commands: skip HLSL glass pass.
        let renderer = D2dOverlayRenderer::new_with_shared(
            shared_gpu,
            window.hwnd(),
            w_px,
            h_px,
            scale,
            false,
        )
        .ok()?;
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

    pub(crate) fn render_if_dirty(
        &mut self,
        cfg: &ReplacementTaskbarConfig,
        notch: &NotchConfig,
        monitor_info: &str,
        mem_diag: Option<&MemoryDiagnostics>,
    ) {
        if !self.dirty {
            return;
        }
        let tree = build_studio_tree_with_diagnostics(
            self.state.active_tab,
            cfg,
            notch,
            self.state.hovered_id.as_deref(),
            &self.state.status_line,
            monitor_info,
            self.width_pt,
            self.height_pt,
            self.state.scroll_y,
            mem_diag,
        );
        self.last_layout =
            compute_layout_with_measure(&tree, self.width_pt, self.height_pt, |s, st| {
                self.renderer.measure_text(s, st)
            });
        self.state.max_scroll_y = self.last_layout.scroll_max_y;
        self.state.scroll_y = self.state.scroll_y.clamp(0.0, self.state.max_scroll_y);
        let _ = self
            .renderer
            .render(&self.last_layout.commands, self.width_pt, self.height_pt);
        self.dirty = false;
    }
}

/// Borrowed daemon state bundle for applying [`studio_view::StudioAction`] side effects.
pub(crate) struct StudioEffectCtx<'a> {
    pub(crate) cfg: &'a ReplacementTaskbarConfig,
    pub(crate) notch_cfg: &'a NotchConfig,
    pub(crate) window: &'a OverlayWindow,
    pub(crate) renderer: &'a mut D2dOverlayRenderer,
    pub(crate) notch: Option<&'a mut NotchHost>,
    pub(crate) search_host: Option<&'a mut SearchHost>,
    pub(crate) search_service: Option<&'a SearchIndexService>,
    pub(crate) shell_sync: &'a ShellSyncWorker,
    pub(crate) shared_config: &'a Arc<Mutex<ReplacementTaskbarConfig>>,
    pub(crate) shared_notch_config: &'a Arc<Mutex<NotchConfig>>,
    pub(crate) shared_order: &'a Arc<Mutex<Vec<String>>>,
    pub(crate) shared_backdrop: &'a Arc<Mutex<BackdropFrame>>,
    pub(crate) backdrop_gen: &'a AtomicU64,
    pub(crate) uploaded_backdrop_gen: &'a mut u64,
    pub(crate) hotkeys_enabled: &'a Arc<AtomicBool>,
    pub(crate) search_hotkey_enabled: &'a Arc<AtomicBool>,
    pub(crate) notch_hotkey_enabled: &'a Arc<AtomicBool>,
    pub(crate) notch_media_enabled: &'a Arc<AtomicBool>,
    pub(crate) auto_hide_revealed: &'a Arc<AtomicBool>,
    pub(crate) bar_hwnd_visible: &'a Arc<AtomicBool>,
    pub(crate) capture_allowed: &'a Arc<AtomicBool>,
    pub(crate) capture_gate: &'a Arc<Mutex<()>>,
    pub(crate) bar_visible: &'a mut bool,
    pub(crate) canvas_w_pt: &'a mut f32,
    pub(crate) canvas_h_pt: &'a mut f32,
    pub(crate) last_overlay_bounds: &'a mut (i32, i32, i32, i32, i32),
    pub(crate) studio: &'a mut StudioHost,
    pub(crate) bar_dirty: &'a mut bool,
    pub(crate) close_studio_now: &'a mut bool,
    pub(crate) quit_from_studio: &'a mut bool,
}

/// Returns `true` when editing taskbar glass/theme settings must also repaint the Dynamic Notch
/// (because `NotchSurface::LiquidGlass` derives its optical parameters from `bar_cfg`).
pub(crate) fn should_dirty_notch_on_bar_config_change(
    config_changed: bool,
    notch_cfg: &NotchConfig,
) -> bool {
    config_changed && notch_cfg.enabled && notch_cfg.surface == NotchSurface::LiquidGlass
}

pub(crate) fn sync_notch_side_effects(ctx: &mut StudioEffectCtx<'_>) {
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

pub(crate) fn apply_studio_side_effects(
    act: &studio_view::StudioAction,
    ctx: &mut StudioEffectCtx<'_>,
) {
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
        let search_host = &mut ctx.search_host;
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
                if let Some(ref mut sh) = *search_host {
                    sh.window.set_exclude_from_capture(exclude);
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
    if let Some(ref mut sh) = ctx.search_host {
        sh.dirty = true;
    }
    if !ctx.cfg.auto_hide {
        *ctx.bar_visible = true;
        ctx.auto_hide_revealed.store(true, Ordering::Release);
    }
    if act.hotkeys_changed {
        ctx.hotkeys_enabled
            .store(ctx.cfg.enable_win_number_shortcuts, Ordering::Release);
        ctx.search_hotkey_enabled
            .store(ctx.cfg.enable_alt_space_search, Ordering::Release);
    }
    if act.search_options_changed
        && let Some(svc) = ctx.search_service
    {
        svc.update_options(
            ctx.cfg.search_exclude_dev_caches,
            ctx.cfg.search_idle_hibernate_secs,
        );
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

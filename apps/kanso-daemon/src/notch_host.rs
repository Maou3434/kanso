//! **Dynamic Notch** overlay host lifecycle (`OverlayWindow` + `D2dOverlayRenderer` + `NotchController`).
//!
//! ## Lifecycle Contract
//! - `NotchHost::new` creates a secondary non-activating overlay (`quit_on_destroy = false`) and
//!   declares `renderer` BEFORE `window` so GPU/DirectComposition targets release before `DestroyWindow`.
//! - `reposition` and `capture_backdrop_if_glass` handle monitor/DPI updates without feedback loops.
//! - `step_and_render` advances spring physics and repaints only when dirty or animating.
//! - Dropping `NotchHost` tears down the notch overlay cleanly without posting `WM_QUIT`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kanso_notch::{
    MediaTrackInfo, NotchConfig, NotchController, NotchMode, NotchSurface,
    cursor_in_expanded_notch, cursor_in_notch_trigger_zone,
};
use kanso_taskbar::{BarPosition, ReplacementTaskbarConfig};
use kanso_ui::Spring;
use kanso_ui::layout::{LayoutResult, compute_layout_with_measure};
use kanso_ui::renderer::{D2dOverlayRenderer, SharedGpuContext};
use kanso_ui::window::OverlayWindow;
use kanso_win32::{
    DesktopStripCapturer, MasterAudioState, MonitorGeometry, SystemMetricsSnapshot, shell,
};

use crate::bar_view;
use crate::interaction::NotchInteractionState;
use crate::notch_view;

/// Top-center morphing **Kanso Notch** overlay host (NotchPixel + MacBook Island).
pub(crate) struct NotchHost {
    /// Declared BEFORE `window` so D3D11/Direct2D/DirectComposition targets release before `DestroyWindow`.
    pub(crate) renderer: D2dOverlayRenderer,
    pub(crate) window: OverlayWindow,
    pub(crate) controller: NotchController,
    pub(crate) input: NotchInteractionState,
    pub(crate) spring_w: Spring,
    pub(crate) spring_h: Spring,
    pub(crate) spring_r: Spring,
    pub(crate) spring_expand: Spring,
    pub(crate) eq_phase: f32,
    pub(crate) canvas_w_pt: f32,
    pub(crate) canvas_h_pt: f32,
    pub(crate) last_bounds: (i32, i32, i32, i32, i32),
    pub(crate) last_layout: LayoutResult,
    pub(crate) backdrop_capturer: DesktopStripCapturer,
    pub(crate) backdrop_scratch: Vec<u8>,
    pub(crate) has_glass_backdrop: bool,
    pub(crate) dirty: bool,
    pub(crate) repaint_dirty: bool,
}

impl NotchHost {
    pub(crate) fn compute_bounds_px(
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

    pub(crate) fn new(
        shared_gpu: SharedGpuContext,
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
        let renderer = D2dOverlayRenderer::new_with_shared(
            shared_gpu,
            window.hwnd(),
            w as u32,
            h as u32,
            monitor.scale,
            true,
        )
        .ok()?;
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
    pub(crate) fn capture_backdrop_if_glass(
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
            self.backdrop_scratch = Vec::new();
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
    pub(crate) fn reposition(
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
    pub(crate) fn step_and_render(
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
                self.backdrop_scratch = Vec::new();
                self.dirty = false;
                self.repaint_dirty = false;
                self.renderer.trim();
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

/// Returns `true` when the settled Notch requires a 33 ms idle timer wake (active hover/collapse
/// countdown, unpinned hover-expanded pointer tracking, or live playing media equalizer).
///
/// Pinned expanded Notches with no active playing media return `false` so the daemon enters
/// `INFINITE` kernel sleep (`0%` idle CPU).
pub(crate) fn notch_needs_idle_timer(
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

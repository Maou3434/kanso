//! Pure-Rust pointer, click, drag-reorder, and Studio interaction state machines.
//!
//! Kept free of Win32/GPU FFI so every button, taskbar icon, slider, drag threshold,
//! and cancellation path can be verified exhaustively in headless `cargo test` runs.

use kanso_notch::{NotchConfig, NotchSlide};
use kanso_taskbar::{
    EntryAction, ReplacementTaskbarConfig, TaskbarEntry, reorder_entry, resolve_entry_activation,
};
use kanso_ui::Rect;
use kanso_ui::layout::LayoutResult;

use crate::studio_view::{StudioAction, StudioTab, apply_studio_interaction};

/// Active horizontal icon-reorder drag state on the taskbar.
#[derive(Clone, Debug, PartialEq)]
pub struct DragState {
    pub entry_id: String,
    pub start_x: f32,
    pub original_idx: usize,
    pub current_idx: usize,
    pub moved: bool,
}

/// Side-effect commands emitted by [`TaskbarInteractionState`] for `main.rs` to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskbarCommand {
    HoldOpenInc,
    HoldOpenDec,
    MarkDirty,
    SyncSharedEntries,
    SaveCustomOrder,
    ActivateEntry(EntryAction),
    FocusWindow(isize),
    OpenStartMenu,
    OpenSearch,
    OpenTaskView,
    OpenQuickSettings,
    OpenNotifications,
    OpenOrFocusStudio,
    ShowDesktop,
}

/// Pure-Rust pointer interaction state for the replacement taskbar overlay.
#[derive(Clone, Debug, Default)]
pub struct TaskbarInteractionState {
    pub hovered_id: Option<String>,
    pub preview_entry_id: Option<String>,
    pub pressed_button: Option<String>,
    pub dragging: Option<DragState>,
}

impl TaskbarInteractionState {
    #[must_use]
    pub fn is_dragging(&self) -> bool {
        self.dragging.is_some()
    }

    #[must_use]
    pub fn active_drag_entry_id(&self) -> Option<&str> {
        self.dragging
            .as_ref()
            .filter(|d| d.moved)
            .map(|d| d.entry_id.as_str())
    }

    #[must_use]
    pub fn active_preview_entry_id(&self) -> Option<&str> {
        self.preview_entry_id.as_deref()
    }

    pub fn handle_mouse_move(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        cfg: &ReplacementTaskbarConfig,
        canvas_w_pt: f32,
        layout: &LayoutResult,
        entries: &mut Vec<TaskbarEntry>,
        custom_order: &mut Vec<String>,
    ) -> Vec<TaskbarCommand> {
        let mut cmds = Vec::new();
        if let Some(ref mut drag) = self.dragging {
            let dx = x_pt - drag.start_x;
            if dx.abs() >= 6.0 {
                drag.moved = true;
            }
            if drag.moved {
                let tile_stride = crate::bar_view::dock_tile_stride_pt(cfg.bar_height);
                let max_vis = crate::bar_view::max_visible_entries(canvas_w_pt, cfg);
                let max_idx = entries.len().min(max_vis).saturating_sub(1);
                let delta_slots = (dx / tile_stride).round() as isize;
                let target =
                    (drag.original_idx as isize + delta_slots).clamp(0, max_idx as isize) as usize;
                if target != drag.current_idx
                    && reorder_entry(entries, custom_order, drag.current_idx, target)
                {
                    drag.current_idx = target;
                    cmds.push(TaskbarCommand::SyncSharedEntries);
                    cmds.push(TaskbarCommand::MarkDirty);
                }
            }
        } else {
            let next_hover = layout.hit_test(x_pt, y_pt).map(|h| h.id.clone());
            let next_preview = match next_hover.as_deref() {
                Some(id) if id.starts_with("preview:") || id == "preview-bar" => {
                    self.preview_entry_id.clone()
                }
                Some(id) => id
                    .strip_prefix("entry:")
                    .and_then(|eid| entries.iter().find(|e| e.id == eid && e.windows.len() > 1))
                    .map(|e| e.id.clone()),
                None => None,
            };
            if next_hover != self.hovered_id || next_preview != self.preview_entry_id {
                self.hovered_id = next_hover;
                self.preview_entry_id = next_preview;
                cmds.push(TaskbarCommand::MarkDirty);
            }
        }
        cmds
    }

    pub fn handle_mouse_leave(&mut self) -> Vec<TaskbarCommand> {
        let had_hover = self.hovered_id.take().is_some();
        let had_preview = self.preview_entry_id.take().is_some();
        if had_hover || had_preview {
            vec![TaskbarCommand::MarkDirty]
        } else {
            Vec::new()
        }
    }

    pub fn handle_left_down(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        layout: &LayoutResult,
        entries: &[TaskbarEntry],
    ) -> Vec<TaskbarCommand> {
        let mut cmds = Vec::new();
        // Guard against duplicate `LeftDown` while a prior drag is still active so
        // `hold_open_count` is never leaked without a matching `HoldOpenDec`.
        if self.dragging.take().is_some() {
            cmds.push(TaskbarCommand::HoldOpenDec);
            cmds.push(TaskbarCommand::MarkDirty);
        }

        let Some(hit) = layout.hit_test(x_pt, y_pt) else {
            self.pressed_button = None;
            return cmds;
        };

        if let Some(entry_id) = hit.id.strip_prefix("entry:") {
            if let Some(orig_idx) = entries.iter().position(|e| e.id == entry_id) {
                self.pressed_button = None;
                self.preview_entry_id = None;
                self.dragging = Some(DragState {
                    entry_id: entry_id.to_owned(),
                    start_x: x_pt,
                    original_idx: orig_idx,
                    current_idx: orig_idx,
                    moved: false,
                });
                cmds.push(TaskbarCommand::HoldOpenInc);
                cmds.push(TaskbarCommand::MarkDirty);
                return cmds;
            }
            self.pressed_button = None;
            return cmds;
        }

        if hit.id.starts_with("btn-") || hit.id.starts_with("preview:") {
            self.pressed_button = Some(hit.id.clone());
        } else {
            self.pressed_button = None;
        }
        cmds
    }

    pub fn handle_left_up(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        layout: &LayoutResult,
        entries: &[TaskbarEntry],
    ) -> Vec<TaskbarCommand> {
        let mut cmds = Vec::new();
        if let Some(drag) = self.dragging.take() {
            self.pressed_button = None;
            cmds.push(TaskbarCommand::HoldOpenDec);
            if drag.moved {
                cmds.push(TaskbarCommand::SaveCustomOrder);
            } else if layout
                .hit_test(x_pt, y_pt)
                .is_some_and(|h| h.id.strip_prefix("entry:") == Some(drag.entry_id.as_str()))
                && let Some(entry) = entries.iter().find(|e| e.id == drag.entry_id)
            {
                cmds.push(TaskbarCommand::ActivateEntry(resolve_entry_activation(
                    entry, false,
                )));
            }
            cmds.push(TaskbarCommand::MarkDirty);
        } else if let Some(pressed) = self.pressed_button.take()
            && let Some(hit) = layout.hit_test(x_pt, y_pt)
            && hit.id == pressed
        {
            if let Some(hwnd_str) = hit.id.strip_prefix("preview:")
                && let Ok(hwnd) = hwnd_str.parse::<isize>()
            {
                self.preview_entry_id = None;
                cmds.push(TaskbarCommand::FocusWindow(hwnd));
                cmds.push(TaskbarCommand::MarkDirty);
            } else {
                match hit.id.as_str() {
                    "btn-win-start" => cmds.push(TaskbarCommand::OpenStartMenu),
                    "btn-win-search" => cmds.push(TaskbarCommand::OpenSearch),
                    "btn-win-taskview" => cmds.push(TaskbarCommand::OpenTaskView),
                    "btn-quick-settings" => cmds.push(TaskbarCommand::OpenQuickSettings),
                    "btn-clock-notify" => cmds.push(TaskbarCommand::OpenNotifications),
                    "btn-open-settings" => cmds.push(TaskbarCommand::OpenOrFocusStudio),
                    "btn-show-desktop" => cmds.push(TaskbarCommand::ShowDesktop),
                    _ => {}
                }
            }
        }
        cmds
    }

    pub fn handle_capture_lost(&mut self) -> Vec<TaskbarCommand> {
        self.pressed_button = None;
        let had_preview = self.preview_entry_id.take().is_some();
        if let Some(drag) = self.dragging.take() {
            let mut cmds = vec![TaskbarCommand::HoldOpenDec];
            if drag.moved {
                cmds.push(TaskbarCommand::SaveCustomOrder);
            }
            cmds.push(TaskbarCommand::MarkDirty);
            cmds
        } else if had_preview {
            vec![TaskbarCommand::MarkDirty]
        } else {
            Vec::new()
        }
    }
}

/// Windows `Win + A` Quick Settings actions exposed on Slide 2 of the Dynamic Notch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuickSettingKind {
    Wifi,
    Bluetooth,
    Airplane,
    NightLight,
    Focus,
    Battery,
    Display,
    Project,
    Accessibility,
    Sound,
}

impl QuickSettingKind {
    /// Returns the safe, zero-registry `ms-settings:` URI for this Quick Setting, if any.
    #[must_use]
    pub const fn settings_uri(self) -> Option<&'static str> {
        match self {
            Self::Wifi => Some("ms-settings:network-wifi"),
            Self::Bluetooth => Some("ms-settings:bluetooth"),
            Self::Airplane => Some("ms-settings:network-airplanemode"),
            Self::NightLight => Some("ms-settings:nightlight"),
            Self::Focus => Some("ms-settings:quiethours"),
            Self::Battery => Some("ms-settings:batterysaver"),
            Self::Display => Some("ms-settings:display"),
            Self::Project => None,
            Self::Accessibility => Some("ms-settings:easeofaccess"),
            Self::Sound => Some("ms-settings:sound"),
        }
    }
}

/// Side-effect commands emitted by [`NotchInteractionState`] for `main.rs` to execute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotchCommand {
    MediaTogglePlayPause,
    MediaNext,
    MediaPrev,
    ToggleMute,
    VolumeDown,
    VolumeUp,
    SetVolumePct(u8),
    SelectSlide(NotchSlide),
    OpenQuickSetting(QuickSettingKind),
    OpenStudioNotchTab,
    TogglePinned,
}

/// Pure-Rust pointer interaction state for the top-center **Kanso Notch** overlay.
///
/// Tracks `pressed_id` across `LeftDown` -> `LeftUp`, inline volume slider drags, and resets on
/// `CaptureLost` so pressing on one control and releasing on another never fires the wrong action.
#[derive(Clone, Debug, Default)]
pub struct NotchInteractionState {
    pub hovered_surface: bool,
    pub hovered_id: Option<String>,
    pub pressed_id: Option<String>,
    pub dragging_volume_slider: Option<(Rect, u8)>,
}

impl NotchInteractionState {
    fn slider_pct(x_pt: f32, rect: Rect) -> u8 {
        let frac = ((x_pt - rect.x) / rect.w.max(1.0)).clamp(0.0, 1.0);
        (frac * 100.0).round().clamp(0.0, 100.0) as u8
    }

    pub fn handle_mouse_move(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        layout: &LayoutResult,
    ) -> (bool, Option<NotchCommand>) {
        self.hovered_surface = true;
        if let Some((rect, ref mut last_pct)) = self.dragging_volume_slider {
            let pct = Self::slider_pct(x_pt, rect);
            if pct != *last_pct {
                *last_pct = pct;
                return (true, Some(NotchCommand::SetVolumePct(pct)));
            }
            return (false, None);
        }
        let next_hover = layout.hit_test(x_pt, y_pt).map(|h| h.id.clone());
        if next_hover != self.hovered_id {
            self.hovered_id = next_hover;
            (true, None)
        } else {
            (false, None)
        }
    }

    pub fn handle_mouse_leave(&mut self) -> bool {
        self.hovered_surface = false;
        self.hovered_id.take().is_some()
    }

    pub fn handle_left_down(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        layout: &LayoutResult,
    ) -> Option<NotchCommand> {
        let hit = layout.hit_test(x_pt, y_pt)?;
        if hit.id == "notch-slider-volume" {
            let pct = Self::slider_pct(x_pt, hit.rect);
            self.pressed_id = None;
            self.dragging_volume_slider = Some((hit.rect, pct));
            return Some(NotchCommand::SetVolumePct(pct));
        }
        self.dragging_volume_slider = None;
        self.pressed_id = Some(hit.id.clone());
        None
    }

    pub fn handle_left_up(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        layout: &LayoutResult,
    ) -> Option<NotchCommand> {
        if self.dragging_volume_slider.take().is_some() {
            self.pressed_id = None;
            return None;
        }
        let pressed = self.pressed_id.take()?;
        let hit = layout.hit_test(x_pt, y_pt)?;
        if hit.id != pressed {
            return None;
        }
        match hit.id.as_str() {
            "notch-play-pause" => Some(NotchCommand::MediaTogglePlayPause),
            "notch-next" => Some(NotchCommand::MediaNext),
            "notch-prev" => Some(NotchCommand::MediaPrev),
            "notch-mute" => Some(NotchCommand::ToggleMute),
            "notch-vol-down" => Some(NotchCommand::VolumeDown),
            "notch-vol-up" => Some(NotchCommand::VolumeUp),
            "notch-slide-media" => Some(NotchCommand::SelectSlide(NotchSlide::MediaHub)),
            "notch-slide-controls" => Some(NotchCommand::SelectSlide(NotchSlide::QuickControls)),
            "notch-qs-wifi" => Some(NotchCommand::OpenQuickSetting(QuickSettingKind::Wifi)),
            "notch-qs-bluetooth" => {
                Some(NotchCommand::OpenQuickSetting(QuickSettingKind::Bluetooth))
            }
            "notch-qs-airplane" => Some(NotchCommand::OpenQuickSetting(QuickSettingKind::Airplane)),
            "notch-qs-nightlight" => {
                Some(NotchCommand::OpenQuickSetting(QuickSettingKind::NightLight))
            }
            "notch-qs-focus" => Some(NotchCommand::OpenQuickSetting(QuickSettingKind::Focus)),
            "notch-qs-battery" => Some(NotchCommand::OpenQuickSetting(QuickSettingKind::Battery)),
            "notch-qs-display" => Some(NotchCommand::OpenQuickSetting(QuickSettingKind::Display)),
            "notch-qs-project" => Some(NotchCommand::OpenQuickSetting(QuickSettingKind::Project)),
            "notch-qs-accessibility" => Some(NotchCommand::OpenQuickSetting(
                QuickSettingKind::Accessibility,
            )),
            "notch-qs-sound" => Some(NotchCommand::OpenQuickSetting(QuickSettingKind::Sound)),
            "notch-studio" => Some(NotchCommand::OpenStudioNotchTab),
            "notch-surface" => Some(NotchCommand::TogglePinned),
            _ => None,
        }
    }

    pub fn handle_capture_lost(&mut self) -> bool {
        let had_slider = self.dragging_volume_slider.take().is_some();
        let had_press = self.pressed_id.take().is_some();
        had_slider || had_press
    }

    /// Resets all hover and press state when the Notch HWND becomes hidden (`SW_HIDE`) or
    /// click-through (`WS_EX_TRANSPARENT`), since Win32 does not deliver `WM_MOUSELEAVE`.
    pub fn reset_pointer_state(&mut self) -> bool {
        let had_any = self.hovered_surface
            || self.hovered_id.is_some()
            || self.pressed_id.is_some()
            || self.dragging_volume_slider.is_some();
        self.hovered_surface = false;
        self.hovered_id = None;
        self.pressed_id = None;
        self.dragging_volume_slider = None;
        had_any
    }
}

/// Pure-Rust pointer interaction state for the on-demand **Kanso Studio** window.
#[derive(Clone, Debug)]
pub struct StudioInteractionState {
    pub active_tab: StudioTab,
    pub hovered_id: Option<String>,
    pub pressed_id: Option<String>,
    pub dragging_slider: Option<(String, Rect)>,
    pub scroll_y: f32,
    pub max_scroll_y: f32,
    pub status_line: String,
}

impl Default for StudioInteractionState {
    fn default() -> Self {
        Self {
            active_tab: StudioTab::Appearance,
            hovered_id: None,
            pressed_id: None,
            dragging_slider: None,
            scroll_y: 0.0,
            max_scroll_y: 0.0,
            status_line: "Ready · Zero Registry / In-Memory".to_owned(),
        }
    }
}

impl StudioInteractionState {
    pub fn handle_mouse_wheel(&mut self, delta_y: f32) -> bool {
        if !delta_y.is_finite() {
            return false;
        }
        let next = (self.scroll_y - delta_y).clamp(0.0, self.max_scroll_y.max(0.0));
        if (next - self.scroll_y).abs() > 0.01 {
            self.scroll_y = next;
            true
        } else {
            false
        }
    }
    pub fn handle_mouse_move(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        cfg: &mut ReplacementTaskbarConfig,
        notch: &mut NotchConfig,
        layout: &LayoutResult,
    ) -> (Option<StudioAction>, bool) {
        if let Some((ref slider_id, rect)) = self.dragging_slider.clone() {
            let frac = ((x_pt - rect.x) / rect.w.max(1.0)).clamp(0.0, 1.0);
            let act =
                apply_studio_interaction(slider_id, Some(frac), cfg, notch, &mut self.active_tab);
            if act.config_changed || act.notch_changed || act.reposition || act.sync_shell {
                (Some(act), true)
            } else {
                (None, false)
            }
        } else {
            let next_hover = layout.hit_test(x_pt, y_pt).map(|h| h.id.clone());
            if next_hover != self.hovered_id {
                self.hovered_id = next_hover;
                (None, true)
            } else {
                (None, false)
            }
        }
    }

    pub fn handle_mouse_leave(&mut self) -> bool {
        self.hovered_id.take().is_some()
    }

    pub fn handle_left_down(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        cfg: &mut ReplacementTaskbarConfig,
        notch: &mut NotchConfig,
        layout: &LayoutResult,
    ) -> (Option<StudioAction>, bool) {
        let hit = layout.hit_test(x_pt, y_pt).cloned();
        if let Some(hit) = hit {
            if hit.id.starts_with("slider-") {
                self.pressed_id = None;
                let frac = ((x_pt - hit.rect.x) / hit.rect.w.max(1.0)).clamp(0.0, 1.0);
                self.dragging_slider = Some((hit.id.clone(), hit.rect));
                let act =
                    apply_studio_interaction(&hit.id, Some(frac), cfg, notch, &mut self.active_tab);
                (Some(act), true)
            } else {
                self.pressed_id = Some(hit.id);
                (None, false)
            }
        } else {
            self.pressed_id = None;
            (None, false)
        }
    }

    pub fn handle_left_up(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        cfg: &mut ReplacementTaskbarConfig,
        notch: &mut NotchConfig,
        layout: &LayoutResult,
    ) -> (Option<StudioAction>, bool) {
        if self.dragging_slider.take().is_some() {
            self.pressed_id = None;
            (None, true)
        } else {
            let pressed = self.pressed_id.take();
            if let Some(hit) = layout.hit_test(x_pt, y_pt).cloned()
                && pressed.as_deref() == Some(hit.id.as_str())
            {
                let prev_tab = self.active_tab;
                let act = apply_studio_interaction(&hit.id, None, cfg, notch, &mut self.active_tab);
                if self.active_tab != prev_tab {
                    self.scroll_y = 0.0;
                }
                (Some(act), true)
            } else {
                (None, false)
            }
        }
    }

    pub fn handle_capture_lost(&mut self) -> bool {
        let had_slider = self.dragging_slider.take().is_some();
        let had_press = self.pressed_id.take().is_some();
        had_slider || had_press
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bar_view::{build_taskbar_tree, compute_window_region_rects};
    use crate::notch_view::build_notch_tree;
    use crate::studio_view::build_studio_tree;
    use kanso_notch::{MediaTrackInfo, NotchMode};
    use kanso_taskbar::{
        BarLayout, BarPosition, BarTheme, GlassStyle, merge_taskbar_entries, sample_taskbar_entries,
    };
    use kanso_ui::layout::compute_layout;
    use kanso_win32::{DesktopWindow, MasterAudioState, SystemMetricsSnapshot};

    fn sample_telemetry() -> SystemMetricsSnapshot {
        SystemMetricsSnapshot {
            cpu_usage_pct: 12.0,
            memory_load_pct: 48,
            memory_used_gb: 7.7,
            memory_total_gb: 16.0,
            clock_hm: "14:20".to_owned(),
            date_short: "Mon, Dec 7".to_owned(),
            battery_pct: Some(92),
            battery_charging: true,
        }
    }

    fn studio_layout(
        state: &StudioInteractionState,
        cfg: &ReplacementTaskbarConfig,
        notch: &NotchConfig,
    ) -> LayoutResult {
        let tree = build_studio_tree(
            state.active_tab,
            cfg,
            notch,
            state.hovered_id.as_deref(),
            &state.status_line,
            "2560 × 1440 @ 150%",
            940.0,
            640.0,
        );
        compute_layout(&tree, 940.0, 640.0)
    }

    #[test]
    fn studio_every_tab_every_control_is_clickable_and_responsive() {
        let all_tabs = [
            StudioTab::Appearance,
            StudioTab::Dimensions,
            StudioTab::ShellPrivacy,
            StudioTab::Shortcuts,
            StudioTab::Notch,
            StudioTab::Modules,
            StudioTab::Diagnostics,
        ];

        for tab in all_tabs {
            let cfg_base = ReplacementTaskbarConfig::default();
            let notch_base = NotchConfig::default();
            let mut state_probe = StudioInteractionState {
                active_tab: tab,
                ..StudioInteractionState::default()
            };
            let layout = studio_layout(&state_probe, &cfg_base, &notch_base);
            assert!(
                !layout.hit_regions.is_empty(),
                "tab {tab:?} must expose hit regions"
            );

            for region in &layout.hit_regions {
                let cx = region.rect.x + region.rect.w * 0.5;
                let cy = region.rect.y + region.rect.h * 0.5;

                // Topmost hit_test at the control's center must resolve back to this exact control.
                let hit = layout
                    .hit_test(cx, cy)
                    .unwrap_or_else(|| panic!("no hit at center of {} on {tab:?}", region.id));
                assert_eq!(
                    hit.id, region.id,
                    "control {} on {tab:?} was occluded by {}",
                    region.id, hit.id
                );

                // Every interactive control must react to MouseMove -> LeftDown -> LeftUp.
                let mut cfg = ReplacementTaskbarConfig::default();
                let mut notch = NotchConfig::default();
                let mut st = StudioInteractionState {
                    active_tab: tab,
                    ..StudioInteractionState::default()
                };
                let _ = st.handle_mouse_move(cx, cy, &mut cfg, &mut notch, &layout);
                assert_eq!(st.hovered_id.as_deref(), Some(region.id.as_str()));

                let (down_act, _) = st.handle_left_down(cx, cy, &mut cfg, &mut notch, &layout);
                let (up_act, _) = st.handle_left_up(cx, cy, &mut cfg, &mut notch, &layout);

                let resolved = down_act.or(up_act).unwrap_or_else(|| {
                    panic!("clicking {} on {tab:?} produced no StudioAction", region.id)
                });
                assert_ne!(
                    resolved,
                    StudioAction::default(),
                    "clicking {} on {tab:?} produced a no-op StudioAction",
                    region.id
                );
            }
            state_probe.hovered_id = None;
        }
    }

    #[test]
    fn studio_full_navigation_and_slider_drag_flow() {
        let mut cfg = ReplacementTaskbarConfig::default();
        let mut notch = NotchConfig::default();
        let mut st = StudioInteractionState::default();

        let click_id = |st: &mut StudioInteractionState,
                        cfg: &mut ReplacementTaskbarConfig,
                        notch: &mut NotchConfig,
                        id: &str| {
            let layout = studio_layout(st, cfg, notch);
            let region = layout
                .hit_regions
                .iter()
                .find(|r| r.id == id)
                .unwrap_or_else(|| panic!("missing Studio hit_id {id}"))
                .clone();
            let cx = region.rect.x + region.rect.w * 0.5;
            let cy = region.rect.y + region.rect.h * 0.5;
            let (down, _) = st.handle_left_down(cx, cy, cfg, notch, &layout);
            let (up, _) = st.handle_left_up(cx, cy, cfg, notch, &layout);
            down.or(up).expect("action from click")
        };

        // Switch Appearance controls
        let act = click_id(&mut st, &mut cfg, &mut notch, "layout-dock");
        assert_eq!(cfg.layout, BarLayout::FloatingDock);
        assert!(act.reposition && act.sync_shell);

        let act = click_id(&mut st, &mut cfg, &mut notch, "glass-prism");
        assert_eq!(cfg.glass_style, GlassStyle::CrystalPrism);
        assert!(act.config_changed);

        let act = click_id(&mut st, &mut cfg, &mut notch, "theme-daylight");
        assert_eq!(cfg.theme, BarTheme::DaylightGlass);
        assert!(act.theme_changed);

        // Navigate to Dimensions & drag height slider to 100%
        let nav_dim = click_id(&mut st, &mut cfg, &mut notch, "nav-dimensions");
        assert!(nav_dim.tab_changed);
        assert_eq!(st.active_tab, StudioTab::Dimensions);

        let dim_layout = studio_layout(&st, &cfg, &notch);
        let slider = dim_layout
            .hit_regions
            .iter()
            .find(|r| r.id == "slider-height")
            .expect("slider-height")
            .clone();
        let sy = slider.rect.y + slider.rect.h * 0.5;
        let (down_act, _) = st.handle_left_down(
            slider.rect.x + slider.rect.w * 0.25,
            sy,
            &mut cfg,
            &mut notch,
            &dim_layout,
        );
        assert!(down_act.is_some());
        let (drag_act, _) = st.handle_mouse_move(
            slider.rect.x + slider.rect.w,
            sy,
            &mut cfg,
            &mut notch,
            &dim_layout,
        );
        assert!(drag_act.is_some());
        assert!((cfg.bar_height - 64.0).abs() < 0.01);
        let (_, dirty_up) = st.handle_left_up(
            slider.rect.x + slider.rect.w,
            sy,
            &mut cfg,
            &mut notch,
            &dim_layout,
        );
        assert!(dirty_up);
        assert!(st.dragging_slider.is_none());

        // Navigate to Shell & Privacy and toggle auto-hide
        let _ = click_id(&mut st, &mut cfg, &mut notch, "nav-shell");
        assert_eq!(st.active_tab, StudioTab::ShellPrivacy);
        let toggle_act = click_id(&mut st, &mut cfg, &mut notch, "toggle-auto-hide");
        assert!(cfg.auto_hide && toggle_act.sync_shell);

        // Navigate to Dynamic Notch and switch to Floating Island
        st.active_tab = StudioTab::Notch;
        assert_eq!(st.active_tab, StudioTab::Notch);
        let notch_act = click_id(&mut st, &mut cfg, &mut notch, "notch-style-island");
        assert!(notch_act.notch_changed);

        // Navigate to Diagnostics and reset defaults, then close Studio
        let _ = click_id(&mut st, &mut cfg, &mut notch, "nav-diagnostics");
        assert_eq!(st.active_tab, StudioTab::Diagnostics);
        let reset_act = click_id(&mut st, &mut cfg, &mut notch, "btn-reset-defaults");
        assert_eq!(cfg, ReplacementTaskbarConfig::default());
        assert_eq!(notch, NotchConfig::default());
        assert!(reset_act.theme_changed && reset_act.reposition && reset_act.sync_shell);

        let close_act = click_id(&mut st, &mut cfg, &mut notch, "btn-close-studio");
        assert!(close_act.close_studio);
    }

    #[test]
    fn studio_drag_off_and_capture_lost_cancel_interactions() {
        let mut cfg = ReplacementTaskbarConfig::default();
        let mut notch = NotchConfig::default();
        let mut st = StudioInteractionState::default();
        let layout = studio_layout(&st, &cfg, &notch);
        let region = layout
            .hit_regions
            .iter()
            .find(|r| r.id == "layout-full")
            .expect("layout-full")
            .clone();

        // Press inside button, release far outside -> must NOT switch layout.
        let _ = st.handle_left_down(
            region.rect.x + region.rect.w * 0.5,
            region.rect.y + region.rect.h * 0.5,
            &mut cfg,
            &mut notch,
            &layout,
        );
        assert_eq!(st.pressed_id.as_deref(), Some("layout-full"));
        let (up_act, _) = st.handle_left_up(5.0, 5.0, &mut cfg, &mut notch, &layout);
        assert!(up_act.is_none());
        assert_eq!(cfg.layout, BarLayout::SplitIslands);

        // Genuine CaptureLost clears pressed_id and dragging_slider cleanly, then next click succeeds.
        let _ = st.handle_left_down(
            region.rect.x + region.rect.w * 0.5,
            region.rect.y + region.rect.h * 0.5,
            &mut cfg,
            &mut notch,
            &layout,
        );
        assert!(st.handle_capture_lost());
        assert!(st.pressed_id.is_none());

        st.dragging_slider = Some(("slider-frost".to_owned(), Rect::new(0.0, 0.0, 100.0, 22.0)));
        assert!(st.handle_capture_lost());
        assert!(st.dragging_slider.is_none());

        let (up_after_lost, _) = st.handle_left_up(
            region.rect.x + region.rect.w * 0.5,
            region.rect.y + region.rect.h * 0.5,
            &mut cfg,
            &mut notch,
            &layout,
        );
        assert!(up_after_lost.is_none());
        assert_eq!(cfg.layout, BarLayout::SplitIslands);

        // Subsequent normal click works.
        let _ = st.handle_left_down(
            region.rect.x + region.rect.w * 0.5,
            region.rect.y + region.rect.h * 0.5,
            &mut cfg,
            &mut notch,
            &layout,
        );
        let (ok_act, _) = st.handle_left_up(
            region.rect.x + region.rect.w * 0.5,
            region.rect.y + region.rect.h * 0.5,
            &mut cfg,
            &mut notch,
            &layout,
        );
        assert!(ok_act.is_some());
        assert_eq!(cfg.layout, BarLayout::FullBar);
    }

    #[test]
    fn notch_interaction_tracks_press_release_and_capture_lost() {
        let notch_cfg = NotchConfig::default();
        let bar_cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let media = MediaTrackInfo {
            title: "Resonance".to_owned(),
            artist: "HOME".to_owned(),
            app_name: "Spotify".to_owned(),
            is_playing: true,
            has_session: true,
            has_artwork: false,
        };
        let (cw, ch) = notch_cfg.canvas_size_pt();
        let exp = notch_cfg.dimensions_for(NotchMode::Expanded);
        let tree = build_notch_tree(
            &notch_cfg,
            &bar_cfg,
            &media,
            &telemetry,
            MasterAudioState::default(),
            NotchSlide::MediaHub,
            None,
            None,
            exp.width_pt,
            exp.height_pt,
            exp.radius_pt,
            1.0,
            0.0,
            cw,
            ch,
        );
        let layout = compute_layout(&tree, cw, ch);

        let center_of = |id: &str| {
            let hr = layout
                .hit_regions
                .iter()
                .find(|h| h.id == id)
                .unwrap_or_else(|| panic!("missing {id}"));
            (hr.rect.x + hr.rect.w * 0.5, hr.rect.y + hr.rect.h * 0.5)
        };

        let (px, py) = center_of("notch-prev");
        let (nx, ny) = center_of("notch-next");
        let (mx, my) = center_of("notch-mute");

        let mut st = NotchInteractionState::default();

        // Press on prev, release on next -> must NOT fire either command.
        st.handle_left_down(px, py, &layout);
        assert_eq!(st.pressed_id.as_deref(), Some("notch-prev"));
        assert_eq!(st.handle_left_up(nx, ny, &layout), None);

        // Press on mute, CaptureLost -> clears pressed_id and suppresses subsequent LeftUp.
        st.handle_left_down(mx, my, &layout);
        assert!(st.handle_capture_lost());
        assert_eq!(st.handle_left_up(mx, my, &layout), None);

        // Normal press + release on mute fires ToggleMute.
        st.handle_left_down(mx, my, &layout);
        assert_eq!(
            st.handle_left_up(mx, my, &layout),
            Some(NotchCommand::ToggleMute)
        );

        // Reset pointer state (called when hiding or going click-through) clears all hover/press state.
        assert!(st.handle_mouse_move(mx, my, &layout).0);
        let _ = st.handle_left_down(mx, my, &layout);
        assert!(st.hovered_surface && st.hovered_id.is_some() && st.pressed_id.is_some());
        assert!(st.reset_pointer_state());
        assert!(!st.hovered_surface && st.hovered_id.is_none() && st.pressed_id.is_none());
        assert!(!st.reset_pointer_state());
    }

    #[test]
    fn notch_quick_controls_slide_clicks_emit_expected_commands() {
        let notch_cfg = NotchConfig::default();
        let bar_cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let media = MediaTrackInfo::default();
        let (cw, ch) = notch_cfg.canvas_size_pt();
        let exp = notch_cfg.dimensions_for_slide(NotchMode::Expanded, NotchSlide::QuickControls);
        let tree = build_notch_tree(
            &notch_cfg,
            &bar_cfg,
            &media,
            &telemetry,
            MasterAudioState {
                volume_pct: 60,
                muted: false,
                available: true,
            },
            NotchSlide::QuickControls,
            None,
            None,
            exp.width_pt,
            exp.height_pt,
            exp.radius_pt,
            1.0,
            0.0,
            cw,
            ch,
        );
        let layout = compute_layout(&tree, cw, ch);
        let mut st = NotchInteractionState::default();

        let expected = [
            (
                "notch-slide-media",
                NotchCommand::SelectSlide(NotchSlide::MediaHub),
            ),
            (
                "notch-slide-controls",
                NotchCommand::SelectSlide(NotchSlide::QuickControls),
            ),
            ("notch-vol-down", NotchCommand::VolumeDown),
            ("notch-mute", NotchCommand::ToggleMute),
            ("notch-vol-up", NotchCommand::VolumeUp),
            ("notch-studio", NotchCommand::OpenStudioNotchTab),
            (
                "notch-qs-wifi",
                NotchCommand::OpenQuickSetting(QuickSettingKind::Wifi),
            ),
            (
                "notch-qs-bluetooth",
                NotchCommand::OpenQuickSetting(QuickSettingKind::Bluetooth),
            ),
            (
                "notch-qs-airplane",
                NotchCommand::OpenQuickSetting(QuickSettingKind::Airplane),
            ),
            (
                "notch-qs-nightlight",
                NotchCommand::OpenQuickSetting(QuickSettingKind::NightLight),
            ),
            (
                "notch-qs-focus",
                NotchCommand::OpenQuickSetting(QuickSettingKind::Focus),
            ),
            (
                "notch-qs-battery",
                NotchCommand::OpenQuickSetting(QuickSettingKind::Battery),
            ),
            (
                "notch-qs-display",
                NotchCommand::OpenQuickSetting(QuickSettingKind::Display),
            ),
            (
                "notch-qs-project",
                NotchCommand::OpenQuickSetting(QuickSettingKind::Project),
            ),
            (
                "notch-qs-accessibility",
                NotchCommand::OpenQuickSetting(QuickSettingKind::Accessibility),
            ),
            (
                "notch-qs-sound",
                NotchCommand::OpenQuickSetting(QuickSettingKind::Sound),
            ),
        ];

        for (id, cmd) in expected {
            let hr = layout
                .hit_regions
                .iter()
                .find(|h| h.id == id)
                .unwrap_or_else(|| panic!("missing Quick Controls hit region '{id}'"));
            let cx = hr.rect.x + hr.rect.w * 0.5;
            let cy = hr.rect.y + hr.rect.h * 0.5;
            let _ = st.handle_left_down(cx, cy, &layout);
            assert_eq!(st.handle_left_up(cx, cy, &layout), Some(cmd));
        }

        // Verify dragging the inline Volume slider emits SetVolumePct smoothly.
        let slider = layout
            .hit_regions
            .iter()
            .find(|h| h.id == "notch-slider-volume")
            .expect("notch-slider-volume")
            .rect;
        let sy = slider.y + slider.h * 0.5;
        assert_eq!(
            st.handle_left_down(slider.x + slider.w * 0.25, sy, &layout),
            Some(NotchCommand::SetVolumePct(25))
        );
        assert_eq!(
            st.handle_mouse_move(slider.x + slider.w * 0.75, sy, &layout),
            (true, Some(NotchCommand::SetVolumePct(75)))
        );
        assert_eq!(
            st.handle_left_up(slider.x + slider.w * 0.75, sy, &layout),
            None
        );
    }

    #[test]
    fn taskbar_clicking_every_app_icon_and_shell_button_works_across_all_layouts_and_edges() {
        let telemetry = sample_telemetry();
        let studio_hwnd = 0x9999_isize;
        let mut entries = sample_taskbar_entries();
        entries.extend(merge_taskbar_entries(
            &[],
            &[DesktopWindow {
                hwnd: studio_hwnd,
                pid: 4242,
                title: "Kanso Studio".into(),
                exe_path: "C:\\Program Files\\Kanso\\kanso-daemon.exe".into(),
                exe_stem: "kanso-daemon".into(),
                is_focused: false,
                is_minimized: false,
            }],
            false,
        ));

        let expected_buttons = [
            ("btn-win-start", TaskbarCommand::OpenStartMenu),
            ("btn-win-search", TaskbarCommand::OpenSearch),
            ("btn-win-taskview", TaskbarCommand::OpenTaskView),
            ("btn-quick-settings", TaskbarCommand::OpenQuickSettings),
            ("btn-clock-notify", TaskbarCommand::OpenNotifications),
            ("btn-open-settings", TaskbarCommand::OpenOrFocusStudio),
            ("btn-show-desktop", TaskbarCommand::ShowDesktop),
        ];

        for position in BarPosition::ALL {
            for layout_mode in BarLayout::ALL {
                let cfg = ReplacementTaskbarConfig {
                    position,
                    layout: layout_mode,
                    ..ReplacementTaskbarConfig::default()
                };
                let canvas_h = cfg.canvas_height_pt();
                let tree = build_taskbar_tree(
                    &cfg, &entries, &telemetry, None, None, true, 1707.0, canvas_h,
                );
                let layout = compute_layout(&tree, 1707.0, canvas_h);
                let regions = compute_window_region_rects(&layout, 0.0, 1707.0, canvas_h);

                // Every taskbar app icon (including Kanso Studio!) must be hit-testable, interactive,
                // inside SetWindowRgn, and resolve to ActivateEntry even with 2 pt micro-jitter.
                for entry in &entries {
                    let hit_id = format!("entry:{}", entry.id);
                    let region = layout
                        .hit_regions
                        .iter()
                        .find(|r| r.id == hit_id)
                        .unwrap_or_else(|| {
                            panic!("missing {hit_id} in {layout_mode:?}/{position:?}")
                        });
                    let cx = region.rect.x + region.rect.w * 0.5;
                    let cy = region.rect.y + region.rect.h * 0.5;

                    assert!(
                        layout.is_interactive_point(cx, cy),
                        "{hit_id} must be inside interactive_rects"
                    );
                    assert!(
                        regions.iter().any(|r| r.contains(cx, cy)),
                        "{hit_id} must be enclosed by SetWindowRgn"
                    );
                    assert_eq!(
                        layout.hit_test(cx, cy).map(|h| h.id.as_str()),
                        Some(hit_id.as_str())
                    );

                    let mut st = TaskbarInteractionState::default();
                    let mut entries_copy = entries.clone();
                    let mut order = Vec::new();

                    let down = st.handle_left_down(cx, cy, &layout, &entries_copy);
                    assert_eq!(
                        down,
                        vec![TaskbarCommand::HoldOpenInc, TaskbarCommand::MarkDirty]
                    );

                    // Simulate realistic 2 pt pointer micro-jitter (< 6 pt drag threshold) before release.
                    let jitter = st.handle_mouse_move(
                        cx + 2.0,
                        cy,
                        &cfg,
                        1707.0,
                        &layout,
                        &mut entries_copy,
                        &mut order,
                    );
                    assert!(jitter.is_empty());

                    let up = st.handle_left_up(cx + 2.0, cy, &layout, &entries_copy);
                    let expected_action = resolve_entry_activation(entry, false);
                    assert_eq!(
                        up,
                        vec![
                            TaskbarCommand::HoldOpenDec,
                            TaskbarCommand::ActivateEntry(expected_action),
                            TaskbarCommand::MarkDirty,
                        ],
                        "clicking {hit_id} in {layout_mode:?}/{position:?} failed"
                    );
                }

                // Every shell button must also activate cleanly on click.
                for (btn_id, expected_cmd) in &expected_buttons {
                    let region = layout
                        .hit_regions
                        .iter()
                        .find(|r| r.id == *btn_id)
                        .unwrap_or_else(|| panic!("missing {btn_id}"));
                    let cx = region.rect.x + region.rect.w * 0.5;
                    let cy = region.rect.y + region.rect.h * 0.5;
                    assert!(layout.is_interactive_point(cx, cy));
                    assert!(regions.iter().any(|r| r.contains(cx, cy)));

                    let mut st = TaskbarInteractionState::default();
                    let down = st.handle_left_down(cx, cy, &layout, &entries);
                    assert!(down.is_empty());
                    let up = st.handle_left_up(cx, cy, &layout, &entries);
                    assert_eq!(up, vec![expected_cmd.clone()]);
                }
            }
        }
    }

    #[test]
    fn taskbar_drag_reorder_saves_order_without_activating_app() {
        let cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let mut entries = sample_taskbar_entries();
        let mut order = Vec::new();
        let canvas_h = cfg.canvas_height_pt();
        let tree = build_taskbar_tree(
            &cfg, &entries, &telemetry, None, None, true, 1707.0, canvas_h,
        );
        let layout = compute_layout(&tree, 1707.0, canvas_h);

        let first = layout
            .hit_regions
            .iter()
            .find(|r| r.id == "entry:sample-explorer")
            .expect("sample-explorer")
            .clone();
        let cx = first.rect.x + first.rect.w * 0.5;
        let cy = first.rect.y + first.rect.h * 0.5;

        let mut st = TaskbarInteractionState::default();
        let down = st.handle_left_down(cx, cy, &layout, &entries);
        assert_eq!(
            down,
            vec![TaskbarCommand::HoldOpenInc, TaskbarCommand::MarkDirty]
        );

        let move_cmds = st.handle_mouse_move(
            cx + 52.0,
            cy,
            &cfg,
            1707.0,
            &layout,
            &mut entries,
            &mut order,
        );
        assert!(move_cmds.contains(&TaskbarCommand::SyncSharedEntries));
        assert_eq!(entries[1].id, "sample-explorer");
        assert_eq!(st.active_drag_entry_id(), Some("sample-explorer"));

        let up_cmds = st.handle_left_up(cx + 52.0, cy, &layout, &entries);
        assert_eq!(
            up_cmds,
            vec![
                TaskbarCommand::HoldOpenDec,
                TaskbarCommand::SaveCustomOrder,
                TaskbarCommand::MarkDirty,
            ]
        );
        assert!(!st.is_dragging());
    }

    #[test]
    fn taskbar_capture_lost_and_release_outside_cancel_click_and_release_hold_open() {
        let cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let entries = sample_taskbar_entries();
        let canvas_h = cfg.canvas_height_pt();
        let tree = build_taskbar_tree(
            &cfg, &entries, &telemetry, None, None, true, 1707.0, canvas_h,
        );
        let layout = compute_layout(&tree, 1707.0, canvas_h);

        let icon = layout
            .hit_regions
            .iter()
            .find(|r| r.id == "entry:sample-zen")
            .expect("sample-zen")
            .clone();
        let cx = icon.rect.x + icon.rect.w * 0.5;
        let cy = icon.rect.y + icon.rect.h * 0.5;

        // 1. CaptureLost cancels pending drag/click and balances HoldOpenDec.
        let mut st = TaskbarInteractionState::default();
        assert_eq!(
            st.handle_left_down(cx, cy, &layout, &entries),
            vec![TaskbarCommand::HoldOpenInc, TaskbarCommand::MarkDirty]
        );
        assert_eq!(
            st.handle_capture_lost(),
            vec![TaskbarCommand::HoldOpenDec, TaskbarCommand::MarkDirty]
        );
        assert!(!st.is_dragging());
        assert!(st.handle_left_up(cx, cy, &layout, &entries).is_empty());

        // 2. Releasing outside the icon (< 6 pt or different hit region) does NOT activate the app.
        let mut st2 = TaskbarInteractionState::default();
        assert_eq!(
            st2.handle_left_down(cx, cy, &layout, &entries),
            vec![TaskbarCommand::HoldOpenInc, TaskbarCommand::MarkDirty]
        );
        assert_eq!(
            st2.handle_left_up(1.0, 1.0, &layout, &entries),
            vec![TaskbarCommand::HoldOpenDec, TaskbarCommand::MarkDirty]
        );
    }

    #[test]
    fn duplicate_left_down_balances_hold_open_without_leaking() {
        let cfg = ReplacementTaskbarConfig::default();
        let entries = sample_taskbar_entries();
        let telemetry = SystemMetricsSnapshot::deterministic_default();
        let canvas_h = cfg.canvas_height_pt();
        let tree = build_taskbar_tree(
            &cfg, &entries, &telemetry, None, None, true, 1707.0, canvas_h,
        );
        let layout = compute_layout(&tree, 1707.0, canvas_h);
        let first_hit = layout
            .hit_regions
            .iter()
            .find(|h| h.id.starts_with("entry:"))
            .expect("entry hit region");
        let cx = first_hit.rect.x + first_hit.rect.w * 0.5;
        let cy = first_hit.rect.y + first_hit.rect.h * 0.5;

        let mut state = TaskbarInteractionState::default();
        let mut hold_balance: isize = 0;
        let apply = |cmds: &[TaskbarCommand], bal: &mut isize| {
            for c in cmds {
                match c {
                    TaskbarCommand::HoldOpenInc => *bal += 1,
                    TaskbarCommand::HoldOpenDec => *bal -= 1,
                    _ => {}
                }
            }
        };

        let c1 = state.handle_left_down(cx, cy, &layout, &entries);
        apply(&c1, &mut hold_balance);
        assert_eq!(hold_balance, 1);

        // Duplicate LeftDown on entry before LeftUp must decrement prior drag before incrementing.
        let c2 = state.handle_left_down(cx, cy, &layout, &entries);
        apply(&c2, &mut hold_balance);
        assert_eq!(hold_balance, 1);

        // Duplicate LeftDown on background must cancel active drag and drop balance back to 0.
        let c3 = state.handle_left_down(0.5, 0.5, &layout, &entries);
        apply(&c3, &mut hold_balance);
        assert_eq!(hold_balance, 0);
        assert!(!state.is_dragging());
    }

    #[test]
    fn studio_slider_drag_suppresses_noop_mouse_move_emissions() {
        let mut st = StudioInteractionState::default();
        let mut cfg = ReplacementTaskbarConfig::default();
        let mut notch = NotchConfig::default();

        // 1. Notch width slider: sub-step mouse moves that round to the same width_scale emit None.
        st.active_tab = StudioTab::Notch;
        let notch_layout = studio_layout(&st, &cfg, &notch);
        let width_slider = notch_layout
            .hit_regions
            .iter()
            .find(|r| r.id == "slider-notch-width")
            .expect("slider-notch-width")
            .clone();
        let wy = width_slider.rect.y + width_slider.rect.h * 0.5;
        let _ = st.handle_left_down(
            width_slider.rect.x + width_slider.rect.w * 0.5,
            wy,
            &mut cfg,
            &mut notch,
            &notch_layout,
        );
        let initial_scale = notch.width_scale;

        // Tiny 0.1 px movement stays on the same rounded 1% step -> suppressed.
        let (noop_act, noop_dirty) = st.handle_mouse_move(
            width_slider.rect.x + width_slider.rect.w * 0.5 + 0.1,
            wy,
            &mut cfg,
            &mut notch,
            &notch_layout,
        );
        assert!(noop_act.is_none());
        assert!(!noop_dirty);
        assert!((notch.width_scale - initial_scale).abs() < f32::EPSILON);

        // Moving to the right edge changes the rounded step -> emits notch_changed once.
        let (changed_act, changed_dirty) = st.handle_mouse_move(
            width_slider.rect.x + width_slider.rect.w,
            wy,
            &mut cfg,
            &mut notch,
            &notch_layout,
        );
        assert!(changed_dirty);
        assert!(changed_act.is_some_and(|a| a.notch_changed));
        assert!((notch.width_scale - 1.25).abs() < 0.001);

        // Repeating the same end position emits None (no redundant capture/reposition).
        let (repeat_act, repeat_dirty) = st.handle_mouse_move(
            width_slider.rect.x + width_slider.rect.w,
            wy,
            &mut cfg,
            &mut notch,
            &notch_layout,
        );
        assert!(repeat_act.is_none());
        assert!(!repeat_dirty);
        let _ = st.handle_left_up(
            width_slider.rect.x + width_slider.rect.w,
            wy,
            &mut cfg,
            &mut notch,
            &notch_layout,
        );

        // 2. Taskbar height slider: sub-step move suppresses reposition/sync_shell.
        st.active_tab = StudioTab::Dimensions;
        let dim_layout = studio_layout(&st, &cfg, &notch);
        let height_slider = dim_layout
            .hit_regions
            .iter()
            .find(|r| r.id == "slider-height")
            .expect("slider-height")
            .clone();
        let hy = height_slider.rect.y + height_slider.rect.h * 0.5;
        let _ = st.handle_left_down(
            height_slider.rect.x + height_slider.rect.w * 0.5,
            hy,
            &mut cfg,
            &mut notch,
            &dim_layout,
        );
        let (h_noop, h_dirty) = st.handle_mouse_move(
            height_slider.rect.x + height_slider.rect.w * 0.5 + 0.1,
            hy,
            &mut cfg,
            &mut notch,
            &dim_layout,
        );
        assert!(h_noop.is_none());
        assert!(!h_dirty);
    }

    #[test]
    fn issue94_hover_preview_is_sticky_focuses_selected_window_and_dismisses_on_leave() {
        use kanso_win32::DesktopWindow;
        let cfg = ReplacementTaskbarConfig::default();
        let entries = vec![TaskbarEntry {
            id: "exe:demo".to_owned(),
            label: "Demo".to_owned(),
            tooltip: "Doc 1".to_owned(),
            icon_key: "demo.exe".to_owned(),
            launch_path: None,
            windows: vec![
                DesktopWindow {
                    hwnd: 101,
                    pid: 1,
                    title: "Doc 1".to_owned(),
                    exe_path: "demo.exe".to_owned(),
                    exe_stem: "demo".to_owned(),
                    is_focused: true,
                    is_minimized: false,
                },
                DesktopWindow {
                    hwnd: 202,
                    pid: 1,
                    title: "Doc 2".to_owned(),
                    exe_path: "demo.exe".to_owned(),
                    exe_stem: "demo".to_owned(),
                    is_focused: false,
                    is_minimized: false,
                },
            ],
            is_focused: true,
            is_minimized: false,
            accent_hue: 200.0,
        }];
        let mut st = TaskbarInteractionState::default();
        let mut order = Vec::new();
        let mut entries_mut = entries.clone();
        let tel = kanso_win32::SystemMetricsSnapshot::deterministic_default();
        let base_tree = crate::bar_view::build_taskbar_tree(
            &cfg,
            &entries,
            &tel,
            None,
            None,
            true,
            1920.0,
            cfg.canvas_height_pt(),
        );
        let base_layout =
            kanso_ui::layout::compute_layout(&base_tree, 1920.0, cfg.canvas_height_pt());
        let entry_hr = base_layout
            .hit_regions
            .iter()
            .find(|r| r.id == "entry:exe:demo")
            .expect("entry hit");
        let _ = st.handle_mouse_move(
            entry_hr.rect.x + entry_hr.rect.w * 0.5,
            entry_hr.rect.y + entry_hr.rect.h * 0.5,
            &cfg,
            1920.0,
            &base_layout,
            &mut entries_mut,
            &mut order,
        );
        assert_eq!(st.active_preview_entry_id(), Some("exe:demo"));

        // Moving onto preview:202 keeps preview sticky, and clicking emits FocusWindow(202).
        let prev_tree = crate::bar_view::build_taskbar_tree_with_preview(
            &cfg,
            &entries,
            &tel,
            st.hovered_id.as_deref(),
            st.active_preview_entry_id(),
            None,
            true,
            1920.0,
            cfg.canvas_height_pt(),
        );
        let prev_layout =
            kanso_ui::layout::compute_layout(&prev_tree, 1920.0, cfg.canvas_height_pt());
        let p202 = prev_layout
            .hit_regions
            .iter()
            .find(|r| r.id == "preview:202")
            .expect("preview:202 hit");
        let px = p202.rect.x + p202.rect.w * 0.5;
        let py = p202.rect.y + p202.rect.h * 0.5;
        let _ = st.handle_mouse_move(
            px,
            py,
            &cfg,
            1920.0,
            &prev_layout,
            &mut entries_mut,
            &mut order,
        );
        assert_eq!(st.active_preview_entry_id(), Some("exe:demo"));

        let _ = st.handle_left_down(px, py, &prev_layout, &entries);
        let up_cmds = st.handle_left_up(px, py, &prev_layout, &entries);
        assert!(up_cmds.contains(&TaskbarCommand::FocusWindow(202)));
        assert_eq!(st.active_preview_entry_id(), None);

        // MouseLeave dismisses any active preview.
        st.preview_entry_id = Some("exe:demo".to_owned());
        let leave_cmds = st.handle_mouse_leave();
        assert!(leave_cmds.contains(&TaskbarCommand::MarkDirty));
        assert_eq!(st.active_preview_entry_id(), None);
    }
}

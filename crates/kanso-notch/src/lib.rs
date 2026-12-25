//! Pure Rust domain model, configuration, and morphing state machine for **Kanso Notch**
//! (NotchPixel + MacBook Dynamic Island bar).
//!
//! Zero Win32/GPU FFI so all state transitions, sizing, and fullscreen auto-hide rules are
//! deterministically unit-testable.
//!
//! ```
//! use kanso_notch::{NotchConfig, NotchController, NotchMode};
//!
//! let cfg = NotchConfig::default();
//! let mut ctrl = NotchController::new();
//! ctrl.toggle_pinned();
//! ctrl.step(&cfg, false, false, false, false, 0);
//! assert_eq!(ctrl.mode(), NotchMode::Expanded);
//! ```

/// Visual silhouette of the top-center notch overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotchStyle {
    /// Flush against the top screen bezel (`y = 0`) with deep rounded bottom corners.
    #[default]
    MacBookNotch,
    /// Detached floating pill below the top bezel (Dynamic Island / NotchPixel floating style).
    FloatingIsland,
}

impl NotchStyle {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::MacBookNotch => "MacBook Notch",
            Self::FloatingIsland => "Floating Island",
        }
    }
}

/// Surface material used for the notch body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotchSurface {
    /// Deep MacBook-style obsidian black pill with subtle crisp rim.
    Obsidian,
    /// Full HLSL Liquid Glass surface synced with the active Kanso taskbar theme & glass transparency.
    #[default]
    LiquidGlass,
}

impl NotchSurface {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Obsidian => "Obsidian",
            Self::LiquidGlass => "Liquid Glass",
        }
    }
}

/// Active morphing state of the Dynamic Notch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotchMode {
    /// Completely collapsed/hidden (disabled, top-edge taskbar active, or fullscreen app active).
    Hidden,
    /// Razor-thin, faded, 100% click-through indicator flush with the top screen edge.
    /// Never interferes with browser tabs or window titlebars.
    #[default]
    MinimalIndicator,
    /// Subtle compact top pill showing time & live status indicator (when `auto_hide` is off).
    CompactIdle,
    /// Medium compact pill showing active media track / equalizer while playing (when `auto_hide` is off).
    MediaCompact,
    /// Brief click-through HUD micro-pill (`~1.8 s`) for Volume, Mute, or Track-change feedback.
    HudPill,
    /// Full interactive NotchPixel hub with media controls, system telemetry & Quick Controls.
    Expanded,
}

/// Transient HUD notification surfaced briefly in [`NotchMode::HudPill`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotchHudEvent {
    /// Master volume or mute state changed.
    Volume { pct: u8, muted: bool },
    /// Active media track changed while resting.
    TrackChanged { title: String, artist: String },
}

/// Active slide inside the expanded Dynamic Notch hub.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotchSlide {
    /// Slide 1: Media player, equalizer, and live system telemetry (CPU / RAM / Battery).
    #[default]
    MediaHub,
    /// Slide 2: Windows `Win + A` Quick Controls grid (Wi-Fi, Bluetooth, Airplane, Night Light,
    /// Focus, Battery, Display, Project, Accessibility, Sound).
    QuickControls,
}

impl NotchSlide {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::MediaHub => "Media",
            Self::QuickControls => "Controls",
        }
    }

    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::MediaHub => Self::QuickControls,
            Self::QuickControls => Self::MediaHub,
        }
    }
}

/// Target logical dimensions `(width, height, corner_radius)` for a notch mode.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NotchDimensions {
    pub width_pt: f32,
    pub height_pt: f32,
    pub radius_pt: f32,
}

/// Snapshot of the currently active Windows media session (WinRT GSMTC).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaTrackInfo {
    pub title: String,
    pub artist: String,
    pub app_name: String,
    pub is_playing: bool,
    pub has_session: bool,
    pub has_artwork: bool,
}

impl MediaTrackInfo {
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.has_session && !self.title.trim().is_empty()
    }
}

/// User-facing configuration for **Kanso Notch** (editable live in Kanso Studio).
#[derive(Clone, Debug, PartialEq)]
pub struct NotchConfig {
    pub enabled: bool,
    /// When `true` (default), rests as a razor-thin faded, click-through top-edge indicator and
    /// pops open only when hovering the top-center screen bezel or pressing `Win + A`.
    pub auto_hide: bool,
    pub style: NotchStyle,
    pub surface: NotchSurface,
    pub show_media: bool,
    pub show_system_strip: bool,
    pub expand_on_hover: bool,
    pub enable_win_a_shortcut: bool,
    pub auto_hide_fullscreen: bool,
    pub width_scale: f32,
}

impl Default for NotchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_hide: true,
            style: NotchStyle::MacBookNotch,
            surface: NotchSurface::LiquidGlass,
            show_media: true,
            show_system_strip: true,
            expand_on_hover: true,
            enable_win_a_shortcut: true,
            auto_hide_fullscreen: true,
            width_scale: 1.0,
        }
    }
}

impl NotchConfig {
    /// Vertical offset in logical pixels from the top monitor edge.
    #[must_use]
    pub const fn top_offset_pt(&self) -> f32 {
        match self.style {
            NotchStyle::MacBookNotch => 0.0,
            NotchStyle::FloatingIsland => 8.0,
        }
    }

    /// Fixed maximum overlay canvas size `(width_pt, height_pt)` so spring morphing never
    /// requires recreating the Win32 HWND or D3D11 swapchain.
    #[must_use]
    pub fn canvas_size_pt(&self) -> (f32, f32) {
        let scale = self.width_scale.clamp(0.85, 1.25);
        ((472.0 * scale + 44.0).ceil(), 216.0)
    }

    /// Target pill dimensions for a given [`NotchMode`].
    #[must_use]
    pub fn dimensions_for(&self, mode: NotchMode) -> NotchDimensions {
        self.dimensions_for_slide(mode, NotchSlide::MediaHub)
    }

    /// Target pill dimensions for a given [`NotchMode`] and active [`NotchSlide`].
    #[must_use]
    pub fn dimensions_for_slide(&self, mode: NotchMode, slide: NotchSlide) -> NotchDimensions {
        let scale = self.width_scale.clamp(0.85, 1.25);
        match mode {
            NotchMode::Hidden => NotchDimensions {
                width_pt: 88.0 * scale,
                height_pt: 0.0,
                radius_pt: 0.0,
            },
            NotchMode::MinimalIndicator => NotchDimensions {
                width_pt: 102.0 * scale,
                height_pt: 5.0,
                radius_pt: 2.5,
            },
            NotchMode::CompactIdle => NotchDimensions {
                width_pt: 192.0 * scale,
                height_pt: 32.0,
                radius_pt: 16.0,
            },
            NotchMode::MediaCompact => NotchDimensions {
                width_pt: 288.0 * scale,
                height_pt: 36.0,
                radius_pt: 18.0,
            },
            NotchMode::HudPill => NotchDimensions {
                width_pt: 256.0 * scale,
                height_pt: 36.0,
                radius_pt: 18.0,
            },
            NotchMode::Expanded => NotchDimensions {
                width_pt: 456.0 * scale,
                height_pt: match slide {
                    NotchSlide::QuickControls => 178.0,
                    NotchSlide::MediaHub => {
                        if self.show_system_strip {
                            178.0
                        } else {
                            142.0
                        }
                    }
                },
                radius_pt: 24.0,
            },
        }
    }
}

/// Returns `true` when the physical cursor `(cx, cy)` is resting on the top-center screen bezel
/// (`y <= monitor_top + round(3 pt * scale)`, horizontally within `±92 pt` of center) — high
/// enough that normal Chrome tab switching and window controls never accidentally trigger the notch
/// while remaining consistent across 100%–250% HiDPI displays.
#[must_use]
pub fn cursor_in_notch_trigger_zone(
    cursor_px: Option<(i32, i32)>,
    monitor_left_px: i32,
    monitor_top_px: i32,
    monitor_width_px: i32,
    scale: f32,
    width_scale: f32,
) -> bool {
    let Some((cx, cy)) = cursor_px else {
        return false;
    };
    let s = scale.max(1.0);
    let half_w_px = (92.0 * width_scale.clamp(0.85, 1.25) * s).round() as i32;
    let trigger_h_px = (3.0 * s).round().clamp(3.0, 12.0) as i32;
    let center_x = monitor_left_px + monitor_width_px / 2;
    let in_top_bezel = cy >= monitor_top_px && cy <= monitor_top_px + trigger_h_px;
    let in_center_band = cx >= center_x - half_w_px && cx <= center_x + half_w_px;
    in_top_bezel && in_center_band
}

/// Returns `true` when the physical cursor `(cx, cy)` is inside the expanded notch card
/// (plus a small 12 pt grace margin so moving to buttons never prematurely collapses it).
#[must_use]
pub fn cursor_in_expanded_notch(
    cursor_px: Option<(i32, i32)>,
    monitor_left_px: i32,
    monitor_top_px: i32,
    monitor_width_px: i32,
    scale: f32,
    cfg: &NotchConfig,
) -> bool {
    let Some((cx, cy)) = cursor_px else {
        return false;
    };
    let s = scale.max(1.0);
    let exp = cfg.dimensions_for(NotchMode::Expanded);
    let pad_px = (12.0 * s).round() as i32;
    let half_w_px = ((exp.width_pt * 0.5) * s).round() as i32 + pad_px;
    let bottom_px =
        monitor_top_px + ((cfg.top_offset_pt() + exp.height_pt) * s).round() as i32 + pad_px;
    let center_x = monitor_left_px + monitor_width_px / 2;
    cx >= center_x - half_w_px
        && cx <= center_x + half_w_px
        && cy >= monitor_top_px
        && cy <= bottom_px
}

/// Deterministic hover-debounce and state-transition controller for the Dynamic Notch.
#[derive(Clone, Debug)]
pub struct NotchController {
    mode: NotchMode,
    active_slide: NotchSlide,
    active_hud: Option<(NotchHudEvent, u64)>,
    pinned_expanded: bool,
    dismiss_requested: bool,
    dismissed_while_hovered: bool,
    hover_since_ms: Option<u64>,
    leave_since_ms: Option<u64>,
}

impl Default for NotchController {
    fn default() -> Self {
        Self::new()
    }
}

impl NotchController {
    const HOVER_EXPAND_DELAY_MS: u64 = 115;
    const LEAVE_COLLAPSE_DELAY_MS: u64 = 260;
    const HUD_DURATION_MS: u64 = 1_800;

    #[must_use]
    pub const fn new() -> Self {
        Self {
            mode: NotchMode::MinimalIndicator,
            active_slide: NotchSlide::MediaHub,
            active_hud: None,
            pinned_expanded: false,
            dismiss_requested: false,
            dismissed_while_hovered: false,
            hover_since_ms: None,
            leave_since_ms: None,
        }
    }

    #[must_use]
    pub const fn mode(&self) -> NotchMode {
        self.mode
    }

    #[must_use]
    pub const fn active_slide(&self) -> NotchSlide {
        self.active_slide
    }

    #[must_use]
    pub fn active_hud(&self) -> Option<&NotchHudEvent> {
        self.active_hud.as_ref().map(|(ev, _)| ev)
    }

    /// Triggers a brief (`1.8 s`) transient HUD micro-pill when not already expanded.
    pub fn trigger_hud(&mut self, event: NotchHudEvent, now_ms: u64) {
        if self.mode == NotchMode::Expanded || self.pinned_expanded {
            return;
        }
        self.active_hud = Some((event, now_ms.saturating_add(Self::HUD_DURATION_MS)));
    }

    pub fn set_slide(&mut self, slide: NotchSlide) {
        self.active_slide = slide;
    }

    pub fn toggle_slide(&mut self) {
        self.active_slide = self.active_slide.toggle();
    }

    /// `Win + A` summon/dismiss handler:
    /// - If collapsed, pins the notch open directly onto [`NotchSlide::QuickControls`].
    /// - If expanded on [`NotchSlide::MediaHub`], switches to [`NotchSlide::QuickControls`] and pins.
    /// - If already expanded on [`NotchSlide::QuickControls`], dismisses immediately.
    pub fn toggle_quick_controls(&mut self) {
        if self.mode == NotchMode::Expanded || self.pinned_expanded {
            if self.active_slide == NotchSlide::QuickControls {
                self.collapse();
            } else {
                self.active_slide = NotchSlide::QuickControls;
                self.pinned_expanded = true;
                self.dismiss_requested = false;
                self.dismissed_while_hovered = false;
                self.hover_since_ms = None;
                self.leave_since_ms = None;
            }
        } else {
            self.active_slide = NotchSlide::QuickControls;
            self.pinned_expanded = true;
            self.dismiss_requested = false;
            self.dismissed_while_hovered = false;
            self.hover_since_ms = None;
            self.leave_since_ms = None;
        }
    }

    #[must_use]
    pub const fn is_pinned_expanded(&self) -> bool {
        self.pinned_expanded
    }

    /// Returns `true` when the controller has an active hover-expand or leave-collapse
    /// delay countdown that requires periodic stepping to complete.
    #[must_use]
    pub const fn has_pending_timer(&self) -> bool {
        self.hover_since_ms.is_some() || self.leave_since_ms.is_some() || self.active_hud.is_some()
    }

    /// Toggles expansion (click on notch surface or `Win + A` summon/dismiss).
    ///
    /// If the notch is currently expanded (whether pinned OR hover-expanded), dismisses it
    /// immediately and suppresses hover re-expansion until the pointer leaves the notch zone.
    /// Otherwise pins it open immediately.
    pub fn toggle_pinned(&mut self) {
        if self.mode == NotchMode::Expanded || self.pinned_expanded {
            self.pinned_expanded = false;
            self.dismiss_requested = true;
            self.dismissed_while_hovered = true;
        } else {
            self.pinned_expanded = true;
            self.dismiss_requested = false;
            self.dismissed_while_hovered = false;
        }
        self.hover_since_ms = None;
        self.leave_since_ms = None;
    }

    /// Collapses any active or pinned expansion immediately and suppresses hover re-expansion
    /// until the pointer leaves the notch zone.
    pub fn collapse(&mut self) {
        self.pinned_expanded = false;
        self.dismiss_requested = true;
        self.dismissed_while_hovered = true;
        self.hover_since_ms = None;
        self.leave_since_ms = None;
    }

    /// Advances the notch state machine and returns `true` if the active [`NotchMode`] changed.
    ///
    /// When `top_edge_occupied` is `true` (replacement taskbar anchored to `BarPosition::Top`),
    /// the notch yields cleanly into [`NotchMode::Hidden`] so the two `WS_EX_TOPMOST` overlays
    /// never overlap at `y = 0`.
    pub fn step(
        &mut self,
        cfg: &NotchConfig,
        hovered: bool,
        media_active: bool,
        fullscreen_active: bool,
        top_edge_occupied: bool,
        now_ms: u64,
    ) -> bool {
        let prev = self.mode;

        if !hovered {
            self.dismissed_while_hovered = false;
        }
        if let Some((_, expires_at)) = self.active_hud
            && now_ms >= expires_at
        {
            self.active_hud = None;
        }

        if !cfg.enabled || top_edge_occupied {
            self.mode = NotchMode::Hidden;
            self.active_hud = None;
            self.pinned_expanded = false;
            self.dismiss_requested = false;
            self.dismissed_while_hovered = false;
            self.hover_since_ms = None;
            self.leave_since_ms = None;
            return self.mode != prev;
        }

        if self.pinned_expanded {
            self.mode = NotchMode::Expanded;
            self.active_hud = None;
            self.dismiss_requested = false;
            self.hover_since_ms = None;
            self.leave_since_ms = None;
            return self.mode != prev;
        }

        if cfg.auto_hide_fullscreen && fullscreen_active {
            self.mode = NotchMode::Hidden;
            self.active_hud = None;
            self.dismiss_requested = false;
            self.hover_since_ms = None;
            self.leave_since_ms = None;
            return self.mode != prev;
        }

        let resting_mode = if self.active_hud.is_some() {
            NotchMode::HudPill
        } else if cfg.auto_hide {
            NotchMode::MinimalIndicator
        } else if cfg.show_media && media_active {
            NotchMode::MediaCompact
        } else {
            NotchMode::CompactIdle
        };

        if self.dismiss_requested {
            self.dismiss_requested = false;
            self.dismissed_while_hovered = hovered;
            self.mode = resting_mode;
            self.hover_since_ms = None;
            self.leave_since_ms = None;
            return self.mode != prev;
        }

        if cfg.expand_on_hover {
            if hovered {
                self.leave_since_ms = None;
                if self.dismissed_while_hovered {
                    self.mode = resting_mode;
                } else {
                    let since = *self.hover_since_ms.get_or_insert(now_ms);
                    if self.mode == NotchMode::Expanded
                        || now_ms.saturating_sub(since) >= Self::HOVER_EXPAND_DELAY_MS
                    {
                        self.mode = NotchMode::Expanded;
                    } else {
                        self.mode = resting_mode;
                    }
                }
            } else {
                self.hover_since_ms = None;
                if self.mode == NotchMode::Expanded {
                    let since = *self.leave_since_ms.get_or_insert(now_ms);
                    if now_ms.saturating_sub(since) >= Self::LEAVE_COLLAPSE_DELAY_MS {
                        self.mode = resting_mode;
                        self.leave_since_ms = None;
                    }
                } else {
                    self.mode = resting_mode;
                    self.leave_since_ms = None;
                }
            }
        } else {
            self.hover_since_ms = None;
            self.leave_since_ms = None;
            self.mode = resting_mode;
        }

        self.mode != prev
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notch_expands_on_hover_with_debounce_and_hysteresis() {
        let cfg = NotchConfig::default();
        let mut ctrl = NotchController::new();

        // Auto-hide default rests as MinimalIndicator
        assert!(!ctrl.step(&cfg, false, false, false, false, 0));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);

        // Hover starts: stays minimal during brief dwell so stray sweeps don't trigger
        assert!(!ctrl.step(&cfg, true, false, false, false, 100));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);

        // After 115 ms dwell at top edge: expands
        assert!(ctrl.step(&cfg, true, false, false, false, 230));
        assert_eq!(ctrl.mode(), NotchMode::Expanded);

        // Pointer leaves: stays expanded during grace period
        assert!(!ctrl.step(&cfg, false, false, false, false, 350));
        assert_eq!(ctrl.mode(), NotchMode::Expanded);

        // After 260 ms leave grace: collapses back to MinimalIndicator
        assert!(ctrl.step(&cfg, false, true, false, false, 650));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);
    }

    #[test]
    fn trigger_zone_scales_with_dpi_and_ignores_chrome_tab_strip_and_side_edges() {
        // 100% DPI: trigger height = 3 px
        assert!(cursor_in_notch_trigger_zone(
            Some((960, 3)),
            0,
            0,
            1920,
            1.0,
            1.0
        ));
        assert!(!cursor_in_notch_trigger_zone(
            Some((960, 4)),
            0,
            0,
            1920,
            1.0,
            1.0
        ));
        assert!(!cursor_in_notch_trigger_zone(
            Some((960, 14)),
            0,
            0,
            1920,
            1.0,
            1.0
        ));
        assert!(!cursor_in_notch_trigger_zone(
            Some((250, 0)),
            0,
            0,
            1920,
            1.0,
            1.0
        ));
        assert!(!cursor_in_notch_trigger_zone(
            Some((1900, 0)),
            0,
            0,
            1920,
            1.0,
            1.0
        ));

        // 200% HiDPI: 3 pt * 2.0 = 6 px trigger height (still well above Chrome's ~64 px tab strip)
        assert!(cursor_in_notch_trigger_zone(
            Some((1920, 6)),
            0,
            0,
            3840,
            2.0,
            1.0
        ));
        assert!(!cursor_in_notch_trigger_zone(
            Some((1920, 7)),
            0,
            0,
            3840,
            2.0,
            1.0
        ));

        // 250% HiDPI: 3 pt * 2.5 = 8 px trigger height
        assert!(cursor_in_notch_trigger_zone(
            Some((1920, 8)),
            0,
            0,
            3840,
            2.5,
            1.0
        ));
        assert!(!cursor_in_notch_trigger_zone(
            Some((1920, 9)),
            0,
            0,
            3840,
            2.5,
            1.0
        ));
    }

    #[test]
    fn toggle_pinned_and_collapse_dismiss_immediately_while_hovered_and_unhovered() {
        let cfg = NotchConfig::default();
        let mut ctrl = NotchController::new();

        // 1. Hover-expand, then toggle_pinned() -> MUST dismiss immediately (not pin!),
        //    and MUST stay dismissed while still hovered until pointer leaves.
        assert!(!ctrl.step(&cfg, true, false, false, false, 0));
        assert!(ctrl.step(&cfg, true, false, false, false, 150));
        assert_eq!(ctrl.mode(), NotchMode::Expanded);
        assert!(!ctrl.is_pinned_expanded());

        ctrl.toggle_pinned();
        assert!(ctrl.step(&cfg, true, false, false, false, 160));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);
        // Still hovered even after 500 ms -> stays dismissed until pointer leaves
        assert!(!ctrl.step(&cfg, true, false, false, false, 660));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);
        // Pointer leaves -> clears suppression; next hover expands again cleanly
        assert!(!ctrl.step(&cfg, false, false, false, false, 700));
        assert!(!ctrl.step(&cfg, true, false, false, false, 720));
        assert!(ctrl.step(&cfg, true, false, false, false, 850));
        assert_eq!(ctrl.mode(), NotchMode::Expanded);

        // 2. Collapse while hovered dismisses immediately and suppresses re-expand until leave.
        ctrl.collapse();
        assert!(ctrl.step(&cfg, true, false, false, false, 860));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);
        assert!(!ctrl.step(&cfg, true, false, false, false, 1200));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);

        // 3. Summon via Win+A while unhovered, then dismiss via Win+A while unhovered ->
        //    MUST collapse immediately on the very next step (zero 260 ms stall).
        assert!(!ctrl.step(&cfg, false, false, false, false, 1250));
        ctrl.toggle_pinned();
        assert!(ctrl.step(&cfg, false, false, false, false, 1260));
        assert_eq!(ctrl.mode(), NotchMode::Expanded);
        assert!(ctrl.is_pinned_expanded());

        ctrl.toggle_pinned();
        assert!(ctrl.step(&cfg, false, false, false, false, 1265));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);
        assert!(!ctrl.is_pinned_expanded());
    }

    #[test]
    fn notch_hides_during_fullscreen_and_yields_to_top_taskbar() {
        let cfg = NotchConfig {
            auto_hide: false,
            ..NotchConfig::default()
        };
        let mut ctrl = NotchController::new();
        assert!(ctrl.step(&cfg, false, true, false, false, 10));
        assert_eq!(ctrl.mode(), NotchMode::MediaCompact);

        // Fullscreen game/video hides notch when not explicitly pinned
        assert!(ctrl.step(&cfg, false, true, true, false, 50));
        assert_eq!(ctrl.mode(), NotchMode::Hidden);

        // Explicit Win+A toggle overrides fullscreen hide so the user can summon the notch
        ctrl.toggle_pinned();
        assert!(ctrl.step(&cfg, false, true, true, false, 75));
        assert_eq!(ctrl.mode(), NotchMode::Expanded);

        // Top-edge taskbar yields cleanly even if pinned
        assert!(ctrl.step(&cfg, false, true, false, true, 90));
        assert_eq!(ctrl.mode(), NotchMode::Hidden);
        assert!(!ctrl.is_pinned_expanded());

        // Returning taskbar to bottom restores MediaCompact
        assert!(ctrl.step(&cfg, false, true, false, false, 120));
        assert_eq!(ctrl.mode(), NotchMode::MediaCompact);
    }

    #[test]
    fn canvas_always_accommodates_expanded_dimensions_with_margin() {
        for style in [NotchStyle::MacBookNotch, NotchStyle::FloatingIsland] {
            for width_scale in [0.85, 1.0, 1.25] {
                let cfg = NotchConfig {
                    style,
                    width_scale,
                    ..NotchConfig::default()
                };
                let (cw, ch) = cfg.canvas_size_pt();
                let exp = cfg.dimensions_for(NotchMode::Expanded);
                assert!(cw > exp.width_pt + 20.0);
                assert!(ch > exp.height_pt + cfg.top_offset_pt() + 16.0);
                let exp_qc =
                    cfg.dimensions_for_slide(NotchMode::Expanded, NotchSlide::QuickControls);
                assert!(cw > exp_qc.width_pt + 20.0);
                assert!(ch > exp_qc.height_pt + cfg.top_offset_pt() + 16.0);
            }
        }
    }

    #[test]
    fn win_a_quick_controls_summons_switches_and_dismisses() {
        let cfg = NotchConfig::default();
        let mut ctrl = NotchController::new();
        assert_eq!(ctrl.active_slide(), NotchSlide::MediaHub);

        // From collapsed: Win + A opens directly to QuickControls and pins
        ctrl.toggle_quick_controls();
        assert!(ctrl.step(&cfg, false, false, false, false, 10));
        assert_eq!(ctrl.mode(), NotchMode::Expanded);
        assert_eq!(ctrl.active_slide(), NotchSlide::QuickControls);
        assert!(ctrl.is_pinned_expanded());

        // Switching to MediaHub while expanded, then pressing Win + A switches back to QuickControls
        ctrl.set_slide(NotchSlide::MediaHub);
        ctrl.toggle_quick_controls();
        assert!(!ctrl.step(&cfg, false, false, false, false, 20));
        assert_eq!(ctrl.mode(), NotchMode::Expanded);
        assert_eq!(ctrl.active_slide(), NotchSlide::QuickControls);

        // Pressing Win + A while already on QuickControls dismisses immediately
        ctrl.toggle_quick_controls();
        assert!(ctrl.step(&cfg, false, false, false, false, 30));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);
        assert!(!ctrl.is_pinned_expanded());
    }

    #[test]
    fn hud_pill_appears_for_volume_event_and_auto_retracts_after_timeout() {
        let cfg = NotchConfig::default();
        let mut ctrl = NotchController::new();

        ctrl.trigger_hud(
            NotchHudEvent::Volume {
                pct: 64,
                muted: false,
            },
            1000,
        );
        assert!(ctrl.has_pending_timer());
        assert!(ctrl.step(&cfg, false, false, false, false, 1010));
        assert_eq!(ctrl.mode(), NotchMode::HudPill);

        // Still visible at +1500 ms
        assert!(!ctrl.step(&cfg, false, false, false, false, 2500));
        assert_eq!(ctrl.mode(), NotchMode::HudPill);

        // Auto-retracts cleanly at +1800 ms and clears pending timer (0% idle CPU)
        assert!(ctrl.step(&cfg, false, false, false, false, 2800));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);
        assert!(!ctrl.has_pending_timer());
    }
}

//! Windows 11 Replacement Taskbar domain model for **Kanso**.
//!
//! Defines layout modes ([`BarLayout`]: Split Islands, Floating Dock, Full Bar),
//! themes ([`BarTheme`]), Liquid/Frozen Glass optical materials ([`GlassStyle`], [`GlassParams`]),
//! positioning ([`BarPosition`]), configuration ([`ReplacementTaskbarConfig`]),
//! and live pinned + running window merging ([`merge_taskbar_entries`]).
//!
//! ```
//! use kanso_taskbar::{BarLayout, ReplacementTaskbarConfig};
//!
//! let cfg = ReplacementTaskbarConfig::default();
//! assert_eq!(cfg.layout, BarLayout::SplitIslands);
//! assert!(cfg.effective_margin() > 0.0);
//! ```

use kanso_core::RgbaColor;
use kanso_win32::{DesktopWindow, MonitorGeometry, PinnedShortcut};

/// Visual structure of the replacement taskbar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BarLayout {
    /// Signature Seelen-style 3-island layout: Start/Search left pill, centered App Dock, right System/Clock pill.
    #[default]
    SplitIslands,
    /// Single centered floating dock pill containing Start, Apps, System telemetry & Clock.
    FloatingDock,
    /// Sleek edge-to-edge full-width taskbar with optical glass sheen.
    FullBar,
}

impl BarLayout {
    pub const ALL: [Self; 3] = [Self::SplitIslands, Self::FloatingDock, Self::FullBar];

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::SplitIslands => "split-islands",
            Self::FloatingDock => "floating-dock",
            Self::FullBar => "full-bar",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::SplitIslands => "Split Islands",
            Self::FloatingDock => "Floating Dock",
            Self::FullBar => "Full Bar",
        }
    }
}

/// Screen edge where the replacement taskbar sits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BarPosition {
    #[default]
    Bottom,
    Top,
}

impl BarPosition {
    pub const ALL: [Self; 2] = [Self::Bottom, Self::Top];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bottom => "Bottom",
            Self::Top => "Top",
        }
    }
}

/// Optical material preset driving Kanso's D3D11 HLSL Liquid Glass shader (`GlassParams`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GlassStyle {
    /// Curved refractive bevel (`n = 1.5`), subtle dispersion, bright sky Fresnel rim, balanced frost.
    #[default]
    LiquidGlass,
    /// Heavy Kawase frosted diffusion (`92%` frost), gentle soft rim, frosted Arctic glass feel.
    FrozenGlass,
    /// Unfrosted ultra-clear lens with pronounced chromatic prism dispersion & curved bevel magnification.
    CrystalPrism,
    /// Deep smoked obsidian glass with calm rim and higher tint legibility.
    SmokedGlass,
}

/// Physical optical parameters mapped to Kanso's HLSL Liquid Glass shader (`GlassAppearance`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlassParams {
    pub bevel_pt: f32,
    pub depth_pt: f32,
    pub dispersion: f32,
    pub magnification: f32,
    pub frost: f32,
    pub rim: f32,
    pub tint_amount: f32,
}

impl GlassStyle {
    pub const ALL: [Self; 4] = [
        Self::LiquidGlass,
        Self::FrozenGlass,
        Self::CrystalPrism,
        Self::SmokedGlass,
    ];

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::LiquidGlass => "glass-liquid",
            Self::FrozenGlass => "glass-frozen",
            Self::CrystalPrism => "glass-prism",
            Self::SmokedGlass => "glass-smoked",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::LiquidGlass => "Liquid Glass",
            Self::FrozenGlass => "Frozen Glass",
            Self::CrystalPrism => "Crystal Prism",
            Self::SmokedGlass => "Smoked",
        }
    }

    #[must_use]
    pub const fn defaults(self) -> GlassParams {
        match self {
            Self::LiquidGlass => GlassParams {
                bevel_pt: 11.0,
                depth_pt: 10.0,
                dispersion: 0.14,
                magnification: 1.02,
                frost: 0.46,
                rim: 0.86,
                tint_amount: 0.14,
            },
            Self::FrozenGlass => GlassParams {
                bevel_pt: 8.0,
                depth_pt: 6.0,
                dispersion: 0.04,
                magnification: 1.01,
                frost: 0.90,
                rim: 0.68,
                tint_amount: 0.22,
            },
            Self::CrystalPrism => GlassParams {
                bevel_pt: 13.0,
                depth_pt: 14.0,
                dispersion: 0.24,
                magnification: 1.035,
                frost: 0.14,
                rim: 1.08,
                tint_amount: 0.08,
            },
            Self::SmokedGlass => GlassParams {
                bevel_pt: 6.5,
                depth_pt: 4.5,
                dispersion: 0.02,
                magnification: 1.00,
                frost: 0.74,
                rim: 0.48,
                tint_amount: 0.40,
            },
        }
    }
}

/// Visual color palette for the replacement taskbar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BarTheme {
    #[default]
    ObsidianGlass,
    MidnightFrost,
    EmeraldCarbon,
    DaylightGlass,
}

/// Resolved RGBA tokens for a [`BarTheme`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BarThemePalette {
    pub dark: bool,
    pub surface: RgbaColor,
    pub glass_tint: RgbaColor,
    pub border: RgbaColor,
    pub chip_bg: RgbaColor,
    pub active_chip_bg: RgbaColor,
    pub text: RgbaColor,
    pub text_muted: RgbaColor,
    pub accent_hue: f32,
}

impl BarTheme {
    pub const ALL: [Self; 4] = [
        Self::ObsidianGlass,
        Self::MidnightFrost,
        Self::EmeraldCarbon,
        Self::DaylightGlass,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ObsidianGlass => "Obsidian",
            Self::MidnightFrost => "Frost Blue",
            Self::EmeraldCarbon => "Emerald",
            Self::DaylightGlass => "Daylight",
        }
    }

    #[must_use]
    pub const fn palette(self) -> BarThemePalette {
        match self {
            Self::ObsidianGlass => BarThemePalette {
                dark: true,
                surface: RgbaColor::new(18, 20, 26, 36),
                glass_tint: RgbaColor::rgb(175, 188, 212),
                border: RgbaColor::new(255, 255, 255, 28),
                chip_bg: RgbaColor::new(255, 255, 255, 16),
                active_chip_bg: RgbaColor::new(255, 255, 255, 30),
                text: RgbaColor::new(248, 250, 255, 255),
                text_muted: RgbaColor::new(188, 198, 216, 230),
                accent_hue: 205.0,
            },
            Self::MidnightFrost => BarThemePalette {
                dark: true,
                surface: RgbaColor::new(14, 24, 44, 42),
                glass_tint: RgbaColor::rgb(155, 195, 245),
                border: RgbaColor::new(186, 224, 255, 38),
                chip_bg: RgbaColor::new(200, 232, 255, 18),
                active_chip_bg: RgbaColor::new(147, 197, 253, 38),
                text: RgbaColor::new(246, 251, 255, 255),
                text_muted: RgbaColor::new(184, 212, 242, 235),
                accent_hue: 222.0,
            },
            Self::EmeraldCarbon => BarThemePalette {
                dark: true,
                surface: RgbaColor::new(10, 28, 24, 42),
                glass_tint: RgbaColor::rgb(155, 222, 198),
                border: RgbaColor::new(167, 243, 208, 34),
                chip_bg: RgbaColor::new(180, 245, 220, 16),
                active_chip_bg: RgbaColor::new(110, 231, 183, 34),
                text: RgbaColor::new(242, 253, 248, 255),
                text_muted: RgbaColor::new(176, 224, 206, 235),
                accent_hue: 162.0,
            },
            Self::DaylightGlass => BarThemePalette {
                dark: false,
                surface: RgbaColor::new(252, 253, 255, 120),
                glass_tint: RgbaColor::rgb(252, 253, 255),
                border: RgbaColor::new(255, 255, 255, 165),
                chip_bg: RgbaColor::new(15, 23, 42, 14),
                active_chip_bg: RgbaColor::new(15, 23, 42, 24),
                text: RgbaColor::new(15, 20, 32, 255),
                text_muted: RgbaColor::new(52, 62, 82, 235),
                accent_hue: 220.0,
            },
        }
    }
}

/// Headroom above/below the bar inside the overlay canvas so hover tooltip pills never clip.
pub const TOOLTIP_HEADROOM_PT: f32 = 40.0;

/// Declarative configuration for the Replacement Taskbar.
#[derive(Clone, Debug, PartialEq)]
pub struct ReplacementTaskbarConfig {
    pub layout: BarLayout,
    pub position: BarPosition,
    pub theme: BarTheme,
    pub glass_style: GlassStyle,
    /// Glass frost intensity (`0.0..=1.0`, `0.36` = Liquid Glass, `0.92` = Frozen Glass).
    pub glass_frost: f32,
    /// Optical refraction & specular rim intensity (`0.0..=1.0`).
    pub glass_refraction: f32,
    /// Height of the visible taskbar pills/bar (`44.0..=60.0` pt).
    pub bar_height: f32,
    /// Distance from screen edges (`0.0..=16.0` pt; forced to `0.0` in [`BarLayout::FullBar`]).
    pub margin: f32,
    /// Corner radius of pills (`8.0..=24.0` pt; clamped to `0.0` in [`BarLayout::FullBar`]).
    pub corner_radius: f32,
    /// Whether to hide the native Windows `Shell_TrayWnd` while our replacement taskbar is active.
    pub hide_native_taskbar: bool,
    /// Whether to reserve desktop work area (`SPI_SETWORKAREA`) in memory so maximized windows sit cleanly beside the bar.
    pub reserve_work_area: bool,
    /// Whether to show live CPU/RAM metrics in the right system cluster.
    pub show_system_metrics: bool,
    /// Whether to include pinned Windows shortcuts alongside running apps.
    pub show_pinned_apps: bool,
    /// Whether to also hide secondary monitor native taskbars (`Shell_SecondaryTrayWnd`).
    pub include_secondary_monitors: bool,
    /// Whether global `Win + 1`..`Win + 0` (and `Win + Shift + 1..0`) shortcuts control this taskbar.
    pub enable_win_number_shortcuts: bool,
    /// Whether clicking the Search pill opens Kanso Quick Search (`true`) or native Windows Search (`false`).
    pub use_kanso_search: bool,
    /// Whether global `Alt + Space` summons or dismisses Kanso Quick Search.
    pub enable_alt_space_search: bool,
    /// When `true`, excludes heavy developer/build cache folders (`target`, `.venv`, `__pycache__`, etc.)
    /// from unprivileged Quick Search crawls to shrink RAM and disk footprint.
    pub search_exclude_dev_caches: bool,
    /// Optional idle timeout in seconds (`0` = stay hot in RAM; e.g. `300` = unload index 5 min after close).
    pub search_idle_hibernate_secs: u32,
    /// Whether the taskbar automatically slides out of view until the cursor approaches its edge.
    pub auto_hide: bool,
    /// Excludes the taskbar from Windows screenshots and screen captures (`WDA_EXCLUDEFROMCAPTURE`)
    /// while enabling live continuous desktop refraction (`true`), or keeps the taskbar visible
    /// in screenshots (`WDA_NONE`) while pausing continuous backdrop re-capture to prevent feedback (`false`).
    pub hide_in_screenshots: bool,
}

impl Default for ReplacementTaskbarConfig {
    fn default() -> Self {
        let style = GlassStyle::LiquidGlass;
        let def = style.defaults();
        Self {
            layout: BarLayout::SplitIslands,
            position: BarPosition::Bottom,
            theme: BarTheme::ObsidianGlass,
            glass_style: style,
            glass_frost: def.frost,
            glass_refraction: 0.58,
            bar_height: 52.0,
            margin: 10.0,
            corner_radius: 17.0,
            hide_native_taskbar: true,
            reserve_work_area: true,
            show_system_metrics: true,
            show_pinned_apps: true,
            include_secondary_monitors: false,
            enable_win_number_shortcuts: true,
            use_kanso_search: true,
            enable_alt_space_search: true,
            search_exclude_dev_caches: false,
            search_idle_hibernate_secs: 0,
            auto_hide: false,
            hide_in_screenshots: true,
        }
    }
}

impl ReplacementTaskbarConfig {
    /// Switches [`Self::glass_style`] and updates [`Self::glass_frost`] & [`Self::glass_refraction`] to that preset.
    pub fn select_glass_style(&mut self, style: GlassStyle) {
        self.glass_style = style;
        let def = style.defaults();
        self.glass_frost = def.frost;
        self.glass_refraction = match style {
            GlassStyle::LiquidGlass => 0.58,
            GlassStyle::FrozenGlass => 0.40,
            GlassStyle::CrystalPrism => 0.82,
            GlassStyle::SmokedGlass => 0.25,
        };
    }

    /// Computes final [`GlassParams`] values blending preset defaults with user frost & refraction sliders.
    #[must_use]
    pub fn resolved_glass_params(&self) -> GlassParams {
        let base = self.glass_style.defaults();
        let ref_scale = 0.35 + self.glass_refraction.clamp(0.0, 1.0) * 0.90;
        let frost = self.glass_frost.clamp(0.0, 1.0);
        GlassParams {
            bevel_pt: (base.bevel_pt * ref_scale).clamp(4.0, 18.0),
            depth_pt: (base.depth_pt * ref_scale).clamp(2.0, 18.0),
            dispersion: (base.dispersion * ref_scale).clamp(0.0, 0.30),
            magnification: 1.0 + (base.magnification - 1.0) * ref_scale,
            frost,
            rim: (base.rim * (0.45 + self.glass_refraction.clamp(0.0, 1.0) * 0.65))
                .clamp(0.25, 1.40),
            tint_amount: if self.theme == BarTheme::DaylightGlass {
                (base.tint_amount + 0.18).clamp(0.32, 0.60)
            } else {
                base.tint_amount
            },
        }
    }

    #[must_use]
    pub fn effective_margin(&self) -> f32 {
        match self.layout {
            BarLayout::FullBar => 0.0,
            BarLayout::SplitIslands | BarLayout::FloatingDock => self.margin.clamp(0.0, 16.0),
        }
    }

    #[must_use]
    pub fn effective_radius(&self) -> f32 {
        match self.layout {
            BarLayout::FullBar => 0.0,
            BarLayout::SplitIslands | BarLayout::FloatingDock => {
                let max_radius = (self.bar_height.clamp(42.0, 64.0) / 2.0).max(6.0);
                self.corner_radius.clamp(6.0, max_radius)
            }
        }
    }

    /// Logical height reserved along the screen edge (`bar_height + effective_margin`).
    #[must_use]
    pub fn reserved_height_pt(&self) -> f32 {
        self.bar_height.clamp(42.0, 64.0) + self.effective_margin()
    }

    /// Total logical height of the transparent overlay surface including hover tooltip headroom.
    #[must_use]
    pub fn canvas_height_pt(&self) -> f32 {
        self.reserved_height_pt() + TOOLTIP_HEADROOM_PT
    }

    /// Whether desktop work-area reservation should currently be active (`auto_hide` gives windows full screen).
    #[must_use]
    pub const fn effective_reserve_work_area(&self) -> bool {
        self.reserve_work_area && !self.auto_hide
    }
}

/// Edge trigger strip thickness (in logical points) that wakes the hidden floating taskbar.
pub const AUTO_HIDE_REVEAL_ZONE_PT: f32 = 4.0;
/// Extra hysteresis margin (in logical points) above/below the visible bar while open so tooltips
/// and cursor overshoot do not trigger premature hiding.
pub const AUTO_HIDE_KEEP_OPEN_PAD_PT: f32 = 10.0;
/// Grace delay (ms) after leaving the keep-open zone before sliding the taskbar away.
pub const AUTO_HIDE_DELAY_MS: u64 = 220;

/// Transition emitted by [`AutoHideController::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoHideTransition {
    Unchanged,
    Reveal,
    Hide,
}

/// Pure hysteresis proximity controller for auto-hide floating taskbar reveal and collapse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoHideController {
    is_revealed: bool,
    leave_since_ms: Option<u64>,
    hide_delay_ms: u64,
}

impl AutoHideController {
    /// Creates a new controller with initial visibility (`true` when auto-hide is disabled).
    #[must_use]
    pub const fn new(initially_revealed: bool) -> Self {
        Self {
            is_revealed: initially_revealed,
            leave_since_ms: None,
            hide_delay_ms: AUTO_HIDE_DELAY_MS,
        }
    }

    /// Returns whether the taskbar should currently be revealed.
    #[must_use]
    pub const fn is_revealed(&self) -> bool {
        self.is_revealed
    }

    /// Advances the controller state for the current pointer position and timestamp (`now_ms`).
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        enabled: bool,
        position: BarPosition,
        cursor_px: Option<(i32, i32)>,
        monitor: MonitorGeometry,
        bar_reserved_pt: f32,
        hold_open: bool,
        now_ms: u64,
    ) -> AutoHideTransition {
        if !enabled {
            self.leave_since_ms = None;
            if !self.is_revealed {
                self.is_revealed = true;
                return AutoHideTransition::Reveal;
            }
            return AutoHideTransition::Unchanged;
        }

        let reveal_px = (AUTO_HIDE_REVEAL_ZONE_PT * monitor.scale).round().max(4.0) as i32;
        let keep_px = ((bar_reserved_pt + AUTO_HIDE_KEEP_OPEN_PAD_PT) * monitor.scale)
            .round()
            .max(reveal_px as f32) as i32;

        let (in_reveal_zone, in_keep_open_zone) = match cursor_px {
            Some((cx, cy)) => {
                let in_x = cx >= monitor.left_px && cx < monitor.left_px + monitor.width_px;
                let edge_dist_px = match position {
                    BarPosition::Bottom => (monitor.top_px + monitor.height_px - 1) - cy,
                    BarPosition::Top => cy - monitor.top_px,
                };
                // Allow slight negative overshoot (-reveal_px) so pushing the pointer hard under
                // the bottom/top monitor edge reliably wakes and keeps the taskbar open.
                let valid = in_x && edge_dist_px >= -reveal_px;
                (
                    valid && edge_dist_px <= reveal_px,
                    valid && edge_dist_px <= keep_px,
                )
            }
            None => (false, false),
        };

        if !self.is_revealed {
            if hold_open || in_reveal_zone {
                self.is_revealed = true;
                self.leave_since_ms = None;
                return AutoHideTransition::Reveal;
            }
            return AutoHideTransition::Unchanged;
        }

        if hold_open || in_keep_open_zone {
            self.leave_since_ms = None;
            return AutoHideTransition::Unchanged;
        }

        let since = *self.leave_since_ms.get_or_insert(now_ms);
        if now_ms.saturating_sub(since) >= self.hide_delay_ms {
            self.is_revealed = false;
            self.leave_since_ms = None;
            AutoHideTransition::Hide
        } else {
            AutoHideTransition::Unchanged
        }
    }
}

/// Active burst capture cadence (125 Hz) while scrolling or switching windows.
pub const BACKDROP_ACTIVE_SLEEP_MS: u64 = 8;
/// Coast cadence (60 Hz) right after motion stops so momentum scrolling stays silky.
pub const BACKDROP_COAST_SLEEP_MS: u64 = 16;
/// Calm idle polling interval once the desktop background settles.
pub const BACKDROP_IDLE_SLEEP_MS: u64 = 48;
/// How long `BarGlassCompositor::animating()` stays active after a backdrop pixel change.
pub const BACKDROP_COMPOSITOR_HOLD_MS: u64 = 280;

/// Adaptive cadence controller ramping backdrop captures between 125 Hz motion bursts and calm 0% GPU idle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackdropPacer {
    last_change_ms: u64,
    last_fg_hwnd: isize,
}

impl BackdropPacer {
    /// Creates a new pacer initialized at `now_ms`.
    #[must_use]
    pub const fn new(now_ms: u64) -> Self {
        Self {
            last_change_ms: now_ms,
            last_fg_hwnd: 0,
        }
    }

    /// Marks desktop activity (changed backdrop pixels or window switch) at `now_ms`.
    pub fn record_activity(&mut self, now_ms: u64, fg_hwnd: isize) {
        self.last_change_ms = now_ms;
        self.last_fg_hwnd = fg_hwnd;
    }

    /// Returns `true` and updates stored foreground handle when active window focus changed.
    pub fn fg_changed(&mut self, fg_hwnd: isize) -> bool {
        if fg_hwnd != self.last_fg_hwnd {
            self.last_fg_hwnd = fg_hwnd;
            true
        } else {
            false
        }
    }

    /// Optimal sleep interval (ms) before the next capture attempt.
    #[must_use]
    pub const fn next_sleep_ms(&self, now_ms: u64) -> u64 {
        let elapsed = now_ms.saturating_sub(self.last_change_ms);
        if elapsed < 120 {
            BACKDROP_ACTIVE_SLEEP_MS
        } else if elapsed < 350 {
            BACKDROP_COAST_SLEEP_MS
        } else {
            BACKDROP_IDLE_SLEEP_MS
        }
    }

    /// Returns `true` while the overlay compositor should keep ticking the glass shader without UI rebuilds.
    #[must_use]
    pub const fn should_animate_compositor(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.last_change_ms) < BACKDROP_COMPOSITOR_HOLD_MS
    }
}

/// Merged pinned shortcut + live running window group rendered as a single taskbar icon tile.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskbarEntry {
    pub id: String,
    pub label: String,
    pub tooltip: String,
    pub icon_key: String,
    pub launch_path: Option<String>,
    pub windows: Vec<DesktopWindow>,
    pub is_focused: bool,
    pub is_minimized: bool,
    pub accent_hue: f32,
}

fn deterministic_hue(seed: &str) -> f32 {
    let mut hash: u32 = 2166136261;
    for b in seed.bytes() {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(16777619);
    }
    ((hash % 12) as f32 * 30.0 + 195.0) % 360.0
}

fn normalize_exe_stem(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_owned()
}

fn is_launcher_stub_stem(stem: &str) -> bool {
    matches!(
        stem,
        "update" | "squirrel" | "launcher" | "rundll32" | "cmd" | "powershell" | "pwsh"
    )
}

fn effective_window_stem(win: &DesktopWindow) -> String {
    let stem = normalize_exe_stem(&win.exe_stem);
    if !stem.is_empty() {
        return stem;
    }
    std::path::Path::new(&win.exe_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(normalize_exe_stem)
        .unwrap_or_default()
}

fn normalize_words(raw: &str) -> Vec<String> {
    raw.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn shortcut_matches_window(pinned: &PinnedShortcut, win: &DesktopWindow) -> bool {
    // Exact AppUserModelID match (UWP/Store apps and Chromium/Edge PWAs).
    if let (Some(pa), Some(wa)) = (pinned.app_id.as_deref(), win.app_id.as_deref()) {
        let pa = pa.trim();
        let wa = wa.trim();
        if !pa.is_empty() && !wa.is_empty() {
            return pa.eq_ignore_ascii_case(wa);
        }
    }

    let win_stem = effective_window_stem(win);
    let pname = pinned.name.trim().to_ascii_lowercase();

    // When the window's executable cannot be queried (protected/elevated process), fall back
    // to exact window title or `" - <App Name>"` suffix matching.
    if win_stem.is_empty() {
        if pname.is_empty() {
            return false;
        }
        let title_lower = win.title.trim().to_ascii_lowercase();
        if title_lower == pname {
            return true;
        }
        return title_lower.ends_with(&format!(" - {pname}"));
    }

    // When the `.lnk` specifies an explicit target executable stem, trust it instead of falling
    // through to substring heuristics (prevents false merges like `obs.exe` -> "Obsidian").
    // Exception: generic Squirrel/Electron launcher stubs (`Update.exe`, etc.) and legacy DOS 8.3
    // short aliases (`antigr~1`) fall through to word-sequence name matching.
    if let Some(ref raw_target) = pinned.target_exe_stem {
        let target_stem = normalize_exe_stem(raw_target);
        if !target_stem.is_empty() {
            if target_stem == win_stem {
                return true;
            }
            if matches!(target_stem.as_str(), "wt" | "windowsterminal")
                && matches!(win_stem.as_str(), "wt" | "windowsterminal")
            {
                return true;
            }
            if !is_launcher_stub_stem(&target_stem)
                && !kanso_win32::windows::is_dos_short_stem(&target_stem)
            {
                return false;
            }
        }
    }

    if pname.contains("file explorer") && win_stem == "explorer" {
        return true;
    }
    if pname.contains("terminal") && matches!(win_stem.as_str(), "windowsterminal" | "wt") {
        return true;
    }
    if pname.contains("microsoft edge") && win_stem == "msedge" {
        return true;
    }
    if pname.contains("visual studio code") && win_stem == "code" {
        return true;
    }
    if pname == win_stem {
        return true;
    }

    // Require exact contiguous whole-word token match (handles `"Antigravity IDE"` <->
    // `"antigravity ide"` and `"Sublime Text"` <-> `"sublime_text"` while preventing false
    // substring merges like `"obs"` in `"obsidian"` or `"go"` in `"google chrome"`).
    let pname_words = normalize_words(&pname);
    let win_words = normalize_words(&win_stem);
    if win_words.is_empty() || pname_words.is_empty() || win_words.len() > pname_words.len() {
        return false;
    }
    pname_words
        .windows(win_words.len())
        .any(|w| w == win_words.as_slice())
}

/// Merges Windows pinned taskbar shortcuts with live open desktop windows into unified taskbar entries.
#[must_use]
pub fn merge_taskbar_entries(
    pinned: &[PinnedShortcut],
    windows: &[DesktopWindow],
    show_pinned: bool,
) -> Vec<TaskbarEntry> {
    let mut entries = Vec::new();
    let mut used = vec![false; windows.len()];

    if show_pinned {
        let mut pin_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for p in pinned {
            let mut matched = Vec::new();
            for (wi, win) in windows.iter().enumerate() {
                if !used[wi] && shortcut_matches_window(p, win) {
                    used[wi] = true;
                    matched.push(win.clone());
                }
            }
            // Keep per-entry window ordering deterministic regardless of EnumWindows Z-order so
            // multi-window cycling visits every window instead of ping-ponging the top two.
            matched.sort_unstable_by_key(|w| w.hwnd);
            let is_focused = matched.iter().any(|w| w.is_focused);
            let is_minimized = !matched.is_empty() && matched.iter().all(|w| w.is_minimized);
            let tooltip = matched
                .iter()
                .find(|w| w.is_focused)
                .or_else(|| matched.first())
                .map(|w| w.title.clone())
                .unwrap_or_else(|| p.name.clone());
            // Keep pinned entries anchored to their `.lnk` icon key so launching an app never
            // swaps away a custom shortcut icon or causes a brief fallback-badge flash.
            let icon_key = if !p.lnk_path.is_empty() {
                p.lnk_path.clone()
            } else {
                matched
                    .first()
                    .map(|w| w.exe_path.clone())
                    .unwrap_or_default()
            };

            let base_id = format!("pin:{}", p.name.to_ascii_lowercase());
            let count = pin_counts.entry(base_id.clone()).or_insert(0);
            *count += 1;
            let id = if *count == 1 {
                base_id
            } else {
                format!("{base_id}#{count}")
            };

            entries.push(TaskbarEntry {
                id,
                label: p.name.clone(),
                tooltip,
                icon_key,
                launch_path: Some(p.lnk_path.clone()),
                windows: matched,
                is_focused,
                is_minimized,
                accent_hue: deterministic_hue(&p.name),
            });
        }
    }

    let mut group_index: std::collections::HashMap<String, usize> =
        std::collections::HashMap::with_capacity(windows.len());
    let mut groups: Vec<(String, Vec<DesktopWindow>)> = Vec::new();

    for (wi, win) in windows.iter().enumerate() {
        if used[wi] {
            continue;
        }
        let stem = effective_window_stem(win);
        let aumid_opt = win
            .app_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let is_generic = kanso_win32::is_generic_host_stem(&stem);
        let group_key = if stem == "kanso-daemon" {
            format!("exe:{stem}")
        } else if is_generic && let Some(aumid) = aumid_opt {
            format!("aumid:{}", aumid.to_ascii_lowercase())
        } else if is_generic {
            if win.pid > 0 {
                format!("pid:{}", win.pid)
            } else {
                format!("hwnd:{}", win.hwnd)
            }
        } else if !stem.is_empty() {
            format!("exe:{stem}")
        } else if win.pid > 0 {
            format!("pid:{}", win.pid)
        } else {
            format!("hwnd:{}", win.hwnd)
        };
        if let Some(&pos) = group_index.get(&group_key) {
            groups[pos].1.push(win.clone());
        } else {
            let pos = groups.len();
            group_index.insert(group_key.clone(), pos);
            groups.push((group_key, vec![win.clone()]));
        }
    }

    // Keep unpinned group order and intra-group window order deterministic regardless of
    // EnumWindows Z-order so Alt-Tab never shuffles taskbar tiles or breaks cycling.
    groups.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    for (key, mut wins) in groups {
        wins.sort_unstable_by_key(|w| w.hwnd);
        let primary = &wins[0];
        let is_focused = wins.iter().any(|w| w.is_focused);
        let is_minimized = wins.iter().all(|w| w.is_minimized);
        let primary_stem = effective_window_stem(primary);
        let primary_aumid = primary
            .app_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let primary_generic = kanso_win32::is_generic_host_stem(&primary_stem);
        let label = if primary_stem == "kanso-daemon" {
            if !primary.title.is_empty() {
                primary.title.clone()
            } else {
                "Kanso Studio".to_owned()
            }
        } else if primary_generic && !primary.title.trim().is_empty() {
            primary.title.trim().to_owned()
        } else if !primary_stem.is_empty() {
            let mut chars = primary_stem.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => primary.title.clone(),
            }
        } else {
            primary.title.clone()
        };
        let tooltip = wins
            .iter()
            .find(|w| w.is_focused)
            .unwrap_or(primary)
            .title
            .clone();
        let icon_key = if primary_stem == "kanso-daemon" {
            "kanso-studio".to_owned()
        } else if let Some(aumid) = primary_aumid
            && (kanso_win32::is_windows_apps_exe(&primary.exe_path)
                || primary_generic
                || primary.exe_path.trim().is_empty())
        {
            format!("aumid:{aumid}")
        } else if primary_generic {
            format!("hwnd:{}", primary.hwnd)
        } else if !primary.exe_path.is_empty() {
            primary.exe_path.clone()
        } else {
            format!("hwnd:{}", primary.hwnd)
        };

        entries.push(TaskbarEntry {
            id: key.clone(),
            label,
            tooltip,
            icon_key,
            launch_path: None,
            windows: wins,
            is_focused,
            is_minimized,
            accent_hue: deterministic_hue(&key),
        });
    }

    entries
}

/// Preserves prior appearance order for unpinned entries so opening a new unpinned app appends
/// it to the end instead of alphabetically shuffling existing unpinned taskbar tiles.
pub fn stabilize_unpinned_order(entries: &mut [TaskbarEntry], previous_ids: &[String]) {
    if previous_ids.is_empty() || entries.len() < 2 {
        return;
    }
    let mut prev_rank: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::with_capacity(previous_ids.len());
    for (idx, id) in previous_ids.iter().enumerate() {
        prev_rank.entry(id.as_str()).or_insert(idx);
    }
    entries.sort_by_key(|e| {
        if e.id.starts_with("pin:") {
            (0u8, 0usize)
        } else if let Some(&idx) = prev_rank.get(e.id.as_str()) {
            (1u8, idx)
        } else {
            (2u8, 0usize)
        }
    });
}

/// Filters a session icon order down to durable pinned entries (`pin:*`) for disk persistence
/// so ephemeral unpinned `exe:*` / `pid:*` / `hwnd:*` entries never pollute `taskbar_order.txt`.
#[must_use]
pub fn filter_persisted_pin_order(order: &[String]) -> Vec<String> {
    order
        .iter()
        .filter(|id| id.starts_with("pin:"))
        .cloned()
        .collect()
}

/// Applies a persisted icon order list (`entry.id` strings) stably to `entries`.
///
/// Entries present in `custom_order` appear first in that order; when pinned entries are present,
/// newly pinned entries remain in the pinned zone ahead of unpinned entries even if older
/// ephemeral unpinned IDs existed in `custom_order`.
pub fn apply_custom_order(entries: &mut [TaskbarEntry], custom_order: &[String]) {
    if custom_order.is_empty() || entries.len() < 2 {
        return;
    }

    let mut rank: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::with_capacity(custom_order.len());
    for (idx, id) in custom_order.iter().enumerate() {
        rank.entry(id.as_str()).or_insert(idx);
    }

    let has_pins = entries.iter().any(|e| e.id.starts_with("pin:"));
    if has_pins {
        entries.sort_by_key(|e| {
            let is_pin = e.id.starts_with("pin:");
            match (is_pin, rank.get(e.id.as_str()).copied()) {
                (true, Some(r)) => (0u8, r),
                (true, None) => (1u8, 0usize),
                (false, Some(r)) => (2u8, r),
                (false, None) => (3u8, 0usize),
            }
        });
    } else {
        // Stable sort in-place: ordered entries come first by rank; unseen entries keep natural order.
        entries.sort_by_key(|e| rank.get(e.id.as_str()).copied().unwrap_or(usize::MAX));
    }
}

/// Moves an entry from `from_idx` to `to_idx` and snapshots the resulting full ID sequence into `custom_order`.
///
/// Returns `true` if `entries` changed order.
pub fn reorder_entry(
    entries: &mut Vec<TaskbarEntry>,
    custom_order: &mut Vec<String>,
    from_idx: usize,
    to_idx: usize,
) -> bool {
    if from_idx >= entries.len() || to_idx >= entries.len() || from_idx == to_idx {
        return false;
    }

    let item = entries.remove(from_idx);
    entries.insert(to_idx, item);

    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(entries.len() + custom_order.len());
    let mut next_order: Vec<String> = Vec::with_capacity(entries.len() + custom_order.len());
    for e in entries.iter() {
        if seen.insert(e.id.clone()) {
            next_order.push(e.id.clone());
        }
    }
    for id in custom_order.iter() {
        if seen.insert(id.clone()) {
            next_order.push(id.clone());
        }
    }
    next_order.truncate(MAX_ORDER_ENTRIES);
    *custom_order = next_order;
    true
}

/// Local user data path where Kanso saves icon order (never touches the Windows Registry).
#[must_use]
pub fn custom_order_file_path() -> std::path::PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        if !local_app_data.trim().is_empty() {
            return std::path::PathBuf::from(local_app_data)
                .join("Kanso")
                .join("taskbar_order.txt");
        }
    }
    std::env::temp_dir().join("Kanso").join("taskbar_order.txt")
}

/// Legacy user data path (`%LOCALAPPDATA%\LappyTools\taskbar_order.txt`) checked for transparent migration.
#[must_use]
pub fn legacy_custom_order_file_path() -> std::path::PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        if !local_app_data.trim().is_empty() {
            return std::path::PathBuf::from(local_app_data)
                .join("LappyTools")
                .join("taskbar_order.txt");
        }
    }
    std::env::temp_dir()
        .join("LappyTools")
        .join("taskbar_order.txt")
}

/// Maximum bytes read from `taskbar_order.txt` (256 KiB) to prevent unbounded startup allocation.
const MAX_ORDER_FILE_BYTES: u64 = 256 * 1024;
/// Maximum distinct persisted entries loaded or kept in `taskbar_order.txt`.
const MAX_ORDER_ENTRIES: usize = 512;

fn parse_order_lines(contents: &str) -> Vec<String> {
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for line in contents.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if seen.insert(line) {
            out.push(line.to_owned());
            if out.len() >= MAX_ORDER_ENTRIES {
                break;
            }
        }
    }
    out
}

fn read_order_file_bounded(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(MAX_ORDER_FILE_BYTES).read_to_end(&mut buf)?;
    if buf.len() == MAX_ORDER_FILE_BYTES as usize
        && let Some(pos) = buf.iter().rposition(|&b| b == b'\n')
    {
        buf.truncate(pos + 1);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn try_write_order_to_path(path: &std::path::Path, order: &[String]) -> std::io::Result<()> {
    use std::io::{ErrorKind, Write};
    use std::sync::atomic::{AtomicU64, Ordering};

    static ORDER_TMP_NONCE: AtomicU64 = AtomicU64::new(0);

    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;

    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut bounded: Vec<&str> = Vec::with_capacity(order.len().min(MAX_ORDER_ENTRIES));
    for raw in order {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed) {
            bounded.push(trimmed);
            if bounded.len() >= MAX_ORDER_ENTRIES {
                break;
            }
        }
    }
    let body = if bounded.is_empty() {
        String::new()
    } else {
        let mut s = bounded.join("\n");
        s.push('\n');
        s
    };

    // Write exclusively (`create_new(true)`) to a unique sibling temp file, fsync, and atomically
    // rename over `path` so a crash mid-write never truncates or follows a pre-existing symlink.
    let pid = std::process::id();
    let mut last_err = None;
    for _ in 0..8 {
        let nonce = ORDER_TMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let tmp_path = parent.join(format!(".taskbar_order_{pid}_{ts}_{nonce}.tmp"));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        };

        let write_res = (|| -> std::io::Result<()> {
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp_path, path)?;
            Ok(())
        })();
        if write_res.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        return write_res;
    }

    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            ErrorKind::AlreadyExists,
            "failed to allocate unique temp file for taskbar_order.txt",
        )
    }))
}

fn write_order_to_path(path: &std::path::Path, order: &[String]) {
    let _ = try_write_order_to_path(path, order);
}

/// Loads saved taskbar entry IDs from `primary`, transparently migrating from `legacy` if
/// `primary` does not yet exist so existing `LappyTools` users never lose their saved icon order.
#[must_use]
pub fn load_custom_order_from_paths(
    primary: &std::path::Path,
    legacy: &std::path::Path,
) -> Vec<String> {
    if let Ok(contents) = read_order_file_bounded(primary) {
        return parse_order_lines(&contents);
    }
    if let Ok(contents) = read_order_file_bounded(legacy) {
        let migrated = parse_order_lines(&contents);
        if !migrated.is_empty() {
            write_order_to_path(primary, &migrated);
        }
        return migrated;
    }
    Vec::new()
}

/// Loads saved taskbar entry IDs from `%LOCALAPPDATA%\Kanso\taskbar_order.txt`,
/// migrating automatically from `%LOCALAPPDATA%\LappyTools\taskbar_order.txt` if present.
#[must_use]
pub fn load_custom_order() -> Vec<String> {
    load_custom_order_from_paths(&custom_order_file_path(), &legacy_custom_order_file_path())
}

/// Persists taskbar entry IDs to `%LOCALAPPDATA%\Kanso\taskbar_order.txt`.
pub fn save_custom_order(order: &[String]) {
    write_order_to_path(&custom_order_file_path(), order);
}

/// Action resolved when activating a taskbar entry via click or `Win + 1..0` shortcut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryAction {
    Focus(isize),
    FocusOrToggle(isize),
    Launch(String),
    None,
}

/// Resolves what activating `entry` should do, matching Windows 11 taskbar click and `Win + <num>` semantics.
#[must_use]
pub fn resolve_entry_activation(entry: &TaskbarEntry, new_instance: bool) -> EntryAction {
    if new_instance {
        if let Some(path) = &entry.launch_path {
            if !path.is_empty() {
                return EntryAction::Launch(path.clone());
            }
        }
        if let Some(first) = entry.windows.first() {
            if !first.exe_path.is_empty() {
                return EntryAction::Launch(first.exe_path.clone());
            }
        }
        return EntryAction::None;
    }

    match entry.windows.len() {
        0 => entry
            .launch_path
            .as_ref()
            .filter(|p| !p.is_empty())
            .map_or(EntryAction::None, |p| EntryAction::Launch(p.clone())),
        1 => EntryAction::FocusOrToggle(entry.windows[0].hwnd),
        _ => {
            if let Some(pos) = entry.windows.iter().position(|w| w.is_focused) {
                let next = (pos + 1) % entry.windows.len();
                EntryAction::Focus(entry.windows[next].hwnd)
            } else if let Some(restored) = entry.windows.iter().find(|w| !w.is_minimized) {
                EntryAction::Focus(restored.hwnd)
            } else {
                EntryAction::Focus(entry.windows[0].hwnd)
            }
        }
    }
}

/// Returns the human-readable shortcut badge (`"Win+1"`..`"Win+0"`) for the first 10 slots.
#[must_use]
pub const fn shortcut_label_for_index(idx: usize) -> Option<&'static str> {
    match idx {
        0 => Some("Win+1"),
        1 => Some("Win+2"),
        2 => Some("Win+3"),
        3 => Some("Win+4"),
        4 => Some("Win+5"),
        5 => Some("Win+6"),
        6 => Some("Win+7"),
        7 => Some("Win+8"),
        8 => Some("Win+9"),
        9 => Some("Win+0"),
        _ => None,
    }
}

/// Deterministic preview entries shown in Settings preview and `--snap` headless renders.
#[must_use]
pub fn sample_taskbar_entries() -> Vec<TaskbarEntry> {
    let mk_win =
        |hwnd: isize, title: &str, stem: &str, focused: bool, minimized: bool| DesktopWindow {
            hwnd,
            pid: 1000 + hwnd as u32,
            title: title.to_owned(),
            exe_path: String::new(),
            exe_stem: stem.to_owned(),
            app_id: None,
            is_focused: focused,
            is_minimized: minimized,
        };

    vec![
        TaskbarEntry {
            id: "sample-explorer".into(),
            label: "Files".into(),
            tooltip: "File Explorer · C:\\Projects\\kanso".into(),
            icon_key: "sample-explorer".into(),
            launch_path: None,
            windows: vec![mk_win(1, "File Explorer", "explorer", false, false)],
            is_focused: false,
            is_minimized: false,
            accent_hue: 45.0,
        },
        TaskbarEntry {
            id: "sample-zen".into(),
            label: "Zen".into(),
            tooltip: "Zen Browser — GitHub · anomalyco/rune".into(),
            icon_key: "sample-zen".into(),
            launch_path: None,
            windows: vec![
                mk_win(2, "Zen Browser", "zen", true, false),
                mk_win(22, "Docs", "zen", false, false),
            ],
            is_focused: true,
            is_minimized: false,
            accent_hue: 215.0,
        },
        TaskbarEntry {
            id: "sample-code".into(),
            label: "IDE".into(),
            tooltip: "Antigravity IDE — Kanso".into(),
            icon_key: "sample-code".into(),
            launch_path: None,
            windows: vec![mk_win(3, "Antigravity IDE", "antigravity", false, false)],
            is_focused: false,
            is_minimized: false,
            accent_hue: 265.0,
        },
        TaskbarEntry {
            id: "sample-terminal".into(),
            label: "Term".into(),
            tooltip: "Windows Terminal (PowerShell)".into(),
            icon_key: "sample-terminal".into(),
            launch_path: None,
            windows: vec![mk_win(
                4,
                "Windows Terminal",
                "windowsterminal",
                false,
                true,
            )],
            is_focused: false,
            is_minimized: true,
            accent_hue: 165.0,
        },
        TaskbarEntry {
            id: "sample-music".into(),
            label: "Music".into(),
            tooltip: "Spotify (Pinned)".into(),
            icon_key: "sample-music".into(),
            launch_path: Some("Spotify.lnk".into()),
            windows: Vec::new(),
            is_focused: false,
            is_minimized: false,
            accent_hue: 145.0,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_pinned_shortcuts_and_open_windows_cleanly() {
        let pinned = vec![
            PinnedShortcut {
                name: "File Explorer".into(),
                lnk_path: "Explorer.lnk".into(),
                target_exe_stem: Some("explorer".into()),
                app_id: None,
            },
            PinnedShortcut {
                name: "Terminal".into(),
                lnk_path: "Terminal.lnk".into(),
                target_exe_stem: Some("wt".into()),
                app_id: None,
            },
        ];
        let windows = vec![
            DesktopWindow {
                hwnd: 10,
                pid: 100,
                title: "Documents".into(),
                exe_path: "C:\\Windows\\explorer.exe".into(),
                exe_stem: "explorer".into(),
                app_id: None,
                is_focused: false,
                is_minimized: false,
            },
            DesktopWindow {
                hwnd: 20,
                pid: 200,
                title: "Zen Browser".into(),
                exe_path: "C:\\Program Files\\Zen\\zen.exe".into(),
                exe_stem: "zen".into(),
                app_id: None,
                is_focused: true,
                is_minimized: false,
            },
        ];

        let merged = merge_taskbar_entries(&pinned, &windows, true);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].windows.len(), 1);
        assert_eq!(merged[0].tooltip, "Documents");
        assert!(merged[1].windows.is_empty());
        assert_eq!(merged[2].label, "Zen");
        assert!(merged[2].is_focused);

        let running_only = merge_taskbar_entries(&pinned, &windows, false);
        assert_eq!(running_only.len(), 2);
    }

    #[test]
    fn full_bar_forces_zero_margin_and_radius() {
        let mut cfg = ReplacementTaskbarConfig::default();
        assert_eq!(cfg.effective_margin(), 10.0);
        cfg.layout = BarLayout::FullBar;
        assert_eq!(cfg.effective_margin(), 0.0);
        assert_eq!(cfg.effective_radius(), 0.0);
    }

    #[test]
    fn glass_presets_adjust_frost_and_refraction() {
        let mut cfg = ReplacementTaskbarConfig::default();
        assert_eq!(cfg.glass_style, GlassStyle::LiquidGlass);
        let liq = cfg.resolved_glass_params();

        cfg.select_glass_style(GlassStyle::FrozenGlass);
        let frozen = cfg.resolved_glass_params();
        assert!(frozen.frost > liq.frost);

        cfg.select_glass_style(GlassStyle::CrystalPrism);
        let prism = cfg.resolved_glass_params();
        assert!(prism.dispersion > frozen.dispersion);
        assert!(prism.bevel_pt > frozen.bevel_pt);
    }

    #[test]
    fn custom_order_reorders_and_preserves_new_apps() {
        let mut entries = sample_taskbar_entries();
        let mut order = vec!["sample-code".to_owned(), "sample-explorer".to_owned()];
        apply_custom_order(&mut entries, &order);
        assert_eq!(entries[0].id, "sample-code");
        assert_eq!(entries[1].id, "sample-explorer");
        assert_eq!(entries[2].id, "sample-zen");

        assert!(reorder_entry(&mut entries, &mut order, 0, 2));
        assert_eq!(entries[0].id, "sample-explorer");
        assert_eq!(entries[1].id, "sample-zen");
        assert_eq!(entries[2].id, "sample-code");
        assert_eq!(order[0], "sample-explorer");
        assert_eq!(order[1], "sample-zen");
        assert_eq!(order[2], "sample-code");
        assert!(!reorder_entry(&mut entries, &mut order, 1, 1));
    }

    #[test]
    fn resolve_entry_activation_handles_single_group_and_pinned() {
        let entries = sample_taskbar_entries();
        // Single window -> FocusOrToggle
        assert_eq!(
            resolve_entry_activation(&entries[0], false),
            EntryAction::FocusOrToggle(1)
        );
        // Multi-window with focused first -> cycles to second hwnd (22)
        assert_eq!(
            resolve_entry_activation(&entries[1], false),
            EntryAction::Focus(22)
        );
        // Pinned only -> launches shortcut
        assert_eq!(
            resolve_entry_activation(&entries[4], false),
            EntryAction::Launch("Spotify.lnk".to_owned())
        );
        // New instance on pinned -> launches shortcut
        assert_eq!(
            resolve_entry_activation(&entries[4], true),
            EntryAction::Launch("Spotify.lnk".to_owned())
        );
        // Shortcut badges
        assert_eq!(shortcut_label_for_index(0), Some("Win+1"));
        assert_eq!(shortcut_label_for_index(9), Some("Win+0"));
        assert_eq!(shortcut_label_for_index(10), None);
    }

    #[test]
    fn auto_hide_reveals_at_edge_holds_with_hysteresis_and_hides_after_delay() {
        let mon = MonitorGeometry {
            left_px: 0,
            top_px: 0,
            width_pt: 1920.0,
            height_pt: 1080.0,
            scale: 1.0,
            width_px: 1920,
            height_px: 1080,
        };
        let mut ctrl = AutoHideController::new(false);
        assert!(!ctrl.is_revealed());

        // Far from bottom edge stays hidden.
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Bottom,
                Some((500, 600)),
                mon,
                58.0,
                false,
                100
            ),
            AutoHideTransition::Unchanged
        );

        // Pushing to the bottom edge (1077 or slightly under at 1080) reveals immediately.
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Bottom,
                Some((500, 1080)),
                mon,
                58.0,
                false,
                150
            ),
            AutoHideTransition::Reveal
        );
        assert!(ctrl.is_revealed());

        // Moving up within bar + hysteresis padding (1079 - 1015 = 64 <= 68) stays revealed.
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Bottom,
                Some((500, 1015)),
                mon,
                58.0,
                false,
                200
            ),
            AutoHideTransition::Unchanged
        );

        // Leaving keep-open zone starts the hide timer without hiding immediately (< 220 ms).
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Bottom,
                Some((500, 700)),
                mon,
                58.0,
                false,
                300
            ),
            AutoHideTransition::Unchanged
        );
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Bottom,
                Some((500, 700)),
                mon,
                58.0,
                false,
                450
            ),
            AutoHideTransition::Unchanged
        );

        // Re-entering keep-open zone cancels the pending timer.
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Bottom,
                Some((500, 1030)),
                mon,
                58.0,
                false,
                500
            ),
            AutoHideTransition::Unchanged
        );
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Bottom,
                Some((500, 700)),
                mon,
                58.0,
                false,
                600
            ),
            AutoHideTransition::Unchanged
        );

        // Reaching delay threshold while hold_open=true keeps it open.
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Bottom,
                Some((500, 700)),
                mon,
                58.0,
                true,
                900
            ),
            AutoHideTransition::Unchanged
        );

        // Releasing hold_open starts fresh delay, then hides cleanly once 220 ms elapsed.
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Bottom,
                Some((500, 700)),
                mon,
                58.0,
                false,
                950
            ),
            AutoHideTransition::Unchanged
        );
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Bottom,
                Some((500, 700)),
                mon,
                58.0,
                false,
                1170
            ),
            AutoHideTransition::Hide
        );
        assert!(!ctrl.is_revealed());

        // Top edge reveal also works and disabling auto-hide forces reveal.
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Top,
                Some((500, 2)),
                mon,
                58.0,
                false,
                1200
            ),
            AutoHideTransition::Reveal
        );
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Top,
                Some((500, 700)),
                mon,
                58.0,
                false,
                1250
            ),
            AutoHideTransition::Unchanged
        );
        assert_eq!(
            ctrl.step(
                true,
                BarPosition::Top,
                Some((500, 700)),
                mon,
                58.0,
                false,
                1470
            ),
            AutoHideTransition::Hide
        );
        assert_eq!(
            ctrl.step(
                false,
                BarPosition::Top,
                Some((500, 700)),
                mon,
                58.0,
                false,
                1500
            ),
            AutoHideTransition::Reveal
        );
    }

    #[test]
    fn auto_hide_disables_effective_work_area_reservation() {
        let mut cfg = ReplacementTaskbarConfig::default();
        assert!(cfg.effective_reserve_work_area());
        cfg.auto_hide = true;
        assert!(!cfg.effective_reserve_work_area());
        cfg.auto_hide = false;
        cfg.reserve_work_area = false;
        assert!(!cfg.effective_reserve_work_area());
    }

    #[test]
    fn backdrop_pacer_ramps_from_120hz_burst_to_calm_idle_and_wakes_on_fg_change() {
        let mut pacer = BackdropPacer::new(1000);
        assert_eq!(pacer.next_sleep_ms(1050), BACKDROP_ACTIVE_SLEEP_MS);
        assert!(pacer.should_animate_compositor(1050));

        assert_eq!(pacer.next_sleep_ms(1200), BACKDROP_COAST_SLEEP_MS);
        assert!(pacer.should_animate_compositor(1200));

        assert_eq!(pacer.next_sleep_ms(1400), BACKDROP_IDLE_SLEEP_MS);
        assert!(!pacer.should_animate_compositor(1400));

        assert!(pacer.fg_changed(42));
        assert!(!pacer.fg_changed(42));
        pacer.record_activity(1500, 42);
        assert_eq!(pacer.next_sleep_ms(1520), BACKDROP_ACTIVE_SLEEP_MS);
        assert!(pacer.should_animate_compositor(1520));
    }

    #[test]
    fn glass_style_optical_invariants_hold_for_all_presets() {
        for style in GlassStyle::ALL {
            let def = style.defaults();
            assert!(
                def.rim <= 1.45 && def.rim > 0.0,
                "{:?} rim out of luxury bounds: {}",
                style,
                def.rim
            );
            assert!(
                def.tint_amount <= 0.45 && def.tint_amount >= 0.0,
                "{:?} tint_amount out of bounds: {}",
                style,
                def.tint_amount
            );
            assert!(def.bevel_pt > 0.0 && def.depth_pt > 0.0);
            assert!(def.frost >= 0.0 && def.frost <= 1.0);

            for theme in BarTheme::ALL {
                let mut cfg = ReplacementTaskbarConfig {
                    theme,
                    ..ReplacementTaskbarConfig::default()
                };
                cfg.select_glass_style(style);
                let resolved = cfg.resolved_glass_params();
                assert!(resolved.rim <= 1.45 && resolved.rim >= 0.25);
                assert!(resolved.bevel_pt >= 4.0 && resolved.bevel_pt <= 18.0);
                assert!(resolved.depth_pt >= 2.0 && resolved.depth_pt <= 18.0);
            }
        }
    }

    #[test]
    fn default_config_preserves_safety_and_ergonomics() {
        let cfg = ReplacementTaskbarConfig::default();
        assert!(cfg.hide_native_taskbar);
        assert!(cfg.reserve_work_area);
        assert!(cfg.hide_in_screenshots);
        assert!(cfg.enable_win_number_shortcuts);
        assert!(!cfg.auto_hide);
        assert!(cfg.reserved_height_pt() > 0.0);
        assert!(cfg.canvas_height_pt() > cfg.reserved_height_pt());
    }

    #[test]
    fn load_custom_order_migrates_legacy_lappytools_file() {
        let base =
            std::env::temp_dir().join(format!("kanso-order-migration-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let primary = base.join("Kanso").join("taskbar_order.txt");
        let legacy = base.join("LappyTools").join("taskbar_order.txt");

        write_order_to_path(&legacy, &["pin:zen".to_owned(), "exe:code".to_owned()]);
        assert!(!primary.exists());

        // First load migrates legacy order into primary Kanso path.
        let loaded = load_custom_order_from_paths(&primary, &legacy);
        assert_eq!(loaded, vec!["pin:zen".to_owned(), "exe:code".to_owned()]);
        assert!(primary.exists());

        // Subsequent changes to primary take precedence over legacy.
        write_order_to_path(&primary, &["exe:terminal".to_owned()]);
        let reloaded = load_custom_order_from_paths(&primary, &legacy);
        assert_eq!(reloaded, vec!["exe:terminal".to_owned()]);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn merges_kanso_studio_window_with_clean_label_and_focus_action() {
        let studio_hwnd = 0x1234_isize;
        let windows = vec![DesktopWindow {
            hwnd: studio_hwnd,
            pid: 4242,
            title: "Kanso Studio".into(),
            exe_path: "C:\\Program Files\\Kanso\\kanso-daemon.exe".into(),
            exe_stem: "kanso-daemon".into(),
            app_id: None,
            is_focused: false,
            is_minimized: false,
        }];

        let merged = merge_taskbar_entries(&[], &windows, false);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "exe:kanso-daemon");
        assert_eq!(merged[0].label, "Kanso Studio");
        assert_eq!(merged[0].tooltip, "Kanso Studio");
        assert_eq!(merged[0].icon_key, "kanso-studio");
        assert_eq!(
            resolve_entry_activation(&merged[0], false),
            EntryAction::FocusOrToggle(studio_hwnd)
        );
    }

    #[test]
    fn issue49_effective_radius_shortcut_matching_and_atomic_order_write() {
        // 1. `effective_radius()` must never panic when `bar_height < 12.0` (or negative/zero).
        for bad_h in [-10.0, 0.0, 4.0, 11.9] {
            let mut cfg = ReplacementTaskbarConfig::default();
            cfg.bar_height = bad_h;
            cfg.corner_radius = 18.0;
            let r = cfg.effective_radius();
            assert!(
                (6.0..=32.0).contains(&r),
                "unexpected radius {r} for bar_height={bad_h}"
            );
        }

        // 2. `shortcut_matches_window`: reject false substring merges (`obs` -> "Obsidian",
        //    `go` -> "Google Chrome") and respect explicit target_exe_stem mismatches & case-insensitivity.
        let obsidian = PinnedShortcut {
            name: "Obsidian".to_owned(),
            lnk_path: "C:\\Obsidian.lnk".to_owned(),
            target_exe_stem: Some("Obsidian".to_owned()),
            app_id: None,
        };
        let obs_win = DesktopWindow {
            hwnd: 1,
            pid: 1,
            title: "OBS Studio".to_owned(),
            exe_path: "C:\\obs.exe".to_owned(),
            exe_stem: "obs".to_owned(),
            app_id: None,
            is_focused: false,
            is_minimized: false,
        };
        assert!(!shortcut_matches_window(&obsidian, &obs_win));

        let chrome_no_target = PinnedShortcut {
            name: "Google Chrome".to_owned(),
            lnk_path: "C:\\Chrome.lnk".to_owned(),
            target_exe_stem: None,
            app_id: None,
        };
        let go_win = DesktopWindow {
            hwnd: 2,
            pid: 2,
            title: "Go Tool".to_owned(),
            exe_path: "C:\\go.exe".to_owned(),
            exe_stem: "go".to_owned(),
            app_id: None,
            is_focused: false,
            is_minimized: false,
        };
        assert!(!shortcut_matches_window(&chrome_no_target, &go_win));

        // Case-insensitive match when target_exe_stem matches exe_stem.
        let obsidian_win = DesktopWindow {
            hwnd: 3,
            pid: 3,
            title: "Vault - Obsidian".to_owned(),
            exe_path: "C:\\Obsidian.exe".to_owned(),
            exe_stem: "obsidian".to_owned(),
            app_id: None,
            is_focused: false,
            is_minimized: false,
        };
        assert!(shortcut_matches_window(&obsidian, &obsidian_win));

        // 3. Atomic order write leaves no leftover temp files and overwrites cleanly.
        let dir = std::env::temp_dir().join(format!("kanso-order-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("taskbar_order.txt");
        try_write_order_to_path(&path, &["pin:a".to_owned(), "exe:b".to_owned()])
            .expect("atomic write 1");
        try_write_order_to_path(&path, &["exe:c".to_owned()]).expect("atomic write 2");
        assert_eq!(
            load_custom_order_from_paths(&path, &dir.join("none.txt")),
            vec!["exe:c".to_owned()]
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "atomic write must leave zero .tmp files"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue93_order_persistence_bounds_size_deduplicates_and_uses_unique_tmp() {
        struct TempDirGuard(std::path::PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir_path =
            std::env::temp_dir().join(format!("kanso-order-bounds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_path);
        std::fs::create_dir_all(&dir_path).expect("mkdir");
        let dir = TempDirGuard(dir_path);
        let order_path = dir.0.join("taskbar_order.txt");
        let none_path = dir.0.join("missing.txt");

        // 1. Deduplicates preserving first-seen order and caps at MAX_ORDER_ENTRIES (512).
        let mut lines = vec![
            "pin:first".to_owned(),
            "exe:dup".to_owned(),
            "pin:first".to_owned(),
        ];
        for i in 0..600 {
            lines.push(format!("exe:app-{i}"));
        }
        lines.push("exe:dup".to_owned());
        std::fs::write(&order_path, lines.join("\n")).expect("write dup/excess order file");
        let loaded = load_custom_order_from_paths(&order_path, &none_path);
        assert_eq!(loaded.len(), MAX_ORDER_ENTRIES);
        assert_eq!(loaded[0], "pin:first");
        assert_eq!(loaded[1], "exe:dup");
        assert_eq!(loaded[2], "exe:app-0");
        let unique: std::collections::HashSet<&str> = loaded.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), MAX_ORDER_ENTRIES);

        // 2. Oversized > 300 KiB file is bounded to 256 KiB and drops any partial final line.
        let mut huge = String::new();
        for i in 0..400 {
            huge.push_str(&format!("exe:item-{i:04}-{}\n", "x".repeat(800)));
        }
        assert!(huge.len() > 300 * 1024);
        std::fs::write(&order_path, &huge).expect("write oversized order file");
        let huge_loaded = load_custom_order_from_paths(&order_path, &none_path);
        assert!(!huge_loaded.is_empty());
        assert!(huge_loaded.len() <= MAX_ORDER_ENTRIES);
        assert!(
            huge_loaded.iter().all(|s| s.ends_with(&"x".repeat(800))),
            "truncated partial line at 256 KiB boundary must be dropped"
        );

        // 3. Repeated exclusive writes succeed cleanly and leave zero `.tmp` leftovers.
        let sample = vec!["pin:a".to_owned(), "pin:a".to_owned(), "exe:b".to_owned()];
        for _ in 0..10 {
            try_write_order_to_path(&order_path, &sample).expect("exclusive temp write");
        }
        assert_eq!(
            load_custom_order_from_paths(&order_path, &none_path),
            vec!["pin:a".to_owned(), "exe:b".to_owned()]
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "must leave zero .tmp files");
    }

    #[test]
    fn persisted_order_stores_only_entry_ids_never_window_titles() {
        struct TempDirGuard(std::path::PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir_path =
            std::env::temp_dir().join(format!("kanso-order-privacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_path);
        std::fs::create_dir_all(&dir_path).expect("mkdir");
        let dir = TempDirGuard(dir_path);
        let order_path = dir.0.join("taskbar_order.txt");
        let none_path = dir.0.join("legacy.txt");

        let pins = vec![PinnedShortcut {
            name: "Browser".to_owned(),
            lnk_path: "C:\\Users\\Alice\\Desktop\\PrivateBrowser.lnk".to_owned(),
            target_exe_stem: Some("browser".to_owned()),
            app_id: None,
        }];
        let wins = vec![DesktopWindow {
            hwnd: 42,
            pid: 9001,
            title: "TOP_SECRET_BANK_STATEMENT.pdf - Browser".to_owned(),
            exe_path: "C:\\Users\\Alice\\Apps\\browser.exe".to_owned(),
            exe_stem: "browser".to_owned(),
            app_id: None,
            is_focused: true,
            is_minimized: false,
        }];
        let merged = merge_taskbar_entries(&pins, &wins, true);
        let ids: Vec<String> = merged.iter().map(|e| e.id.clone()).collect();
        try_write_order_to_path(&order_path, &ids).expect("write order ids");

        let raw = std::fs::read_to_string(&order_path).expect("read order file");
        assert!(!raw.contains("TOP_SECRET_BANK_STATEMENT"));
        assert!(!raw.contains("Alice"));
        assert!(!raw.contains("Desktop"));
        assert_eq!(
            load_custom_order_from_paths(&order_path, &none_path),
            vec!["pin:browser".to_owned()]
        );
    }

    #[test]
    fn issue95_groups_same_app_windows_across_case_launcher_stubs_and_pid_fallback() {
        // 1. Mixed-case / whitespace / `.exe`-suffixed stems collapse to one entry.
        let mixed_case = vec![
            DesktopWindow {
                hwnd: 10,
                pid: 100,
                title: "Window A".to_owned(),
                exe_path: "C:\\Apps\\Antigravity.exe".to_owned(),
                exe_stem: "Antigravity".to_owned(),
                app_id: None,
                is_focused: true,
                is_minimized: false,
            },
            DesktopWindow {
                hwnd: 20,
                pid: 101,
                title: "Window B".to_owned(),
                exe_path: "C:\\Apps\\antigravity.exe".to_owned(),
                exe_stem: "antigravity".to_owned(),
                app_id: None,
                is_focused: false,
                is_minimized: false,
            },
            DesktopWindow {
                hwnd: 30,
                pid: 102,
                title: "Window C".to_owned(),
                exe_path: "C:\\Apps\\Antigravity.exe".to_owned(),
                exe_stem: " ANTIGRAVITY.EXE ".to_owned(),
                app_id: None,
                is_focused: false,
                is_minimized: true,
            },
        ];
        let grouped = merge_taskbar_entries(&[], &mixed_case, false);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].id, "exe:antigravity");
        assert_eq!(grouped[0].windows.len(), 3);
        assert!(grouped[0].is_focused);
        assert!(!grouped[0].is_minimized);

        // 2. Squirrel/Electron `Update.exe` launcher pin absorbs real spawned app windows.
        let stub_pin = vec![PinnedShortcut {
            name: "Antigravity".to_owned(),
            lnk_path: "C:\\Pins\\Antigravity.lnk".to_owned(),
            target_exe_stem: Some("Update".to_owned()),
            app_id: None,
        }];
        let pinned_merged = merge_taskbar_entries(&stub_pin, &mixed_case, true);
        assert_eq!(pinned_merged.len(), 1);
        assert_eq!(pinned_merged[0].id, "pin:antigravity");
        assert_eq!(pinned_merged[0].windows.len(), 3);

        // 3. Empty exe_stem falls back to exe_path stem, then pid, grouping safely.
        let fallback_wins = vec![
            DesktopWindow {
                hwnd: 1,
                pid: 555,
                title: "First".to_owned(),
                exe_path: "C:\\Apps\\MyTool.exe".to_owned(),
                exe_stem: String::new(),
                app_id: None,
                is_focused: false,
                is_minimized: false,
            },
            DesktopWindow {
                hwnd: 2,
                pid: 556,
                title: "Second".to_owned(),
                exe_path: "C:\\Apps\\mytool.exe".to_owned(),
                exe_stem: String::new(),
                app_id: None,
                is_focused: false,
                is_minimized: false,
            },
            DesktopWindow {
                hwnd: 3,
                pid: 999,
                title: "Protected A".to_owned(),
                exe_path: String::new(),
                exe_stem: String::new(),
                app_id: None,
                is_focused: false,
                is_minimized: false,
            },
            DesktopWindow {
                hwnd: 4,
                pid: 999,
                title: "Protected B".to_owned(),
                exe_path: String::new(),
                exe_stem: String::new(),
                app_id: None,
                is_focused: false,
                is_minimized: false,
            },
        ];
        let fb_grouped = merge_taskbar_entries(&[], &fallback_wins, false);
        assert_eq!(fb_grouped.len(), 2);
        assert_eq!(fb_grouped[0].id, "exe:mytool");
        assert_eq!(fb_grouped[0].windows.len(), 2);
        assert_eq!(fb_grouped[1].id, "pid:999");
        assert_eq!(fb_grouped[1].windows.len(), 2);
    }

    #[test]
    fn matches_multi_word_stems_aumids_and_stabilizes_unpinned_order() {
        // 1. Multi-word & punctuated executable names match without substring false positives.
        let cases = [
            ("Antigravity IDE", None, "antigravity ide", true),
            ("Antigravity IDE", Some("antigr~1"), "antigravity ide", true),
            (
                "Antigravity IDE",
                Some("antigravity ide"),
                "antigravity ide",
                true,
            ),
            ("Sublime Text", None, "sublime_text", true),
            ("Notepad++", None, "notepad++", true),
            ("Microsoft Edge", None, "msedge", true),
            ("Visual Studio Code", None, "code", true),
            ("Obsidian", None, "obs", false),
            ("Google Chrome", None, "go", false),
        ];
        for (name, target, win_stem, expected) in cases {
            let p = PinnedShortcut {
                name: name.to_owned(),
                lnk_path: format!("C:\\Pins\\{name}.lnk"),
                target_exe_stem: target.map(str::to_owned),
                app_id: None,
            };
            let w = DesktopWindow {
                hwnd: 1,
                pid: 100,
                title: name.to_owned(),
                exe_path: format!("C:\\Apps\\{win_stem}.exe"),
                exe_stem: win_stem.to_owned(),
                app_id: None,
                is_focused: false,
                is_minimized: false,
            };
            assert_eq!(
                shortcut_matches_window(&p, &w),
                expected,
                "name={name} target={target:?} win_stem={win_stem}"
            );
        }

        // 2. Distinct AUMIDs never collide even with identical exe_stem ("chrome").
        let pwa_a = PinnedShortcut {
            name: "Mail PWA".to_owned(),
            lnk_path: "C:\\Pins\\Mail.lnk".to_owned(),
            target_exe_stem: Some("chrome".to_owned()),
            app_id: Some("Chrome._crx_mail".to_owned()),
        };
        let pwa_b = PinnedShortcut {
            name: "Docs PWA".to_owned(),
            lnk_path: "C:\\Pins\\Docs.lnk".to_owned(),
            target_exe_stem: Some("chrome".to_owned()),
            app_id: Some("Chrome._crx_docs".to_owned()),
        };
        let win_b = DesktopWindow {
            hwnd: 55,
            pid: 555,
            title: "Docs".to_owned(),
            exe_path: "C:\\Program Files\\Chrome\\chrome.exe".to_owned(),
            exe_stem: "chrome".to_owned(),
            app_id: Some("Chrome._crx_docs".to_owned()),
            is_focused: false,
            is_minimized: false,
        };
        assert!(!shortcut_matches_window(&pwa_a, &win_b));
        assert!(shortcut_matches_window(&pwa_b, &win_b));

        // 3. Pinned entry keeps its `.lnk` icon_key when running.
        let merged = merge_taskbar_entries(&[pwa_b], &[win_b], true);
        assert_eq!(merged[0].icon_key, "C:\\Pins\\Docs.lnk");
        assert_eq!(merged[0].windows.len(), 1);

        // 4. Empty-stem window retains stable `pid:<pid>` ID across 1 vs 2 windows.
        let elevated_one = vec![DesktopWindow {
            hwnd: 7,
            pid: 777,
            title: "Task Manager".to_owned(),
            exe_path: String::new(),
            exe_stem: String::new(),
            app_id: None,
            is_focused: false,
            is_minimized: false,
        }];
        let mut elevated_two = elevated_one.clone();
        elevated_two.push(DesktopWindow {
            hwnd: 8,
            pid: 777,
            title: "Task Manager 2".to_owned(),
            ..elevated_one[0].clone()
        });
        assert_eq!(
            merge_taskbar_entries(&[], &elevated_one, false)[0].id,
            "pid:777"
        );
        assert_eq!(
            merge_taskbar_entries(&[], &elevated_two, false)[0].id,
            "pid:777"
        );

        // 5. Opening an unpinned app sorting earlier keeps previous unpinned order stable.
        let prev = vec![
            "pin:zen".to_owned(),
            "exe:terminal".to_owned(),
            "exe:notepad".to_owned(),
        ];
        let mut next = vec![
            TaskbarEntry {
                id: "pin:zen".to_owned(),
                label: "Zen".to_owned(),
                tooltip: "Zen".to_owned(),
                icon_key: "zen".to_owned(),
                launch_path: None,
                windows: Vec::new(),
                is_focused: false,
                is_minimized: false,
                accent_hue: 0.0,
            },
            TaskbarEntry {
                id: "exe:alpha".to_owned(),
                label: "Alpha".to_owned(),
                tooltip: "Alpha".to_owned(),
                icon_key: "alpha".to_owned(),
                launch_path: None,
                windows: Vec::new(),
                is_focused: false,
                is_minimized: false,
                accent_hue: 0.0,
            },
            TaskbarEntry {
                id: "exe:notepad".to_owned(),
                label: "Notepad".to_owned(),
                tooltip: "Notepad".to_owned(),
                icon_key: "notepad".to_owned(),
                launch_path: None,
                windows: Vec::new(),
                is_focused: false,
                is_minimized: false,
                accent_hue: 0.0,
            },
            TaskbarEntry {
                id: "exe:terminal".to_owned(),
                label: "Terminal".to_owned(),
                tooltip: "Terminal".to_owned(),
                icon_key: "terminal".to_owned(),
                launch_path: None,
                windows: Vec::new(),
                is_focused: false,
                is_minimized: false,
                accent_hue: 0.0,
            },
        ];
        stabilize_unpinned_order(&mut next, &prev);
        let ids: Vec<&str> = next.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["pin:zen", "exe:terminal", "exe:notepad", "exe:alpha"]
        );

        // 6. Newly pinned app stays ahead of older unpinned `exe:*` IDs in custom_order.
        let mut with_new_pin = vec![
            TaskbarEntry {
                id: "pin:discord".to_owned(),
                ..next[0].clone()
            },
            next[1].clone(),
            next[0].clone(),
        ];
        let old_order = vec!["pin:zen".to_owned(), "exe:terminal".to_owned()];
        apply_custom_order(&mut with_new_pin, &old_order);
        let ordered_ids: Vec<&str> = with_new_pin.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ordered_ids, vec!["pin:zen", "pin:discord", "exe:terminal"]);

        // 7. Persistence filter keeps only `pin:*` IDs.
        assert_eq!(
            filter_persisted_pin_order(&[
                "pin:zen".to_owned(),
                "exe:terminal".to_owned(),
                "pid:777".to_owned(),
                "hwnd:5".to_owned(),
                "pin:discord".to_owned(),
            ]),
            vec!["pin:zen".to_owned(), "pin:discord".to_owned()]
        );
    }

    #[test]
    fn isolates_shared_host_processes_and_uses_aumid_icon_keys_for_uwp() {
        let java_a = DesktopWindow {
            hwnd: 11,
            pid: 1001,
            title: "Minecraft".to_owned(),
            exe_path: r"C:\Java\javaw.exe".to_owned(),
            exe_stem: "javaw".to_owned(),
            app_id: None,
            is_focused: false,
            is_minimized: false,
        };
        let java_b = DesktopWindow {
            hwnd: 22,
            pid: 1002,
            title: "Burp Suite".to_owned(),
            exe_path: r"C:\Java\javaw.exe".to_owned(),
            exe_stem: "javaw".to_owned(),
            app_id: None,
            is_focused: false,
            is_minimized: false,
        };
        let uwp = DesktopWindow {
            hwnd: 33,
            pid: 2001,
            title: "Armoury Crate".to_owned(),
            exe_path: r"C:\Program Files\WindowsApps\B9ECED6F.ArmouryCrate_6.7.6.0_x64__qmba6cd70vzyy\ArmouryCrate.exe".to_owned(),
            exe_stem: "armourycrate".to_owned(),
            app_id: Some("B9ECED6F.ArmouryCrate_qmba6cd70vzyy!App".to_owned()),
            is_focused: false,
            is_minimized: false,
        };

        let merged = merge_taskbar_entries(&[], &[java_a, java_b, uwp], false);
        assert_eq!(merged.len(), 3);
        let j1 = merged.iter().find(|e| e.id == "pid:1001").expect("java_a");
        let j2 = merged.iter().find(|e| e.id == "pid:1002").expect("java_b");
        assert_ne!(j1.icon_key, j2.icon_key);
        assert_eq!(j1.label, "Minecraft");
        assert_eq!(j2.label, "Burp Suite");

        let u = merged
            .iter()
            .find(|e| e.id == "exe:armourycrate")
            .expect("uwp");
        assert_eq!(u.icon_key, "aumid:B9ECED6F.ArmouryCrate_qmba6cd70vzyy!App");
    }
}

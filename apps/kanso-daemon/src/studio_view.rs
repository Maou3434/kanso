//! Dedicated two-pane **Kanso Studio** settings & module workspace UI (pure Rust, unit-testable).
//!
//! Designed to host both current Taskbar controls (Appearance, Dimensions, Shell & Privacy,
//! Shortcuts) and upcoming Kanso customization modules (Dynamic Notch, Global DWM Borders/Tiling,
//! App Theme Sync) in one extensible native window that drops to 0 MB RAM when closed.

use kanso_core::RgbaColor;
use kanso_notch::{NotchConfig, NotchStyle, NotchSurface};
use kanso_taskbar::{BarLayout, BarPosition, BarTheme, GlassStyle, ReplacementTaskbarConfig};
use kanso_ui::{Align, Insets, TextStyle, UiNode};

use crate::bar_view::glass_for_config;

/// Active navigation tab in Kanso Studio.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StudioTab {
    #[default]
    Appearance,
    Dimensions,
    ShellPrivacy,
    Shortcuts,
    Notch,
    Modules,
    Diagnostics,
}

impl StudioTab {
    #[must_use]
    pub const fn hit_id(self) -> &'static str {
        match self {
            Self::Appearance => "nav-appearance",
            Self::Dimensions => "nav-dimensions",
            Self::ShellPrivacy => "nav-shell",
            Self::Shortcuts => "nav-shortcuts",
            Self::Notch => "nav-notch",
            Self::Modules => "nav-modules",
            Self::Diagnostics => "nav-diagnostics",
        }
    }

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Dimensions => "Dimensions & Optics",
            Self::ShellPrivacy => "Shell & Privacy",
            Self::Shortcuts => "Keyboard Shortcuts",
            Self::Notch => "Dynamic Notch",
            Self::Modules => "Kanso Modules",
            Self::Diagnostics => "Diagnostics & Recovery",
        }
    }

    #[must_use]
    pub const fn icon_glyph(self) -> &'static str {
        match self {
            Self::Appearance => "\u{E790}",
            Self::Dimensions => "\u{E9E9}",
            Self::ShellPrivacy => "\u{E72E}",
            Self::Shortcuts => "\u{E765}",
            Self::Notch => "\u{E8D6}",
            Self::Modules => "\u{E74C}",
            Self::Diagnostics => "\u{E9D9}",
        }
    }

    #[must_use]
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Appearance => {
                "Taskbar layout, Liquid Glass material, color theme, and screen edge"
            }
            Self::Dimensions => {
                "Fine-tune height, corner radius, floating margin, frost, and refraction"
            }
            Self::ShellPrivacy => {
                "Native Windows taskbar replacement, work area, auto-hide, and capture privacy"
            }
            Self::Shortcuts => {
                "Global Win + 1..0 and Win + A keyboard hooks and ergonomics reference"
            }
            Self::Notch => {
                "Top-center MacBook & NotchPixel island with live Now Playing media and system HUD"
            }
            Self::Modules => {
                "Pluggable Kanso desktop customizer modules (Taskbar, Notch, DWM, Theme Sync)"
            }
            Self::Diagnostics => {
                "Zero-registry safety audit, display geometry, and instant taskbar recovery"
            }
        }
    }
}

/// Action emitted when a user clicks or drags a control in Kanso Studio.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StudioAction {
    pub tab_changed: bool,
    pub config_changed: bool,
    pub notch_changed: bool,
    pub reposition: bool,
    pub sync_shell: bool,
    pub screenshots_changed: bool,
    pub hotkeys_changed: bool,
    pub search_options_changed: bool,
    pub theme_changed: bool,
    pub reset_order: bool,
    pub close_studio: bool,
    pub restore_and_quit: bool,
    pub status_message: Option<String>,
}

/// Applies a Studio button click or slider drag (`slider_t` in `0.0..=1.0`) to `cfg`, `notch`, and `tab`.
#[must_use]
pub fn apply_studio_interaction(
    hit_id: &str,
    slider_t: Option<f32>,
    cfg: &mut ReplacementTaskbarConfig,
    notch: &mut NotchConfig,
    tab: &mut StudioTab,
) -> StudioAction {
    let mut act = StudioAction::default();
    let t = slider_t.unwrap_or(0.5).clamp(0.0, 1.0);

    match hit_id {
        "nav-appearance" => {
            *tab = StudioTab::Appearance;
            act.tab_changed = true;
        }
        "nav-dimensions" => {
            *tab = StudioTab::Dimensions;
            act.tab_changed = true;
        }
        "nav-shell" => {
            *tab = StudioTab::ShellPrivacy;
            act.tab_changed = true;
        }
        "nav-shortcuts" => {
            *tab = StudioTab::Shortcuts;
            act.tab_changed = true;
        }
        "nav-notch" => {
            *tab = StudioTab::Notch;
            act.tab_changed = true;
        }
        "nav-modules" => {
            *tab = StudioTab::Modules;
            act.tab_changed = true;
        }
        "nav-diagnostics" => {
            *tab = StudioTab::Diagnostics;
            act.tab_changed = true;
        }
        "layout-split" => {
            cfg.layout = BarLayout::SplitIslands;
            act.config_changed = true;
            act.reposition = true;
            act.sync_shell = true;
            act.status_message = Some("Switched layout to Split Islands".to_owned());
        }
        "layout-dock" => {
            cfg.layout = BarLayout::FloatingDock;
            act.config_changed = true;
            act.reposition = true;
            act.sync_shell = true;
            act.status_message = Some("Switched layout to Floating Dock".to_owned());
        }
        "layout-full" => {
            cfg.layout = BarLayout::FullBar;
            act.config_changed = true;
            act.reposition = true;
            act.sync_shell = true;
            act.status_message = Some("Switched layout to Full Bar".to_owned());
        }
        "glass-liquid" => {
            cfg.select_glass_style(GlassStyle::LiquidGlass);
            act.config_changed = true;
            act.status_message = Some("Applied Liquid Glass optical preset".to_owned());
        }
        "glass-frozen" => {
            cfg.select_glass_style(GlassStyle::FrozenGlass);
            act.config_changed = true;
            act.status_message = Some("Applied Frozen Glass optical preset".to_owned());
        }
        "glass-prism" => {
            cfg.select_glass_style(GlassStyle::CrystalPrism);
            act.config_changed = true;
            act.status_message = Some("Applied Crystal Prism optical preset".to_owned());
        }
        "glass-smoked" => {
            cfg.select_glass_style(GlassStyle::SmokedGlass);
            act.config_changed = true;
            act.status_message = Some("Applied Smoked Glass optical preset".to_owned());
        }
        "theme-obsidian" => {
            cfg.theme = BarTheme::ObsidianGlass;
            act.config_changed = true;
            act.theme_changed = true;
            act.status_message = Some("Theme set to Obsidian Glass".to_owned());
        }
        "theme-midnight" => {
            cfg.theme = BarTheme::MidnightFrost;
            act.config_changed = true;
            act.theme_changed = true;
            act.status_message = Some("Theme set to Midnight Frost".to_owned());
        }
        "theme-emerald" => {
            cfg.theme = BarTheme::EmeraldCarbon;
            act.config_changed = true;
            act.theme_changed = true;
            act.status_message = Some("Theme set to Emerald Carbon".to_owned());
        }
        "theme-daylight" => {
            cfg.theme = BarTheme::DaylightGlass;
            act.config_changed = true;
            act.theme_changed = true;
            act.status_message = Some("Theme set to Daylight Glass".to_owned());
        }
        "edge-bottom" => {
            cfg.position = BarPosition::Bottom;
            act.config_changed = true;
            act.reposition = true;
            act.sync_shell = true;
            act.status_message = Some("Anchored taskbar to Bottom edge".to_owned());
        }
        "edge-top" => {
            cfg.position = BarPosition::Top;
            act.config_changed = true;
            act.reposition = true;
            act.sync_shell = true;
            act.status_message = Some("Anchored taskbar to Top edge".to_owned());
        }
        "slider-height" => {
            let next = (42.0 + t * 22.0).round();
            if (cfg.bar_height - next).abs() > f32::EPSILON {
                cfg.bar_height = next;
                act.config_changed = true;
                act.reposition = true;
                act.sync_shell = true;
            }
        }
        "slider-radius" => {
            let next = (6.0 + t * 20.0).round();
            if (cfg.corner_radius - next).abs() > f32::EPSILON {
                cfg.corner_radius = next;
                act.config_changed = true;
            }
        }
        "slider-margin" => {
            let next = (t * 16.0).round();
            if (cfg.margin - next).abs() > f32::EPSILON {
                cfg.margin = next;
                act.config_changed = true;
                act.reposition = true;
                act.sync_shell = true;
            }
        }
        "slider-frost" => {
            let next = (t * 100.0).round() / 100.0;
            if (cfg.glass_frost - next).abs() > f32::EPSILON {
                cfg.glass_frost = next;
                act.config_changed = true;
            }
        }
        "slider-refraction" => {
            let next = (t * 100.0).round() / 100.0;
            if (cfg.glass_refraction - next).abs() > f32::EPSILON {
                cfg.glass_refraction = next;
                act.config_changed = true;
            }
        }
        "toggle-hide-native" => {
            cfg.hide_native_taskbar = !cfg.hide_native_taskbar;
            act.config_changed = true;
            act.sync_shell = true;
            act.status_message = Some(if cfg.hide_native_taskbar {
                "Native Windows taskbar hidden (in-memory)".to_owned()
            } else {
                "Native Windows taskbar restored".to_owned()
            });
        }
        "toggle-work-area" => {
            cfg.reserve_work_area = !cfg.reserve_work_area;
            act.config_changed = true;
            act.sync_shell = true;
        }
        "toggle-pinned" => {
            cfg.show_pinned_apps = !cfg.show_pinned_apps;
            act.config_changed = true;
        }
        "toggle-metrics" => {
            cfg.show_system_metrics = !cfg.show_system_metrics;
            act.config_changed = true;
        }
        "toggle-auto-hide" => {
            cfg.auto_hide = !cfg.auto_hide;
            act.config_changed = true;
            act.sync_shell = true;
            act.status_message = Some(if cfg.auto_hide {
                "Auto-hide enabled — move pointer to edge to pop out".to_owned()
            } else {
                "Auto-hide disabled".to_owned()
            });
        }
        "toggle-screenshots" => {
            cfg.hide_in_screenshots = !cfg.hide_in_screenshots;
            act.config_changed = true;
            act.screenshots_changed = true;
        }
        "toggle-shortcuts" => {
            cfg.enable_win_number_shortcuts = !cfg.enable_win_number_shortcuts;
            act.config_changed = true;
            act.hotkeys_changed = true;
        }
        "toggle-kanso-search" => {
            cfg.use_kanso_search = !cfg.use_kanso_search;
            act.config_changed = true;
            act.status_message = Some(if cfg.use_kanso_search {
                "Taskbar Search pill routed to Kanso Quick Search".to_owned()
            } else {
                "Taskbar Search pill routed to native Windows Search".to_owned()
            });
        }
        "toggle-search-hotkey" => {
            cfg.enable_alt_space_search = !cfg.enable_alt_space_search;
            act.config_changed = true;
            act.hotkeys_changed = true;
            act.status_message = Some(if cfg.enable_alt_space_search {
                "Alt + Space Quick Search shortcut enabled".to_owned()
            } else {
                "Alt + Space Quick Search shortcut disabled".to_owned()
            });
        }
        "toggle-search-exclude-dev" => {
            cfg.search_exclude_dev_caches = !cfg.search_exclude_dev_caches;
            act.config_changed = true;
            act.search_options_changed = true;
            act.status_message = Some(if cfg.search_exclude_dev_caches {
                "Excluded heavy dev/build caches from Quick Search".to_owned()
            } else {
                "Included all developer folders in Quick Search".to_owned()
            });
        }
        "search-hibernate-0" => {
            cfg.search_idle_hibernate_secs = 0;
            act.config_changed = true;
            act.search_options_changed = true;
            act.status_message = Some("Quick Search index stays hot in RAM".to_owned());
        }
        "search-hibernate-300" => {
            cfg.search_idle_hibernate_secs = 300;
            act.config_changed = true;
            act.search_options_changed = true;
            act.status_message = Some("Quick Search index unloads after 5 min idle".to_owned());
        }
        "btn-reset-order" => {
            act.reset_order = true;
            act.status_message = Some("Reset custom taskbar icon order".to_owned());
        }
        "notch-mode-off" => {
            notch.enabled = false;
            act.notch_changed = true;
            act.status_message = Some("Dynamic Notch disabled".to_owned());
        }
        "notch-mode-indicator" => {
            notch.enabled = true;
            notch.auto_hide = true;
            act.notch_changed = true;
            act.status_message = Some("Notch set to click-through top indicator".to_owned());
        }
        "notch-mode-always" => {
            notch.enabled = true;
            notch.auto_hide = false;
            act.notch_changed = true;
            act.status_message = Some("Notch set to always-visible compact bar".to_owned());
        }
        "notch-style-macbook" => {
            notch.style = NotchStyle::MacBookNotch;
            act.notch_changed = true;
            act.status_message = Some("Notch style set to MacBook Notch".to_owned());
        }
        "notch-style-island" => {
            notch.style = NotchStyle::FloatingIsland;
            act.notch_changed = true;
            act.status_message = Some("Notch style set to Floating Island".to_owned());
        }
        "notch-surface-obsidian" => {
            notch.surface = NotchSurface::Obsidian;
            act.notch_changed = true;
            act.status_message = Some("Notch surface set to Obsidian".to_owned());
        }
        "notch-surface-glass" => {
            notch.surface = NotchSurface::LiquidGlass;
            act.notch_changed = true;
            act.status_message = Some("Notch surface set to Liquid Glass".to_owned());
        }
        "slider-notch-width" => {
            let next = (((0.85 + t * 0.40) * 100.0).round() / 100.0).clamp(0.85, 1.25);
            if (notch.width_scale - next).abs() > f32::EPSILON {
                notch.width_scale = next;
                act.notch_changed = true;
            }
        }
        "toggle-notch-hover" => {
            notch.expand_on_hover = !notch.expand_on_hover;
            act.notch_changed = true;
        }
        "toggle-notch-win-a" => {
            notch.enable_win_a_shortcut = !notch.enable_win_a_shortcut;
            act.notch_changed = true;
        }
        "toggle-notch-media" => {
            notch.show_media = !notch.show_media;
            act.notch_changed = true;
        }
        "toggle-notch-fullscreen" => {
            notch.auto_hide_fullscreen = !notch.auto_hide_fullscreen;
            act.notch_changed = true;
        }
        "toggle-notch-sys" => {
            notch.show_system_strip = !notch.show_system_strip;
            act.notch_changed = true;
            act.status_message = Some(if notch.show_system_strip {
                "Notch system telemetry strip shown".to_owned()
            } else {
                "Notch system telemetry strip hidden".to_owned()
            });
        }
        "btn-reset-defaults" => {
            *cfg = ReplacementTaskbarConfig::default();
            *notch = NotchConfig::default();
            act.config_changed = true;
            act.notch_changed = true;
            act.reposition = true;
            act.sync_shell = true;
            act.screenshots_changed = true;
            act.hotkeys_changed = true;
            act.search_options_changed = true;
            act.theme_changed = true;
            act.status_message = Some("Restored all settings to defaults".to_owned());
        }
        "btn-close-studio" => {
            act.close_studio = true;
        }
        "btn-restore-quit" | "btn-diag-restore-quit" => {
            act.restore_and_quit = true;
        }
        _ => {}
    }

    act
}

#[derive(Clone, Copy)]
struct StudioPalette {
    bg: RgbaColor,
    sidebar_bg: RgbaColor,
    card_bg: RgbaColor,
    chip_bg: RgbaColor,
    chip_hover: RgbaColor,
    border: RgbaColor,
    text: RgbaColor,
    text_muted: RgbaColor,
    accent: RgbaColor,
    accent_soft: RgbaColor,
    danger_bg: RgbaColor,
    danger_text: RgbaColor,
    ok_bg: RgbaColor,
    ok_text: RgbaColor,
}

fn studio_palette(theme: BarTheme) -> StudioPalette {
    if theme == BarTheme::DaylightGlass {
        StudioPalette {
            bg: RgbaColor::rgb(245, 247, 251),
            sidebar_bg: RgbaColor::rgb(236, 240, 247),
            card_bg: RgbaColor::rgb(255, 255, 255),
            chip_bg: RgbaColor::rgb(233, 238, 246),
            chip_hover: RgbaColor::rgb(222, 229, 241),
            border: RgbaColor::new(15, 23, 42, 32),
            text: RgbaColor::rgb(15, 23, 42),
            text_muted: RgbaColor::rgb(82, 96, 118),
            accent: RgbaColor::rgb(2, 132, 199),
            accent_soft: RgbaColor::new(2, 132, 199, 32),
            danger_bg: RgbaColor::new(220, 38, 38, 26),
            danger_text: RgbaColor::rgb(185, 28, 28),
            ok_bg: RgbaColor::new(16, 185, 129, 28),
            ok_text: RgbaColor::rgb(4, 120, 87),
        }
    } else {
        StudioPalette {
            bg: RgbaColor::rgb(16, 19, 27),
            sidebar_bg: RgbaColor::rgb(12, 15, 22),
            card_bg: RgbaColor::rgb(23, 27, 38),
            chip_bg: RgbaColor::rgb(33, 39, 54),
            chip_hover: RgbaColor::rgb(44, 52, 72),
            border: RgbaColor::new(255, 255, 255, 28),
            text: RgbaColor::rgb(241, 245, 249),
            text_muted: RgbaColor::rgb(148, 163, 184),
            accent: RgbaColor::rgb(56, 189, 248),
            accent_soft: RgbaColor::new(56, 189, 248, 36),
            danger_bg: RgbaColor::new(239, 68, 68, 34),
            danger_text: RgbaColor::rgb(252, 165, 165),
            ok_bg: RgbaColor::new(16, 185, 129, 30),
            ok_text: RgbaColor::rgb(110, 231, 183),
        }
    }
}

fn section_card(p: StudioPalette, title: &str, rows: Vec<UiNode>) -> UiNode {
    let mut card = UiNode::col()
        .pad(Insets::xy(14.0, 10.0))
        .gap(8.0)
        .radius(12.0)
        .fill(p.card_bg)
        .border(0.75, p.border)
        .align_items(Align::Stretch)
        .child(UiNode::label(
            title,
            TextStyle::new(10.0, 700, p.text_muted),
        ));
    for (idx, row) in rows.into_iter().enumerate() {
        if idx > 0 {
            card = card.child(UiNode::row().h(1.0).fill(p.border.with_alpha(0.55)));
        }
        card = card.child(row);
    }
    card
}

fn setting_row(p: StudioPalette, title: &str, subtitle: &str, control: UiNode) -> UiNode {
    UiNode::row()
        .h(40.0)
        .justify(Align::SpaceBetween)
        .align_items(Align::Center)
        .child(
            UiNode::col()
                .gap(2.0)
                .align_items(Align::Start)
                .child(UiNode::label(title, TextStyle::new(12.0, 600, p.text)))
                .child(UiNode::label(
                    subtitle,
                    TextStyle::new(10.0, 400, p.text_muted),
                )),
        )
        .child(control)
}

fn segmented_control(
    p: StudioPalette,
    hovered_id: Option<&str>,
    options: &[(&str, &str, bool)],
) -> UiNode {
    let mut group = UiNode::row()
        .gap(4.0)
        .pad(Insets::all(3.0))
        .radius(9.0)
        .fill(p.chip_bg)
        .border(0.6, p.border)
        .align_items(Align::Center);

    for &(id, label, selected) in options {
        let bg = if selected {
            p.accent_soft
        } else if hovered_id == Some(id) {
            p.chip_hover
        } else {
            RgbaColor::new(0, 0, 0, 0)
        };
        let fg = if selected { p.text } else { p.text_muted };
        let mut pill = UiNode::row()
            .hit_id(id)
            .h(24.0)
            .pad(Insets::xy(10.0, 0.0))
            .radius(6.5)
            .align_items(Align::Center)
            .fill(bg)
            .child(UiNode::label(label, TextStyle::new(10.5, 600, fg)));
        if selected {
            pill = pill.border(0.75, p.accent.with_alpha(0.75));
        }
        group = group.child(pill);
    }
    group
}

fn toggle_switch(p: StudioPalette, id: &str, on: bool) -> UiNode {
    let track_bg = if on { p.accent } else { p.chip_bg };
    let knob = UiNode::row()
        .size(16.0, 16.0)
        .radius(8.0)
        .fill(RgbaColor::rgb(255, 255, 255));
    UiNode::row()
        .hit_id(id)
        .size(38.0, 22.0)
        .pad(Insets::all(3.0))
        .radius(11.0)
        .fill(track_bg)
        .border(0.6, p.border)
        .justify(if on { Align::End } else { Align::Start })
        .align_items(Align::Center)
        .child(knob)
}

fn slider_control(p: StudioPalette, id: &str, fraction: f32, readout: String) -> UiNode {
    let track_w = 160.0_f32;
    let filled_w = (fraction.clamp(0.0, 1.0) * track_w).clamp(12.0, track_w);
    let track = UiNode::row()
        .hit_id(id)
        .size(track_w, 22.0)
        .align_items(Align::Center)
        .child(
            UiNode::row()
                .size(track_w, 6.0)
                .radius(3.0)
                .fill(p.chip_bg)
                .align_items(Align::Center)
                .child(
                    UiNode::row()
                        .size(filled_w, 6.0)
                        .radius(3.0)
                        .fill(p.accent)
                        .justify(Align::End)
                        .align_items(Align::Center)
                        .child(
                            UiNode::row()
                                .size(12.0, 12.0)
                                .radius(6.0)
                                .fill(RgbaColor::rgb(255, 255, 255))
                                .border(0.75, p.accent),
                        ),
                ),
        );

    UiNode::row()
        .gap(10.0)
        .align_items(Align::Center)
        .child(track)
        .child(
            UiNode::row()
                .w(48.0)
                .justify(Align::End)
                .child(UiNode::label(
                    readout,
                    TextStyle::new(11.0, 600, p.text).tabular(),
                )),
        )
}

fn action_button(
    p: StudioPalette,
    id: &str,
    label: &str,
    hovered_id: Option<&str>,
    danger: bool,
) -> UiNode {
    let bg = if danger {
        if hovered_id == Some(id) {
            p.danger_bg.with_alpha(0.32)
        } else {
            p.danger_bg
        }
    } else if hovered_id == Some(id) {
        p.chip_hover
    } else {
        p.chip_bg
    };
    let fg = if danger { p.danger_text } else { p.text };
    UiNode::row()
        .hit_id(id)
        .h(30.0)
        .pad(Insets::xy(12.0, 0.0))
        .radius(8.0)
        .justify(Align::Center)
        .align_items(Align::Center)
        .fill(bg)
        .border(
            0.7,
            if danger {
                p.danger_text.with_alpha(0.4)
            } else {
                p.border
            },
        )
        .child(UiNode::label(label, TextStyle::new(11.0, 600, fg)))
}

fn nav_item(
    p: StudioPalette,
    tab: StudioTab,
    label: &str,
    active: StudioTab,
    hovered_id: Option<&str>,
) -> UiNode {
    let id = tab.hit_id();
    let selected = tab == active;
    let bg = if selected {
        p.accent_soft
    } else if hovered_id == Some(id) {
        p.chip_bg
    } else {
        RgbaColor::new(0, 0, 0, 0)
    };
    let indicator = UiNode::row().size(3.0, 14.0).radius(1.5).fill(if selected {
        p.accent
    } else {
        RgbaColor::new(0, 0, 0, 0)
    });

    UiNode::row()
        .hit_id(id)
        .h(32.0)
        .pad(Insets::xy(8.0, 0.0))
        .gap(8.0)
        .radius(8.0)
        .align_items(Align::Center)
        .fill(bg)
        .child(indicator)
        .child(UiNode::fluent_icon(
            tab.icon_glyph(),
            12.0,
            if selected { p.accent } else { p.text_muted },
        ))
        .child(UiNode::label(
            label,
            TextStyle::new(
                11.5,
                if selected { 650 } else { 500 },
                if selected { p.text } else { p.text_muted },
            ),
        ))
}

fn build_live_preview_stage(cfg: &ReplacementTaskbarConfig, p: StudioPalette) -> UiNode {
    let pal = cfg.theme.palette();
    let glass = glass_for_config(cfg, pal);
    let stage_bg = if pal.dark {
        RgbaColor::rgb(26, 40, 68)
    } else {
        RgbaColor::rgb(196, 224, 249)
    };
    let bar_h = cfg.bar_height.clamp(42.0, 56.0);
    let r = cfg.effective_radius().min(20.0);

    let sample_icons = UiNode::row()
        .gap(8.0)
        .align_items(Align::Center)
        .child(
            UiNode::row()
                .size(22.0, 22.0)
                .radius(6.0)
                .fill(RgbaColor::rgb(59, 130, 246)),
        )
        .child(
            UiNode::row()
                .size(22.0, 22.0)
                .radius(6.0)
                .fill(RgbaColor::rgb(16, 185, 129)),
        )
        .child(
            UiNode::row()
                .size(22.0, 22.0)
                .radius(6.0)
                .fill(RgbaColor::rgb(139, 92, 246)),
        )
        .child(
            UiNode::row()
                .size(22.0, 22.0)
                .radius(6.0)
                .fill(RgbaColor::rgb(245, 158, 11)),
        );

    let preview_pill = UiNode::row()
        .h(bar_h)
        .pad(Insets::xy(14.0, 0.0))
        .gap(12.0)
        .radius(r)
        .glass(glass)
        .align_items(Align::Center)
        .child(UiNode::label("Kanso", TextStyle::new(11.0, 650, pal.text)))
        .child(sample_icons)
        .child(UiNode::label(
            "12:00",
            TextStyle::new(11.0, 650, pal.text).tabular(),
        ));

    UiNode::col()
        .h(96.0)
        .pad(Insets::xy(16.0, 12.0))
        .radius(12.0)
        .fill(stage_bg)
        .border(0.75, p.border)
        .justify(Align::Center)
        .align_items(Align::Center)
        .child(preview_pill)
}

/// Pure-Rust snapshot of daemon RAM and active surface counts rendered in `StudioTab::Diagnostics`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MemoryDiagnostics {
    pub working_set_mb: f64,
    pub private_mb: f64,
    pub active_windows: usize,
    pub index_entries: usize,
    pub index_ram_mb: f64,
    pub index_bpe: f64,
}

fn build_tab_body(
    tab: StudioTab,
    cfg: &ReplacementTaskbarConfig,
    notch: &NotchConfig,
    p: StudioPalette,
    hovered_id: Option<&str>,
    monitor_info: &str,
    mem_diag: Option<&MemoryDiagnostics>,
) -> Vec<UiNode> {
    match tab {
        StudioTab::Appearance => vec![
            build_live_preview_stage(cfg, p),
            section_card(
                p,
                "LAYOUT & OPTICAL MATERIAL",
                vec![
                    setting_row(
                        p,
                        "Taskbar Layout",
                        "Floating split islands, unified dock, or edge-to-edge bar",
                        segmented_control(
                            p,
                            hovered_id,
                            &[
                                (
                                    "layout-split",
                                    "Split Islands",
                                    cfg.layout == BarLayout::SplitIslands,
                                ),
                                (
                                    "layout-dock",
                                    "Floating Dock",
                                    cfg.layout == BarLayout::FloatingDock,
                                ),
                                ("layout-full", "Full Bar", cfg.layout == BarLayout::FullBar),
                            ],
                        ),
                    ),
                    setting_row(
                        p,
                        "Glass Material",
                        "Real-time D3D11 HLSL refraction, frost, and prism presets",
                        segmented_control(
                            p,
                            hovered_id,
                            &[
                                (
                                    "glass-liquid",
                                    "Liquid",
                                    cfg.glass_style == GlassStyle::LiquidGlass,
                                ),
                                (
                                    "glass-frozen",
                                    "Frozen",
                                    cfg.glass_style == GlassStyle::FrozenGlass,
                                ),
                                (
                                    "glass-prism",
                                    "Prism",
                                    cfg.glass_style == GlassStyle::CrystalPrism,
                                ),
                                (
                                    "glass-smoked",
                                    "Smoked",
                                    cfg.glass_style == GlassStyle::SmokedGlass,
                                ),
                            ],
                        ),
                    ),
                    setting_row(
                        p,
                        "Color Theme",
                        "Dark and Daylight palettes synced across taskbar and Studio",
                        segmented_control(
                            p,
                            hovered_id,
                            &[
                                (
                                    "theme-obsidian",
                                    "Obsidian",
                                    cfg.theme == BarTheme::ObsidianGlass,
                                ),
                                (
                                    "theme-midnight",
                                    "Midnight",
                                    cfg.theme == BarTheme::MidnightFrost,
                                ),
                                (
                                    "theme-emerald",
                                    "Emerald",
                                    cfg.theme == BarTheme::EmeraldCarbon,
                                ),
                                (
                                    "theme-daylight",
                                    "Daylight",
                                    cfg.theme == BarTheme::DaylightGlass,
                                ),
                            ],
                        ),
                    ),
                    setting_row(
                        p,
                        "Screen Edge",
                        "Anchor replacement taskbar to Bottom or Top edge",
                        segmented_control(
                            p,
                            hovered_id,
                            &[
                                ("edge-bottom", "Bottom", cfg.position == BarPosition::Bottom),
                                ("edge-top", "Top", cfg.position == BarPosition::Top),
                            ],
                        ),
                    ),
                ],
            ),
        ],
        StudioTab::Dimensions => vec![
            section_card(
                p,
                "GEOMETRY & LIQUID GLASS CALIBRATION",
                vec![
                    setting_row(
                        p,
                        "Bar Height",
                        "Logical height of glass islands (42–64 pt)",
                        slider_control(
                            p,
                            "slider-height",
                            (cfg.bar_height - 42.0) / 22.0,
                            format!("{:.0} pt", cfg.bar_height),
                        ),
                    ),
                    setting_row(
                        p,
                        "Corner Radius",
                        "Outer rounded-rect curvature (6–26 pt)",
                        slider_control(
                            p,
                            "slider-radius",
                            (cfg.corner_radius - 6.0) / 20.0,
                            format!("{:.0} pt", cfg.corner_radius),
                        ),
                    ),
                    setting_row(
                        p,
                        "Floating Margin",
                        "Screen-edge inset for Split Islands & Floating Dock (0–16 pt)",
                        slider_control(
                            p,
                            "slider-margin",
                            cfg.margin.clamp(0.0, 16.0) / 16.0,
                            format!("{:.0} pt", cfg.margin.clamp(0.0, 16.0)),
                        ),
                    ),
                    setting_row(
                        p,
                        "Glass Frost",
                        "Optical blur diffusion strength behind islands (0–100%)",
                        slider_control(
                            p,
                            "slider-frost",
                            cfg.glass_frost,
                            format!("{:.0}%", cfg.glass_frost * 100.0),
                        ),
                    ),
                    setting_row(
                        p,
                        "Glass Refraction",
                        "Snell curved bevel bending & prism dispersion (0–100%)",
                        slider_control(
                            p,
                            "slider-refraction",
                            cfg.glass_refraction,
                            format!("{:.0}%", cfg.glass_refraction * 100.0),
                        ),
                    ),
                ],
            ),
            section_card(
                p,
                "DOCK ARRANGEMENT",
                vec![setting_row(
                    p,
                    "Custom Icon Order",
                    "Stored locally in %LOCALAPPDATA%\\Kanso\\taskbar_order.txt",
                    action_button(p, "btn-reset-order", "Reset Icon Order", hovered_id, false),
                )],
            ),
        ],
        StudioTab::ShellPrivacy => vec![section_card(
            p,
            "WINDOWS SHELL INTEGRATION (ZERO REGISTRY)",
            vec![
                setting_row(
                    p,
                    "Hide Native Windows Taskbar",
                    "In-memory ShowWindow(SW_HIDE) — restores automatically on exit",
                    toggle_switch(p, "toggle-hide-native", cfg.hide_native_taskbar),
                ),
                setting_row(
                    p,
                    "Reserve Screen Work Area",
                    "Prevents maximized windows from sliding beneath the taskbar",
                    toggle_switch(p, "toggle-work-area", cfg.reserve_work_area),
                ),
                setting_row(
                    p,
                    "Auto-Hide Floating Taskbar",
                    "Springs smoothly off-screen and pops out on edge approach",
                    toggle_switch(p, "toggle-auto-hide", cfg.auto_hide),
                ),
                setting_row(
                    p,
                    "Hide Taskbar in Screenshots",
                    "Sets WDA_EXCLUDEFROMCAPTURE so live glass never loops",
                    toggle_switch(p, "toggle-screenshots", cfg.hide_in_screenshots),
                ),
                setting_row(
                    p,
                    "Show Pinned Apps",
                    "Display Windows pinned shortcuts alongside running windows",
                    toggle_switch(p, "toggle-pinned", cfg.show_pinned_apps),
                ),
                setting_row(
                    p,
                    "Show CPU / RAM Telemetry",
                    "Live hardware usage readout in the right island",
                    toggle_switch(p, "toggle-metrics", cfg.show_system_metrics),
                ),
                setting_row(
                    p,
                    "Use Kanso Quick Search",
                    "Route taskbar Search pill to Liquid Glass Quick Search instead of Windows Search",
                    toggle_switch(p, "toggle-kanso-search", cfg.use_kanso_search),
                ),
            ],
        )],
        StudioTab::Shortcuts => vec![
            section_card(
                p,
                "GLOBAL KEYBOARD HOOK",
                vec![
                    setting_row(
                        p,
                        "Enable Win + 1..0 Slot Shortcuts",
                        "In-memory WH_KEYBOARD_LL hook — unhooks cleanly on quit",
                        toggle_switch(p, "toggle-shortcuts", cfg.enable_win_number_shortcuts),
                    ),
                    setting_row(
                        p,
                        "Enable Win + A Dynamic Notch Shortcut",
                        "Summon/dismiss Kanso Notch and suppress Windows Quick Settings",
                        toggle_switch(p, "toggle-notch-win-a", notch.enable_win_a_shortcut),
                    ),
                    setting_row(
                        p,
                        "Enable Alt + Space Quick Search",
                        "Summon/dismiss Liquid Glass Quick Search overlay anywhere",
                        toggle_switch(p, "toggle-search-hotkey", cfg.enable_alt_space_search),
                    ),
                    setting_row(
                        p,
                        "Exclude Dev Build Caches",
                        "Skip target, .venv, __pycache__, .cargo, and .npm folders to cut index RAM",
                        toggle_switch(
                            p,
                            "toggle-search-exclude-dev",
                            cfg.search_exclude_dev_caches,
                        ),
                    ),
                    setting_row(
                        p,
                        "Idle Index Hibernation",
                        "Keep index hot for instant reopen, or unload after 5 min idle to save RAM",
                        segmented_control(
                            p,
                            hovered_id,
                            &[
                                (
                                    "search-hibernate-0",
                                    "Stay Hot",
                                    cfg.search_idle_hibernate_secs == 0,
                                ),
                                (
                                    "search-hibernate-300",
                                    "5 min Idle",
                                    cfg.search_idle_hibernate_secs > 0,
                                ),
                            ],
                        ),
                    ),
                ],
            ),
            section_card(
                p,
                "SHORTCUT REFERENCE",
                vec![
                    setting_row(
                        p,
                        "Win + 1 .. Win + 9 / Win + 0",
                        "Focus, minimize toggle, cycle grouped windows, or launch pinned slot 1–10",
                        UiNode::row()
                            .h(22.0)
                            .pad(Insets::xy(8.0, 0.0))
                            .radius(6.0)
                            .fill(p.chip_bg)
                            .border(0.6, p.border)
                            .align_items(Align::Center)
                            .child(UiNode::label(
                                "Win + 1..0",
                                TextStyle::new(10.0, 650, p.text).tabular(),
                            )),
                    ),
                    setting_row(
                        p,
                        "Win + Shift + 1..0",
                        "Launch a new window instance for the app in that dock slot",
                        UiNode::row()
                            .h(22.0)
                            .pad(Insets::xy(8.0, 0.0))
                            .radius(6.0)
                            .fill(p.chip_bg)
                            .border(0.6, p.border)
                            .align_items(Align::Center)
                            .child(UiNode::label(
                                "Win + Shift + 1..0",
                                TextStyle::new(10.0, 650, p.text).tabular(),
                            )),
                    ),
                    setting_row(
                        p,
                        "Drag Dock Icons Horizontally",
                        "Reorder slots smoothly; right-click any icon for Move Left / Move Right / Close",
                        UiNode::row()
                            .h(22.0)
                            .pad(Insets::xy(8.0, 0.0))
                            .radius(6.0)
                            .fill(p.chip_bg)
                            .border(0.6, p.border)
                            .align_items(Align::Center)
                            .child(UiNode::label(
                                "Drag >= 6 pt",
                                TextStyle::new(10.0, 650, p.text).tabular(),
                            )),
                    ),
                    setting_row(
                        p,
                        "Win + A",
                        "Toggle Kanso Dynamic Notch expanded hub without opening native Quick Settings",
                        UiNode::row()
                            .h(22.0)
                            .pad(Insets::xy(8.0, 0.0))
                            .radius(6.0)
                            .fill(p.chip_bg)
                            .border(0.6, p.border)
                            .align_items(Align::Center)
                            .child(UiNode::label(
                                "Win + A",
                                TextStyle::new(10.0, 650, p.text).tabular(),
                            )),
                    ),
                    setting_row(
                        p,
                        "Alt + Space",
                        "Open or dismiss Kanso Quick Search & file launcher (kanso-indexer)",
                        UiNode::row()
                            .h(22.0)
                            .pad(Insets::xy(8.0, 0.0))
                            .radius(6.0)
                            .fill(p.chip_bg)
                            .border(0.6, p.border)
                            .align_items(Align::Center)
                            .child(UiNode::label(
                                "Alt + Space",
                                TextStyle::new(10.0, 650, p.text).tabular(),
                            )),
                    ),
                ],
            ),
        ],
        StudioTab::Notch => vec![
            section_card(
                p,
                "NOTCH APPEARANCE & MODE",
                vec![
                    setting_row(
                        p,
                        "Notch Visibility",
                        if cfg.position == BarPosition::Top {
                            "Yields automatically while taskbar is anchored to Top"
                        } else {
                            "Faded click-through top indicator or always-visible bar"
                        },
                        segmented_control(
                            p,
                            hovered_id,
                            &[
                                ("notch-mode-off", "Off", !notch.enabled),
                                (
                                    "notch-mode-indicator",
                                    "Top Indicator",
                                    notch.enabled && notch.auto_hide,
                                ),
                                (
                                    "notch-mode-always",
                                    "Always On",
                                    notch.enabled && !notch.auto_hide,
                                ),
                            ],
                        ),
                    ),
                    setting_row(
                        p,
                        "Notch Style",
                        "Flush top-bezel MacBook Notch or detached Floating Island",
                        segmented_control(
                            p,
                            hovered_id,
                            &[
                                (
                                    "notch-style-macbook",
                                    "MacBook Notch",
                                    notch.style == NotchStyle::MacBookNotch,
                                ),
                                (
                                    "notch-style-island",
                                    "Floating Island",
                                    notch.style == NotchStyle::FloatingIsland,
                                ),
                            ],
                        ),
                    ),
                    setting_row(
                        p,
                        "Surface Material",
                        "Synced with taskbar Liquid Glass transparency or solid obsidian",
                        segmented_control(
                            p,
                            hovered_id,
                            &[
                                (
                                    "notch-surface-glass",
                                    "Liquid Glass",
                                    notch.surface == NotchSurface::LiquidGlass,
                                ),
                                (
                                    "notch-surface-obsidian",
                                    "Obsidian",
                                    notch.surface == NotchSurface::Obsidian,
                                ),
                            ],
                        ),
                    ),
                    setting_row(
                        p,
                        "Width Scale",
                        "Adjust horizontal footprint of compact and expanded states",
                        slider_control(
                            p,
                            "slider-notch-width",
                            ((notch.width_scale - 0.85) / 0.40).clamp(0.0, 1.0),
                            format!("{:.0}%", notch.width_scale * 100.0),
                        ),
                    ),
                ],
            ),
            section_card(
                p,
                "BEHAVIOR & LIVE MODULES",
                vec![
                    setting_row(
                        p,
                        "Expand on Top-Bezel Hover",
                        "Spring open on top-center bezel hover without blocking Chrome tabs",
                        toggle_switch(p, "toggle-notch-hover", notch.expand_on_hover),
                    ),
                    setting_row(
                        p,
                        "Win + A Summon Shortcut",
                        "Open or dismiss the Notch with Win + A (suppresses Quick Settings)",
                        toggle_switch(p, "toggle-notch-win-a", notch.enable_win_a_shortcut),
                    ),
                    setting_row(
                        p,
                        "Now Playing Media (GSMTC)",
                        "Show active track, animated equalizer, and Play/Pause/Skip controls",
                        toggle_switch(p, "toggle-notch-media", notch.show_media),
                    ),
                    setting_row(
                        p,
                        "Auto-Hide in Fullscreen",
                        "Collapse automatically during borderless fullscreen games and videos",
                        toggle_switch(p, "toggle-notch-fullscreen", notch.auto_hide_fullscreen),
                    ),
                    setting_row(
                        p,
                        "System Telemetry Strip",
                        "Show CPU, RAM, battery, audio mute, and Studio chips in expanded Notch",
                        toggle_switch(p, "toggle-notch-sys", notch.show_system_strip),
                    ),
                ],
            ),
        ],
        StudioTab::Modules => vec![section_card(
            p,
            "KANSO CUSTOMIZATION FRAMEWORK MODULES",
            vec![
                setting_row(
                    p,
                    "Replacement Taskbar & Dock (kanso-taskbar)",
                    "Liquid Glass islands, drag-reorder, hover tooltips, auto-hide, Win+1..0",
                    UiNode::row()
                        .h(22.0)
                        .pad(Insets::xy(8.0, 0.0))
                        .radius(6.0)
                        .fill(p.ok_bg)
                        .align_items(Align::Center)
                        .child(UiNode::label(
                            "Active",
                            TextStyle::new(10.0, 650, p.ok_text),
                        )),
                ),
                setting_row(
                    p,
                    "Dynamic Notch / Island (kanso-notch)",
                    "Top-center morphing MacBook / NotchPixel island with live GSMTC media & system HUD",
                    UiNode::row()
                        .h(22.0)
                        .pad(Insets::xy(8.0, 0.0))
                        .radius(6.0)
                        .fill(if notch.enabled { p.ok_bg } else { p.chip_bg })
                        .align_items(Align::Center)
                        .child(UiNode::label(
                            if notch.enabled { "Active" } else { "Disabled" },
                            TextStyle::new(
                                10.0,
                                if notch.enabled { 650 } else { 600 },
                                if notch.enabled {
                                    p.ok_text
                                } else {
                                    p.text_muted
                                },
                            ),
                        )),
                ),
                setting_row(
                    p,
                    "Quick Search & File Indexer (kanso-indexer)",
                    "On-demand Liquid Glass launcher with SoA index, AVX2 filtering & USN/IOCP sync",
                    UiNode::row()
                        .h(22.0)
                        .pad(Insets::xy(8.0, 0.0))
                        .radius(6.0)
                        .fill(if cfg.use_kanso_search || cfg.enable_alt_space_search {
                            p.ok_bg
                        } else {
                            p.chip_bg
                        })
                        .align_items(Align::Center)
                        .child(UiNode::label(
                            if cfg.use_kanso_search || cfg.enable_alt_space_search {
                                "Active"
                            } else {
                                "Disabled"
                            },
                            TextStyle::new(
                                10.0,
                                if cfg.use_kanso_search || cfg.enable_alt_space_search {
                                    650
                                } else {
                                    600
                                },
                                if cfg.use_kanso_search || cfg.enable_alt_space_search {
                                    p.ok_text
                                } else {
                                    p.text_muted
                                },
                            ),
                        )),
                ),
                setting_row(
                    p,
                    "Global DWM Borders & Tiling (kanso-wm)",
                    "Zero-injection borders, titlebars, corners, Mica/Acrylic & workspaces across Windows",
                    UiNode::row()
                        .h(22.0)
                        .pad(Insets::xy(8.0, 0.0))
                        .radius(6.0)
                        .fill(p.chip_bg)
                        .align_items(Align::Center)
                        .child(UiNode::label(
                            "Planned",
                            TextStyle::new(10.0, 600, p.text_muted),
                        )),
                ),
                setting_row(
                    p,
                    "Global App Theme Sync (kanso-sync)",
                    "OKLCH wallpaper palette syncing Terminal, VS Code, Zen/Firefox, and Files App",
                    UiNode::row()
                        .h(22.0)
                        .pad(Insets::xy(8.0, 0.0))
                        .radius(6.0)
                        .fill(p.chip_bg)
                        .align_items(Align::Center)
                        .child(UiNode::label(
                            "Planned",
                            TextStyle::new(10.0, 600, p.text_muted),
                        )),
                ),
            ],
        )],
        StudioTab::Diagnostics => {
            let (ram_summary, surfaces_summary, index_summary) = match mem_diag {
                Some(d) => (
                    format!(
                        "{:.1} MB priv · {:.1} MB WS",
                        d.private_mb, d.working_set_mb
                    ),
                    format!("{} active", d.active_windows),
                    if d.index_entries > 0 {
                        format!(
                            "{} files · {:.1} MB ({:.0} B/e)",
                            d.index_entries, d.index_ram_mb, d.index_bpe
                        )
                    } else {
                        "Idle (0 MB)".to_owned()
                    },
                ),
                None => (
                    "Sampling...".to_owned(),
                    "Sampling...".to_owned(),
                    "Idle (0 MB)".to_owned(),
                ),
            };
            vec![
                section_card(
                    p,
                    "RUNTIME & SAFETY AUDIT",
                    vec![
                        setting_row(
                            p,
                            "Windows Registry Guard",
                            "Zero registry writes — all shell mutations are strictly in-memory",
                            UiNode::row()
                                .h(22.0)
                                .pad(Insets::xy(8.0, 0.0))
                                .radius(6.0)
                                .fill(p.ok_bg)
                                .align_items(Align::Center)
                                .child(UiNode::label(
                                    "Zero Registry",
                                    TextStyle::new(10.0, 650, p.ok_text),
                                )),
                        ),
                        setting_row(
                            p,
                            "Primary Display & DPI",
                            monitor_info,
                            UiNode::row()
                                .h(22.0)
                                .pad(Insets::xy(8.0, 0.0))
                                .radius(6.0)
                                .fill(p.chip_bg)
                                .align_items(Align::Center)
                                .child(UiNode::label(
                                    "Per-Monitor V2",
                                    TextStyle::new(10.0, 600, p.text_muted),
                                )),
                        ),
                    ],
                ),
                section_card(
                    p,
                    "MEMORY & PROCESS DIAGNOSTICS",
                    vec![
                        setting_row(
                            p,
                            "Process RAM",
                            "Live private commit and resident working set of kanso-daemon",
                            UiNode::row()
                                .h(22.0)
                                .pad(Insets::xy(8.0, 0.0))
                                .radius(6.0)
                                .fill(p.chip_bg)
                                .align_items(Align::Center)
                                .child(UiNode::label(
                                    ram_summary,
                                    TextStyle::new(10.0, 600, p.text).tabular(),
                                )),
                        ),
                        setting_row(
                            p,
                            "Active GPU Surfaces",
                            "Windows sharing one D3D11/Direct2D/DirectComposition device",
                            UiNode::row()
                                .h(22.0)
                                .pad(Insets::xy(8.0, 0.0))
                                .radius(6.0)
                                .fill(p.chip_bg)
                                .align_items(Align::Center)
                                .child(UiNode::label(
                                    surfaces_summary,
                                    TextStyle::new(10.0, 600, p.text).tabular(),
                                )),
                        ),
                        setting_row(
                            p,
                            "Quick Search Index",
                            "In-memory compact SoA slabs (KIDX v3 streaming snapshots)",
                            UiNode::row()
                                .h(22.0)
                                .pad(Insets::xy(8.0, 0.0))
                                .radius(6.0)
                                .fill(p.chip_bg)
                                .align_items(Align::Center)
                                .child(UiNode::label(
                                    index_summary,
                                    TextStyle::new(10.0, 600, p.text).tabular(),
                                )),
                        ),
                    ],
                ),
                section_card(
                    p,
                    "RECOVERY & RESET",
                    vec![
                        setting_row(
                            p,
                            "Reset Configuration",
                            "Restore default layout, glass, theme, dimensions, and privacy toggles",
                            action_button(
                                p,
                                "btn-reset-defaults",
                                "Reset to Defaults",
                                hovered_id,
                                false,
                            ),
                        ),
                        setting_row(
                            p,
                            "Emergency Taskbar Restore",
                            "Unhook shortcuts, restore Shell_TrayWnd & screen work area, and exit Kanso",
                            action_button(
                                p,
                                "btn-diag-restore-quit",
                                "Restore Taskbar & Quit",
                                hovered_id,
                                true,
                            ),
                        ),
                    ],
                ),
            ]
        }
    }
}

/// Builds the complete declarative `UiNode` tree for the dedicated two-pane **Kanso Studio** window.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn build_studio_tree(
    tab: StudioTab,
    cfg: &ReplacementTaskbarConfig,
    notch: &NotchConfig,
    hovered_id: Option<&str>,
    status_line: &str,
    monitor_info: &str,
    width_pt: f32,
    height_pt: f32,
) -> UiNode {
    build_studio_tree_scrolled(
        tab,
        cfg,
        notch,
        hovered_id,
        status_line,
        monitor_info,
        width_pt,
        height_pt,
        0.0,
    )
}

/// Builds the **Kanso Studio** tree with a vertically scrollable detail body pane.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn build_studio_tree_scrolled(
    tab: StudioTab,
    cfg: &ReplacementTaskbarConfig,
    notch: &NotchConfig,
    hovered_id: Option<&str>,
    status_line: &str,
    monitor_info: &str,
    width_pt: f32,
    height_pt: f32,
    scroll_y: f32,
) -> UiNode {
    build_studio_tree_with_diagnostics(
        tab,
        cfg,
        notch,
        hovered_id,
        status_line,
        monitor_info,
        width_pt,
        height_pt,
        scroll_y,
        None,
    )
}

/// Builds the **Kanso Studio** tree with optional live [`MemoryDiagnostics`] for the Diagnostics tab.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn build_studio_tree_with_diagnostics(
    tab: StudioTab,
    cfg: &ReplacementTaskbarConfig,
    notch: &NotchConfig,
    hovered_id: Option<&str>,
    status_line: &str,
    monitor_info: &str,
    width_pt: f32,
    height_pt: f32,
    scroll_y: f32,
    mem_diag: Option<&MemoryDiagnostics>,
) -> UiNode {
    let p = studio_palette(cfg.theme);

    // 2×2 Kanso brand mark
    let sq = |a: f32| {
        UiNode::row()
            .size(6.0, 6.0)
            .radius(1.5)
            .fill(p.accent.with_alpha(a))
    };
    let brand_mark = UiNode::col()
        .size(28.0, 28.0)
        .radius(8.0)
        .fill(p.accent_soft)
        .border(0.75, p.accent.with_alpha(0.5))
        .justify(Align::Center)
        .align_items(Align::Center)
        .gap(2.0)
        .child(UiNode::row().gap(2.0).child(sq(0.95)).child(sq(0.65)))
        .child(UiNode::row().gap(2.0).child(sq(0.65)).child(sq(0.95)));

    let sidebar = UiNode::col()
        .w(216.0)
        .h(height_pt)
        .pad(Insets::xy(12.0, 14.0))
        .gap(12.0)
        .fill(p.sidebar_bg)
        .align_items(Align::Stretch)
        .child(
            UiNode::row()
                .gap(10.0)
                .align_items(Align::Center)
                .child(brand_mark)
                .child(
                    UiNode::col()
                        .gap(1.0)
                        .align_items(Align::Start)
                        .child(UiNode::label("Kanso", TextStyle::new(14.0, 700, p.text)))
                        .child(UiNode::label(
                            "Studio · v0.3",
                            TextStyle::new(10.0, 500, p.text_muted),
                        )),
                ),
        )
        .child(
            UiNode::col()
                .gap(3.0)
                .align_items(Align::Stretch)
                .child(UiNode::row().pad(Insets::xy(8.0, 2.0)).child(UiNode::label(
                    "TASKBAR",
                    TextStyle::new(9.5, 700, p.text_muted),
                )))
                .child(nav_item(
                    p,
                    StudioTab::Appearance,
                    "Appearance",
                    tab,
                    hovered_id,
                ))
                .child(nav_item(
                    p,
                    StudioTab::Dimensions,
                    "Dimensions",
                    tab,
                    hovered_id,
                ))
                .child(nav_item(
                    p,
                    StudioTab::ShellPrivacy,
                    "Shell & Privacy",
                    tab,
                    hovered_id,
                ))
                .child(nav_item(
                    p,
                    StudioTab::Shortcuts,
                    "Shortcuts",
                    tab,
                    hovered_id,
                )),
        )
        .child(
            UiNode::col()
                .gap(3.0)
                .align_items(Align::Stretch)
                .child(UiNode::row().pad(Insets::xy(8.0, 2.0)).child(UiNode::label(
                    "WORKSPACE",
                    TextStyle::new(9.5, 700, p.text_muted),
                )))
                .child(nav_item(
                    p,
                    StudioTab::Notch,
                    "Dynamic Notch",
                    tab,
                    hovered_id,
                ))
                .child(nav_item(p, StudioTab::Modules, "Modules", tab, hovered_id))
                .child(nav_item(
                    p,
                    StudioTab::Diagnostics,
                    "Diagnostics",
                    tab,
                    hovered_id,
                )),
        )
        .child(UiNode::spacer())
        .child(
            UiNode::col()
                .gap(8.0)
                .align_items(Align::Stretch)
                .child(
                    UiNode::row()
                        .h(24.0)
                        .pad(Insets::xy(10.0, 0.0))
                        .radius(7.0)
                        .fill(p.ok_bg)
                        .align_items(Align::Center)
                        .child(UiNode::label(
                            "Zero Registry · In-Memory",
                            TextStyle::new(9.5, 650, p.ok_text),
                        )),
                )
                .child(action_button(
                    p,
                    "btn-restore-quit",
                    "Restore Taskbar & Quit",
                    hovered_id,
                    true,
                )),
        );

    let detail_w = (width_pt - 217.0).max(400.0);
    let optical_chip = format!("{} · {}", cfg.layout.label(), cfg.glass_style.label());

    let header = UiNode::row()
        .h(62.0)
        .pad(Insets::xy(22.0, 0.0))
        .justify(Align::SpaceBetween)
        .align_items(Align::Center)
        .child(
            UiNode::col()
                .gap(2.0)
                .align_items(Align::Start)
                .child(UiNode::label(
                    tab.title(),
                    TextStyle::new(17.0, 700, p.text),
                ))
                .child(UiNode::label(
                    tab.subtitle(),
                    TextStyle::new(10.5, 400, p.text_muted),
                )),
        )
        .child(
            UiNode::row()
                .gap(8.0)
                .align_items(Align::Center)
                .child(
                    UiNode::row()
                        .h(26.0)
                        .pad(Insets::xy(10.0, 0.0))
                        .radius(7.0)
                        .fill(p.chip_bg)
                        .border(0.6, p.border)
                        .align_items(Align::Center)
                        .child(UiNode::label(
                            optical_chip,
                            TextStyle::new(10.0, 600, p.text_muted),
                        )),
                )
                .child(action_button(
                    p,
                    "btn-close-studio",
                    "Close Studio",
                    hovered_id,
                    false,
                )),
        );

    let body_cards = build_tab_body(tab, cfg, notch, p, hovered_id, monitor_info, mem_diag);
    let body_h = (height_pt - 94.0).max(160.0);
    let body_content = UiNode::col()
        .pad(Insets::xy(22.0, 14.0))
        .gap(12.0)
        .align_items(Align::Stretch)
        .children(body_cards);
    let body = UiNode::col()
        .h(body_h)
        .align_items(Align::Stretch)
        .scroll_y(scroll_y)
        .child(body_content);

    let footer = UiNode::row()
        .h(30.0)
        .pad(Insets::xy(22.0, 0.0))
        .align_items(Align::Center)
        .child(UiNode::label(
            status_line,
            TextStyle::new(10.0, 500, p.text_muted),
        ));

    let detail = UiNode::col()
        .w(detail_w)
        .h(height_pt)
        .fill(p.bg)
        .align_items(Align::Stretch)
        .child(header)
        .child(UiNode::row().h(1.0).fill(p.border))
        .child(body)
        .child(UiNode::row().h(1.0).fill(p.border))
        .child(footer);

    UiNode::row()
        .size(width_pt, height_pt)
        .fill(p.bg)
        .align_items(Align::Stretch)
        .child(sidebar)
        .child(UiNode::row().w(1.0).h(height_pt).fill(p.border))
        .child(detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanso_ui::layout::compute_layout;

    #[test]
    fn studio_renders_all_tabs_in_dark_and_daylight_themes() {
        let mut cfg = ReplacementTaskbarConfig::default();
        let notch = NotchConfig::default();
        for theme in [BarTheme::ObsidianGlass, BarTheme::DaylightGlass] {
            cfg.theme = theme;
            for tab in [
                StudioTab::Appearance,
                StudioTab::Dimensions,
                StudioTab::ShellPrivacy,
                StudioTab::Shortcuts,
                StudioTab::Notch,
                StudioTab::Modules,
                StudioTab::Diagnostics,
            ] {
                let tree = build_studio_tree(
                    tab,
                    &cfg,
                    &notch,
                    None,
                    "Ready · Zero Registry",
                    "2560 × 1440 @ 150%",
                    940.0,
                    640.0,
                );
                let res = compute_layout(&tree, 940.0, 640.0);
                assert!(res.hit_regions.iter().any(|h| h.id == "btn-close-studio"));
                assert!(res.hit_regions.iter().any(|h| h.id == "btn-restore-quit"));
                assert!(res.hit_regions.iter().any(|h| h.id == tab.hit_id()));

                // Issue #49: every HitRegion ID within a Studio tab must be unique (no coupled hover/clicks).
                let mut seen_ids = std::collections::HashSet::new();
                for hr in &res.hit_regions {
                    assert!(
                        seen_ids.insert(hr.id.as_str()),
                        "duplicate hit_id '{}' found on Studio tab {:?}",
                        hr.id,
                        tab
                    );
                }
                if tab == StudioTab::Notch {
                    for hr in &res.hit_regions {
                        if !hr.id.starts_with("nav-") && hr.id != "btn-restore-quit" {
                            assert!(
                                hr.rect.y + hr.rect.h <= 609.0,
                                "Notch tab control '{}' overflows 940x640 footer (bottom = {:.1})",
                                hr.id,
                                hr.rect.y + hr.rect.h
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn studio_interactions_update_layout_glass_sliders_toggles_and_defaults() {
        let mut cfg = ReplacementTaskbarConfig::default();
        let mut notch = NotchConfig::default();
        let mut tab = StudioTab::Appearance;

        let act = apply_studio_interaction("layout-dock", None, &mut cfg, &mut notch, &mut tab);
        assert_eq!(cfg.layout, BarLayout::FloatingDock);
        assert!(act.reposition && act.sync_shell);

        let act = apply_studio_interaction("glass-prism", None, &mut cfg, &mut notch, &mut tab);
        assert_eq!(cfg.glass_style, GlassStyle::CrystalPrism);
        assert!(act.config_changed);

        let _ =
            apply_studio_interaction("slider-height", Some(1.0), &mut cfg, &mut notch, &mut tab);
        assert!((cfg.bar_height - 64.0).abs() < 0.01);

        // Issue #49: Floating Margin slider max (t = 1.0) must match `effective_margin()` ceiling (16 pt).
        let _ =
            apply_studio_interaction("slider-margin", Some(1.0), &mut cfg, &mut notch, &mut tab);
        assert!((cfg.margin - 16.0).abs() < 0.01);
        assert!((cfg.effective_margin() - 16.0).abs() < 0.01);

        // Diagnostics emergency restore button uses distinct hit ID and still triggers restore_and_quit.
        let diag_quit = apply_studio_interaction(
            "btn-diag-restore-quit",
            None,
            &mut cfg,
            &mut notch,
            &mut tab,
        );
        assert!(diag_quit.restore_and_quit);

        let _ =
            apply_studio_interaction("slider-frost", Some(0.25), &mut cfg, &mut notch, &mut tab);
        assert!((cfg.glass_frost - 0.25).abs() < 0.01);

        let act =
            apply_studio_interaction("toggle-auto-hide", None, &mut cfg, &mut notch, &mut tab);
        assert!(cfg.auto_hide && act.sync_shell);

        let act =
            apply_studio_interaction("notch-style-island", None, &mut cfg, &mut notch, &mut tab);
        assert_eq!(notch.style, NotchStyle::FloatingIsland);
        assert!(act.notch_changed);

        let act =
            apply_studio_interaction("toggle-notch-win-a", None, &mut cfg, &mut notch, &mut tab);
        assert!(!notch.enable_win_a_shortcut && act.notch_changed);

        let act =
            apply_studio_interaction("toggle-kanso-search", None, &mut cfg, &mut notch, &mut tab);
        assert!(!cfg.use_kanso_search && act.config_changed);
        assert!(!act.hotkeys_changed);

        let act =
            apply_studio_interaction("toggle-search-hotkey", None, &mut cfg, &mut notch, &mut tab);
        assert!(!cfg.enable_alt_space_search && act.config_changed && act.hotkeys_changed);

        let act = apply_studio_interaction(
            "toggle-search-exclude-dev",
            None,
            &mut cfg,
            &mut notch,
            &mut tab,
        );
        assert!(cfg.search_exclude_dev_caches && act.config_changed && act.search_options_changed);

        let act =
            apply_studio_interaction("search-hibernate-300", None, &mut cfg, &mut notch, &mut tab);
        assert_eq!(cfg.search_idle_hibernate_secs, 300);
        assert!(act.config_changed && act.search_options_changed);

        let act =
            apply_studio_interaction("search-hibernate-0", None, &mut cfg, &mut notch, &mut tab);
        assert_eq!(cfg.search_idle_hibernate_secs, 0);
        assert!(act.config_changed && act.search_options_changed);

        let _ =
            apply_studio_interaction("search-hibernate-300", None, &mut cfg, &mut notch, &mut tab);

        let act =
            apply_studio_interaction("btn-reset-defaults", None, &mut cfg, &mut notch, &mut tab);
        assert_eq!(cfg, ReplacementTaskbarConfig::default());
        assert_eq!(notch, NotchConfig::default());
        assert!(!cfg.search_exclude_dev_caches);
        assert_eq!(cfg.search_idle_hibernate_secs, 0);
        assert!(
            act.reposition
                && act.sync_shell
                && act.theme_changed
                && act.notch_changed
                && act.search_options_changed
        );
    }

    #[test]
    fn studio_tabs_have_unique_hit_ids_and_slider_domain_clamp_parity() {
        let cfg = ReplacementTaskbarConfig::default();
        let notch = NotchConfig::default();
        for tab in [
            StudioTab::Appearance,
            StudioTab::Dimensions,
            StudioTab::ShellPrivacy,
            StudioTab::Shortcuts,
            StudioTab::Notch,
            StudioTab::Modules,
            StudioTab::Diagnostics,
        ] {
            let tree =
                build_studio_tree(tab, &cfg, &notch, None, "Ready", "1920x1080", 940.0, 640.0);
            let layout = compute_layout(&tree, 940.0, 640.0);
            let mut seen = std::collections::HashSet::new();
            for hr in &layout.hit_regions {
                assert!(
                    seen.insert(hr.id.as_str()),
                    "duplicate hit_id '{}' on StudioTab::{tab:?}",
                    hr.id
                );
            }
        }

        // Slider min/max bounds must stay within domain clamps at t = 0.0 and t = 1.0.
        let mut c = ReplacementTaskbarConfig::default();
        let mut n = NotchConfig::default();
        let mut t = StudioTab::Dimensions;
        for &(id, min_ok, max_ok) in &[
            ("slider-height", 42.0f32, 64.0f32),
            ("slider-radius", 6.0, 26.0),
            ("slider-margin", 0.0, 16.0),
            ("slider-frost", 0.0, 1.0),
            ("slider-refraction", 0.0, 1.0),
            ("slider-notch-width", 0.85, 1.25),
        ] {
            let _ = apply_studio_interaction(id, Some(0.0), &mut c, &mut n, &mut t);
            let v0 = match id {
                "slider-height" => c.bar_height,
                "slider-radius" => c.corner_radius,
                "slider-margin" => c.margin,
                "slider-frost" => c.glass_frost,
                "slider-refraction" => c.glass_refraction,
                "slider-notch-width" => n.width_scale,
                _ => unreachable!(),
            };
            assert!(
                (v0 - min_ok).abs() < 0.01,
                "{id} min mismatch: {v0} != {min_ok}"
            );

            let _ = apply_studio_interaction(id, Some(1.0), &mut c, &mut n, &mut t);
            let v1 = match id {
                "slider-height" => c.bar_height,
                "slider-radius" => c.corner_radius,
                "slider-margin" => c.margin,
                "slider-frost" => c.glass_frost,
                "slider-refraction" => c.glass_refraction,
                "slider-notch-width" => n.width_scale,
                _ => unreachable!(),
            };
            assert!(
                (v1 - max_ok).abs() < 0.01,
                "{id} max mismatch: {v1} != {max_ok}"
            );
        }
    }

    #[test]
    fn issue5_notch_tab_scrolls_and_exposes_system_strip_toggle() {
        let cfg = ReplacementTaskbarConfig::default();
        let mut notch = NotchConfig::default();
        assert!(notch.show_system_strip);

        let top_tree = build_studio_tree_scrolled(
            StudioTab::Notch,
            &cfg,
            &notch,
            None,
            "Ready",
            "1920x1080",
            940.0,
            640.0,
            0.0,
        );
        let top_layout = compute_layout(&top_tree, 940.0, 640.0);
        assert!(
            top_layout.scroll_max_y > 0.0,
            "expected StudioTab::Notch to overflow at 940x640, got scroll_max_y={}",
            top_layout.scroll_max_y
        );

        let scrolled_tree = build_studio_tree_scrolled(
            StudioTab::Notch,
            &cfg,
            &notch,
            None,
            "Ready",
            "1920x1080",
            940.0,
            640.0,
            top_layout.scroll_max_y,
        );
        let scrolled_layout = compute_layout(&scrolled_tree, 940.0, 640.0);
        let hr = scrolled_layout
            .hit_regions
            .iter()
            .find(|r| r.id == "toggle-notch-sys")
            .expect("toggle-notch-sys must be visible after scrolling to bottom");
        assert_eq!(
            scrolled_layout
                .hit_test(hr.rect.x + hr.rect.w * 0.5, hr.rect.y + hr.rect.h * 0.5)
                .map(|r| r.id.as_str()),
            Some("toggle-notch-sys")
        );

        let mut tab = StudioTab::Notch;
        let mut cfg_mut = cfg;
        let act =
            apply_studio_interaction("toggle-notch-sys", None, &mut cfg_mut, &mut notch, &mut tab);
        assert!(act.notch_changed);
        assert!(!notch.show_system_strip);
    }

    #[test]
    fn issue130_diagnostics_tab_renders_memory_card_with_unobstructed_buttons() {
        let cfg = ReplacementTaskbarConfig::default();
        let notch = NotchConfig::default();
        let diag = MemoryDiagnostics {
            working_set_mb: 34.2,
            private_mb: 28.6,
            active_windows: 3,
            index_entries: 120_000,
            index_ram_mb: 9.8,
            index_bpe: 85.4,
        };

        for sample in [Some(&diag), None] {
            let top_tree = build_studio_tree_with_diagnostics(
                StudioTab::Diagnostics,
                &cfg,
                &notch,
                None,
                "Ready",
                "1920x1080 @ 100%",
                940.0,
                640.0,
                0.0,
                sample,
            );
            let top_layout = compute_layout(&top_tree, 940.0, 640.0);
            let mut seen = std::collections::HashSet::new();
            for hr in &top_layout.hit_regions {
                assert!(
                    seen.insert(hr.id.as_str()),
                    "duplicate hit_id '{}' on Diagnostics tab",
                    hr.id
                );
            }

            let scrolled_tree = build_studio_tree_with_diagnostics(
                StudioTab::Diagnostics,
                &cfg,
                &notch,
                None,
                "Ready",
                "1920x1080 @ 100%",
                940.0,
                640.0,
                top_layout.scroll_max_y,
                sample,
            );
            let scrolled_layout = compute_layout(&scrolled_tree, 940.0, 640.0);
            for id in ["btn-reset-defaults", "btn-diag-restore-quit"] {
                let hr = scrolled_layout
                    .hit_regions
                    .iter()
                    .find(|r| r.id == id)
                    .unwrap_or_else(|| panic!("{id} missing on Diagnostics tab"));
                assert_eq!(
                    scrolled_layout
                        .hit_test(hr.rect.x + hr.rect.w * 0.5, hr.rect.y + hr.rect.h * 0.5)
                        .map(|r| r.id.as_str()),
                    Some(id),
                    "{id} obstructed on Diagnostics tab"
                );
            }
        }
    }
}

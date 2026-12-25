//! Declarative `kanso-ui` taskbar view builder (pure Rust, unit-testable).

use kanso_core::RgbaColor;
use kanso_taskbar::{
    BarLayout, BarPosition, BarThemePalette, ReplacementTaskbarConfig, TOOLTIP_HEADROOM_PT,
    TaskbarEntry, shortcut_label_for_index,
};
use kanso_ui::{Align, GlassAppearance, Insets, TextStyle, UiNode};
use kanso_win32::SystemMetricsSnapshot;

/// Maps [`ReplacementTaskbarConfig::resolved_glass_params`] directly to [`GlassAppearance`]
/// so both presets and fine-grained frost/refraction/tint controls drive the HLSL Liquid Glass shader.
#[must_use]
pub fn glass_for_config(cfg: &ReplacementTaskbarConfig, pal: BarThemePalette) -> GlassAppearance {
    let gp = cfg.resolved_glass_params();

    let blur_sigma_pt = (0.8 + gp.frost.powf(1.5) * 14.5).clamp(0.8, 16.0);
    let refraction =
        ((gp.depth_pt / 18.0) * 0.72 + (gp.magnification - 1.0) * 4.5).clamp(0.08, 0.85);
    let dispersion = (gp.dispersion * 1.65).clamp(0.0, 0.75);
    let vibrancy = (1.62 - gp.frost * 0.36).clamp(1.12, 1.65);
    let tint_alpha = if pal.dark {
        (gp.tint_amount * 0.95).clamp(0.05, 0.55)
    } else {
        (gp.tint_amount * 1.15 + 0.04).clamp(0.08, 0.62)
    };
    let rim_alpha = if pal.dark {
        (gp.rim * 0.72).clamp(0.22, 0.95)
    } else {
        (gp.rim * 0.88).clamp(0.35, 1.0)
    };

    GlassAppearance {
        blur_sigma_pt,
        bevel_pt: gp.bevel_pt.clamp(4.0, 18.0),
        refraction,
        dispersion,
        vibrancy,
        is_dark: pal.dark,
        tint: pal.glass_tint.with_alpha(tint_alpha),
        specular_rim: RgbaColor::rgb(255, 255, 255).with_alpha(rim_alpha),
        border: pal.border,
        border_width: 0.75,
        shadow_alpha: if pal.dark { 0.38 } else { 0.20 },
    }
}

fn divider(pal: BarThemePalette, h: f32) -> UiNode {
    UiNode::row()
        .size(1.0, h)
        .radius(0.5)
        .fill(pal.border.with_alpha(0.65))
}

fn build_left_cluster(pal: BarThemePalette, hovered_id: Option<&str>) -> UiNode {
    let btn_fill = |id: &str, default_bg: RgbaColor| {
        if hovered_id == Some(id) {
            pal.active_chip_bg
        } else {
            default_bg
        }
    };

    // 2×2 Start grid icon
    let sq = |a: f32| {
        UiNode::row()
            .size(6.0, 6.0)
            .radius(1.5)
            .fill(pal.text.with_alpha(a))
    };
    let start_glyph = UiNode::col()
        .gap(2.0)
        .align_items(Align::Center)
        .justify(Align::Center)
        .child(UiNode::row().gap(2.0).child(sq(0.95)).child(sq(0.72)))
        .child(UiNode::row().gap(2.0).child(sq(0.72)).child(sq(0.95)));

    let start_btn = UiNode::row()
        .hit_id("btn-win-start")
        .size(34.0, 34.0)
        .radius(10.0)
        .justify(Align::Center)
        .align_items(Align::Center)
        .fill(btn_fill("btn-win-start", RgbaColor::new(0, 0, 0, 0)))
        .child(start_glyph);

    let search_btn = UiNode::row()
        .hit_id("btn-win-search")
        .h(32.0)
        .pad(Insets::xy(10.0, 0.0))
        .gap(6.0)
        .radius(9.5)
        .align_items(Align::Center)
        .fill(btn_fill("btn-win-search", pal.chip_bg))
        .border(0.5, pal.border.with_alpha(0.6))
        .child(UiNode::fluent_icon("\u{E721}", 11.5, pal.text_muted))
        .child(UiNode::label(
            "Search",
            TextStyle::new(11.0, 500, pal.text_muted),
        ));

    let taskview_btn = UiNode::row()
        .hit_id("btn-win-taskview")
        .size(32.0, 32.0)
        .radius(9.5)
        .justify(Align::Center)
        .align_items(Align::Center)
        .fill(btn_fill("btn-win-taskview", RgbaColor::new(0, 0, 0, 0)))
        .child(UiNode::fluent_icon("\u{E7C4}", 13.0, pal.text_muted));

    UiNode::row()
        .gap(5.0)
        .align_items(Align::Center)
        .child(start_btn)
        .child(search_btn)
        .child(taskview_btn)
}

/// Horizontal gap between adjacent app tiles in the dock.
const DOCK_TILE_GAP_PT: f32 = 6.0;

/// Hard upper bound on visible dock app entries.
pub const MAX_DOCK_ENTRIES: usize = 15;

/// Logical square size of a dock app tile for a given bar height.
#[must_use]
pub fn dock_tile_size_pt(bar_height: f32) -> f32 {
    (bar_height.clamp(42.0, 64.0) - 10.0).clamp(36.0, 46.0)
}

/// Center-to-center horizontal stride between adjacent dock tiles (used by drag-to-reorder).
#[must_use]
pub fn dock_tile_stride_pt(bar_height: f32) -> f32 {
    dock_tile_size_pt(bar_height) + DOCK_TILE_GAP_PT
}

/// Computes the maximum number of dock entries that fit inside `canvas_w_pt` without clipping
/// the left/right shell clusters (Start, Search, Clock, Settings gear, Show Desktop).
#[must_use]
pub fn max_visible_entries(canvas_w_pt: f32, cfg: &ReplacementTaskbarConfig) -> usize {
    let stride = dock_tile_stride_pt(cfg.bar_height);
    let margin = cfg.effective_margin();
    let left_cluster_w = 165.0;
    let right_cluster_w = if cfg.show_system_metrics {
        360.0
    } else {
        205.0
    };
    let chrome_w = match cfg.layout {
        BarLayout::SplitIslands => 2.0 * margin + 88.0,
        BarLayout::FloatingDock => 2.0 * margin.max(8.0) + 70.0,
        BarLayout::FullBar => 52.0,
    };
    let avail = (canvas_w_pt - left_cluster_w - right_cluster_w - chrome_w).max(0.0);
    let fit = ((avail + DOCK_TILE_GAP_PT) / stride).floor() as usize;
    fit.clamp(1, MAX_DOCK_ENTRIES)
}

#[allow(clippy::too_many_arguments)]
fn build_center_dock(
    entries: &[TaskbarEntry],
    max_entries: usize,
    hovered_id: Option<&str>,
    dragging_id: Option<&str>,
    pal: BarThemePalette,
    bar_h: f32,
    outer_radius: f32,
) -> UiNode {
    let mut dock = UiNode::row()
        .gap(DOCK_TILE_GAP_PT)
        .align_items(Align::Center);
    if entries.is_empty() {
        return dock.child(UiNode::label(
            "No open windows",
            TextStyle::new(11.0, 500, pal.text_muted),
        ));
    }

    let tile_sz = dock_tile_size_pt(bar_h);
    let icon_sz = (bar_h * 0.54).clamp(24.0, 30.0);
    let tile_radius = (outer_radius - 6.0).clamp(9.0, 13.0);

    let (visible_count, overflow_count) = if entries.len() > max_entries && max_entries >= 2 {
        let vis = max_entries - 1;
        (vis, entries.len() - vis)
    } else {
        (entries.len().min(max_entries), 0)
    };

    for entry in entries.iter().take(visible_count) {
        let hit = format!("entry:{}", entry.id);
        let is_running = !entry.windows.is_empty();
        let is_focused = entry.is_focused;
        let is_min = entry.is_minimized;
        let multi = entry.windows.len() > 1;
        let is_hovered = hovered_id == Some(hit.as_str());
        let is_dragging = dragging_id == Some(entry.id.as_str());

        let tile_bg = if is_dragging {
            pal.text.with_alpha(0.22)
        } else if is_focused {
            pal.active_chip_bg
        } else if is_hovered {
            pal.chip_bg
        } else {
            RgbaColor::new(0, 0, 0, 0)
        };

        let letter = entry
            .label
            .chars()
            .next()
            .unwrap_or('A')
            .to_uppercase()
            .to_string();

        let fallback_bg = if pal.dark {
            RgbaColor::rgb(52, 92, 148)
        } else {
            RgbaColor::rgb(37, 99, 235)
        };

        let icon_node = UiNode::icon(entry.icon_key.clone(), icon_sz)
            .radius(6.0)
            .with_fallback_badge(letter, fallback_bg);

        let indicator = if is_focused {
            let mut ind = UiNode::row().gap(2.0).child(
                UiNode::row()
                    .size(12.0, 2.5)
                    .radius(1.25)
                    .fill(pal.text.with_alpha(0.95)),
            );
            if multi {
                ind = ind.child(
                    UiNode::row()
                        .size(3.5, 2.5)
                        .radius(1.25)
                        .fill(pal.text.with_alpha(0.65)),
                );
            }
            ind
        } else if is_running && !is_min {
            let mut ind = UiNode::row().gap(2.0).child(
                UiNode::row()
                    .size(5.0, 2.5)
                    .radius(1.25)
                    .fill(pal.text.with_alpha(0.62)),
            );
            if multi {
                ind = ind.child(
                    UiNode::row()
                        .size(3.0, 2.5)
                        .radius(1.25)
                        .fill(pal.text.with_alpha(0.42)),
                );
            }
            ind
        } else if is_running {
            UiNode::row()
                .size(3.0, 2.5)
                .radius(1.25)
                .fill(pal.text_muted.with_alpha(0.5))
        } else {
            UiNode::row().size(3.0, 2.5)
        };

        let mut tile = UiNode::col()
            .hit_id(hit)
            .size(tile_sz, tile_sz)
            .radius(tile_radius)
            .justify(Align::Center)
            .align_items(Align::Center)
            .gap(3.0)
            .fill(tile_bg)
            .child(icon_node)
            .child(indicator);

        if is_focused || is_dragging {
            tile = tile.border(0.6, pal.border.with_alpha(0.75));
        }
        dock = dock.child(tile);
    }

    if overflow_count > 0 {
        let overflow_hovered = hovered_id == Some("btn-dock-overflow");
        let overflow_tile = UiNode::row()
            .hit_id("btn-dock-overflow")
            .size(tile_sz, tile_sz)
            .radius(tile_radius)
            .justify(Align::Center)
            .align_items(Align::Center)
            .fill(if overflow_hovered {
                pal.active_chip_bg
            } else {
                pal.chip_bg
            })
            .border(0.6, pal.border.with_alpha(0.65))
            .child(UiNode::label(
                format!("+{overflow_count}"),
                TextStyle::new(11.0, 650, pal.text).tabular(),
            ));
        dock = dock.child(overflow_tile);
    }

    dock
}

fn build_right_cluster(
    telemetry: &SystemMetricsSnapshot,
    cfg: &ReplacementTaskbarConfig,
    pal: BarThemePalette,
    hovered_id: Option<&str>,
) -> UiNode {
    let btn_fill = |id: &str| {
        if hovered_id == Some(id) {
            pal.active_chip_bg
        } else {
            RgbaColor::new(0, 0, 0, 0)
        }
    };

    let mut right = UiNode::row().gap(6.0).align_items(Align::Center);

    if cfg.show_system_metrics {
        let cpu_ram = format!(
            "CPU {:>2.0}% · RAM {:>2}%",
            telemetry.cpu_usage_pct.clamp(0.0, 100.0),
            telemetry.memory_load_pct.min(100)
        );
        right = right
            .child(
                UiNode::row()
                    .h(30.0)
                    .pad(Insets::xy(6.0, 0.0))
                    .align_items(Align::Center)
                    .child(UiNode::label(
                        cpu_ram,
                        TextStyle::new(10.5, 500, pal.text_muted).tabular(),
                    )),
            )
            .child(divider(pal, 16.0));
    }

    let bat_label = match telemetry.battery_pct {
        Some(pct) if telemetry.battery_charging => format!("+{pct}%"),
        Some(pct) => format!("{pct}%"),
        None => "AC".to_owned(),
    };
    let bat_glyph = if telemetry.battery_charging {
        "\u{EA93}"
    } else {
        "\u{E83F}"
    };
    let mut quick_btn = UiNode::row()
        .hit_id("btn-quick-settings")
        .h(30.0)
        .pad(Insets::xy(8.0, 0.0))
        .gap(6.0)
        .radius(8.0)
        .align_items(Align::Center)
        .fill(btn_fill("btn-quick-settings"))
        .child(UiNode::fluent_icon(
            "\u{E701}",
            11.0,
            pal.text.with_alpha(0.88),
        ))
        .child(UiNode::fluent_icon(
            "\u{E767}",
            11.0,
            pal.text.with_alpha(0.88),
        ));
    if telemetry.battery_pct.is_some() {
        quick_btn = quick_btn.child(UiNode::fluent_icon(
            bat_glyph,
            11.5,
            pal.text.with_alpha(0.9),
        ));
    }
    let quick_btn = quick_btn.child(UiNode::label(
        bat_label,
        TextStyle::new(10.5, 600, pal.text).tabular(),
    ));

    let clock_btn = UiNode::col()
        .hit_id("btn-clock-notify")
        .h(34.0)
        .pad(Insets::xy(7.0, 0.0))
        .radius(8.0)
        .justify(Align::Center)
        .align_items(Align::Center)
        .fill(btn_fill("btn-clock-notify"))
        .child(UiNode::label(
            &telemetry.clock_hm,
            TextStyle::new(11.5, 650, pal.text).centered().tabular(),
        ))
        .child(UiNode::label(
            &telemetry.date_short,
            TextStyle::new(9.0, 500, pal.text_muted).centered(),
        ));

    let settings_btn = UiNode::row()
        .hit_id("btn-open-settings")
        .size(30.0, 30.0)
        .radius(8.0)
        .justify(Align::Center)
        .align_items(Align::Center)
        .fill(btn_fill("btn-open-settings"))
        .child(UiNode::fluent_icon(
            "\u{E713}",
            13.0,
            pal.text.with_alpha(0.88),
        ));

    let show_desktop = UiNode::row()
        .hit_id("btn-show-desktop")
        .size(5.0, 22.0)
        .radius(2.5)
        .fill(if hovered_id == Some("btn-show-desktop") {
            pal.text.with_alpha(0.9)
        } else {
            pal.border.with_alpha(0.85)
        });

    right
        .child(quick_btn)
        .child(divider(pal, 16.0))
        .child(clock_btn)
        .child(divider(pal, 16.0))
        .child(settings_btn)
        .child(show_desktop)
}

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

#[allow(clippy::too_many_arguments)]
fn build_tooltip_band(
    entries: &[TaskbarEntry],
    max_entries: usize,
    hovered_id: Option<&str>,
    preview_entry_id: Option<&str>,
    dragging_id: Option<&str>,
    cfg: &ReplacementTaskbarConfig,
    pal: BarThemePalette,
    glass: GlassAppearance,
    canvas_w_pt: f32,
) -> UiNode {
    let mut band = UiNode::row()
        .size(canvas_w_pt, TOOLTIP_HEADROOM_PT)
        .justify(Align::Center)
        .align_items(Align::Center);

    if dragging_id.is_some() {
        return band;
    }

    let visible_entries = if entries.len() > max_entries && max_entries >= 2 {
        max_entries - 1
    } else {
        max_entries
    };
    let preview_entry = preview_entry_id.and_then(|entry_id| {
        entries
            .iter()
            .take(visible_entries)
            .enumerate()
            .find(|(_, e)| e.id == entry_id && e.windows.len() > 1)
    });
    let hovered_entry = hovered_id
        .and_then(|id| id.strip_prefix("entry:"))
        .and_then(|entry_id| {
            entries
                .iter()
                .take(visible_entries)
                .enumerate()
                .find(|(_, e)| e.id == entry_id)
        });

    if preview_entry.is_some() {
        // Align preview switcher flush against the dock strip (0 pt dead zone) so moving the
        // pointer vertically from a multi-window tile into a preview card never drops hover.
        band.align_items = match cfg.position {
            BarPosition::Bottom => Align::End,
            BarPosition::Top => Align::Start,
        };
    }

    if let Some((idx, entry)) = preview_entry {
        let mut switcher = UiNode::row()
            .hit_id("preview-bar")
            .h(38.0)
            .pad(Insets::xy(6.0, 0.0))
            .gap(5.0)
            .radius(11.0)
            .align_items(Align::Center)
            .glass(GlassAppearance {
                bevel_pt: (glass.bevel_pt * 0.7).clamp(4.0, 12.0),
                dispersion: glass.dispersion * 0.65,
                shadow_alpha: glass.shadow_alpha * 0.9,
                ..glass
            });

        if cfg.enable_win_number_shortcuts
            && let Some(badge) = shortcut_label_for_index(idx)
        {
            switcher = switcher.child(
                UiNode::row()
                    .h(18.0)
                    .pad(Insets::xy(5.0, 0.0))
                    .radius(5.0)
                    .align_items(Align::Center)
                    .fill(pal.active_chip_bg)
                    .border(0.6, pal.border.with_alpha(0.75))
                    .child(UiNode::label(
                        badge,
                        TextStyle::new(9.5, 650, pal.text).tabular(),
                    )),
            );
        }

        let max_cards = 5usize;
        for win in entry.windows.iter().take(max_cards) {
            let hit_id = format!("preview:{}", win.hwnd);
            let card_hovered = hovered_id == Some(hit_id.as_str());
            let fill = if card_hovered {
                pal.active_chip_bg
            } else if win.is_focused {
                pal.active_chip_bg.with_alpha(0.75)
            } else {
                pal.chip_bg
            };
            let dot_color = if win.is_focused {
                pal.text.with_alpha(0.95)
            } else if win.is_minimized {
                pal.text_muted.with_alpha(0.65)
            } else {
                pal.text.with_alpha(0.62)
            };
            let fallback_bg = if pal.dark {
                RgbaColor::rgb(52, 92, 148)
            } else {
                RgbaColor::rgb(37, 99, 235)
            };
            let letter = entry
                .label
                .chars()
                .next()
                .unwrap_or('A')
                .to_uppercase()
                .to_string();
            let title = if win.title.trim().is_empty() {
                entry.label.clone()
            } else {
                truncate_chars(&win.title, 20)
            };
            let card = UiNode::row()
                .hit_id(hit_id)
                .h(26.0)
                .pad(Insets::xy(8.0, 0.0))
                .gap(6.0)
                .radius(7.5)
                .align_items(Align::Center)
                .fill(fill)
                .border(
                    0.6,
                    if win.is_focused || card_hovered {
                        pal.border.with_alpha(0.85)
                    } else {
                        pal.border.with_alpha(0.35)
                    },
                )
                .child(UiNode::row().size(5.0, 5.0).radius(2.5).fill(dot_color))
                .child(
                    UiNode::icon(entry.icon_key.clone(), 14.0)
                        .radius(3.5)
                        .with_fallback_badge(letter, fallback_bg),
                )
                .child(UiNode::label(title, TextStyle::new(10.0, 550, pal.text)));
            switcher = switcher.child(card);
        }

        if entry.windows.len() > max_cards {
            let overflow = entry.windows.len() - max_cards;
            switcher = switcher.child(
                UiNode::row()
                    .h(22.0)
                    .pad(Insets::xy(6.0, 0.0))
                    .radius(6.0)
                    .align_items(Align::Center)
                    .fill(pal.active_chip_bg)
                    .child(UiNode::label(
                        format!("+{overflow}"),
                        TextStyle::new(9.5, 650, pal.text_muted).tabular(),
                    )),
            );
        }

        band = band.child(switcher);
        return band;
    }

    if let Some((idx, entry)) = hovered_entry {
        let mut pill = UiNode::row()
            .h(28.0)
            .pad(Insets::xy(10.0, 0.0))
            .gap(7.0)
            .radius(9.5)
            .align_items(Align::Center)
            .glass(GlassAppearance {
                bevel_pt: (glass.bevel_pt * 0.65).clamp(4.0, 12.0),
                dispersion: glass.dispersion * 0.65,
                shadow_alpha: glass.shadow_alpha * 0.85,
                ..glass
            });
        // Tooltips are visual-only overlays and should remain click-through.
        pill.interactive_surface = false;

        if cfg.enable_win_number_shortcuts
            && let Some(badge) = shortcut_label_for_index(idx)
        {
            pill = pill.child(
                UiNode::row()
                    .h(18.0)
                    .pad(Insets::xy(5.0, 0.0))
                    .radius(5.0)
                    .align_items(Align::Center)
                    .fill(pal.active_chip_bg)
                    .border(0.6, pal.border.with_alpha(0.75))
                    .child(UiNode::label(
                        badge,
                        TextStyle::new(9.5, 650, pal.text).tabular(),
                    )),
            );
        }

        let tip_text = truncate_chars(&entry.tooltip, 52);
        pill = pill.child(UiNode::label(tip_text, TextStyle::new(10.5, 550, pal.text)));

        band = band.child(pill);
    } else if hovered_id == Some("btn-dock-overflow") && entries.len() > visible_entries {
        let overflow = entries.len() - visible_entries;
        let mut pill = UiNode::row()
            .h(28.0)
            .pad(Insets::xy(10.0, 0.0))
            .radius(9.5)
            .align_items(Align::Center)
            .glass(GlassAppearance {
                bevel_pt: (glass.bevel_pt * 0.65).clamp(4.0, 12.0),
                dispersion: glass.dispersion * 0.65,
                shadow_alpha: glass.shadow_alpha * 0.85,
                ..glass
            })
            .child(UiNode::label(
                format!("+{overflow} more (Task View)"),
                TextStyle::new(10.5, 550, pal.text),
            ));
        pill.interactive_surface = false;
        band = band.child(pill);
    }

    band
}

/// Builds the complete declarative `UiNode` tree for the taskbar overlay canvas.
#[must_use]
pub fn build_taskbar_tree(
    cfg: &ReplacementTaskbarConfig,
    entries: &[TaskbarEntry],
    telemetry: &SystemMetricsSnapshot,
    hovered_id: Option<&str>,
    dragging_id: Option<&str>,
    bar_visible: bool,
    canvas_w_pt: f32,
    canvas_h_pt: f32,
) -> UiNode {
    build_taskbar_tree_with_preview(
        cfg,
        entries,
        telemetry,
        hovered_id,
        None,
        dragging_id,
        bar_visible,
        canvas_w_pt,
        canvas_h_pt,
    )
}

/// Builds the taskbar overlay tree with an optional sticky multi-window hover preview switcher.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn build_taskbar_tree_with_preview(
    cfg: &ReplacementTaskbarConfig,
    entries: &[TaskbarEntry],
    telemetry: &SystemMetricsSnapshot,
    hovered_id: Option<&str>,
    preview_entry_id: Option<&str>,
    dragging_id: Option<&str>,
    bar_visible: bool,
    canvas_w_pt: f32,
    canvas_h_pt: f32,
) -> UiNode {
    if !bar_visible {
        // Hidden in auto-hide mode: emit empty transparent non-interactive tree (100% click-through).
        return UiNode::row().size(canvas_w_pt, canvas_h_pt);
    }

    let pal = cfg.theme.palette();
    let glass = glass_for_config(cfg, pal);
    let margin = cfg.effective_margin();
    let bar_h = cfg.bar_height.clamp(42.0, 64.0);
    let radius = cfg.effective_radius();
    let max_entries = max_visible_entries(canvas_w_pt, cfg);

    let tooltip_band = build_tooltip_band(
        entries,
        max_entries,
        hovered_id,
        preview_entry_id,
        dragging_id,
        cfg,
        pal,
        glass,
        canvas_w_pt,
    );
    let left_cluster = build_left_cluster(pal, hovered_id);
    let center_dock = build_center_dock(
        entries,
        max_entries,
        hovered_id,
        dragging_id,
        pal,
        bar_h,
        radius,
    );
    let right_cluster = build_right_cluster(telemetry, cfg, pal, hovered_id);

    let strip = match cfg.layout {
        BarLayout::SplitIslands => {
            let left_island = UiNode::row()
                .hit_id("island-left")
                .h(bar_h)
                .pad(Insets::xy(10.0, 0.0))
                .radius(radius)
                .glass(glass)
                .align_items(Align::Center)
                .child(left_cluster);

            let center_island = UiNode::row()
                .hit_id("island-center")
                .h(bar_h)
                .pad(Insets::xy(12.0, 0.0))
                .radius(radius)
                .glass(glass)
                .align_items(Align::Center)
                .child(center_dock);

            let right_island = UiNode::row()
                .hit_id("island-right")
                .h(bar_h)
                .pad(Insets::xy(10.0, 0.0))
                .radius(radius)
                .glass(glass)
                .align_items(Align::Center)
                .child(right_cluster);

            UiNode::row()
                .w(canvas_w_pt)
                .h(bar_h)
                .pad(Insets::xy(margin, 0.0))
                .justify(Align::SpaceBetween)
                .align_items(Align::Center)
                .child(left_island)
                .child(center_island)
                .child(right_island)
        }
        BarLayout::FloatingDock => {
            let dock = UiNode::row()
                .hit_id("island-dock")
                .h(bar_h)
                .pad(Insets::xy(14.0, 0.0))
                .gap(10.0)
                .radius(radius)
                .glass(glass)
                .align_items(Align::Center)
                .child(left_cluster)
                .child(divider(pal, 20.0))
                .child(center_dock)
                .child(divider(pal, 20.0))
                .child(right_cluster);

            UiNode::row()
                .w(canvas_w_pt)
                .h(bar_h)
                .justify(Align::Center)
                .align_items(Align::Center)
                .child(dock)
        }
        BarLayout::FullBar => UiNode::row()
            .hit_id("island-full")
            .w(canvas_w_pt)
            .h(bar_h)
            .pad(Insets::xy(14.0, 0.0))
            .radius(0.0)
            .glass(glass)
            .justify(Align::SpaceBetween)
            .align_items(Align::Center)
            .child(left_cluster)
            .child(center_dock)
            .child(right_cluster),
    };

    let root_pad = match cfg.position {
        BarPosition::Bottom => Insets {
            left: 0.0,
            top: 0.0,
            right: 0.0,
            bottom: margin,
        },
        BarPosition::Top => Insets {
            left: 0.0,
            top: margin,
            right: 0.0,
            bottom: 0.0,
        },
    };
    let root = UiNode::col()
        .size(canvas_w_pt, canvas_h_pt)
        .pad(root_pad)
        .align_items(Align::Stretch);

    match cfg.position {
        BarPosition::Bottom => root.justify(Align::End).child(tooltip_band).child(strip),
        BarPosition::Top => root.justify(Align::Start).child(strip).child(tooltip_band),
    }
}

/// Computes minimal `SetWindowRgn` bounding boxes covering both interactive islands and
/// non-interactive visual glass pills (such as active hover tooltips) with `10 pt` shadow padding,
/// collapsing any rectangle completely contained inside a larger rectangle so GDI only combines
/// ~3–4 regions instead of ~28 overlapping child buttons.
#[must_use]
pub fn compute_window_region_rects(
    layout: &kanso_ui::LayoutResult,
    y_offset_pt: f32,
    canvas_w_pt: f32,
    canvas_h_pt: f32,
) -> Vec<kanso_ui::Rect> {
    const SHADOW_PAD_PT: f32 = 10.0;
    let push_padded = |r: kanso_ui::Rect, out: &mut Vec<kanso_ui::Rect>| {
        let x1 = (r.x - SHADOW_PAD_PT).max(0.0);
        let y1 = (r.y + y_offset_pt - SHADOW_PAD_PT).max(0.0);
        let x2 = (r.x + r.w + SHADOW_PAD_PT).min(canvas_w_pt);
        let y2 = (r.y + y_offset_pt + r.h + SHADOW_PAD_PT).min(canvas_h_pt);
        let w = (x2 - x1).max(0.0);
        let h = (y2 - y1).max(0.0);
        if w > 0.0 && h > 0.0 {
            out.push(kanso_ui::Rect::new(x1, y1, w, h));
        }
    };

    let mut raw = Vec::with_capacity(layout.interactive_rects.len() + 2);
    for &r in &layout.interactive_rects {
        push_padded(r, &mut raw);
    }
    for cmd in &layout.commands {
        if let kanso_ui::DrawCmd::GlassPill { rect, .. } = cmd {
            push_padded(*rect, &mut raw);
        }
    }

    collapse_contained_rects(raw)
}

/// Drops any rectangle contained within an already-kept larger rectangle so
/// `CreateRectRgn` / `CombineRgn` only processes minimal outer island/tooltip hulls.
///
/// Sorts by descending area and checks containment strictly against already-`kept` rectangles,
/// which is acyclic by construction and guarantees no hull is ever dropped by epsilon cycles.
#[must_use]
pub fn collapse_contained_rects(mut rects: Vec<kanso_ui::Rect>) -> Vec<kanso_ui::Rect> {
    rects.sort_by(|a, b| (b.w * b.h).total_cmp(&(a.w * a.h)));
    let mut kept: Vec<kanso_ui::Rect> = Vec::with_capacity(rects.len().min(6));
    for a in rects {
        let a_r = a.x + a.w;
        let a_b = a.y + a.h;
        let covered = kept.iter().any(|b| {
            let b_r = b.x + b.w;
            let b_b = b.y + b.h;
            a.x >= b.x - 0.01 && a.y >= b.y - 0.01 && a_r <= b_r + 0.01 && a_b <= b_b + 0.01
        });
        if !covered {
            kept.push(a);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanso_taskbar::{BarTheme, GlassStyle, sample_taskbar_entries};
    use kanso_ui::DrawCmd;
    use kanso_ui::layout::compute_layout;

    fn sample_telemetry() -> SystemMetricsSnapshot {
        SystemMetricsSnapshot {
            cpu_usage_pct: 14.0,
            memory_load_pct: 52,
            memory_used_gb: 8.3,
            memory_total_gb: 16.0,
            clock_hm: "10:45".to_owned(),
            date_short: "Mon, Dec 7".to_owned(),
            battery_pct: Some(88),
            battery_charging: false,
        }
    }

    #[test]
    fn taskbar_tree_renders_all_layouts_edges_and_click_through_when_hidden() {
        let entries = sample_taskbar_entries();
        let telemetry = sample_telemetry();

        let mut cfg = ReplacementTaskbarConfig::default();
        for position in [BarPosition::Bottom, BarPosition::Top] {
            cfg.position = position;
            for layout in [
                BarLayout::SplitIslands,
                BarLayout::FloatingDock,
                BarLayout::FullBar,
            ] {
                cfg.layout = layout;
                let h = cfg.canvas_height_pt();
                let tree =
                    build_taskbar_tree(&cfg, &entries, &telemetry, None, None, true, 1707.0, h);
                let res = compute_layout(&tree, 1707.0, h);
                assert!(res.hit_regions.iter().any(|r| r.id == "btn-win-start"));
                assert!(res.hit_regions.iter().any(|r| r.id == "btn-clock-notify"));
                assert!(res.hit_regions.iter().any(|r| r.id == "btn-open-settings"));
                assert!(res.hit_regions.iter().any(|r| r.id == "entry:sample-zen"));
            }
        }

        // Hidden bar must have zero interactive rects (100% click-through).
        let h = cfg.canvas_height_pt();
        let hidden_tree =
            build_taskbar_tree(&cfg, &entries, &telemetry, None, None, false, 1707.0, h);
        let hidden_res = compute_layout(&hidden_tree, 1707.0, h);
        assert!(hidden_res.interactive_rects.is_empty());
        assert!(hidden_res.commands.is_empty());
    }

    #[test]
    fn hovering_dock_entry_renders_tooltip_and_win_number_shortcut_badge() {
        let entries = sample_taskbar_entries();
        let telemetry = sample_telemetry();
        let mut cfg = ReplacementTaskbarConfig::default();
        let h = cfg.canvas_height_pt();

        // Slot index 1 (`sample-zen`) should display "Win+2" and its tooltip text.
        let tree = build_taskbar_tree(
            &cfg,
            &entries,
            &telemetry,
            Some("entry:sample-zen"),
            None,
            true,
            1707.0,
            h,
        );
        let res = compute_layout(&tree, 1707.0, h);
        let texts: Vec<&str> = res
            .commands
            .iter()
            .filter_map(|c| match c {
                DrawCmd::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            texts.contains(&"Win+2"),
            "expected Win+2 badge, got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("Zen Browser")),
            "expected tooltip text, got {texts:?}"
        );

        // Disabling shortcuts hides the "Win+2" keycap while keeping the tooltip.
        cfg.enable_win_number_shortcuts = false;
        let tree_no_hk = build_taskbar_tree(
            &cfg,
            &entries,
            &telemetry,
            Some("entry:sample-zen"),
            None,
            true,
            1707.0,
            h,
        );
        let res_no_hk = compute_layout(&tree_no_hk, 1707.0, h);
        let texts_no_hk: Vec<&str> = res_no_hk
            .commands
            .iter()
            .filter_map(|c| match c {
                DrawCmd::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(!texts_no_hk.contains(&"Win+2"));
        assert!(texts_no_hk.iter().any(|t| t.contains("Zen Browser")));
    }

    #[test]
    fn glass_for_config_respects_resolved_glass_params_and_custom_overrides() {
        let mut cfg = ReplacementTaskbarConfig::default();
        cfg.select_glass_style(GlassStyle::LiquidGlass);
        let pal = cfg.theme.palette();

        let low_frost = {
            cfg.glass_frost = 0.15;
            glass_for_config(&cfg, pal)
        };
        let high_frost = {
            cfg.glass_frost = 0.90;
            glass_for_config(&cfg, pal)
        };
        assert!(high_frost.blur_sigma_pt > low_frost.blur_sigma_pt);

        let low_ref = {
            cfg.glass_refraction = 0.10;
            glass_for_config(&cfg, pal)
        };
        let high_ref = {
            cfg.glass_refraction = 0.95;
            glass_for_config(&cfg, pal)
        };
        assert!(high_ref.refraction > low_ref.refraction);
        assert!(high_ref.dispersion > low_ref.dispersion);

        let prism_tint = {
            cfg.select_glass_style(GlassStyle::CrystalPrism);
            glass_for_config(&cfg, pal)
        };
        let smoked_tint = {
            cfg.select_glass_style(GlassStyle::SmokedGlass);
            glass_for_config(&cfg, pal)
        };
        assert!(smoked_tint.tint.a > prism_tint.tint.a);
    }

    #[test]
    fn dark_and_daylight_themes_render_distinct_glass_surfaces() {
        let mut cfg = ReplacementTaskbarConfig::default();
        cfg.theme = BarTheme::ObsidianGlass;
        let dark_g = glass_for_config(&cfg, cfg.theme.palette());
        assert!(dark_g.is_dark);

        cfg.theme = BarTheme::DaylightGlass;
        let light_g = glass_for_config(&cfg, cfg.theme.palette());
        assert!(!light_g.is_dark);
        assert_ne!(dark_g.tint, light_g.tint);
    }

    #[test]
    fn hover_tooltip_is_included_in_window_region_while_remaining_click_through() {
        let entries = sample_taskbar_entries();
        let telemetry = sample_telemetry();
        let cfg = ReplacementTaskbarConfig::default();
        let h = cfg.canvas_height_pt();

        let hovered_tree = build_taskbar_tree(
            &cfg,
            &entries,
            &telemetry,
            Some("entry:sample-zen"),
            None,
            true,
            1707.0,
            h,
        );
        let hovered_res = compute_layout(&hovered_tree, 1707.0, h);
        let tip_rect = hovered_res
            .commands
            .iter()
            .filter_map(|c| match c {
                DrawCmd::GlassPill { rect, .. } if rect.h <= 30.0 => Some(*rect),
                _ => None,
            })
            .next()
            .expect("hover tooltip GlassPill");

        // Tooltip itself stays click-through (excluded from interactive_rects).
        assert!(
            !hovered_res
                .is_interactive_point(tip_rect.x + tip_rect.w * 0.5, tip_rect.y + tip_rect.h * 0.5)
        );

        // Yet SetWindowRgn encloses the full tooltip pill so Windows does not clip it.
        let regions = compute_window_region_rects(&hovered_res, 0.0, 1707.0, h);
        assert!(regions.iter().any(|r| {
            r.x <= tip_rect.x
                && r.y <= tip_rect.y
                && r.x + r.w >= tip_rect.x + tip_rect.w
                && r.y + r.h >= tip_rect.y + tip_rect.h
        }));

        // When not hovered, the tooltip headroom stays outside the window region.
        let idle_tree = build_taskbar_tree(&cfg, &entries, &telemetry, None, None, true, 1707.0, h);
        let idle_res = compute_layout(&idle_tree, 1707.0, h);
        let idle_regions = compute_window_region_rects(&idle_res, 0.0, 1707.0, h);
        assert!(!idle_regions.iter().any(|r| r.contains(1707.0 * 0.5, 6.0)));
    }

    #[test]
    fn full_matrix_layouts_edges_themes_and_styles_produce_unobstructed_hits() {
        let entries = sample_taskbar_entries();
        let telemetry = sample_telemetry();
        let core_ids = [
            "btn-win-start",
            "btn-win-search",
            "btn-win-taskview",
            "btn-quick-settings",
            "btn-clock-notify",
            "btn-open-settings",
            "btn-show-desktop",
            "entry:sample-zen",
        ];

        for layout in BarLayout::ALL {
            for position in BarPosition::ALL {
                for theme in BarTheme::ALL {
                    for style in GlassStyle::ALL {
                        let mut cfg = ReplacementTaskbarConfig {
                            layout,
                            position,
                            theme,
                            ..ReplacementTaskbarConfig::default()
                        };
                        cfg.select_glass_style(style);

                        let h = cfg.canvas_height_pt();
                        let tree = build_taskbar_tree(
                            &cfg, &entries, &telemetry, None, None, true, 1707.0, h,
                        );
                        let res = compute_layout(&tree, 1707.0, h);
                        let glass_pills = res
                            .commands
                            .iter()
                            .filter(|c| matches!(c, DrawCmd::GlassPill { .. }))
                            .count();
                        assert!(glass_pills >= 1);

                        let regions = compute_window_region_rects(&res, 0.0, 1707.0, h);
                        assert!(!regions.is_empty());
                        // Contained child buttons must collapse into minimal outer island + tooltip hulls (<= 5).
                        assert!(
                            regions.len() <= 5,
                            "expected <= 5 collapsed region rects (3 islands + tooltip), got {}",
                            regions.len()
                        );

                        for id in core_ids {
                            let hr = res
                                .hit_regions
                                .iter()
                                .find(|r| r.id == id)
                                .unwrap_or_else(|| panic!("missing hit region {id}"));
                            assert!(hr.rect.w > 0.0 && hr.rect.h > 0.0);
                            let cx = hr.rect.x + hr.rect.w * 0.5;
                            let cy = hr.rect.y + hr.rect.h * 0.5;
                            assert_eq!(
                                res.hit_test(cx, cy).map(|r| r.id.as_str()),
                                Some(id),
                                "hit region {id} obstructed in {layout:?}/{position:?}"
                            );
                            assert!(res.is_interactive_point(cx, cy));
                            assert!(regions.iter().any(|rr| rr.contains(cx, cy)));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn collapse_contained_rects_never_drops_epsilon_close_or_chained_hulls() {
        use kanso_ui::Rect;

        let is_covered = |r: Rect, kept: &[Rect]| {
            kept.iter().any(|k| {
                r.x >= k.x - 0.01
                    && r.y >= k.y - 0.01
                    && (r.x + r.w) <= (k.x + k.w) + 0.01
                    && (r.y + r.h) <= (k.y + k.h) + 0.01
            })
        };

        // Exact issue #64 counterexample: opposite-edge 0.008 pt delta caused mutual containment
        // with |w_a - w_b| = 0.016 > 0.01, previously dropping BOTH rects.
        let a = Rect::new(10.0, 10.0, 100.0, 50.0);
        let b = Rect::new(10.008, 10.0, 99.984, 50.0);
        for input in [vec![a, b], vec![b, a]] {
            let kept = collapse_contained_rects(input.clone());
            assert_eq!(
                kept.len(),
                1,
                "expected larger outer hull to survive: {kept:?}"
            );
            assert_eq!(kept[0], a);
            for r in input {
                assert!(is_covered(r, &kept), "rect {r:?} not covered by {kept:?}");
            }
        }

        // 3-rectangle epsilon chain: shifting by 0.008 pt per step must remain non-empty
        // and cover every input rectangle.
        let r1 = Rect::new(20.0, 10.0, 100.0, 48.0);
        let r2 = Rect::new(20.008, 10.0, 99.992, 48.0);
        let r3 = Rect::new(20.016, 10.0, 99.984, 48.0);
        let chain = vec![r3, r2, r1];
        let kept_chain = collapse_contained_rects(chain.clone());
        assert!(!kept_chain.is_empty());
        for r in chain {
            assert!(
                is_covered(r, &kept_chain),
                "chain rect {r:?} not covered by {kept_chain:?}"
            );
        }

        // Disjoint islands and strict child containment work cleanly.
        let island_l = Rect::new(0.0, 0.0, 120.0, 52.0);
        let child_l = Rect::new(10.0, 6.0, 40.0, 40.0);
        let island_r = Rect::new(500.0, 0.0, 140.0, 52.0);
        let kept_islands = collapse_contained_rects(vec![child_l, island_l, island_r]);
        assert_eq!(kept_islands.len(), 2);
        assert!(is_covered(child_l, &kept_islands));
        assert!(is_covered(island_l, &kept_islands));
        assert!(is_covered(island_r, &kept_islands));

        assert!(collapse_contained_rects(Vec::new()).is_empty());
    }

    #[test]
    fn issue85_narrow_displays_cap_dock_entries_and_never_clip_shell_controls() {
        let entries: Vec<TaskbarEntry> = (0..15)
            .map(|i| TaskbarEntry {
                id: format!("app-{i}"),
                label: format!("App {i}"),
                tooltip: format!("Application {i}"),
                icon_key: format!("icon-{i}"),
                launch_path: None,
                windows: Vec::new(),
                is_focused: i == 0,
                is_minimized: false,
                accent_hue: (i * 20) as f32,
            })
            .collect();
        let telemetry = sample_telemetry();
        let required_controls = [
            "btn-win-start",
            "btn-win-search",
            "btn-clock-notify",
            "btn-open-settings",
            "btn-show-desktop",
        ];

        let default_cfg = ReplacementTaskbarConfig::default();
        assert_eq!(max_visible_entries(1707.0, &default_cfg), 15);
        assert!(max_visible_entries(1280.0, &default_cfg) < 15);
        assert!(
            max_visible_entries(1097.0, &default_cfg) < max_visible_entries(1280.0, &default_cfg)
        );

        for canvas_w_pt in [1280.0_f32, 1097.0_f32] {
            for layout in BarLayout::ALL {
                for bar_height in [52.0_f32, 64.0_f32] {
                    let cfg = ReplacementTaskbarConfig {
                        layout,
                        bar_height,
                        show_system_metrics: true,
                        ..ReplacementTaskbarConfig::default()
                    };
                    let expected_cap = max_visible_entries(canvas_w_pt, &cfg);
                    let h = cfg.canvas_height_pt();
                    let tree = build_taskbar_tree(
                        &cfg,
                        &entries,
                        &telemetry,
                        None,
                        None,
                        true,
                        canvas_w_pt,
                        h,
                    );
                    let res = compute_layout(&tree, canvas_w_pt, h);
                    let regions = compute_window_region_rects(&res, 0.0, canvas_w_pt, h);

                    let rendered_entries = res
                        .hit_regions
                        .iter()
                        .filter(|r| r.id.starts_with("entry:"))
                        .count();
                    let overflow_pills = res
                        .hit_regions
                        .iter()
                        .filter(|r| r.id == "btn-dock-overflow")
                        .count();
                    assert_eq!(
                        rendered_entries + overflow_pills,
                        expected_cap,
                        "expected {expected_cap} rendered slots (entries + overflow) for {layout:?} w={canvas_w_pt} h={bar_height}"
                    );
                    if entries.len() > expected_cap && expected_cap >= 2 {
                        assert_eq!(overflow_pills, 1);
                    }

                    for id in required_controls {
                        let hr = res
                            .hit_regions
                            .iter()
                            .find(|r| r.id == id)
                            .unwrap_or_else(|| {
                                panic!("missing {id} for {layout:?} w={canvas_w_pt}")
                            });
                        assert!(
                            hr.rect.x >= 0.0 && hr.rect.x + hr.rect.w <= canvas_w_pt + 0.01,
                            "{id} clipped ({:?}) for {layout:?} w={canvas_w_pt} h={bar_height}",
                            hr.rect
                        );
                        let cx = hr.rect.x + hr.rect.w * 0.5;
                        let cy = hr.rect.y + hr.rect.h * 0.5;
                        assert_eq!(
                            res.hit_test(cx, cy).map(|r| r.id.as_str()),
                            Some(id),
                            "{id} obstructed for {layout:?} w={canvas_w_pt} h={bar_height}"
                        );
                        assert!(
                            regions.iter().any(|rr| rr.contains(cx, cy)),
                            "{id} outside window region for {layout:?} w={canvas_w_pt} h={bar_height}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn issue94_multi_window_hover_renders_interactive_preview_cards_with_overflow() {
        use kanso_win32::DesktopWindow;
        let cfg = ReplacementTaskbarConfig::default();
        let h = cfg.canvas_height_pt();
        let wins: Vec<DesktopWindow> = (0..7)
            .map(|i| DesktopWindow {
                hwnd: 1000 + i as isize,
                pid: 42,
                title: format!("Project File {i}"),
                exe_path: "C:\\Apps\\editor.exe".to_owned(),
                exe_stem: "editor".to_owned(),
                app_id: None,
                is_focused: i == 0,
                is_minimized: i % 2 == 1,
            })
            .collect();
        let entry = TaskbarEntry {
            id: "exe:editor".to_owned(),
            label: "Editor".to_owned(),
            tooltip: "Project File 0".to_owned(),
            icon_key: "C:\\Apps\\editor.exe".to_owned(),
            launch_path: None,
            windows: wins,
            is_focused: true,
            is_minimized: false,
            accent_hue: 210.0,
        };
        let tree = build_taskbar_tree_with_preview(
            &cfg,
            &[entry],
            &SystemMetricsSnapshot::deterministic_default(),
            Some("entry:exe:editor"),
            Some("exe:editor"),
            None,
            true,
            1920.0,
            h,
        );
        let res = compute_layout(&tree, 1920.0, h);
        let regions = compute_window_region_rects(&res, 0.0, 1920.0, h);

        for i in 0..5 {
            let pid = format!("preview:{}", 1000 + i);
            let hr = res
                .hit_regions
                .iter()
                .find(|r| r.id == pid)
                .unwrap_or_else(|| panic!("missing {pid}"));
            let cx = hr.rect.x + hr.rect.w * 0.5;
            let cy = hr.rect.y + hr.rect.h * 0.5;
            assert_eq!(
                res.hit_test(cx, cy).map(|r| r.id.as_str()),
                Some(pid.as_str())
            );
            assert!(res.is_interactive_point(cx, cy));
            assert!(regions.iter().any(|rr| rr.contains(cx, cy)));
        }
        assert!(res.hit_regions.iter().all(|r| r.id != "preview:1005"));
        let texts: Vec<&str> = res
            .commands
            .iter()
            .filter_map(|c| match c {
                kanso_ui::DrawCmd::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            texts.contains(&"+2"),
            "expected overflow badge +2, got {texts:?}"
        );
    }
}

//! Pure-Rust declarative Liquid Glass Quick Search overlay UI (`kanso-indexer` launcher).
//!
//! Kept strictly free of `unsafe` and Win32 FFI so layout invariants, hit-target reachability,
//! theme/glass parity, and UTF-8 truncation run headlessly in `cargo test`.

use kanso_core::RgbaColor;
use kanso_taskbar::ReplacementTaskbarConfig;
use kanso_ui::{Align, Insets, TextStyle, UiNode};

use crate::bar_view::glass_for_config;
use crate::interaction::{
    MAX_VISIBLE_SEARCH_RESULTS, QuickSearchInteractionState, QuickSearchStatus,
};

pub const SEARCH_PANEL_W_PT: f32 = 680.0;
pub const SEARCH_PANEL_H_PT: f32 = 472.0;
pub const SEARCH_CANVAS_PAD_PT: f32 = 16.0;
pub const SEARCH_CANVAS_W_PT: f32 = SEARCH_PANEL_W_PT + SEARCH_CANVAS_PAD_PT * 2.0;
pub const SEARCH_CANVAS_H_PT: f32 = SEARCH_PANEL_H_PT + SEARCH_CANVAS_PAD_PT * 2.0;

const FILTER_CHIPS: &[(&str, &str)] = &[
    ("ext:rs", "ext:rs"),
    ("type:dir", "type:dir"),
    ("type:file", "type:file"),
    ("dm:>7d", "dm:>7d"),
    ("size:>10mb", "size:>10mb"),
    ("~", "~fuzzy"),
];

/// Formats a byte size concisely for search result rows (directories render `"Folder"`).
#[must_use]
pub fn format_file_size(bytes: u64, is_dir: bool) -> String {
    if is_dir {
        return "Folder".to_owned();
    }
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MIB {
        format!("{:.1} KB", b / KIB)
    } else if b < GIB {
        format!("{:.1} MB", b / MIB)
    } else {
        format!("{:.2} GB", b / GIB)
    }
}

/// Truncates `path` cleanly on UTF-8 character boundaries, preferring the trailing suffix.
#[must_use]
pub fn truncate_path_for_display(path: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let char_count = path.chars().count();
    if char_count <= max_chars {
        return path.to_owned();
    }
    if max_chars <= 3 {
        return ".".repeat(max_chars);
    }
    let keep_tail = max_chars - 1;
    let skip = char_count - keep_tail;
    let tail: String = path.chars().skip(skip).collect();
    format!("\u{2026}{tail}")
}

fn parent_directory_display(full_path: &str) -> String {
    let trimmed = full_path.trim_end_matches(['\\', '/']);
    match trimmed.rsplit_once(['\\', '/']) {
        Some((parent, _)) if !parent.is_empty() => truncate_path_for_display(parent, 48),
        _ => truncate_path_for_display(full_path, 48),
    }
}

/// Returns a visible query slice of at most `max_chars` characters windowed around `cursor_pos`,
/// together with the adjusted caret character index inside the returned string.
#[must_use]
pub fn window_query_around_caret(
    query: &str,
    cursor_pos: usize,
    max_chars: usize,
) -> (String, usize) {
    if max_chars == 0 {
        return (String::new(), 0);
    }
    let chars: Vec<char> = query.chars().collect();
    let caret = cursor_pos.min(chars.len());
    if chars.len() <= max_chars {
        return (query.to_owned(), caret);
    }
    let half = max_chars / 2;
    let mut start = caret.saturating_sub(half);
    let mut end = (start + max_chars).min(chars.len());
    if end - start < max_chars {
        start = end.saturating_sub(max_chars);
    }
    let prefix = start > 0;
    let suffix = end < chars.len();
    if prefix && start + 1 < end {
        start += 1;
    }
    if suffix && end > start + 1 {
        end -= 1;
    }
    let mut out = String::new();
    if prefix {
        out.push('\u{2026}');
    }
    for &c in &chars[start..end] {
        out.push(c);
    }
    if suffix {
        out.push('\u{2026}');
    }
    let out_caret = usize::from(prefix) + caret.saturating_sub(start).min(end - start);
    (out, out_caret)
}

fn status_badge_text(status: &QuickSearchStatus) -> (String, bool) {
    match status {
        QuickSearchStatus::Warming => ("Indexing...".to_owned(), false),
        QuickSearchStatus::Refreshing {
            indexed_entries,
            backend,
        } => (format!("Refreshing ({indexed_entries} · {backend})"), false),
        QuickSearchStatus::Ready {
            indexed_entries,
            backend,
            complete,
        } => {
            let suffix = if *complete { "" } else { " partial" };
            (
                format!("{indexed_entries} indexed · {backend}{suffix}"),
                true,
            )
        }
        QuickSearchStatus::Error(msg) => (truncate_path_for_display(msg, 38), false),
    }
}

/// Builds the centered Liquid Glass Quick Search overlay tree.
#[must_use]
pub fn build_search_tree(
    cfg: &ReplacementTaskbarConfig,
    state: &QuickSearchInteractionState,
) -> UiNode {
    let pal = cfg.theme.palette();
    let glass = glass_for_config(cfg, pal);
    let accent = if pal.dark {
        RgbaColor::rgb(56, 189, 248)
    } else {
        RgbaColor::rgb(2, 132, 199)
    };
    let ok_fg = if pal.dark {
        RgbaColor::rgb(110, 231, 183)
    } else {
        RgbaColor::rgb(4, 120, 87)
    };
    let hover_id = state.hovered_id.as_deref();

    let icon_btn = |id: &str, glyph: &str| {
        let bg = if hover_id == Some(id) {
            pal.active_chip_bg
        } else {
            pal.chip_bg
        };
        UiNode::row()
            .hit_id(id)
            .size(26.0, 26.0)
            .radius(7.0)
            .justify(Align::Center)
            .align_items(Align::Center)
            .fill(bg)
            .border(0.5, pal.border.with_alpha(0.65))
            .child(UiNode::fluent_icon(glyph, 11.0, pal.text_muted))
    };

    let query_display = if state.query.is_empty() {
        UiNode::label(
            "Search files, folders, ext:rs, size:>10mb, dm:>7d, ~fuzzy...",
            TextStyle::new(14.0, 400, pal.text_muted.with_alpha(0.8)),
        )
    } else if state.select_all {
        let (visible, _) = window_query_around_caret(&state.query, state.cursor_pos, 48);
        UiNode::row()
            .pad(Insets::xy(4.0, 2.0))
            .radius(4.0)
            .fill(accent.with_alpha(if pal.dark { 0.30 } else { 0.22 }))
            .child(UiNode::label(visible, TextStyle::new(15.0, 500, pal.text)))
    } else {
        let (visible, caret) = window_query_around_caret(&state.query, state.cursor_pos, 48);
        let byte_idx = visible
            .char_indices()
            .nth(caret)
            .map_or(visible.len(), |(b, _)| b);
        let before = &visible[..byte_idx];
        let after = &visible[byte_idx..];
        UiNode::label(
            format!("{before}|{after}"),
            TextStyle::new(15.0, 500, pal.text),
        )
    };

    let mut header_actions = UiNode::row().gap(6.0).align_items(Align::Center);
    if !state.query.is_empty() {
        header_actions = header_actions.child(icon_btn("search-clear", "\u{E894}"));
    }
    header_actions = header_actions
        .child(icon_btn("search-refresh", "\u{E72C}"))
        .child(icon_btn("search-close", "\u{E711}"));

    let input_header = UiNode::row()
        .h(48.0)
        .pad(Insets::xy(16.0, 0.0))
        .gap(10.0)
        .align_items(Align::Center)
        .justify(Align::SpaceBetween)
        .child(
            UiNode::row()
                .gap(10.0)
                .grow(1.0)
                .max_w(510.0)
                .align_items(Align::Center)
                .child(UiNode::fluent_icon("\u{E721}", 15.0, accent))
                .child(query_display),
        )
        .child(header_actions);

    let mut chips_row = UiNode::row().gap(5.0).align_items(Align::Center);
    for &(token, label) in FILTER_CHIPS {
        let hit_id = format!("filter:{token}");
        let is_hov = hover_id == Some(hit_id.as_str());
        chips_row = chips_row.child(
            UiNode::row()
                .hit_id(hit_id)
                .h(22.0)
                .pad(Insets::xy(8.0, 0.0))
                .radius(6.0)
                .align_items(Align::Center)
                .fill(if is_hov {
                    pal.active_chip_bg
                } else {
                    pal.chip_bg
                })
                .border(0.5, pal.border.with_alpha(0.65))
                .child(UiNode::label(
                    label,
                    TextStyle::new(10.0, 600, if is_hov { pal.text } else { pal.text_muted }),
                )),
        );
    }

    let timing_ms = state.elapsed_us as f64 / 1000.0;
    let metrics_text = if state.query.trim().is_empty() {
        String::new()
    } else if state.total_matches > state.results.len() {
        format!(
            "top {} of {} · {:.2} ms",
            state.results.len(),
            state.total_matches,
            timing_ms
        )
    } else {
        format!("{} hits · {:.2} ms", state.total_matches, timing_ms)
    };

    let filter_bar = UiNode::row()
        .h(34.0)
        .pad(Insets::xy(14.0, 0.0))
        .justify(Align::SpaceBetween)
        .align_items(Align::Center)
        .child(chips_row)
        .child(UiNode::label(
            metrics_text,
            TextStyle::new(10.0, 500, pal.text_muted).tabular(),
        ));

    let mut results_list = UiNode::col()
        .grow(1.0)
        .h(324.0)
        .gap(3.0)
        .align_items(Align::Stretch);

    if state.results.is_empty() {
        let (empty_title, empty_sub) = if state.query.trim().is_empty() {
            (
                "Type to search your local index",
                "Combine filters like ext:rs type:file dm:>7d !target ~cfg",
            )
        } else {
            (
                "No matching files found",
                "Try broadening your query or removing a filter",
            )
        };
        results_list = results_list.justify(Align::Center).child(
            UiNode::col()
                .gap(5.0)
                .align_items(Align::Center)
                .child(UiNode::fluent_icon("\u{E721}", 22.0, pal.text_muted))
                .child(UiNode::label(
                    empty_title,
                    TextStyle::new(13.0, 600, pal.text),
                ))
                .child(UiNode::label(
                    empty_sub,
                    TextStyle::new(10.5, 400, pal.text_muted),
                )),
        );
    } else {
        let max_scroll = state
            .results
            .len()
            .saturating_sub(MAX_VISIBLE_SEARCH_RESULTS);
        let start = state.scroll_offset.min(max_scroll);
        let end = (start + MAX_VISIBLE_SEARCH_RESULTS).min(state.results.len());

        for (abs_idx, item) in state.results[start..end]
            .iter()
            .enumerate()
            .map(|(i, it)| (start + i, it))
        {
            let row_id = format!("result:{abs_idx}");
            let reveal_id = format!("reveal:{abs_idx}");
            let is_selected = abs_idx == state.selected_idx;
            let is_hovered =
                hover_id == Some(row_id.as_str()) || hover_id == Some(reveal_id.as_str());
            let row_bg = if is_selected {
                accent.with_alpha(if pal.dark { 0.24 } else { 0.18 })
            } else if is_hovered {
                pal.chip_bg
            } else {
                RgbaColor::new(0, 0, 0, 0)
            };
            let glyph = if item.is_dir { "\u{E8B7}" } else { "\u{E8A5}" };
            let glyph_color = if item.is_dir { accent } else { pal.text_muted };

            let mut row = UiNode::row()
                .hit_id(row_id)
                .h(38.0)
                .pad(Insets::xy(10.0, 0.0))
                .gap(10.0)
                .radius(9.0)
                .justify(Align::SpaceBetween)
                .align_items(Align::Center)
                .fill(row_bg);
            if is_selected {
                row = row.border(0.7, accent.with_alpha(0.65));
            }

            let reveal_hovered = hover_id == Some(reveal_id.as_str());
            let reveal_btn = UiNode::row()
                .hit_id(reveal_id)
                .size(26.0, 24.0)
                .radius(6.0)
                .justify(Align::Center)
                .align_items(Align::Center)
                .fill(if reveal_hovered {
                    pal.active_chip_bg
                } else if is_selected || is_hovered {
                    pal.chip_bg
                } else {
                    RgbaColor::new(0, 0, 0, 0)
                })
                .child(UiNode::fluent_icon("\u{E8DA}", 11.0, pal.text_muted));

            row = row
                .child(
                    UiNode::row()
                        .gap(10.0)
                        .grow(1.0)
                        .max_w(470.0)
                        .align_items(Align::Center)
                        .child(UiNode::fluent_icon(glyph, 14.0, glyph_color))
                        .child(
                            UiNode::col()
                                .gap(1.0)
                                .grow(1.0)
                                .align_items(Align::Start)
                                .child(UiNode::label(
                                    truncate_path_for_display(&item.name, 40),
                                    TextStyle::new(12.0, 600, pal.text),
                                ))
                                .child(UiNode::label(
                                    parent_directory_display(&item.full_path),
                                    TextStyle::new(9.5, 400, pal.text_muted),
                                )),
                        ),
                )
                .child(
                    UiNode::row()
                        .gap(8.0)
                        .align_items(Align::Center)
                        .child(UiNode::label(
                            format_file_size(item.size, item.is_dir),
                            TextStyle::new(10.0, 500, pal.text_muted).tabular(),
                        ))
                        .child(reveal_btn),
                );

            results_list = results_list.child(row);
        }
    }

    let mut results_area = UiNode::row()
        .h(336.0)
        .pad(Insets::xy(10.0, 6.0))
        .gap(4.0)
        .align_items(Align::Center)
        .child(results_list);
    if state.results.len() > MAX_VISIBLE_SEARCH_RESULTS {
        let track_h = 324.0;
        let total = state.results.len() as f32;
        let vis = MAX_VISIBLE_SEARCH_RESULTS as f32;
        let thumb_h = ((vis / total) * track_h).clamp(24.0, track_h);
        let max_scroll = state
            .results
            .len()
            .saturating_sub(MAX_VISIBLE_SEARCH_RESULTS);
        let frac = if max_scroll > 0 {
            state.scroll_offset.min(max_scroll) as f32 / max_scroll as f32
        } else {
            0.0
        };
        let top_gap = (track_h - thumb_h) * frac;
        let mut track = UiNode::col()
            .w(4.0)
            .h(track_h)
            .radius(2.0)
            .fill(pal.border.with_alpha(0.30))
            .align_items(Align::Stretch);
        if top_gap > 0.5 {
            track = track.child(UiNode::row().h(top_gap));
        }
        track = track.child(
            UiNode::row()
                .w(4.0)
                .h(thumb_h)
                .radius(2.0)
                .fill(pal.text_muted.with_alpha(0.55)),
        );
        results_area = results_area.child(track);
    }

    let (status_text, is_ok) = status_badge_text(&state.index_status);
    let footer = UiNode::row()
        .h(38.0)
        .pad(Insets::xy(14.0, 0.0))
        .justify(Align::SpaceBetween)
        .align_items(Align::Center)
        .child(
            UiNode::row()
                .h(22.0)
                .pad(Insets::xy(8.0, 0.0))
                .radius(6.0)
                .fill(if is_ok {
                    ok_fg.with_alpha(0.14)
                } else {
                    pal.chip_bg
                })
                .align_items(Align::Center)
                .child(UiNode::label(
                    status_text,
                    TextStyle::new(9.5, 600, if is_ok { ok_fg } else { pal.text_muted }),
                )),
        )
        .child(UiNode::label(
            "↑↓ Navigate · Enter Open · Ctrl+Enter Reveal · Esc Close",
            TextStyle::new(9.5, 500, pal.text_muted),
        ));

    let panel = UiNode::col()
        .size(SEARCH_PANEL_W_PT, SEARCH_PANEL_H_PT)
        .radius(18.0)
        .glass(glass)
        .interactive()
        .align_items(Align::Stretch)
        .child(input_header)
        .child(UiNode::row().h(1.0).fill(pal.border.with_alpha(0.65)))
        .child(filter_bar)
        .child(UiNode::row().h(1.0).fill(pal.border.with_alpha(0.45)))
        .child(results_area)
        .child(UiNode::row().h(1.0).fill(pal.border.with_alpha(0.55)))
        .child(footer);

    UiNode::row()
        .size(SEARCH_CANVAS_W_PT, SEARCH_CANVAS_H_PT)
        .pad(Insets::all(SEARCH_CANVAS_PAD_PT))
        .justify(Align::Center)
        .align_items(Align::Center)
        .child(panel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction::QuickSearchItem;
    use kanso_taskbar::{BarTheme, GlassStyle};
    use kanso_ui::layout::{DrawCmd, compute_layout};

    fn sample_state() -> QuickSearchInteractionState {
        let mut st = QuickSearchInteractionState {
            query: "config".to_owned(),
            index_status: QuickSearchStatus::Ready {
                indexed_entries: 42_000,
                backend: "parallel-crawl".to_owned(),
                complete: true,
            },
            ..QuickSearchInteractionState::default()
        };
        let items = (0..10)
            .map(|i| QuickSearchItem {
                name: format!("config_{i}.toml"),
                full_path: format!("C:\\Projects\\kanso\\sub_{i}\\config_{i}.toml"),
                size: if i == 0 { 0 } else { 2048 * i as u64 },
                mtime_unix_secs: 1_750_000_000,
                is_dir: i == 0,
            })
            .collect();
        st.apply_results(items, 10, 350);
        st
    }

    #[test]
    fn search_view_renders_liquid_glass_across_all_themes_and_styles() {
        let state = sample_state();
        for theme in BarTheme::ALL {
            for style in GlassStyle::ALL {
                let mut cfg = ReplacementTaskbarConfig {
                    theme,
                    ..ReplacementTaskbarConfig::default()
                };
                cfg.select_glass_style(style);
                let tree = build_search_tree(&cfg, &state);
                let layout = compute_layout(&tree, SEARCH_CANVAS_W_PT, SEARCH_CANVAS_H_PT);
                assert!(
                    layout
                        .commands
                        .iter()
                        .any(|c| matches!(c, DrawCmd::GlassPill { .. })),
                    "expected Liquid Glass panel for {theme:?} / {style:?}"
                );
                assert!(!layout.interactive_rects.is_empty());
            }
        }
    }

    #[test]
    fn search_view_hit_regions_are_unique_unobstructed_and_inside_interactive_rects() {
        let cfg = ReplacementTaskbarConfig::default();
        let state = sample_state();
        let tree = build_search_tree(&cfg, &state);
        let layout = compute_layout(&tree, SEARCH_CANVAS_W_PT, SEARCH_CANVAS_H_PT);

        let mut seen = std::collections::HashSet::new();
        for hr in &layout.hit_regions {
            assert!(
                seen.insert(hr.id.as_str()),
                "duplicate hit_id '{}' in search_view",
                hr.id
            );
            let inside = layout.interactive_rects.iter().any(|ir| {
                hr.rect.x >= ir.x - 0.5
                    && hr.rect.y >= ir.y - 0.5
                    && hr.rect.x + hr.rect.w <= ir.x + ir.w + 0.5
                    && hr.rect.y + hr.rect.h <= ir.y + ir.h + 0.5
            });
            assert!(
                inside,
                "hit region '{}' is not enclosed in interactive_rects",
                hr.id
            );
        }

        // Verify every reveal button wins hit_test over its enclosing result row.
        for i in 0..MAX_VISIBLE_SEARCH_RESULTS {
            let rev_id = format!("reveal:{i}");
            let hr = layout
                .hit_regions
                .iter()
                .find(|r| r.id == rev_id)
                .expect("reveal button present");
            let hit = layout.hit_test(hr.rect.x + hr.rect.w * 0.5, hr.rect.y + hr.rect.h * 0.5);
            assert_eq!(hit.map(|h| h.id.as_str()), Some(rev_id.as_str()));
        }
        assert!(seen.contains("search-clear"));
        assert!(seen.contains("search-refresh"));
        assert!(seen.contains("search-close"));
    }

    #[test]
    fn format_file_size_and_utf8_truncation_are_safe() {
        assert_eq!(format_file_size(0, true), "Folder");
        assert_eq!(format_file_size(512, false), "512 B");
        assert_eq!(format_file_size(2048, false), "2.0 KB");
        assert_eq!(format_file_size(5 * 1024 * 1024, false), "5.0 MB");
        assert_eq!(format_file_size(2 * 1024 * 1024 * 1024, false), "2.00 GB");

        let unicode = "C:\\日本語\\ドキュメント\\テストファイル.rs";
        let truncated = truncate_path_for_display(unicode, 12);
        assert!(truncated.starts_with('\u{2026}'));
        assert!(truncated.chars().count() <= 12);
        assert_eq!(truncate_path_for_display("short.rs", 20), "short.rs");
        assert_eq!(truncate_path_for_display("abcdef", 0), "");
        assert_eq!(truncate_path_for_display("abcdef", 2), "..");
    }

    #[test]
    fn long_query_and_filename_stay_bounded_and_region_collapses_to_single_hull() {
        let cfg = ReplacementTaskbarConfig::default();
        let mut st = sample_state();
        st.query = "a".repeat(256);
        st.cursor_pos = 128;
        st.total_matches = 500;
        let long_name = format!("{}.rs", "x".repeat(100));
        st.results[0].name = long_name;
        st.results[0].full_path = format!("C:\\{}\\{}.rs", "dir\\".repeat(25), "x".repeat(100));

        let (windowed, caret) = window_query_around_caret(&st.query, st.cursor_pos, 48);
        assert!(windowed.chars().count() <= 48);
        assert!(windowed.starts_with('\u{2026}'));
        assert!(windowed.ends_with('\u{2026}'));
        assert!(caret <= windowed.chars().count());

        let tree = build_search_tree(&cfg, &st);
        let layout = compute_layout(&tree, SEARCH_CANVAS_W_PT, SEARCH_CANVAS_H_PT);

        // Header close button and row reveal buttons remain strictly inside panel bounds.
        let panel_right = SEARCH_CANVAS_PAD_PT + SEARCH_PANEL_W_PT;
        for id in ["search-clear", "search-refresh", "search-close", "reveal:0"] {
            let hr = layout
                .hit_regions
                .iter()
                .find(|r| r.id == id)
                .unwrap_or_else(|| panic!("missing {id}"));
            assert!(
                hr.rect.x + hr.rect.w <= panel_right + 0.5,
                "{id} overflowed panel right edge"
            );
        }

        // Outer shadow-padded region collapses to a single hull.
        let regions = crate::bar_view::compute_window_region_rects(
            &layout,
            0.0,
            SEARCH_CANVAS_W_PT,
            SEARCH_CANVAS_H_PT,
        );
        assert_eq!(regions.len(), 1, "expected single collapsed region hull");

        // Metrics text reports "top N of M" when total_matches > results.len().
        assert!(layout.commands.iter().any(|c| match c {
            DrawCmd::Text { text, .. } => text.contains("top 10 of 500"),
            _ => false,
        }));
    }
}

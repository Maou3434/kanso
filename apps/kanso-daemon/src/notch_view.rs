//! Declarative `kanso-ui` view builder for **Kanso Notch** (NotchPixel + MacBook Island bar).
//!
//! Pure Rust (zero `unsafe`, zero Win32/GPU FFI) — enforced by `scripts/check-architecture-guard.ps1`.

use kanso_core::RgbaColor;
use kanso_notch::{
    MediaTrackInfo, NotchConfig, NotchHudEvent, NotchSlide, NotchStyle, NotchSurface,
};
use kanso_taskbar::ReplacementTaskbarConfig;
use kanso_ui::{Align, GlassAppearance, Insets, TextStyle, UiNode, VectorShape};
use kanso_win32::{MasterAudioState, SystemMetricsSnapshot};

use crate::bar_view::glass_for_config;

use crate::bar_view::truncate_chars;

/// Builds the animated **Kanso Notch** `UiNode` tree inside the fixed top-center overlay canvas.
///
/// `pill_w`, `pill_h`, and `pill_r` are spring-interpolated logical dimensions; `expand_t` is
/// `0.0` in compact/indicator mode and `1.0` when fully expanded.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn build_notch_tree(
    cfg: &NotchConfig,
    bar_cfg: &ReplacementTaskbarConfig,
    media: &MediaTrackInfo,
    telemetry: &SystemMetricsSnapshot,
    audio: MasterAudioState,
    active_slide: NotchSlide,
    active_hud: Option<&NotchHudEvent>,
    hovered_id: Option<&str>,
    pill_w: f32,
    pill_h: f32,
    pill_r: f32,
    expand_t: f32,
    eq_phase: f32,
    canvas_w_pt: f32,
    canvas_h_pt: f32,
) -> UiNode {
    if !cfg.enabled || pill_h < 1.5 {
        return UiNode::row().size(canvas_w_pt, canvas_h_pt);
    }

    let pal = bar_cfg.theme.palette();
    let use_glass = cfg.surface == NotchSurface::LiquidGlass;
    let glass = glass_for_config(bar_cfg, pal);
    let accent = if pal.dark {
        RgbaColor::rgb(56, 189, 248)
    } else {
        RgbaColor::rgb(2, 132, 199)
    };
    let emerald = RgbaColor::rgb(52, 211, 153);
    let media_active = cfg.show_media && media.is_active();

    // Minimal faded top-bezel indicator (non-interactive, 100% click-through so Chrome tabs
    // and window titlebars are never obstructed). Matches the Taskbar's exact Liquid Glass
    // transparency mode when `NotchSurface::LiquidGlass` is active.
    if pill_h <= 10.0 {
        let ind_w = if media_active && media.is_playing {
            (pill_w * 1.18).max(96.0)
        } else {
            pill_w.max(72.0)
        };
        let ind_h = pill_h.clamp(3.0, 10.0);
        let mut handle = UiNode::row()
            .size(ind_w, ind_h)
            .radius(ind_h * 0.5)
            .justify(Align::Center)
            .align_items(Align::Center);

        if use_glass {
            let ind_glass = GlassAppearance {
                bevel_pt: glass.bevel_pt.min(ind_h * 0.48).max(1.5),
                border_width: 0.65,
                shadow_alpha: glass.shadow_alpha * 0.65,
                ..glass
            };
            handle = handle.glass_passive(ind_glass);
        } else {
            let fill_col = if pal.dark {
                RgbaColor::new(226, 236, 255, 76)
            } else {
                RgbaColor::new(30, 41, 59, 68)
            };
            let rim_col = RgbaColor::new(255, 255, 255, 42);
            handle = handle.fill(fill_col).border(0.5, rim_col);
        }

        if media_active && media.is_playing {
            let dot_sz = (ind_h - 1.5).clamp(2.5, 4.0);
            handle = handle.child(
                UiNode::row()
                    .size(dot_sz * 3.5, dot_sz)
                    .radius(dot_sz * 0.5)
                    .fill(emerald.with_alpha(0.88)),
            );
        }

        return UiNode::col()
            .size(canvas_w_pt, canvas_h_pt)
            .pad(Insets {
                left: 0.0,
                top: 1.5,
                right: 0.0,
                bottom: 0.0,
            })
            .align_items(Align::Center)
            .justify(Align::Start)
            .child(handle);
    }

    let text_primary = if use_glass {
        pal.text
    } else {
        RgbaColor::rgb(245, 247, 252)
    };
    let text_muted = if use_glass {
        pal.text.with_alpha(0.86)
    } else {
        RgbaColor::rgb(154, 163, 180)
    };
    let chip_bg = if use_glass {
        if pal.dark {
            RgbaColor::new(10, 14, 24, 52)
        } else {
            RgbaColor::new(255, 255, 255, 88)
        }
    } else {
        RgbaColor::new(255, 255, 255, 20)
    };
    let chip_hover = if use_glass {
        if pal.dark {
            RgbaColor::new(10, 14, 24, 86)
        } else {
            RgbaColor::new(255, 255, 255, 132)
        }
    } else {
        RgbaColor::new(255, 255, 255, 42)
    };
    let border_col = if use_glass {
        pal.border
    } else {
        RgbaColor::new(255, 255, 255, 30)
    };

    let top_pad = cfg.top_offset_pt();
    let clamped_w = pill_w.max(60.0);
    let clamped_h = pill_h.max(10.0);

    let mut pill = UiNode::col()
        .hit_id("notch-surface")
        .interactive()
        .size(clamped_w, clamped_h)
        .radius(pill_r.clamp(0.0, clamped_h * 0.5))
        .justify(if expand_t >= 0.45 {
            Align::Start
        } else {
            Align::Center
        })
        .align_items(Align::Stretch)
        .pad(if expand_t >= 0.45 {
            Insets::xy(16.0, 12.0)
        } else if clamped_h >= 22.0 {
            Insets::xy(14.0, 0.0)
        } else {
            Insets::all(0.0)
        });

    if use_glass {
        pill = pill.glass(glass);
    } else {
        pill = pill
            .fill(RgbaColor::new(8, 10, 15, 246))
            .border(0.75, border_col);
    }

    // Only mount interior text/buttons once the spring has opened past 22 pt so intermediate
    // frames (10..22 pt) expand smoothly without snapping height or clipping labels.
    if clamped_h >= 22.0 {
        let content = if expand_t >= 0.45 {
            build_expanded_hub(
                cfg,
                use_glass,
                media,
                telemetry,
                audio,
                active_slide,
                hovered_id,
                clamped_w,
                text_primary,
                text_muted,
                chip_bg,
                chip_hover,
                border_col,
                accent,
                emerald,
                eq_phase,
            )
        } else if let Some(hud) = active_hud {
            build_hud_pill_content(
                hud,
                clamped_w,
                text_primary,
                text_muted,
                chip_bg,
                accent,
                emerald,
                eq_phase,
            )
        } else if media_active {
            build_media_compact(media, clamped_w, text_primary, accent, emerald, eq_phase)
        } else {
            build_idle_compact(
                telemetry,
                text_primary,
                text_muted,
                chip_bg,
                border_col,
                emerald,
            )
        };
        pill = pill.child(content);
    }

    let top_inset = match cfg.style {
        NotchStyle::MacBookNotch => 0.0,
        NotchStyle::FloatingIsland => top_pad,
    };

    let notch_body = if cfg.style == NotchStyle::MacBookNotch && clamped_h >= 22.0 && !use_glass {
        let ear_col = RgbaColor::new(8, 10, 15, 246);
        UiNode::row()
            .align_items(Align::Start)
            .justify(Align::Center)
            .child(UiNode::vector_shape(
                VectorShape::NotchEarLeft,
                12.0,
                12.0,
                ear_col,
            ))
            .child(pill)
            .child(UiNode::vector_shape(
                VectorShape::NotchEarRight,
                12.0,
                12.0,
                ear_col,
            ))
    } else {
        pill
    };

    UiNode::col()
        .size(canvas_w_pt, canvas_h_pt)
        .pad(Insets {
            left: 0.0,
            top: top_inset,
            right: 0.0,
            bottom: 0.0,
        })
        .align_items(Align::Center)
        .justify(Align::Start)
        .child(notch_body)
}

#[allow(clippy::too_many_arguments)]
fn build_idle_compact(
    telemetry: &SystemMetricsSnapshot,
    text_primary: RgbaColor,
    text_muted: RgbaColor,
    chip_bg: RgbaColor,
    border_col: RgbaColor,
    emerald: RgbaColor,
) -> UiNode {
    let left = UiNode::row()
        .gap(7.0)
        .align_items(Align::Center)
        .child(
            UiNode::row()
                .size(7.0, 7.0)
                .radius(3.5)
                .fill(emerald.with_alpha(0.92)),
        )
        .child(
            UiNode::row()
                .size(10.0, 10.0)
                .radius(5.0)
                .fill(chip_bg)
                .border(1.0, border_col),
        );

    let right = UiNode::row()
        .gap(6.0)
        .align_items(Align::Center)
        .child(UiNode::label(
            &telemetry.clock_hm,
            TextStyle::new(11.5, 600, text_primary).tabular(),
        ))
        .child(UiNode::label(
            format!("{:.0}%", telemetry.cpu_usage_pct.clamp(0.0, 100.0)),
            TextStyle::new(10.0, 500, text_muted).tabular(),
        ));

    UiNode::row()
        .justify(Align::SpaceBetween)
        .align_items(Align::Center)
        .child(left)
        .child(right)
}

fn build_eq_bars(accent: RgbaColor, is_playing: bool, phase: f32) -> UiNode {
    let heights = if is_playing {
        [
            6.0 + ((phase * 1.0).sin() * 0.5 + 0.5) * 9.0,
            6.0 + ((phase * 1.3 + 1.8).sin() * 0.5 + 0.5) * 11.0,
            6.0 + ((phase * 0.9 + 3.4).sin() * 0.5 + 0.5) * 8.0,
        ]
    } else {
        [4.0, 4.0, 4.0]
    };

    UiNode::row()
        .gap(2.5)
        .h(18.0)
        .align_items(Align::Center)
        .child(
            UiNode::row()
                .size(2.5, heights[0])
                .radius(1.25)
                .fill(accent),
        )
        .child(
            UiNode::row()
                .size(2.5, heights[1])
                .radius(1.25)
                .fill(accent.with_alpha(0.88)),
        )
        .child(
            UiNode::row()
                .size(2.5, heights[2])
                .radius(1.25)
                .fill(accent.with_alpha(0.75)),
        )
}

fn build_media_compact(
    media: &MediaTrackInfo,
    pill_w: f32,
    text_primary: RgbaColor,
    accent: RgbaColor,
    emerald: RgbaColor,
    eq_phase: f32,
) -> UiNode {
    let is_playing = media.is_active() && media.is_playing;
    let badge_col = if is_playing { emerald } else { accent };
    let art_badge = UiNode::row()
        .size(20.0, 20.0)
        .radius(6.0)
        .fill(badge_col.with_alpha(0.24))
        .border(0.75, badge_col.with_alpha(0.75))
        .justify(Align::Center)
        .align_items(Align::Center)
        .child(UiNode::label(
            if is_playing { "♪" } else { "❚❚" },
            TextStyle::new(10.0, 700, badge_col).centered(),
        ));

    let inner_w = (pill_w - 28.0).max(120.0);
    let title_budget = (inner_w - 56.0).max(60.0);
    let max_title_chars = ((title_budget / 7.2).floor() as usize).clamp(8, 28);
    let title = truncate_chars(&media.title, max_title_chars);

    UiNode::row()
        .justify(Align::SpaceBetween)
        .align_items(Align::Center)
        .gap(8.0)
        .child(
            UiNode::row()
                .gap(8.0)
                .min_w(0.0)
                .max_w(title_budget + 28.0)
                .align_items(Align::Center)
                .child(art_badge)
                .child(UiNode::label(
                    title,
                    TextStyle::new(11.5, 600, text_primary),
                )),
        )
        .child(build_eq_bars(badge_col, is_playing, eq_phase))
}

#[allow(clippy::too_many_arguments)]
fn build_hud_pill_content(
    hud: &NotchHudEvent,
    pill_w: f32,
    text_primary: RgbaColor,
    text_muted: RgbaColor,
    chip_bg: RgbaColor,
    accent: RgbaColor,
    emerald: RgbaColor,
    eq_phase: f32,
) -> UiNode {
    let inner_w = (pill_w - 28.0).max(120.0);
    match hud {
        NotchHudEvent::Volume { pct, muted } => {
            let glyph = if *muted || *pct == 0 {
                "\u{E74F}"
            } else if *pct < 35 {
                "\u{E993}"
            } else if *pct < 70 {
                "\u{E994}"
            } else {
                "\u{E767}"
            };
            let track_w = (inner_w - 64.0).max(60.0);
            let fill_w = if *muted {
                0.0
            } else {
                (track_w * (f32::from(*pct) / 100.0)).clamp(0.0, track_w)
            };
            let bar_col = if *muted { text_muted } else { accent };
            let mut track = UiNode::row()
                .size(track_w, 5.0)
                .radius(2.5)
                .fill(chip_bg)
                .align_items(Align::Center);
            if fill_w >= 2.0 {
                track = track.child(UiNode::row().size(fill_w, 5.0).radius(2.5).fill(bar_col));
            }
            UiNode::row()
                .w(inner_w)
                .gap(9.0)
                .justify(Align::SpaceBetween)
                .align_items(Align::Center)
                .child(UiNode::fluent_icon(glyph, 13.0, bar_col))
                .child(track)
                .child(UiNode::label(
                    if *muted {
                        "Mute".to_owned()
                    } else {
                        format!("{pct}%")
                    },
                    TextStyle::new(11.0, 650, text_primary).tabular(),
                ))
        }
        NotchHudEvent::TrackChanged { title, .. } => {
            let max_chars = (((inner_w - 56.0).max(60.0) / 7.2).floor() as usize).clamp(8, 26);
            UiNode::row()
                .w(inner_w)
                .gap(8.0)
                .justify(Align::SpaceBetween)
                .align_items(Align::Center)
                .child(
                    UiNode::row()
                        .gap(8.0)
                        .align_items(Align::Center)
                        .child(UiNode::fluent_icon("\u{E8D6}", 13.0, emerald))
                        .child(UiNode::label(
                            truncate_chars(title, max_chars),
                            TextStyle::new(11.5, 600, text_primary),
                        )),
                )
                .child(build_eq_bars(emerald, true, eq_phase))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_expanded_hub(
    cfg: &NotchConfig,
    use_glass: bool,
    media: &MediaTrackInfo,
    telemetry: &SystemMetricsSnapshot,
    audio: MasterAudioState,
    active_slide: NotchSlide,
    hovered_id: Option<&str>,
    pill_w: f32,
    text_primary: RgbaColor,
    text_muted: RgbaColor,
    chip_bg: RgbaColor,
    chip_hover: RgbaColor,
    border_col: RgbaColor,
    accent: RgbaColor,
    emerald: RgbaColor,
    eq_phase: f32,
) -> UiNode {
    let inner_w = (pill_w - 32.0).max(200.0);
    let header = build_slide_header(
        active_slide,
        telemetry,
        use_glass,
        hovered_id,
        inner_w,
        text_primary,
        text_muted,
        chip_bg,
        chip_hover,
        border_col,
        accent,
    );

    let body = match active_slide {
        NotchSlide::MediaHub => build_media_slide_body(
            cfg,
            use_glass,
            media,
            telemetry,
            hovered_id,
            inner_w,
            text_primary,
            text_muted,
            chip_bg,
            chip_hover,
            border_col,
            accent,
            emerald,
            eq_phase,
        ),
        NotchSlide::QuickControls => build_quick_controls_slide(
            telemetry,
            audio,
            use_glass,
            hovered_id,
            inner_w,
            text_primary,
            chip_bg,
            chip_hover,
            border_col,
            accent,
            emerald,
        ),
    };

    UiNode::col()
        .w(inner_w)
        .gap(8.0)
        .align_items(Align::Stretch)
        .child(header)
        .child(body)
}

#[allow(clippy::too_many_arguments)]
fn build_slide_header(
    active_slide: NotchSlide,
    telemetry: &SystemMetricsSnapshot,
    use_glass: bool,
    hovered_id: Option<&str>,
    inner_w: f32,
    text_primary: RgbaColor,
    text_muted: RgbaColor,
    chip_bg: RgbaColor,
    chip_hover: RgbaColor,
    border_col: RgbaColor,
    accent: RgbaColor,
) -> UiNode {
    let tab_btn = |id: &'static str, icon: UiNode, label: &'static str, w: f32, selected: bool| {
        let bg = if selected {
            chip_hover
        } else if hovered_id == Some(id) {
            chip_bg
        } else {
            RgbaColor::new(0, 0, 0, 0)
        };
        let bdr = if selected {
            border_col
        } else {
            RgbaColor::new(0, 0, 0, 0)
        };
        let fg = if selected { text_primary } else { text_muted };
        UiNode::row()
            .hit_id(id)
            .size(w, 22.0)
            .gap(5.0)
            .radius(7.0)
            .fill(bg)
            .border(if selected { 0.75 } else { 0.0 }, bdr)
            .justify(Align::Center)
            .align_items(Align::Center)
            .child(icon)
            .child(UiNode::label(label, TextStyle::new(10.0, 650, fg)))
    };

    let media_icon = UiNode::fluent_icon(
        "\u{E8D6}",
        10.5,
        if active_slide == NotchSlide::MediaHub {
            text_primary
        } else {
            text_muted
        },
    );
    let controls_icon = UiNode::fluent_icon(
        "\u{E80A}",
        10.5,
        if active_slide == NotchSlide::QuickControls {
            text_primary
        } else {
            text_muted
        },
    );

    let switcher = UiNode::row()
        .gap(3.0)
        .pad(Insets::all(2.0))
        .radius(9.0)
        .fill(chip_bg)
        .border(0.5, border_col.with_alpha(0.65))
        .align_items(Align::Center)
        .child(tab_btn(
            "notch-slide-media",
            media_icon,
            "Media",
            66.0,
            active_slide == NotchSlide::MediaHub,
        ))
        .child(tab_btn(
            "notch-slide-controls",
            controls_icon,
            "Controls",
            80.0,
            active_slide == NotchSlide::QuickControls,
        ));

    let right = if active_slide == NotchSlide::QuickControls {
        let small_btn = |id: &'static str, label: &'static str, w: f32, tinted: bool| {
            let base = if tinted {
                accent.with_alpha(if use_glass { 0.16 } else { 0.24 })
            } else {
                chip_bg
            };
            let bg = if hovered_id == Some(id) {
                chip_hover
            } else {
                base
            };
            let bdr = if tinted {
                accent.with_alpha(0.65)
            } else {
                border_col
            };
            UiNode::row()
                .hit_id(id)
                .size(w, 22.0)
                .radius(7.0)
                .fill(bg)
                .border(0.5, bdr)
                .justify(Align::Center)
                .align_items(Align::Center)
                .child(UiNode::fluent_icon(label, 10.5, text_primary))
        };
        UiNode::row()
            .gap(4.0)
            .align_items(Align::Center)
            .child(small_btn("notch-vol-down", "\u{E992}", 24.0, false))
            .child(small_btn("notch-vol-up", "\u{E995}", 24.0, false))
            .child(small_btn("notch-studio", "\u{E713}", 26.0, true))
    } else {
        UiNode::row()
            .gap(6.0)
            .align_items(Align::Center)
            .child(UiNode::label(
                &telemetry.clock_hm,
                TextStyle::new(11.0, 600, text_muted).tabular(),
            ))
    };

    UiNode::row()
        .w(inner_w)
        .h(26.0)
        .justify(Align::SpaceBetween)
        .align_items(Align::Center)
        .child(switcher)
        .child(right)
}

#[allow(clippy::too_many_arguments)]
fn build_media_slide_body(
    cfg: &NotchConfig,
    use_glass: bool,
    media: &MediaTrackInfo,
    telemetry: &SystemMetricsSnapshot,
    hovered_id: Option<&str>,
    inner_w: f32,
    text_primary: RgbaColor,
    text_muted: RgbaColor,
    chip_bg: RgbaColor,
    chip_hover: RgbaColor,
    border_col: RgbaColor,
    accent: RgbaColor,
    emerald: RgbaColor,
    eq_phase: f32,
) -> UiNode {
    let btn_fill = |id: &str, base: RgbaColor| {
        if hovered_id == Some(id) {
            chip_hover
        } else {
            base
        }
    };

    let top_row = if cfg.show_media {
        let has_media = media.is_active();
        let is_playing = has_media && media.is_playing;

        // Reserve fixed widths for art_card (42) + gap (10) + eq_bars (13) + gap (10)
        // + transport (32+6+36+6+32 = 112) + gap (10) = 197 pt so transport buttons
        // never overflow the pill or SetWindowRgn at any width_scale (0.85..=1.25).
        let meta_w = (inner_w - 205.0).max(96.0);
        let max_title_chars = ((meta_w / 8.6).floor() as usize).clamp(10, 32);
        let max_sub_chars = ((meta_w / 7.0).floor() as usize).clamp(12, 38);

        let title_str = if has_media {
            truncate_chars(&media.title, max_title_chars)
        } else {
            "Nothing Playing".to_owned()
        };
        let subtitle_str = if has_media {
            let raw = if media.artist.is_empty() {
                media.app_name.clone()
            } else {
                format!("{} · {}", media.artist, media.app_name)
            };
            truncate_chars(&raw, max_sub_chars)
        } else {
            truncate_chars(
                &format!("{} · {}", telemetry.date_short, telemetry.clock_hm),
                max_sub_chars,
            )
        };

        let art_accent = if is_playing { emerald } else { accent };
        let art_alpha = if use_glass { 0.15 } else { 0.22 };
        let play_alpha = if use_glass { 0.18 } else { 0.28 };
        let art_card = if has_media && media.has_artwork {
            UiNode::row()
                .size(42.0, 42.0)
                .radius(11.0)
                .fill(art_accent.with_alpha(art_alpha))
                .border(0.75, art_accent.with_alpha(0.65))
                .justify(Align::Center)
                .align_items(Align::Center)
                .child(UiNode::icon("notch-album-art", 38.0).radius(9.0))
        } else {
            UiNode::row()
                .size(42.0, 42.0)
                .radius(11.0)
                .fill(art_accent.with_alpha(art_alpha))
                .border(0.75, art_accent.with_alpha(0.65))
                .justify(Align::Center)
                .align_items(Align::Center)
                .child(UiNode::fluent_icon(
                    if is_playing { "\u{EC4F}" } else { "\u{E8D6}" },
                    17.0,
                    art_accent,
                ))
        };

        let track_meta = UiNode::col()
            .gap(2.0)
            .w(meta_w)
            .min_w(0.0)
            .max_w(meta_w)
            .align_items(Align::Start)
            .child(UiNode::label(
                title_str,
                TextStyle::new(13.0, 650, text_primary),
            ))
            .child(UiNode::label(
                subtitle_str,
                TextStyle::new(10.5, 550, text_muted),
            ));

        // Native Segoe Fluent Icons / MDL2 transport glyphs (crisp vector outlines at all DPIs).
        let prev_glyph = UiNode::fluent_icon("\u{E892}", 11.5, text_primary);
        let play_pause_glyph = UiNode::fluent_icon(
            if is_playing { "\u{E769}" } else { "\u{E768}" },
            13.0,
            text_primary,
        );
        let next_glyph = UiNode::fluent_icon("\u{E893}", 11.5, text_primary);

        let transport = UiNode::row()
            .gap(6.0)
            .align_items(Align::Center)
            .child(
                UiNode::row()
                    .hit_id("notch-prev")
                    .size(32.0, 32.0)
                    .radius(10.0)
                    .fill(btn_fill("notch-prev", chip_bg))
                    .border(0.5, border_col)
                    .justify(Align::Center)
                    .align_items(Align::Center)
                    .child(prev_glyph),
            )
            .child(
                UiNode::row()
                    .hit_id("notch-play-pause")
                    .size(36.0, 36.0)
                    .radius(12.0)
                    .fill(btn_fill(
                        "notch-play-pause",
                        art_accent.with_alpha(play_alpha),
                    ))
                    .border(0.75, art_accent.with_alpha(0.8))
                    .justify(Align::Center)
                    .align_items(Align::Center)
                    .child(play_pause_glyph),
            )
            .child(
                UiNode::row()
                    .hit_id("notch-next")
                    .size(32.0, 32.0)
                    .radius(10.0)
                    .fill(btn_fill("notch-next", chip_bg))
                    .border(0.5, border_col)
                    .justify(Align::Center)
                    .align_items(Align::Center)
                    .child(next_glyph),
            );

        UiNode::row()
            .w(inner_w)
            .gap(10.0)
            .align_items(Align::Center)
            .justify(Align::SpaceBetween)
            .child(
                UiNode::row()
                    .gap(10.0)
                    .min_w(0.0)
                    .align_items(Align::Center)
                    .child(art_card)
                    .child(track_meta),
            )
            .child(build_eq_bars(art_accent, is_playing, eq_phase))
            .child(transport)
    } else {
        // When `show_media == false`, show a clean clock/status header without media transport.
        UiNode::row()
            .w(inner_w)
            .h(42.0)
            .align_items(Align::Center)
            .justify(Align::SpaceBetween)
            .child(
                UiNode::row()
                    .gap(10.0)
                    .align_items(Align::Center)
                    .child(
                        UiNode::row()
                            .size(10.0, 10.0)
                            .radius(5.0)
                            .fill(emerald.with_alpha(0.92)),
                    )
                    .child(
                        UiNode::col()
                            .gap(2.0)
                            .child(UiNode::label(
                                "Kanso Notch",
                                TextStyle::new(13.0, 600, text_primary),
                            ))
                            .child(UiNode::label(
                                &telemetry.date_short,
                                TextStyle::new(10.5, 500, text_muted),
                            )),
                    ),
            )
            .child(UiNode::label(
                &telemetry.clock_hm,
                TextStyle::new(18.0, 700, text_primary).tabular(),
            ))
    };

    let mut hub = UiNode::col()
        .w(inner_w)
        .h(if cfg.show_system_strip { 112.0 } else { 76.0 })
        .justify(Align::Center)
        .gap(12.0)
        .align_items(Align::Stretch)
        .child(top_row);

    if cfg.show_system_strip {
        let cpu_frac = (telemetry.cpu_usage_pct / 100.0).clamp(0.0, 1.0);
        let ram_frac = (telemetry.memory_load_pct as f32 / 100.0).clamp(0.0, 1.0);
        let mut sys_chips = UiNode::row()
            .gap(6.0)
            .align_items(Align::Center)
            .child(metric_ring_pill(
                format!("CPU {:>2.0}%", telemetry.cpu_usage_pct.clamp(0.0, 100.0)),
                cpu_frac,
                accent,
                chip_bg,
                border_col,
                text_muted,
            ))
            .child(metric_ring_pill(
                format!("RAM {}%", telemetry.memory_load_pct),
                ram_frac,
                emerald,
                chip_bg,
                border_col,
                text_muted,
            ));

        if let Some(pct) = telemetry.battery_pct {
            let prefix = if telemetry.battery_charging {
                "+"
            } else {
                "BAT "
            };
            sys_chips = sys_chips.child(metric_pill(
                format!("{prefix}{pct}%"),
                chip_bg,
                border_col,
                text_muted,
            ));
        }

        let quick_actions = UiNode::row()
            .gap(6.0)
            .align_items(Align::Center)
            .child(
                UiNode::row()
                    .hit_id("notch-mute")
                    .h(26.0)
                    .pad(Insets::xy(9.0, 0.0))
                    .radius(8.0)
                    .fill(btn_fill("notch-mute", chip_bg))
                    .border(0.5, border_col)
                    .align_items(Align::Center)
                    .child(UiNode::label(
                        "Mute",
                        TextStyle::new(10.5, 600, text_primary),
                    )),
            )
            .child(
                UiNode::row()
                    .hit_id("notch-studio")
                    .h(26.0)
                    .pad(Insets::xy(9.0, 0.0))
                    .radius(8.0)
                    .fill(btn_fill(
                        "notch-studio",
                        accent.with_alpha(if use_glass { 0.16 } else { 0.24 }),
                    ))
                    .border(0.5, accent.with_alpha(0.65))
                    .align_items(Align::Center)
                    .child(UiNode::label(
                        "Studio",
                        TextStyle::new(10.5, 600, text_primary),
                    )),
            );

        let bottom_strip = UiNode::row()
            .justify(Align::SpaceBetween)
            .align_items(Align::Center)
            .child(sys_chips)
            .child(quick_actions);

        hub = hub
            .child(UiNode::row().h(1.0).fill(border_col.with_alpha(0.55)))
            .child(bottom_strip);
    }

    hub
}

#[allow(clippy::too_many_arguments)]
fn build_quick_controls_slide(
    telemetry: &SystemMetricsSnapshot,
    audio: MasterAudioState,
    use_glass: bool,
    hovered_id: Option<&str>,
    inner_w: f32,
    text_primary: RgbaColor,
    chip_bg: RgbaColor,
    chip_hover: RgbaColor,
    border_col: RgbaColor,
    accent: RgbaColor,
    emerald: RgbaColor,
) -> UiNode {
    let amber = RgbaColor::rgb(251, 191, 36);
    let violet = RgbaColor::rgb(167, 139, 250);
    let gap = 7.0_f32;
    let tile_w = ((inner_w - gap * 4.0) / 5.0).max(58.0);
    let battery_label = telemetry
        .battery_pct
        .map_or_else(|| "Power".to_owned(), |pct| format!("{pct}%"));
    let battery_col = if telemetry.battery_charging {
        emerald
    } else {
        accent
    };
    let sound_label = if audio.available {
        if audio.muted {
            "Muted".to_owned()
        } else {
            format!("{}%", audio.volume_pct)
        }
    } else {
        "Sound".to_owned()
    };
    let sound_glyph = if audio.muted {
        "\u{E74F}"
    } else if audio.available && audio.volume_pct < 35 {
        "\u{E993}"
    } else if audio.available && audio.volume_pct < 70 {
        "\u{E994}"
    } else {
        "\u{E767}"
    };

    let tile = |id: &'static str, icon: UiNode, label: String, tint: RgbaColor| {
        let hovered = hovered_id == Some(id);
        let fill = if hovered { chip_hover } else { chip_bg };
        let bdr = if hovered {
            tint.with_alpha(0.75)
        } else {
            border_col.with_alpha(0.85)
        };
        let badge_alpha = if use_glass { 0.24 } else { 0.30 };
        UiNode::col()
            .hit_id(id)
            .size(tile_w, 43.0)
            .radius(11.0)
            .fill(fill)
            .border(if hovered { 0.85 } else { 0.5 }, bdr)
            .justify(Align::Center)
            .align_items(Align::Center)
            .gap(2.0)
            .child(
                UiNode::row()
                    .size(26.0, 20.0)
                    .radius(6.5)
                    .fill(tint.with_alpha(badge_alpha))
                    .border(0.5, tint.with_alpha(0.55))
                    .justify(Align::Center)
                    .align_items(Align::Center)
                    .child(icon),
            )
            .child(UiNode::label(
                label,
                TextStyle::new(9.2, 600, text_primary).centered(),
            ))
    };

    let battery_glyph = if telemetry.battery_charging {
        "\u{EA93}"
    } else {
        "\u{E83F}"
    };

    let row1 = UiNode::row()
        .w(inner_w)
        .gap(gap)
        .align_items(Align::Center)
        .child(tile(
            "notch-qs-wifi",
            UiNode::fluent_icon("\u{E701}", 12.5, text_primary),
            "Wi-Fi".to_owned(),
            accent,
        ))
        .child(tile(
            "notch-qs-bluetooth",
            UiNode::fluent_icon("\u{E702}", 12.5, text_primary),
            "Bluetooth".to_owned(),
            accent,
        ))
        .child(tile(
            "notch-qs-airplane",
            UiNode::fluent_icon("\u{E709}", 12.5, text_primary),
            "Airplane".to_owned(),
            text_primary,
        ))
        .child(tile(
            "notch-qs-nightlight",
            UiNode::fluent_icon("\u{E793}", 12.5, text_primary),
            "Night Light".to_owned(),
            amber,
        ))
        .child(tile(
            "notch-qs-focus",
            UiNode::fluent_icon("\u{E708}", 12.5, text_primary),
            "Focus".to_owned(),
            violet,
        ));

    let row2 = UiNode::row()
        .w(inner_w)
        .gap(gap)
        .align_items(Align::Center)
        .child(tile(
            "notch-qs-battery",
            UiNode::fluent_icon(battery_glyph, 12.5, text_primary),
            battery_label,
            battery_col,
        ))
        .child(tile(
            "notch-qs-display",
            UiNode::fluent_icon("\u{E706}", 12.5, text_primary),
            "Display".to_owned(),
            amber,
        ))
        .child(tile(
            "notch-qs-project",
            UiNode::fluent_icon("\u{EC15}", 12.5, text_primary),
            "Project".to_owned(),
            accent,
        ))
        .child(tile(
            "notch-qs-accessibility",
            UiNode::fluent_icon("\u{E776}", 12.5, text_primary),
            "Access".to_owned(),
            emerald,
        ))
        .child(tile(
            "notch-qs-sound",
            UiNode::fluent_icon(sound_glyph, 12.5, text_primary),
            sound_label,
            violet,
        ));

    // Inline draggable Liquid Glass Volume Scrubber Bar
    let mute_bg = if hovered_id == Some("notch-mute") {
        chip_hover
    } else {
        chip_bg
    };
    let mute_btn = UiNode::row()
        .hit_id("notch-mute")
        .size(24.0, 20.0)
        .radius(6.5)
        .fill(mute_bg)
        .border(0.5, border_col)
        .justify(Align::Center)
        .align_items(Align::Center)
        .child(UiNode::fluent_icon(
            sound_glyph,
            11.0,
            if audio.muted {
                text_primary.with_alpha(0.6)
            } else {
                accent
            },
        ));

    let vol_pct = if audio.available {
        audio.volume_pct
    } else {
        50
    };
    let vol_frac = if audio.muted {
        0.0
    } else {
        (f32::from(vol_pct) / 100.0).clamp(0.0, 1.0)
    };
    let slider_w = (inner_w - 74.0).max(120.0);
    let fill_w = (slider_w * vol_frac).clamp(0.0, slider_w);
    let mut track = UiNode::row()
        .size(slider_w, 6.0)
        .radius(3.0)
        .fill(chip_bg)
        .border(0.5, border_col.with_alpha(0.65))
        .align_items(Align::Center);
    if fill_w >= 2.0 {
        track = track.child(
            UiNode::row()
                .size(fill_w, 6.0)
                .radius(3.0)
                .fill(accent.with_alpha(0.92)),
        );
    }
    let vol_slider = UiNode::row()
        .hit_id("notch-slider-volume")
        .size(slider_w, 20.0)
        .align_items(Align::Center)
        .child(track);

    let vol_row = UiNode::row()
        .w(inner_w)
        .h(20.0)
        .gap(8.0)
        .justify(Align::SpaceBetween)
        .align_items(Align::Center)
        .child(mute_btn)
        .child(vol_slider)
        .child(UiNode::label(
            if audio.muted {
                "Mute".to_owned()
            } else {
                format!("{vol_pct:>3}%")
            },
            TextStyle::new(10.0, 650, text_primary).tabular(),
        ));

    UiNode::col()
        .w(inner_w)
        .gap(6.0)
        .align_items(Align::Stretch)
        .child(row1)
        .child(row2)
        .child(vol_row)
}

fn metric_ring_pill(
    label: String,
    fraction: f32,
    ring_col: RgbaColor,
    bg: RgbaColor,
    border: RgbaColor,
    fg: RgbaColor,
) -> UiNode {
    UiNode::row()
        .h(26.0)
        .pad(Insets::xy(7.0, 0.0))
        .gap(5.0)
        .radius(8.0)
        .fill(bg)
        .border(0.5, border)
        .align_items(Align::Center)
        .child(UiNode::vector_shape(
            VectorShape::ArcRing {
                fraction,
                stroke_width: 1.75,
            },
            11.0,
            11.0,
            ring_col,
        ))
        .child(UiNode::label(
            label,
            TextStyle::new(10.5, 600, fg).tabular(),
        ))
}

fn metric_pill(label: String, bg: RgbaColor, border: RgbaColor, fg: RgbaColor) -> UiNode {
    UiNode::row()
        .h(26.0)
        .pad(Insets::xy(8.0, 0.0))
        .radius(8.0)
        .fill(bg)
        .border(0.5, border)
        .align_items(Align::Center)
        .child(UiNode::label(
            label,
            TextStyle::new(10.5, 600, fg).tabular(),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanso_notch::NotchMode;
    use kanso_ui::layout::compute_layout;

    fn sample_telemetry() -> SystemMetricsSnapshot {
        SystemMetricsSnapshot {
            cpu_usage_pct: 18.0,
            memory_load_pct: 48,
            memory_used_gb: 7.6,
            memory_total_gb: 16.0,
            clock_hm: "18:35".to_owned(),
            date_short: "Mon, Dec 7".to_owned(),
            battery_pct: Some(92),
            battery_charging: true,
        }
    }

    #[test]
    fn minimal_indicator_emits_zero_interactive_rects_and_hit_regions() {
        let notch_cfg = NotchConfig::default();
        let bar_cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let media = MediaTrackInfo::default();
        let (cw, ch) = notch_cfg.canvas_size_pt();
        let min_dims = notch_cfg.dimensions_for(NotchMode::MinimalIndicator);

        let tree = build_notch_tree(
            &notch_cfg,
            &bar_cfg,
            &media,
            &telemetry,
            MasterAudioState::default(),
            NotchSlide::MediaHub,
            None,
            None,
            min_dims.width_pt,
            min_dims.height_pt,
            min_dims.radius_pt,
            0.0,
            0.0,
            cw,
            ch,
        );
        let layout = compute_layout(&tree, cw, ch);
        assert!(
            layout.interactive_rects.is_empty(),
            "MinimalIndicator must remain 100% click-through (0 interactive_rects)"
        );
        assert!(
            layout.hit_regions.is_empty(),
            "MinimalIndicator must emit 0 hit_regions"
        );
    }

    #[test]
    fn notch_tree_renders_unobstructed_hit_centers_for_all_expanded_controls() {
        let notch_cfg = NotchConfig::default();
        let bar_cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let media = MediaTrackInfo {
            title: "Midnight City".to_owned(),
            artist: "M83".to_owned(),
            app_name: "Spotify".to_owned(),
            is_playing: true,
            has_session: true,
            has_artwork: false,
        };
        let (cw, ch) = notch_cfg.canvas_size_pt();

        let compact = notch_cfg.dimensions_for(NotchMode::MediaCompact);
        let compact_tree = build_notch_tree(
            &notch_cfg,
            &bar_cfg,
            &media,
            &telemetry,
            MasterAudioState::default(),
            NotchSlide::MediaHub,
            None,
            None,
            compact.width_pt,
            compact.height_pt,
            compact.radius_pt,
            0.0,
            0.5,
            cw,
            ch,
        );
        let compact_layout = compute_layout(&compact_tree, cw, ch);
        assert_eq!(compact_layout.interactive_rects.len(), 1);
        let surf = compact_layout
            .hit_regions
            .iter()
            .find(|h| h.id == "notch-surface")
            .expect("compact notch-surface hit region");
        let hit = compact_layout
            .hit_test(
                surf.rect.x + surf.rect.w * 0.5,
                surf.rect.y + surf.rect.h * 0.5,
            )
            .expect("compact surface center hit");
        assert_eq!(hit.id, "notch-surface");

        let exp = notch_cfg.dimensions_for(NotchMode::Expanded);
        let exp_tree = build_notch_tree(
            &notch_cfg,
            &bar_cfg,
            &media,
            &telemetry,
            MasterAudioState::default(),
            NotchSlide::MediaHub,
            None,
            Some("notch-play-pause"),
            exp.width_pt,
            exp.height_pt,
            exp.radius_pt,
            1.0,
            1.2,
            cw,
            ch,
        );
        let exp_layout = compute_layout(&exp_tree, cw, ch);
        for id in [
            "notch-prev",
            "notch-play-pause",
            "notch-next",
            "notch-mute",
            "notch-studio",
        ] {
            let hr = exp_layout
                .hit_regions
                .iter()
                .find(|h| h.id == id)
                .unwrap_or_else(|| panic!("missing expanded notch hit region '{id}'"));
            let cx = hr.rect.x + hr.rect.w * 0.5;
            let cy = hr.rect.y + hr.rect.h * 0.5;
            let actual = exp_layout
                .hit_test(cx, cy)
                .unwrap_or_else(|| panic!("hit_test missed center of '{id}'"));
            assert_eq!(
                actual.id, id,
                "control '{id}' obstructed by '{}'",
                actual.id
            );
        }
    }

    #[test]
    fn expanded_hub_never_overflows_pill_with_40_char_titles_across_width_scales() {
        let bar_cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let long_media = MediaTrackInfo {
            title: "A Very Long Forty Character Track Title!".to_owned(),
            artist: "An Equally Long Forty Character Artist!!".to_owned(),
            app_name: "Spotify".to_owned(),
            is_playing: true,
            has_session: true,
            has_artwork: false,
        };

        for width_scale in [0.85_f32, 1.0, 1.25] {
            let notch_cfg = NotchConfig {
                width_scale,
                ..NotchConfig::default()
            };
            let (cw, ch) = notch_cfg.canvas_size_pt();
            let exp = notch_cfg.dimensions_for(NotchMode::Expanded);
            let tree = build_notch_tree(
                &notch_cfg,
                &bar_cfg,
                &long_media,
                &telemetry,
                MasterAudioState::default(),
                NotchSlide::MediaHub,
                None,
                None,
                exp.width_pt,
                exp.height_pt,
                exp.radius_pt,
                1.0,
                0.7,
                cw,
                ch,
            );
            let layout = compute_layout(&tree, cw, ch);
            let pill_rect = layout
                .interactive_rects
                .first()
                .copied()
                .expect("pill interactive rect");
            // Mirrors SetWindowRgn computation in main.rs (+10 pt shadow pad)
            let rgn = kanso_ui::Rect::new(
                (pill_rect.x - 10.0).max(0.0),
                (pill_rect.y - 10.0).max(0.0),
                ((pill_rect.x + pill_rect.w + 10.0).min(cw) - (pill_rect.x - 10.0).max(0.0))
                    .max(0.0),
                ((pill_rect.y + pill_rect.h + 10.0).min(ch) - (pill_rect.y - 10.0).max(0.0))
                    .max(0.0),
            );

            for id in [
                "notch-prev",
                "notch-play-pause",
                "notch-next",
                "notch-mute",
                "notch-studio",
            ] {
                let hr = layout
                    .hit_regions
                    .iter()
                    .find(|h| h.id == id)
                    .unwrap_or_else(|| panic!("missing '{id}' at width_scale={width_scale}"));
                let cx = hr.rect.x + hr.rect.w * 0.5;
                let cy = hr.rect.y + hr.rect.h * 0.5;
                assert!(
                    hr.rect.x >= pill_rect.x - 0.5
                        && hr.rect.x + hr.rect.w <= pill_rect.x + pill_rect.w + 0.5
                        && hr.rect.y >= pill_rect.y - 0.5
                        && hr.rect.y + hr.rect.h <= pill_rect.y + pill_rect.h + 0.5,
                    "control '{id}' ({:?}) overflowed pill ({:?}) at width_scale={width_scale}",
                    hr.rect,
                    pill_rect
                );
                assert!(
                    rgn.contains(cx, cy),
                    "control '{id}' center ({cx}, {cy}) outside SetWindowRgn ({rgn:?})"
                );
                assert_eq!(layout.hit_test(cx, cy).map(|h| h.id.as_str()), Some(id));
            }
        }
    }

    #[test]
    fn expanded_hub_respects_show_media_false_and_empty_title_playing_state() {
        let bar_cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let (cw, ch) = NotchConfig::default().canvas_size_pt();

        // 1. show_media = false omits media transport buttons while keeping quick actions
        let no_media_cfg = NotchConfig {
            show_media: false,
            ..NotchConfig::default()
        };
        let exp = no_media_cfg.dimensions_for(NotchMode::Expanded);
        let playing_media = MediaTrackInfo {
            title: "Midnight City".to_owned(),
            artist: "M83".to_owned(),
            app_name: "Spotify".to_owned(),
            is_playing: true,
            has_session: true,
            has_artwork: false,
        };
        let tree = build_notch_tree(
            &no_media_cfg,
            &bar_cfg,
            &playing_media,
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
        assert!(
            !layout
                .hit_regions
                .iter()
                .any(|h| h.id == "notch-play-pause")
        );
        assert!(!layout.hit_regions.iter().any(|h| h.id == "notch-prev"));
        assert!(!layout.hit_regions.iter().any(|h| h.id == "notch-next"));
        assert!(layout.hit_regions.iter().any(|h| h.id == "notch-mute"));
        assert!(layout.hit_regions.iter().any(|h| h.id == "notch-studio"));

        // 2. Empty title with raw is_playing = true must show "Nothing Playing" and "▶", NOT "⏸"
        let empty_playing = MediaTrackInfo {
            title: String::new(),
            artist: String::new(),
            app_name: "Chrome".to_owned(),
            is_playing: true,
            has_session: true,
            has_artwork: false,
        };
        let default_cfg = NotchConfig::default();
        let tree2 = build_notch_tree(
            &default_cfg,
            &bar_cfg,
            &empty_playing,
            &telemetry,
            MasterAudioState::default(),
            NotchSlide::MediaHub,
            None,
            None,
            exp.width_pt,
            exp.height_pt,
            exp.radius_pt,
            1.0,
            0.5,
            cw,
            ch,
        );
        let layout2 = compute_layout(&tree2, cw, ch);
        let texts: Vec<&str> = layout2
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                kanso_ui::DrawCmd::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(texts.contains(&"Nothing Playing"));
        assert!(texts.contains(&"\u{E768}"));
        assert!(!texts.contains(&"\u{E769}"));
    }

    #[test]
    fn intermediate_spring_heights_transition_smoothly_without_snapping() {
        let notch_cfg = NotchConfig::default();
        let bar_cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let media = MediaTrackInfo::default();
        let (cw, ch) = notch_cfg.canvas_size_pt();

        let mut prev_h = 0.0_f32;
        for h in [4.5_f32, 8.0, 12.0, 16.0, 20.0, 28.0] {
            let tree = build_notch_tree(
                &notch_cfg,
                &bar_cfg,
                &media,
                &telemetry,
                MasterAudioState::default(),
                NotchSlide::MediaHub,
                None,
                None,
                160.0,
                h,
                h * 0.5,
                0.0,
                0.0,
                cw,
                ch,
            );
            let layout = compute_layout(&tree, cw, ch);
            let rendered_h = layout
                .commands
                .iter()
                .filter_map(|c| match c {
                    kanso_ui::DrawCmd::FillRoundedRect { rect, .. }
                    | kanso_ui::DrawCmd::GlassPill { rect, .. } => Some(rect.h),
                    _ => None,
                })
                .fold(0.0_f32, f32::max);
            assert!(
                rendered_h >= prev_h - 0.5 && (rendered_h - h).abs() <= 1.5,
                "height jumped at target h={h}: rendered_h={rendered_h}, prev_h={prev_h}"
            );
            prev_h = rendered_h;
        }
    }

    #[test]
    fn default_notch_matches_taskbar_liquid_glass_transparency_across_themes_and_styles() {
        use kanso_taskbar::{BarTheme, GlassStyle};

        let notch_cfg = NotchConfig::default();
        assert_eq!(notch_cfg.surface, NotchSurface::LiquidGlass);

        let telemetry = sample_telemetry();
        let media = MediaTrackInfo::default();
        let (cw, ch) = notch_cfg.canvas_size_pt();
        let exp = notch_cfg.dimensions_for(NotchMode::Expanded);

        for theme in BarTheme::ALL {
            for style in GlassStyle::ALL {
                let mut bar_cfg = ReplacementTaskbarConfig {
                    theme,
                    ..ReplacementTaskbarConfig::default()
                };
                bar_cfg.select_glass_style(style);
                let expected_glass = glass_for_config(&bar_cfg, theme.palette());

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
                let notch_glass = layout
                    .commands
                    .iter()
                    .find_map(|c| match c {
                        kanso_ui::DrawCmd::GlassPill { appearance, .. } => Some(*appearance),
                        _ => None,
                    })
                    .expect("default notch must emit a Liquid Glass pill");
                assert_eq!(notch_glass.tint, expected_glass.tint);
                assert_eq!(notch_glass.border, expected_glass.border);
                assert_eq!(notch_glass.specular_rim, expected_glass.specular_rim);
                assert!((notch_glass.blur_sigma_pt - expected_glass.blur_sigma_pt).abs() < 1e-5);
                assert!((notch_glass.refraction - expected_glass.refraction).abs() < 1e-5);
                assert!((notch_glass.dispersion - expected_glass.dispersion).abs() < 1e-5);
                assert!((notch_glass.vibrancy - expected_glass.vibrancy).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn minimal_indicator_matches_taskbar_glass_transparency_mode_and_stays_click_through() {
        use kanso_taskbar::{BarTheme, GlassStyle};

        let notch_cfg = NotchConfig::default();
        let telemetry = sample_telemetry();
        let media = MediaTrackInfo::default();
        let (cw, ch) = notch_cfg.canvas_size_pt();
        let min_dims = notch_cfg.dimensions_for(NotchMode::MinimalIndicator);

        for theme in BarTheme::ALL {
            for style in GlassStyle::ALL {
                let mut bar_cfg = ReplacementTaskbarConfig {
                    theme,
                    ..ReplacementTaskbarConfig::default()
                };
                bar_cfg.select_glass_style(style);
                let expected = glass_for_config(&bar_cfg, theme.palette());

                let tree = build_notch_tree(
                    &notch_cfg,
                    &bar_cfg,
                    &media,
                    &telemetry,
                    MasterAudioState::default(),
                    NotchSlide::MediaHub,
                    None,
                    None,
                    min_dims.width_pt,
                    min_dims.height_pt,
                    min_dims.radius_pt,
                    0.0,
                    0.0,
                    cw,
                    ch,
                );
                let layout = compute_layout(&tree, cw, ch);
                assert!(layout.interactive_rects.is_empty());
                assert!(layout.hit_regions.is_empty());

                let ind_glass = layout
                    .commands
                    .iter()
                    .find_map(|c| match c {
                        kanso_ui::DrawCmd::GlassPill { appearance, .. } => Some(*appearance),
                        _ => None,
                    })
                    .expect("minimal indicator must use passive HLSL Liquid Glass");
                assert_eq!(ind_glass.tint, expected.tint);
                assert_eq!(ind_glass.border, expected.border);
                assert_eq!(ind_glass.specular_rim, expected.specular_rim);
                assert!((ind_glass.blur_sigma_pt - expected.blur_sigma_pt).abs() < 1e-5);
                assert!((ind_glass.refraction - expected.refraction).abs() < 1e-5);
                assert!((ind_glass.dispersion - expected.dispersion).abs() < 1e-5);
                assert!((ind_glass.vibrancy - expected.vibrancy).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn quick_controls_slide_renders_all_tiles_and_header_controls_inside_pill_across_width_scales()
    {
        let bar_cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let media = MediaTrackInfo::default();

        for width_scale in [0.85_f32, 1.0, 1.25] {
            let notch_cfg = NotchConfig {
                width_scale,
                ..NotchConfig::default()
            };
            let (cw, ch) = notch_cfg.canvas_size_pt();
            let exp =
                notch_cfg.dimensions_for_slide(NotchMode::Expanded, NotchSlide::QuickControls);
            let tree = build_notch_tree(
                &notch_cfg,
                &bar_cfg,
                &media,
                &telemetry,
                MasterAudioState {
                    volume_pct: 68,
                    muted: false,
                    available: true,
                },
                NotchSlide::QuickControls,
                None,
                Some("notch-qs-wifi"),
                exp.width_pt,
                exp.height_pt,
                exp.radius_pt,
                1.0,
                0.0,
                cw,
                ch,
            );
            let layout = compute_layout(&tree, cw, ch);
            let pill_rect = layout
                .interactive_rects
                .first()
                .copied()
                .expect("pill interactive rect");
            let rgn = kanso_ui::Rect::new(
                (pill_rect.x - 10.0).max(0.0),
                (pill_rect.y - 10.0).max(0.0),
                ((pill_rect.x + pill_rect.w + 10.0).min(cw) - (pill_rect.x - 10.0).max(0.0))
                    .max(0.0),
                ((pill_rect.y + pill_rect.h + 10.0).min(ch) - (pill_rect.y - 10.0).max(0.0))
                    .max(0.0),
            );

            for id in [
                "notch-slide-media",
                "notch-slide-controls",
                "notch-vol-down",
                "notch-mute",
                "notch-vol-up",
                "notch-slider-volume",
                "notch-studio",
                "notch-qs-wifi",
                "notch-qs-bluetooth",
                "notch-qs-airplane",
                "notch-qs-nightlight",
                "notch-qs-focus",
                "notch-qs-battery",
                "notch-qs-display",
                "notch-qs-project",
                "notch-qs-accessibility",
                "notch-qs-sound",
            ] {
                let hr = layout
                    .hit_regions
                    .iter()
                    .find(|h| h.id == id)
                    .unwrap_or_else(|| panic!("missing '{id}' at width_scale={width_scale}"));
                let cx = hr.rect.x + hr.rect.w * 0.5;
                let cy = hr.rect.y + hr.rect.h * 0.5;
                assert!(
                    hr.rect.x >= pill_rect.x - 0.5
                        && hr.rect.x + hr.rect.w <= pill_rect.x + pill_rect.w + 0.5
                        && hr.rect.y >= pill_rect.y - 0.5
                        && hr.rect.y + hr.rect.h <= pill_rect.y + pill_rect.h + 0.5,
                    "control '{id}' ({:?}) overflowed pill ({:?}) at width_scale={width_scale}",
                    hr.rect,
                    pill_rect
                );
                assert!(
                    rgn.contains(cx, cy),
                    "control '{id}' center ({cx}, {cy}) outside SetWindowRgn ({rgn:?})"
                );
                assert_eq!(layout.hit_test(cx, cy).map(|h| h.id.as_str()), Some(id));
            }
        }
    }

    #[test]
    fn switching_between_media_and_controls_keeps_pill_and_switcher_pixel_locked() {
        let notch_cfg = NotchConfig::default();
        let bar_cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let media = MediaTrackInfo {
            title: "Midnight City".to_owned(),
            artist: "M83".to_owned(),
            app_name: "Spotify".to_owned(),
            is_playing: true,
            has_session: true,
            has_artwork: false,
        };
        let (cw, ch) = notch_cfg.canvas_size_pt();

        let d_media = notch_cfg.dimensions_for_slide(NotchMode::Expanded, NotchSlide::MediaHub);
        let d_ctrl = notch_cfg.dimensions_for_slide(NotchMode::Expanded, NotchSlide::QuickControls);
        assert_eq!(
            d_media, d_ctrl,
            "both slides must share identical expanded pill dimensions"
        );

        let layout_media = compute_layout(
            &build_notch_tree(
                &notch_cfg,
                &bar_cfg,
                &media,
                &telemetry,
                MasterAudioState::default(),
                NotchSlide::MediaHub,
                None,
                None,
                d_media.width_pt,
                d_media.height_pt,
                d_media.radius_pt,
                1.0,
                0.0,
                cw,
                ch,
            ),
            cw,
            ch,
        );
        let layout_ctrl = compute_layout(
            &build_notch_tree(
                &notch_cfg,
                &bar_cfg,
                &media,
                &telemetry,
                MasterAudioState::default(),
                NotchSlide::QuickControls,
                None,
                None,
                d_ctrl.width_pt,
                d_ctrl.height_pt,
                d_ctrl.radius_pt,
                1.0,
                0.0,
                cw,
                ch,
            ),
            cw,
            ch,
        );

        for id in ["notch-surface", "notch-slide-media", "notch-slide-controls"] {
            let r1 = layout_media
                .hit_regions
                .iter()
                .find(|h| h.id == id)
                .expect("media slide region")
                .rect;
            let r2 = layout_ctrl
                .hit_regions
                .iter()
                .find(|h| h.id == id)
                .expect("controls slide region")
                .rect;
            assert!(
                (r1.x - r2.x).abs() < 0.01
                    && (r1.y - r2.y).abs() < 0.01
                    && (r1.w - r2.w).abs() < 0.01
                    && (r1.h - r2.h).abs() < 0.01,
                "'{id}' shifted between slides: media={r1:?} vs controls={r2:?}"
            );
        }
    }
}

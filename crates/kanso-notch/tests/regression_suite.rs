use kanso_notch::{
    MediaTrackInfo, NotchConfig, NotchController, NotchMode, NotchStyle, NotchSurface,
    cursor_in_expanded_notch, cursor_in_notch_trigger_zone,
};

#[test]
fn cursor_in_expanded_notch_respects_style_scale_and_boundaries() {
    let mut cfg = NotchConfig {
        style: NotchStyle::MacBookNotch,
        width_scale: 1.0,
        ..NotchConfig::default()
    };

    // 1920x1080 @ 1.0x: center_x = 960, expanded width = 456 -> half = 228 + 12 pad = 240.
    // expanded height = 178, top_offset = 0 -> bottom = 178 + 12 = 190.
    assert!(!cursor_in_expanded_notch(None, 0, 0, 1920, 1.0, &cfg));
    assert!(cursor_in_expanded_notch(
        Some((960, 0)),
        0,
        0,
        1920,
        1.0,
        &cfg
    ));
    assert!(cursor_in_expanded_notch(
        Some((960 - 240, 190)),
        0,
        0,
        1920,
        1.0,
        &cfg
    ));
    assert!(cursor_in_expanded_notch(
        Some((960 + 240, 190)),
        0,
        0,
        1920,
        1.0,
        &cfg
    ));
    assert!(!cursor_in_expanded_notch(
        Some((960 - 241, 80)),
        0,
        0,
        1920,
        1.0,
        &cfg
    ));
    assert!(!cursor_in_expanded_notch(
        Some((960 + 241, 80)),
        0,
        0,
        1920,
        1.0,
        &cfg
    ));
    assert!(!cursor_in_expanded_notch(
        Some((960, 191)),
        0,
        0,
        1920,
        1.0,
        &cfg
    ));
    assert!(!cursor_in_expanded_notch(
        Some((960, -1)),
        0,
        0,
        1920,
        1.0,
        &cfg
    ));

    // FloatingIsland adds 8 pt top offset -> bottom extends to 198 at 1.0x.
    cfg.style = NotchStyle::FloatingIsland;
    assert!(cursor_in_expanded_notch(
        Some((960, 198)),
        0,
        0,
        1920,
        1.0,
        &cfg
    ));
    assert!(!cursor_in_expanded_notch(
        Some((960, 199)),
        0,
        0,
        1920,
        1.0,
        &cfg
    ));

    // At 2.0x HiDPI on 3840x2160 with negative monitor origin (-3840, 0):
    // center_x = -1920, half = 456 + 24 = 480, bottom = (8 + 178) * 2 + 24 = 396.
    assert!(cursor_in_expanded_notch(
        Some((-1920 + 480, 396)),
        -3840,
        0,
        3840,
        2.0,
        &cfg
    ));
    assert!(!cursor_in_expanded_notch(
        Some((-1920 + 481, 396)),
        -3840,
        0,
        3840,
        2.0,
        &cfg
    ));
    assert!(!cursor_in_expanded_notch(
        Some((-1920, 397)),
        -3840,
        0,
        3840,
        2.0,
        &cfg
    ));
}

#[test]
fn toggle_pinned_and_collapse_work_both_hovered_and_unhovered() {
    let cfg = NotchConfig::default();
    let mut ctrl = NotchController::new();

    // Unhovered toggle_pinned opens immediately, then dismisses immediately without 260 ms delay.
    ctrl.toggle_pinned();
    assert!(ctrl.is_pinned_expanded());
    assert!(ctrl.step(&cfg, false, false, false, false, 0));
    assert_eq!(ctrl.mode(), NotchMode::Expanded);

    ctrl.toggle_pinned();
    assert!(!ctrl.is_pinned_expanded());
    assert!(ctrl.step(&cfg, false, false, false, false, 10));
    assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);
    assert!(!ctrl.has_pending_timer());

    // Hover-expanded -> toggle_pinned dismisses immediately and suppresses re-expand until pointer leaves.
    ctrl.step(&cfg, true, false, false, false, 100);
    assert!(ctrl.has_pending_timer());
    ctrl.step(&cfg, true, false, false, false, 250);
    assert_eq!(ctrl.mode(), NotchMode::Expanded);

    ctrl.toggle_pinned();
    assert!(ctrl.step(&cfg, true, false, false, false, 260));
    assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);
    // Still hovered after 500 ms: must stay suppressed.
    assert!(!ctrl.step(&cfg, true, false, false, false, 760));
    assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);

    // Leaving and re-entering re-enables hover expansion.
    ctrl.step(&cfg, false, false, false, false, 800);
    ctrl.step(&cfg, true, false, false, false, 850);
    assert!(ctrl.step(&cfg, true, false, false, false, 1000));
    assert_eq!(ctrl.mode(), NotchMode::Expanded);

    // collapse() from hover-expanded also dismisses immediately and suppresses while hovered.
    ctrl.collapse();
    assert!(ctrl.step(&cfg, true, false, false, false, 1010));
    assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);
    assert!(!ctrl.step(&cfg, true, false, false, false, 1500));
    assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);
}

#[test]
fn config_toggles_disable_hover_fullscreen_hide_and_media_compact() {
    let mut cfg = NotchConfig {
        enabled: true,
        auto_hide: false,
        expand_on_hover: false,
        auto_hide_fullscreen: false,
        show_media: false,
        ..NotchConfig::default()
    };
    let mut ctrl = NotchController::new();

    // show_media = false: resting mode stays CompactIdle even when media is active.
    ctrl.step(&cfg, false, true, false, false, 0);
    assert_eq!(ctrl.mode(), NotchMode::CompactIdle);

    // expand_on_hover = false: sustained hover never expands.
    ctrl.step(&cfg, true, true, false, false, 50);
    assert!(!ctrl.has_pending_timer());
    ctrl.step(&cfg, true, true, false, false, 500);
    assert_eq!(ctrl.mode(), NotchMode::CompactIdle);

    // auto_hide_fullscreen = false: fullscreen app does NOT hide the notch.
    ctrl.step(&cfg, false, true, true, false, 600);
    assert_eq!(ctrl.mode(), NotchMode::CompactIdle);

    // Enabling show_media switches resting mode to MediaCompact when media is active.
    cfg.show_media = true;
    assert!(ctrl.step(&cfg, false, true, true, false, 650));
    assert_eq!(ctrl.mode(), NotchMode::MediaCompact);

    // Enabling auto_hide_fullscreen hides the notch while fullscreen is active.
    cfg.auto_hide_fullscreen = true;
    assert!(ctrl.step(&cfg, false, true, true, false, 700));
    assert_eq!(ctrl.mode(), NotchMode::Hidden);

    // Top-edge taskbar occupation always yields to Hidden and clears pinned_expanded.
    ctrl.toggle_pinned();
    ctrl.step(&cfg, false, false, false, false, 750);
    assert_eq!(ctrl.mode(), NotchMode::Expanded);
    assert!(ctrl.step(&cfg, false, false, false, true, 800));
    assert_eq!(ctrl.mode(), NotchMode::Hidden);
    assert!(!ctrl.is_pinned_expanded());
}

#[test]
fn media_track_info_is_active_and_width_scale_clamping_and_labels() {
    let empty = MediaTrackInfo::default();
    assert!(!empty.is_active());

    let whitespace_title = MediaTrackInfo {
        has_session: true,
        title: "   \t  ".to_owned(),
        is_playing: true,
        ..MediaTrackInfo::default()
    };
    assert!(!whitespace_title.is_active());

    let no_session = MediaTrackInfo {
        has_session: false,
        title: "Song Title".to_owned(),
        is_playing: true,
        ..MediaTrackInfo::default()
    };
    assert!(!no_session.is_active());

    let active = MediaTrackInfo {
        has_session: true,
        title: "Track 01".to_owned(),
        artist: "Artist".to_owned(),
        app_name: "Spotify".to_owned(),
        is_playing: false,
        has_artwork: false,
    };
    assert!(active.is_active());

    // width_scale clamping across below-min, nominal, and above-max values.
    let low = NotchConfig {
        width_scale: 0.1,
        ..NotchConfig::default()
    };
    let min_cfg = NotchConfig {
        width_scale: 0.85,
        ..NotchConfig::default()
    };
    assert_eq!(low.canvas_size_pt(), min_cfg.canvas_size_pt());
    assert_eq!(
        low.dimensions_for(NotchMode::Expanded),
        min_cfg.dimensions_for(NotchMode::Expanded)
    );

    let high = NotchConfig {
        width_scale: 5.0,
        ..NotchConfig::default()
    };
    let mut max_cfg = NotchConfig {
        width_scale: 1.25,
        ..NotchConfig::default()
    };
    assert_eq!(high.canvas_size_pt(), max_cfg.canvas_size_pt());
    assert_eq!(
        high.dimensions_for(NotchMode::Expanded),
        max_cfg.dimensions_for(NotchMode::Expanded)
    );

    // show_system_strip = false reduces expanded height from 176 to 142.
    max_cfg.show_system_strip = false;
    assert_eq!(max_cfg.dimensions_for(NotchMode::Expanded).height_pt, 142.0);

    // Trigger zone rejects None and honors clamped width_scale.
    assert!(!cursor_in_notch_trigger_zone(None, 0, 0, 1920, 1.0, 1.0));
    assert!(cursor_in_notch_trigger_zone(
        Some((960, 0)),
        0,
        0,
        1920,
        1.0,
        0.1
    ));
    assert_eq!(NotchStyle::MacBookNotch.label(), "MacBook Notch");
    assert_eq!(NotchStyle::FloatingIsland.label(), "Floating Island");
    assert_eq!(NotchSurface::Obsidian.label(), "Obsidian");
    assert_eq!(NotchSurface::LiquidGlass.label(), "Liquid Glass");
}

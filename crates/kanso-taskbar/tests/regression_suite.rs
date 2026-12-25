use kanso_taskbar::{
    AUTO_HIDE_DELAY_MS, AutoHideController, AutoHideTransition, BACKDROP_ACTIVE_SLEEP_MS,
    BACKDROP_COAST_SLEEP_MS, BACKDROP_COMPOSITOR_HOLD_MS, BACKDROP_IDLE_SLEEP_MS, BackdropPacer,
    BarLayout, BarPosition, BarTheme, EntryAction, GlassStyle, ReplacementTaskbarConfig,
    TOOLTIP_HEADROOM_PT, TaskbarEntry, apply_custom_order, load_custom_order_from_paths,
    merge_taskbar_entries, reorder_entry, resolve_entry_activation, shortcut_label_for_index,
};
use kanso_win32::{DesktopWindow, MonitorGeometry, PinnedShortcut};

fn test_monitor() -> MonitorGeometry {
    MonitorGeometry {
        left_px: 0,
        top_px: 0,
        width_pt: 1920.0,
        height_pt: 1080.0,
        scale: 1.0,
        width_px: 1920,
        height_px: 1080,
    }
}

fn mk_win(hwnd: isize, title: &str, stem: &str, focused: bool, minimized: bool) -> DesktopWindow {
    DesktopWindow {
        hwnd,
        pid: 1000 + hwnd as u32,
        title: title.to_owned(),
        exe_path: format!("C:\\Apps\\{stem}.exe"),
        exe_stem: stem.to_owned(),
        app_id: None,
        is_focused: focused,
        is_minimized: minimized,
    }
}

#[test]
fn config_matrix_invariants_across_all_layouts_edges_themes_and_styles() {
    for layout in BarLayout::ALL {
        assert!(!layout.id().is_empty());
        assert!(!layout.label().is_empty());
        for position in BarPosition::ALL {
            assert!(!position.label().is_empty());
            for theme in BarTheme::ALL {
                let pal = theme.palette();
                assert_eq!(pal.dark, theme != BarTheme::DaylightGlass);
                assert_eq!(pal.text.a, 255);
                for style in GlassStyle::ALL {
                    assert!(!style.id().is_empty());
                    assert!(!style.label().is_empty());
                    let mut cfg = ReplacementTaskbarConfig {
                        layout,
                        position,
                        theme,
                        margin: 12.0,
                        corner_radius: 18.0,
                        bar_height: 52.0,
                        ..ReplacementTaskbarConfig::default()
                    };
                    cfg.select_glass_style(style);

                    let gp = cfg.resolved_glass_params();
                    assert!((4.0..=18.0).contains(&gp.bevel_pt));
                    assert!((2.0..=18.0).contains(&gp.depth_pt));
                    assert!((0.0..=0.30).contains(&gp.dispersion));
                    assert!(gp.magnification >= 1.0);
                    assert!((0.0..=1.0).contains(&gp.frost));
                    assert!((0.25..=1.40).contains(&gp.rim));
                    if theme == BarTheme::DaylightGlass {
                        assert!((0.32..=0.60).contains(&gp.tint_amount));
                    }

                    if layout == BarLayout::FullBar {
                        assert_eq!(cfg.effective_margin(), 0.0);
                        assert_eq!(cfg.effective_radius(), 0.0);
                    } else {
                        assert!(cfg.effective_margin() > 0.0);
                        assert!(cfg.effective_radius() >= 6.0);
                    }

                    assert!(
                        (cfg.canvas_height_pt() - (cfg.reserved_height_pt() + TOOLTIP_HEADROOM_PT))
                            .abs()
                            < 1e-4
                    );

                    cfg.reserve_work_area = true;
                    cfg.auto_hide = false;
                    assert!(cfg.effective_reserve_work_area());
                    cfg.auto_hide = true;
                    assert!(!cfg.effective_reserve_work_area());
                }
            }
        }
    }
}

#[test]
fn auto_hide_top_edge_overshoot_hold_open_and_disable_recovery() {
    let mon = test_monitor();
    let mut ctrl = AutoHideController::new(false);
    assert!(!ctrl.is_revealed());

    // Cursor outside monitor horizontal span must not reveal
    assert_eq!(
        ctrl.step(
            true,
            BarPosition::Top,
            Some((-10, 1)),
            mon,
            62.0,
            false,
            100
        ),
        AutoHideTransition::Unchanged
    );
    assert!(!ctrl.is_revealed());

    // Slight negative overshoot (-2px) on top edge still reveals reliably
    assert_eq!(
        ctrl.step(
            true,
            BarPosition::Top,
            Some((500, -2)),
            mon,
            62.0,
            false,
            120
        ),
        AutoHideTransition::Reveal
    );
    assert!(ctrl.is_revealed());

    // Moving far away with hold_open = true must never hide even past delay
    assert_eq!(
        ctrl.step(
            true,
            BarPosition::Top,
            Some((500, 600)),
            mon,
            62.0,
            true,
            140
        ),
        AutoHideTransition::Unchanged
    );
    assert_eq!(
        ctrl.step(
            true,
            BarPosition::Top,
            Some((500, 600)),
            mon,
            62.0,
            true,
            140 + AUTO_HIDE_DELAY_MS + 500
        ),
        AutoHideTransition::Unchanged
    );
    assert!(ctrl.is_revealed());

    // Releasing hold_open starts grace delay, then hides after AUTO_HIDE_DELAY_MS
    assert_eq!(
        ctrl.step(
            true,
            BarPosition::Top,
            Some((500, 600)),
            mon,
            62.0,
            false,
            1000
        ),
        AutoHideTransition::Unchanged
    );
    assert_eq!(
        ctrl.step(
            true,
            BarPosition::Top,
            Some((500, 600)),
            mon,
            62.0,
            false,
            1000 + AUTO_HIDE_DELAY_MS
        ),
        AutoHideTransition::Hide
    );
    assert!(!ctrl.is_revealed());

    // Disabling auto-hide while hidden must emit Reveal
    assert_eq!(
        ctrl.step(false, BarPosition::Top, None, mon, 62.0, false, 1500),
        AutoHideTransition::Reveal
    );
    assert!(ctrl.is_revealed());
}

#[test]
fn backdrop_pacer_cadence_and_focus_transitions() {
    let mut pacer = BackdropPacer::new(1_000);
    assert_eq!(pacer.next_sleep_ms(1_050), BACKDROP_ACTIVE_SLEEP_MS);
    assert_eq!(pacer.next_sleep_ms(1_200), BACKDROP_COAST_SLEEP_MS);
    assert_eq!(pacer.next_sleep_ms(1_500), BACKDROP_IDLE_SLEEP_MS);

    assert!(pacer.should_animate_compositor(1_000 + BACKDROP_COMPOSITOR_HOLD_MS - 1));
    assert!(!pacer.should_animate_compositor(1_000 + BACKDROP_COMPOSITOR_HOLD_MS));

    assert!(pacer.fg_changed(42));
    assert!(!pacer.fg_changed(42));
    pacer.record_activity(2_000, 99);
    assert_eq!(pacer.next_sleep_ms(2_010), BACKDROP_ACTIVE_SLEEP_MS);
    assert!(!pacer.fg_changed(99));
}

#[test]
fn merge_taskbar_entries_edge_cases() {
    let pinned = vec![
        PinnedShortcut {
            name: "File Explorer".to_owned(),
            lnk_path: "C:\\Pins\\File Explorer.lnk".to_owned(),
            target_exe_stem: None,
            app_id: None,
        },
        PinnedShortcut {
            name: "Windows Terminal".to_owned(),
            lnk_path: "C:\\Pins\\Terminal.lnk".to_owned(),
            target_exe_stem: None,
            app_id: None,
        },
        PinnedShortcut {
            name: "Custom App".to_owned(),
            lnk_path: "C:\\Pins\\Custom1.lnk".to_owned(),
            target_exe_stem: Some("custom1".to_owned()),
            app_id: None,
        },
        PinnedShortcut {
            name: "Custom App".to_owned(),
            lnk_path: "C:\\Pins\\Custom2.lnk".to_owned(),
            target_exe_stem: Some("custom2".to_owned()),
            app_id: None,
        },
    ];

    let windows = vec![
        mk_win(1, "Documents", "explorer", false, true),
        mk_win(2, "PowerShell", "wt", true, false),
        mk_win(3, "", "kanso-daemon", false, false),
        DesktopWindow {
            hwnd: 44,
            pid: 440,
            title: "Nameless Tool".to_owned(),
            exe_path: String::new(),
            exe_stem: String::new(),
            app_id: None,
            is_focused: false,
            is_minimized: false,
        },
        mk_win(5, "Notes 1", "notepad", false, true),
        mk_win(6, "Notes 2", "notepad", false, false),
    ];

    let merged = merge_taskbar_entries(&pinned, &windows, true);
    assert_eq!(merged[0].id, "pin:file explorer");
    assert_eq!(merged[0].windows.len(), 1);
    assert!(merged[0].is_minimized);

    assert_eq!(merged[1].id, "pin:windows terminal");
    assert!(merged[1].is_focused);

    // Duplicate pin names receive disambiguated `#2` suffix
    assert_eq!(merged[2].id, "pin:custom app");
    assert_eq!(merged[3].id, "pin:custom app#2");

    // Kanso Studio fallback label & icon key
    let studio = merged
        .iter()
        .find(|e| e.id == "exe:kanso-daemon")
        .expect("kanso-daemon entry");
    assert_eq!(studio.label, "Kanso Studio");
    assert_eq!(studio.icon_key, "kanso-studio");

    // Empty exe_stem falls back to stable pid:<pid> when pid > 0, and hwnd:<id> when pid == 0
    assert!(merged.iter().any(|e| e.id == "pid:440"));

    // Mixed minimized/restored group is NOT considered minimized
    let notepad = merged
        .iter()
        .find(|e| e.id == "exe:notepad")
        .expect("notepad group");
    assert_eq!(notepad.windows.len(), 2);
    assert!(!notepad.is_minimized);

    // Disabling pinned apps drops unlaunched pins and splits running apps cleanly
    let unpinned = merge_taskbar_entries(&pinned, &windows, false);
    assert!(!unpinned.iter().any(|e| e.id.starts_with("pin:")));
    assert!(unpinned.iter().any(|e| e.id == "exe:explorer"));
}

#[test]
fn custom_order_reordering_persistence_and_migration() {
    let mk_entry = |id: &str| TaskbarEntry {
        id: id.to_owned(),
        label: id.to_owned(),
        tooltip: id.to_owned(),
        icon_key: id.to_owned(),
        launch_path: None,
        windows: Vec::new(),
        is_focused: false,
        is_minimized: false,
        accent_hue: 200.0,
    };

    let mut entries = vec![mk_entry("a"), mk_entry("b"), mk_entry("c")];
    let mut order = vec!["offline-z".to_owned(), "c".to_owned()];

    assert!(!reorder_entry(&mut entries, &mut order, 1, 1));
    assert!(!reorder_entry(&mut entries, &mut order, 9, 0));
    assert!(!reorder_entry(&mut entries, &mut order, 0, 9));

    assert!(reorder_entry(&mut entries, &mut order, 2, 0));
    let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, vec!["c", "a", "b"]);
    assert!(order.contains(&"offline-z".to_owned()));

    // Applying custom order brings matching IDs first and preserves unseen items afterward
    let mut fresh = vec![mk_entry("new"), mk_entry("b"), mk_entry("a"), mk_entry("c")];
    apply_custom_order(&mut fresh, &order);
    let fresh_ids: Vec<&str> = fresh.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(fresh_ids, vec!["c", "a", "b", "new"]);

    // Persistence & migration test using isolated temp dir cleaned up via RAII guard
    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir_path = std::env::temp_dir().join(format!("kanso_taskbar_reg_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::create_dir_all(&dir_path).expect("mkdir");
    let dir_guard = TempDirGuard(dir_path);
    let primary = dir_guard.0.join("kanso_order.txt");
    let legacy = dir_guard.0.join("legacy_order.txt");

    std::fs::write(&legacy, "  pin:zen  \n\nexe:code\n").expect("write legacy");
    let migrated = load_custom_order_from_paths(&primary, &legacy);
    assert_eq!(migrated, vec!["pin:zen", "exe:code"]);
    assert!(
        primary.exists(),
        "migrated order should be written to primary"
    );

    // Primary takes precedence once present
    std::fs::write(&primary, "exe:terminal\npin:zen\n").expect("write primary");
    let loaded = load_custom_order_from_paths(&primary, &legacy);
    assert_eq!(loaded, vec!["exe:terminal", "pin:zen"]);
}

#[test]
fn entry_activation_and_shortcut_labels_exhaustive() {
    let pinned_only = TaskbarEntry {
        id: "pin:app".to_owned(),
        label: "App".to_owned(),
        tooltip: "App".to_owned(),
        icon_key: "app".to_owned(),
        launch_path: Some("C:\\App.lnk".to_owned()),
        windows: Vec::new(),
        is_focused: false,
        is_minimized: false,
        accent_hue: 0.0,
    };
    assert_eq!(
        resolve_entry_activation(&pinned_only, false),
        EntryAction::Launch("C:\\App.lnk".to_owned())
    );

    let running_no_pin = TaskbarEntry {
        id: "exe:code".to_owned(),
        label: "Code".to_owned(),
        tooltip: "Code".to_owned(),
        icon_key: "code".to_owned(),
        launch_path: None,
        windows: vec![
            mk_win(10, "W1", "code", false, true),
            mk_win(20, "W2", "code", true, false),
        ],
        is_focused: true,
        is_minimized: false,
        accent_hue: 0.0,
    };
    // Shift+Win+<num> launches new instance via exe_path fallback
    assert_eq!(
        resolve_entry_activation(&running_no_pin, true),
        EntryAction::Launch("C:\\Apps\\code.exe".to_owned())
    );
    // Wrap-around from focused last window (index 1) -> index 0
    assert_eq!(
        resolve_entry_activation(&running_no_pin, false),
        EntryAction::Focus(10)
    );

    // All minimized multi-window entry focuses first window
    let all_min = TaskbarEntry {
        windows: vec![
            mk_win(10, "W1", "code", false, true),
            mk_win(20, "W2", "code", false, true),
        ],
        is_focused: false,
        is_minimized: true,
        ..running_no_pin.clone()
    };
    assert_eq!(
        resolve_entry_activation(&all_min, false),
        EntryAction::Focus(10)
    );

    // Empty entry without launch path returns EntryAction::None
    let dead = TaskbarEntry {
        launch_path: None,
        windows: Vec::new(),
        ..pinned_only
    };
    assert_eq!(resolve_entry_activation(&dead, false), EntryAction::None);
    assert_eq!(resolve_entry_activation(&dead, true), EntryAction::None);

    let expected = [
        Some("Win+1"),
        Some("Win+2"),
        Some("Win+3"),
        Some("Win+4"),
        Some("Win+5"),
        Some("Win+6"),
        Some("Win+7"),
        Some("Win+8"),
        Some("Win+9"),
        Some("Win+0"),
        None,
        None,
    ];
    for (idx, exp) in expected.into_iter().enumerate() {
        assert_eq!(shortcut_label_for_index(idx), exp);
    }
}

#[test]
fn issue66_merge_taskbar_entries_is_invariant_to_z_order_and_cycles_all_windows() {
    let pinned = vec![PinnedShortcut {
        name: "Notepad".to_owned(),
        lnk_path: "C:\\Pins\\Notepad.lnk".to_owned(),
        target_exe_stem: Some("notepad".to_owned()),
        app_id: None,
    }];

    // 1. All 6 permutations of 3 windows yield identical ordered `windows` vecs for both
    //    pinned and unpinned entries.
    let perms = [
        [100, 200, 300],
        [100, 300, 200],
        [200, 100, 300],
        [200, 300, 100],
        [300, 100, 200],
        [300, 200, 100],
    ];
    for p in perms {
        let wins: Vec<_> = p
            .iter()
            .map(|&h| mk_win(h, &format!("Doc {h}"), "notepad", false, false))
            .collect();
        let pinned_merged = merge_taskbar_entries(&pinned, &wins, true);
        let pinned_hwnds: Vec<isize> = pinned_merged[0].windows.iter().map(|w| w.hwnd).collect();
        assert_eq!(pinned_hwnds, vec![100, 200, 300]);

        let unpinned_merged = merge_taskbar_entries(&[], &wins, false);
        let unpinned_hwnds: Vec<isize> =
            unpinned_merged[0].windows.iter().map(|w| w.hwnd).collect();
        assert_eq!(unpinned_hwnds, vec![100, 200, 300]);
    }

    // 2. Simulated EnumWindows Z-order promotion cycles through all 3 windows (100 -> 200 -> 300 -> 100).
    let poll1 = merge_taskbar_entries(
        &pinned,
        &[
            mk_win(100, "W1", "notepad", true, false),
            mk_win(200, "W2", "notepad", false, false),
            mk_win(300, "W3", "notepad", false, false),
        ],
        true,
    );
    assert_eq!(
        resolve_entry_activation(&poll1[0], false),
        EntryAction::Focus(200)
    );

    let poll2 = merge_taskbar_entries(
        &pinned,
        &[
            mk_win(200, "W2", "notepad", true, false),
            mk_win(100, "W1", "notepad", false, false),
            mk_win(300, "W3", "notepad", false, false),
        ],
        true,
    );
    assert_eq!(
        resolve_entry_activation(&poll2[0], false),
        EntryAction::Focus(300)
    );

    let poll3 = merge_taskbar_entries(
        &pinned,
        &[
            mk_win(300, "W3", "notepad", true, false),
            mk_win(200, "W2", "notepad", false, false),
            mk_win(100, "W1", "notepad", false, false),
        ],
        true,
    );
    assert_eq!(
        resolve_entry_activation(&poll3[0], false),
        EntryAction::Focus(100)
    );

    // 3. Unpinned app groups stay in deterministic order regardless of which window is on top.
    let order_a = merge_taskbar_entries(
        &[],
        &[
            mk_win(1, "Alpha", "alpha", true, false),
            mk_win(2, "Beta", "beta", false, false),
            mk_win(3, "Gamma", "gamma", false, false),
        ],
        false,
    );
    let order_b = merge_taskbar_entries(
        &[],
        &[
            mk_win(3, "Gamma", "gamma", true, false),
            mk_win(2, "Beta", "beta", false, false),
            mk_win(1, "Alpha", "alpha", false, false),
        ],
        false,
    );
    let ids_a: Vec<&str> = order_a.iter().map(|e| e.id.as_str()).collect();
    let ids_b: Vec<&str> = order_b.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids_a, vec!["exe:alpha", "exe:beta", "exe:gamma"]);
    assert_eq!(ids_a, ids_b);
}

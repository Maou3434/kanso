//! Zero-registry user settings persistence (`%LOCALAPPDATA%\Kanso\settings.conf`).
//!
//! Saves and restores every [`ReplacementTaskbarConfig`] and [`NotchConfig`] option in a clean,
//! human-readable `key = value` text file using atomic temp-file + `sync_all()` + `rename()` so a
//! sudden crash or power loss never truncates or corrupts user preferences.

use std::io::Write;
use std::path::{Path, PathBuf};

use kanso_notch::{NotchConfig, NotchStyle, NotchSurface};
use kanso_taskbar::{BarLayout, BarPosition, BarTheme, GlassStyle, ReplacementTaskbarConfig};

/// Local user data path where Kanso saves user settings (never touches the Windows Registry).
#[must_use]
pub fn settings_file_path() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA")
        && !local_app_data.trim().is_empty()
    {
        return PathBuf::from(local_app_data)
            .join("Kanso")
            .join("settings.conf");
    }
    std::env::temp_dir().join("Kanso").join("settings.conf")
}

/// Serializes both taskbar and notch configs into deterministic `key = value` text.
#[must_use]
pub fn serialize_settings(bar: &ReplacementTaskbarConfig, notch: &NotchConfig) -> String {
    let layout = match bar.layout {
        BarLayout::SplitIslands => "split",
        BarLayout::FloatingDock => "dock",
        BarLayout::FullBar => "full",
    };
    let position = match bar.position {
        BarPosition::Bottom => "bottom",
        BarPosition::Top => "top",
    };
    let theme = match bar.theme {
        BarTheme::ObsidianGlass => "obsidian",
        BarTheme::MidnightFrost => "midnight",
        BarTheme::EmeraldCarbon => "emerald",
        BarTheme::DaylightGlass => "daylight",
    };
    let glass_style = match bar.glass_style {
        GlassStyle::LiquidGlass => "liquid",
        GlassStyle::FrozenGlass => "frozen",
        GlassStyle::CrystalPrism => "prism",
        GlassStyle::SmokedGlass => "smoked",
    };
    let notch_style = match notch.style {
        NotchStyle::MacBookNotch => "macbook",
        NotchStyle::FloatingIsland => "island",
    };
    let notch_surface = match notch.surface {
        NotchSurface::Obsidian => "obsidian",
        NotchSurface::LiquidGlass => "liquid_glass",
    };

    format!(
        "# Kanso User Settings (Zero Registry - Pure User-Space)\n\
         bar.layout = {layout}\n\
         bar.position = {position}\n\
         bar.theme = {theme}\n\
         bar.glass_style = {glass_style}\n\
         bar.glass_frost = {:.4}\n\
         bar.glass_refraction = {:.4}\n\
         bar.height = {:.2}\n\
         bar.margin = {:.2}\n\
         bar.corner_radius = {:.2}\n\
         bar.hide_native_taskbar = {}\n\
         bar.reserve_work_area = {}\n\
         bar.show_system_metrics = {}\n\
         bar.show_pinned_apps = {}\n\
         bar.include_secondary_monitors = {}\n\
         bar.enable_win_number_shortcuts = {}\n\
         bar.use_kanso_search = {}\n\
         bar.enable_alt_space_search = {}\n\
         bar.search_exclude_dev_caches = {}\n\
         bar.search_idle_hibernate_secs = {}\n\
         bar.auto_hide = {}\n\
         bar.hide_in_screenshots = {}\n\
         notch.enabled = {}\n\
         notch.auto_hide = {}\n\
         notch.style = {notch_style}\n\
         notch.surface = {notch_surface}\n\
         notch.show_media = {}\n\
         notch.show_system_strip = {}\n\
         notch.expand_on_hover = {}\n\
         notch.enable_win_a_shortcut = {}\n\
         notch.auto_hide_fullscreen = {}\n\
         notch.width_scale = {:.4}\n",
        bar.glass_frost.clamp(0.0, 1.0),
        bar.glass_refraction.clamp(0.0, 1.0),
        bar.bar_height.clamp(44.0, 60.0),
        bar.margin.clamp(0.0, 16.0),
        bar.corner_radius.clamp(8.0, 24.0),
        bar.hide_native_taskbar,
        bar.reserve_work_area,
        bar.show_system_metrics,
        bar.show_pinned_apps,
        bar.include_secondary_monitors,
        bar.enable_win_number_shortcuts,
        bar.use_kanso_search,
        bar.enable_alt_space_search,
        bar.search_exclude_dev_caches,
        bar.search_idle_hibernate_secs,
        bar.auto_hide,
        bar.hide_in_screenshots,
        notch.enabled,
        notch.auto_hide,
        notch.show_media,
        notch.show_system_strip,
        notch.expand_on_hover,
        notch.enable_win_a_shortcut,
        notch.auto_hide_fullscreen,
        notch.width_scale.clamp(0.85, 1.25),
    )
}

fn parse_bool(val: &str) -> Option<bool> {
    match val {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn parse_f32_clamped(val: &str, min: f32, max: f32) -> Option<f32> {
    let parsed = val.parse::<f32>().ok()?;
    if parsed.is_finite() {
        Some(parsed.clamp(min, max))
    } else {
        None
    }
}

/// Parses `key = value` settings text into `(ReplacementTaskbarConfig, NotchConfig)`.
///
/// Unknown keys, comments (`#`), and malformed lines are ignored gracefully so future versions
/// and hand-edited files never break startup.
#[must_use]
pub fn parse_settings(contents: &str) -> (ReplacementTaskbarConfig, NotchConfig) {
    let mut bar = ReplacementTaskbarConfig::default();
    let mut notch = NotchConfig::default();
    let mut explicit_frost: Option<f32> = None;
    let mut explicit_refraction: Option<f32> = None;

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "bar.layout" => match val {
                "split" => bar.layout = BarLayout::SplitIslands,
                "dock" | "floating" => bar.layout = BarLayout::FloatingDock,
                "full" => bar.layout = BarLayout::FullBar,
                _ => {}
            },
            "bar.position" => match val {
                "bottom" => bar.position = BarPosition::Bottom,
                "top" => bar.position = BarPosition::Top,
                _ => {}
            },
            "bar.theme" => match val {
                "obsidian" => bar.theme = BarTheme::ObsidianGlass,
                "midnight" => bar.theme = BarTheme::MidnightFrost,
                "emerald" => bar.theme = BarTheme::EmeraldCarbon,
                "daylight" | "light" => bar.theme = BarTheme::DaylightGlass,
                _ => {}
            },
            "bar.glass_style" => match val {
                "liquid" => bar.select_glass_style(GlassStyle::LiquidGlass),
                "frozen" => bar.select_glass_style(GlassStyle::FrozenGlass),
                "prism" => bar.select_glass_style(GlassStyle::CrystalPrism),
                "smoked" => bar.select_glass_style(GlassStyle::SmokedGlass),
                _ => {}
            },
            "bar.glass_frost" => {
                explicit_frost = parse_f32_clamped(val, 0.0, 1.0);
            }
            "bar.glass_refraction" => {
                explicit_refraction = parse_f32_clamped(val, 0.0, 1.0);
            }
            "bar.height" => {
                if let Some(h) = parse_f32_clamped(val, 44.0, 60.0) {
                    bar.bar_height = h;
                }
            }
            "bar.margin" => {
                if let Some(m) = parse_f32_clamped(val, 0.0, 16.0) {
                    bar.margin = m;
                }
            }
            "bar.corner_radius" => {
                if let Some(r) = parse_f32_clamped(val, 8.0, 24.0) {
                    bar.corner_radius = r;
                }
            }
            "bar.hide_native_taskbar" => {
                if let Some(b) = parse_bool(val) {
                    bar.hide_native_taskbar = b;
                }
            }
            "bar.reserve_work_area" => {
                if let Some(b) = parse_bool(val) {
                    bar.reserve_work_area = b;
                }
            }
            "bar.show_system_metrics" => {
                if let Some(b) = parse_bool(val) {
                    bar.show_system_metrics = b;
                }
            }
            "bar.show_pinned_apps" => {
                if let Some(b) = parse_bool(val) {
                    bar.show_pinned_apps = b;
                }
            }
            "bar.include_secondary_monitors" => {
                if let Some(b) = parse_bool(val) {
                    bar.include_secondary_monitors = b;
                }
            }
            "bar.enable_win_number_shortcuts" => {
                if let Some(b) = parse_bool(val) {
                    bar.enable_win_number_shortcuts = b;
                }
            }
            "bar.use_kanso_search" => {
                if let Some(b) = parse_bool(val) {
                    bar.use_kanso_search = b;
                }
            }
            "bar.enable_alt_space_search" => {
                if let Some(b) = parse_bool(val) {
                    bar.enable_alt_space_search = b;
                }
            }
            "bar.search_exclude_dev_caches" => {
                if let Some(b) = parse_bool(val) {
                    bar.search_exclude_dev_caches = b;
                }
            }
            "bar.search_idle_hibernate_secs" => {
                if let Ok(secs) = val.parse::<u32>() {
                    bar.search_idle_hibernate_secs = secs.min(86_400);
                }
            }
            "bar.auto_hide" => {
                if let Some(b) = parse_bool(val) {
                    bar.auto_hide = b;
                }
            }
            "bar.hide_in_screenshots" => {
                if let Some(b) = parse_bool(val) {
                    bar.hide_in_screenshots = b;
                }
            }
            "notch.enabled" => {
                if let Some(b) = parse_bool(val) {
                    notch.enabled = b;
                }
            }
            "notch.auto_hide" => {
                if let Some(b) = parse_bool(val) {
                    notch.auto_hide = b;
                }
            }
            "notch.style" => match val {
                "macbook" => notch.style = NotchStyle::MacBookNotch,
                "island" => notch.style = NotchStyle::FloatingIsland,
                _ => {}
            },
            "notch.surface" => match val {
                "obsidian" => notch.surface = NotchSurface::Obsidian,
                "liquid_glass" | "glass" => notch.surface = NotchSurface::LiquidGlass,
                _ => {}
            },
            "notch.show_media" => {
                if let Some(b) = parse_bool(val) {
                    notch.show_media = b;
                }
            }
            "notch.show_system_strip" => {
                if let Some(b) = parse_bool(val) {
                    notch.show_system_strip = b;
                }
            }
            "notch.expand_on_hover" => {
                if let Some(b) = parse_bool(val) {
                    notch.expand_on_hover = b;
                }
            }
            "notch.enable_win_a_shortcut" => {
                if let Some(b) = parse_bool(val) {
                    notch.enable_win_a_shortcut = b;
                }
            }
            "notch.auto_hide_fullscreen" => {
                if let Some(b) = parse_bool(val) {
                    notch.auto_hide_fullscreen = b;
                }
            }
            "notch.width_scale" => {
                if let Some(s) = parse_f32_clamped(val, 0.85, 1.25) {
                    notch.width_scale = s;
                }
            }
            _ => {}
        }
    }

    if let Some(f) = explicit_frost {
        bar.glass_frost = f;
    }
    if let Some(r) = explicit_refraction {
        bar.glass_refraction = r;
    }
    (bar, notch)
}

/// Atomically writes settings to `path` via sibling temp file + `sync_all()` + `rename()`.
pub fn save_settings_to_path(
    path: &Path,
    bar: &ReplacementTaskbarConfig,
    notch: &NotchConfig,
) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let body = serialize_settings(bar, notch);
    let tmp_name = format!(
        ".settings_{}_{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let tmp_path = parent.join(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

/// Loads saved settings from `path`, falling back to defaults when missing or unreadable.
#[must_use]
pub fn load_settings_from_path(path: &Path) -> (ReplacementTaskbarConfig, NotchConfig) {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse_settings(&contents),
        Err(_) => (ReplacementTaskbarConfig::default(), NotchConfig::default()),
    }
}

/// Loads user settings from `%LOCALAPPDATA%\Kanso\settings.conf`.
#[must_use]
pub fn load_settings() -> (ReplacementTaskbarConfig, NotchConfig) {
    load_settings_from_path(&settings_file_path())
}

/// Saves user settings to `%LOCALAPPDATA%\Kanso\settings.conf`.
pub fn save_settings(bar: &ReplacementTaskbarConfig, notch: &NotchConfig) {
    let _ = save_settings_to_path(&settings_file_path(), bar, notch);
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(tag: &str) -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "kanso_settings_{tag}_{}_{nonce}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create test temp dir");
            Self(path)
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn settings_round_trip_preserves_every_taskbar_and_notch_option() {
        let dir = TempTestDir::new("roundtrip");
        let path = dir.0.join("settings.conf");

        let bar = ReplacementTaskbarConfig {
            layout: BarLayout::FloatingDock,
            position: BarPosition::Top,
            theme: BarTheme::DaylightGlass,
            glass_style: GlassStyle::CrystalPrism,
            glass_frost: 0.73,
            glass_refraction: 0.41,
            bar_height: 58.0,
            margin: 14.0,
            corner_radius: 21.0,
            hide_native_taskbar: false,
            reserve_work_area: false,
            show_system_metrics: false,
            show_pinned_apps: false,
            include_secondary_monitors: true,
            enable_win_number_shortcuts: false,
            use_kanso_search: false,
            enable_alt_space_search: false,
            search_exclude_dev_caches: true,
            search_idle_hibernate_secs: 300,
            auto_hide: true,
            hide_in_screenshots: false,
        };
        let notch = NotchConfig {
            enabled: false,
            auto_hide: false,
            style: NotchStyle::FloatingIsland,
            surface: NotchSurface::Obsidian,
            show_media: false,
            show_system_strip: false,
            expand_on_hover: false,
            enable_win_a_shortcut: false,
            auto_hide_fullscreen: false,
            width_scale: 1.18,
        };

        save_settings_to_path(&path, &bar, &notch).expect("save settings");
        let (loaded_bar, loaded_notch) = load_settings_from_path(&path);

        assert_eq!(loaded_bar.layout, bar.layout);
        assert_eq!(loaded_bar.position, bar.position);
        assert_eq!(loaded_bar.theme, bar.theme);
        assert_eq!(loaded_bar.glass_style, bar.glass_style);
        assert!((loaded_bar.glass_frost - bar.glass_frost).abs() < 0.001);
        assert!((loaded_bar.glass_refraction - bar.glass_refraction).abs() < 0.001);
        assert!((loaded_bar.bar_height - bar.bar_height).abs() < 0.01);
        assert!((loaded_bar.margin - bar.margin).abs() < 0.01);
        assert!((loaded_bar.corner_radius - bar.corner_radius).abs() < 0.01);
        assert_eq!(loaded_bar.hide_native_taskbar, bar.hide_native_taskbar);
        assert_eq!(loaded_bar.reserve_work_area, bar.reserve_work_area);
        assert_eq!(loaded_bar.show_system_metrics, bar.show_system_metrics);
        assert_eq!(loaded_bar.show_pinned_apps, bar.show_pinned_apps);
        assert_eq!(
            loaded_bar.include_secondary_monitors,
            bar.include_secondary_monitors
        );
        assert_eq!(
            loaded_bar.enable_win_number_shortcuts,
            bar.enable_win_number_shortcuts
        );
        assert_eq!(loaded_bar.use_kanso_search, bar.use_kanso_search);
        assert_eq!(
            loaded_bar.enable_alt_space_search,
            bar.enable_alt_space_search
        );
        assert_eq!(
            loaded_bar.search_exclude_dev_caches,
            bar.search_exclude_dev_caches
        );
        assert_eq!(
            loaded_bar.search_idle_hibernate_secs,
            bar.search_idle_hibernate_secs
        );
        assert_eq!(loaded_bar.auto_hide, bar.auto_hide);
        assert_eq!(loaded_bar.hide_in_screenshots, bar.hide_in_screenshots);
        assert_eq!(loaded_notch.enabled, notch.enabled);
        assert_eq!(loaded_notch.auto_hide, notch.auto_hide);
        assert_eq!(loaded_notch.style, notch.style);
        assert_eq!(loaded_notch.surface, notch.surface);
        assert_eq!(loaded_notch.show_media, notch.show_media);
        assert_eq!(loaded_notch.show_system_strip, notch.show_system_strip);
        assert_eq!(loaded_notch.expand_on_hover, notch.expand_on_hover);
        assert_eq!(
            loaded_notch.enable_win_a_shortcut,
            notch.enable_win_a_shortcut
        );
        assert_eq!(
            loaded_notch.auto_hide_fullscreen,
            notch.auto_hide_fullscreen
        );
        assert!((loaded_notch.width_scale - notch.width_scale).abs() < 0.001);
    }

    #[test]
    fn parse_settings_clamps_out_of_range_values_and_ignores_unknown_or_corrupt_lines() {
        let raw = "\
            # comment line\n\
            not_even_a_pair\n\
            future.unknown_key = 123\n\
            bar.height = 999.0\n\
            bar.margin = -50.0\n\
            bar.glass_frost = NaN\n\
            notch.width_scale = 0.10\n\
            bar.auto_hide = maybe\n\
        ";
        let (bar, notch) = parse_settings(raw);
        assert_eq!(bar.bar_height, 60.0);
        assert_eq!(bar.margin, 0.0);
        assert_eq!(
            bar.glass_frost,
            ReplacementTaskbarConfig::default().glass_frost
        );
        assert_eq!(notch.width_scale, 0.85);
        assert!(!bar.auto_hide);
    }

    #[test]
    fn missing_settings_file_returns_defaults() {
        let dir = TempTestDir::new("missing");
        let missing = dir.0.join("does_not_exist.conf");
        let (bar, notch) = load_settings_from_path(&missing);
        assert_eq!(bar, ReplacementTaskbarConfig::default());
        assert_eq!(notch, NotchConfig::default());
    }

    #[test]
    fn serialized_settings_contains_only_config_keys_and_no_runtime_secrets() {
        let bar = ReplacementTaskbarConfig::default();
        let notch = NotchConfig::default();
        let raw = serialize_settings(&bar, &notch);
        let forbidden = ["title", "secret", "password", "C:\\", "track", "artist"];
        for token in forbidden {
            assert!(
                !raw.to_ascii_lowercase()
                    .contains(&token.to_ascii_lowercase()),
                "settings.conf leaked unexpected token {token:?}: {raw}"
            );
        }
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (key, _) = trimmed.split_once('=').expect("valid key = value line");
            let key = key.trim();
            assert!(
                key.starts_with("bar.") || key.starts_with("notch."),
                "unexpected persisted settings key: {key}"
            );
        }
    }
}

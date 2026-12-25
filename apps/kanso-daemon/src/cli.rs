//! Command-line parsing and passive crash-recovery watchdog spawning for **Kanso Daemon**.
//!
//! ## Lifecycle Contract
//! - `parse_cli_args_onto` / `parse_config_from_args`: pure, side-effect-free parsing; invalid or
//!   self-PID `--watchdog` invocations fail closed (`watchdog_requested = true`, `watchdog = None`).
//! - `spawn_recovery_watchdog`: spawns a detached, windowless passive watchdog process (`0%` CPU)
//!   coordinated via `Local\KansoDaemonCleanExit_<pid>` so forced termination restores the shell.

use kanso_taskbar::{BarLayout, BarPosition, BarTheme, GlassStyle, ReplacementTaskbarConfig};
use kanso_win32::shell;

pub(crate) const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;

pub(crate) const WATCHDOG_CLEAN_EVENT_PREFIX: &str = "Local\\KansoDaemonCleanExit_";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ParsedCliArgs {
    pub(crate) config: ReplacementTaskbarConfig,
    pub(crate) restore: bool,
    pub(crate) no_notch: bool,
    pub(crate) no_watchdog: bool,
    pub(crate) open_studio: bool,
    pub(crate) watchdog_requested: bool,
    pub(crate) watchdog: Option<(u32, String)>,
}

pub(crate) fn is_valid_watchdog_args(pid: u32, event_name: &str, self_pid: u32) -> bool {
    pid > 0
        && pid != self_pid
        && !event_name.contains('\0')
        && event_name.starts_with(WATCHDOG_CLEAN_EVENT_PREFIX)
        && event_name.len() > WATCHDOG_CLEAN_EVENT_PREFIX.len()
}

#[cfg(test)]
pub(crate) fn parse_cli_args<'a>(args: impl IntoIterator<Item = &'a str>) -> ParsedCliArgs {
    parse_cli_args_onto(ReplacementTaskbarConfig::default(), args)
}

pub(crate) fn parse_cli_args_onto<'a>(
    mut cfg: ReplacementTaskbarConfig,
    args: impl IntoIterator<Item = &'a str>,
) -> ParsedCliArgs {
    let mut restore = false;
    let mut no_notch = false;
    let mut no_watchdog = false;
    let mut open_studio = false;
    let mut watchdog_requested = false;
    let mut watchdog: Option<(u32, String)> = None;
    let list: Vec<&'a str> = args.into_iter().collect();
    let mut i = 0usize;
    while i < list.len() {
        match list[i] {
            "--restore" => restore = true,
            "--no-notch" => no_notch = true,
            "--no-watchdog" => no_watchdog = true,
            "--settings" => open_studio = true,
            "--watchdog" => {
                watchdog_requested = true;
                if i + 2 < list.len() {
                    if let Ok(pid) = list[i + 1].parse::<u32>()
                        && is_valid_watchdog_args(pid, list[i + 2], std::process::id())
                    {
                        watchdog = Some((pid, list[i + 2].to_owned()));
                    } else {
                        watchdog = None;
                    }
                    i += 2;
                } else {
                    watchdog = None;
                    i = list.len();
                }
            }
            "--auto-hide" => cfg.auto_hide = true,
            "--show-in-screenshots" => cfg.hide_in_screenshots = false,
            "--top" => cfg.position = BarPosition::Top,
            "--layout" if i + 1 < list.len() => {
                i += 1;
                cfg.layout = match list[i] {
                    "dock" | "floating" => BarLayout::FloatingDock,
                    "full" => BarLayout::FullBar,
                    _ => BarLayout::SplitIslands,
                };
            }
            "--glass" if i + 1 < list.len() => {
                i += 1;
                let style = match list[i] {
                    "frozen" => GlassStyle::FrozenGlass,
                    "prism" => GlassStyle::CrystalPrism,
                    "smoked" => GlassStyle::SmokedGlass,
                    _ => GlassStyle::LiquidGlass,
                };
                cfg.select_glass_style(style);
            }
            "--theme" if i + 1 < list.len() => {
                i += 1;
                cfg.theme = match list[i] {
                    "midnight" => BarTheme::MidnightFrost,
                    "emerald" => BarTheme::EmeraldCarbon,
                    "daylight" | "light" => BarTheme::DaylightGlass,
                    _ => BarTheme::ObsidianGlass,
                };
            }
            _ => {}
        }
        i += 1;
    }
    ParsedCliArgs {
        config: cfg,
        restore,
        no_notch,
        no_watchdog,
        open_studio,
        watchdog_requested,
        watchdog,
    }
}

/// Spawns a passive out-of-process watchdog (`--watchdog <pid> <clean_event>`) that blocks in the
/// Windows kernel (`0%` CPU) and restores the native taskbar if this daemon terminates abnormally
/// (e.g. `TerminateProcess` / Task Manager End Task / native crash) without creating competing
/// shell controllers.
pub(crate) fn spawn_recovery_watchdog() {
    let pid = std::process::id();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let event_name = format!("{WATCHDOG_CLEAN_EVENT_PREFIX}{pid}_{nonce}");
    let Some(signal) = shell::CleanExitSignal::create(&event_name) else {
        return;
    };
    shell::register_process_clean_exit_signal(signal);

    if let Ok(exe) = std::env::current_exe() {
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["--watchdog", &pid.to_string(), &event_name]);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW_FLAG);
        }
        let _ = cmd.spawn();
    }
}

#[cfg(test)]
pub(crate) fn parse_config_from_args<'a>(
    args: impl IntoIterator<Item = &'a str>,
) -> ReplacementTaskbarConfig {
    parse_cli_args(args).config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_cli_rejects_missing_prefix_nul_and_self_pid() {
        let self_pid = std::process::id();
        assert!(!is_valid_watchdog_args(
            self_pid,
            "Local\\KansoDaemonCleanExit_ok",
            self_pid
        ));
        assert!(!is_valid_watchdog_args(
            0,
            "Local\\KansoDaemonCleanExit_ok",
            self_pid
        ));
        assert!(!is_valid_watchdog_args(1234, "Local\\Other_1234", self_pid));
        assert!(!is_valid_watchdog_args(
            1234,
            "Local\\KansoDaemonCleanExit_\0bad",
            self_pid
        ));
        assert!(!is_valid_watchdog_args(
            1234,
            "Local\\KansoDaemonCleanExit_",
            self_pid
        ));
        assert!(is_valid_watchdog_args(
            1234,
            "Local\\KansoDaemonCleanExit_1234",
            self_pid
        ));
    }
}

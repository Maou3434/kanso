# Kanso Installation, Update, Rollback & Compatibility Guide

This guide covers supported environments, privilege requirements, building and installing Kanso, safe upgrades, clean uninstallation, and native Windows taskbar recovery.

---

## 1. Compatibility Matrix

| Dimension | Supported | Notes & Known Limitations |
| :--- | :--- | :--- |
| **Operating System** | **Windows 11** (22H2 / 23H2 / 24H2+, primary target) and **Windows 10** (1903+) | Requires Per-Monitor V2 DPI (`SetProcessDpiAwarenessContext`) and DirectComposition. Windows Server and non-Windows operating systems are unsupported at runtime. |
| **Architecture** | `x86_64-pc-windows-msvc` and `x86_64-pc-windows-gnu` (MSYS2 UCRT64) | Builds require Rust stable (`edition = "2024"`, `resolver = "3"`). |
| **Privileges** | **Standard user** for `kanso-daemon` | `kanso-daemon` compiles without `mft` and never requires Administrator rights. Administrator elevation is required **only** for raw NTFS `$MFT` / USN journal scanning in `kanso-indexer` / `kanso-index-bench` (which automatically falls back to unprivileged `FindFirstFileExW` crawling when not elevated). |
| **GPU / Graphics** | Direct3D 11 (Feature Level `11_0`+), Direct2D 1.1, DirectWrite, DirectComposition | Hardware GPU strongly recommended for HLSL Liquid Glass; WARP software rendering works for headless/CI verification. |
| **Displays & DPI** | Single-monitor and multi-monitor (primary-bar mode), Per-Monitor V2 DPI | The Kanso replacement bar and Dynamic Notch run on the **primary** monitor. Secondary native taskbars stay visible by default (`bar.include_secondary_monitors = false`). See [TASKBAR_SPEC.md](TASKBAR_SPEC.md) Section 6 for the full multi-monitor/mixed-DPI matrix and known limitations. |
| **Windows Registry** | **Zero writes** | Kanso never modifies `StuckRects3`, startup Run keys, or OS INI/registry state, and never passes `SPIF_UPDATEINIFILE`. |

---

## 2. Installation & Building from Source

### Prerequisites
- Rust stable toolchain (`rustup`, `edition = "2024"`).
- On Windows GNU targets: MSYS2 UCRT64 toolchain (`gcc.exe` and `dlltool.exe` on `PATH`). On MSVC targets: Visual Studio Build Tools (C++ workload).

### Build & Launch
```powershell
# Clone and build the release daemon (1.22 MiB thin-LTO binary)
cargo build --release --bin kanso-daemon

# Or build and launch directly via the helper script
.\run-kanso.bat
```

### Common Launch Flags
| Flag | Purpose |
| :--- | :--- |
| `--settings` | Opens Kanso Studio immediately on launch |
| `--no-notch` | Disables the Dynamic Notch overlay and `Win + A` shortcut |
| `--no-watchdog` | Disables the passive out-of-process crash recovery watchdog |
| `--show-in-screenshots` | Sets `WDA_NONE` instead of `WDA_EXCLUDEFROMCAPTURE` (also pauses continuous backdrop capture) |
| `--auto-hide` | Starts with auto-hide enabled and full-height work area |
| `--top` | Places the replacement bar along the top edge of the primary monitor |
| `--layout split\|dock\|full` | Selects initial taskbar layout preset |
| `--glass liquid\|frozen\|prism\|smoked` | Selects initial HLSL Liquid Glass preset |
| `--theme obsidian\|midnight\|emerald\|daylight` | Selects initial color palette |
| `--restore` | Restores `Shell_TrayWnd` and screen work area, then exits |

---

## 3. Safe Update Procedure

Because Kanso holds in-memory shell state (`ShowWindow(SW_HIDE)` on `Shell_TrayWnd` and `SPI_SETWORKAREA`), always exit the running daemon cleanly before replacing the binary:

1. **Restore & exit**: Open the tray icon or Kanso Studio and click **Restore Windows Taskbar & Quit** (or run `.\restore-taskbar.bat`).
2. **Confirm no stale process remains**:
   ```powershell
   Get-Process kanso-daemon -ErrorAction SilentlyContinue
   ```
   (If an elevated daemon was left running, stop it from an elevated shell or run `.\restore-taskbar.bat` as Administrator.)
3. **Update & rebuild**:
   ```powershell
   git pull
   cargo build --release --bin kanso-daemon
   ```
4. **Relaunch**:
   ```powershell
   .\run-kanso.bat
   ```

User preferences stored under `%LOCALAPPDATA%\Kanso\` (`settings.conf`, `taskbar_order.txt`, and optional `file_index.bin`) are preserved automatically across updates. First-run migration copies legacy `%LOCALAPPDATA%\LappyTools\taskbar_order.txt` if present.

---

## 4. Rollback & Clean Uninstall

### Rollback to a Previous Version
1. Exit Kanso cleanly (`Restore Windows Taskbar & Quit` or `.\restore-taskbar.bat`).
2. Check out the previous Git tag/commit (or restore the previous `kanso-daemon.exe`).
3. Rebuild with `cargo build --release --bin kanso-daemon` and relaunch.
4. If an older build rejects a newer `settings.conf` or `file_index.bin` schema, remove or rename only that file under `%LOCALAPPDATA%\Kanso\`; Kanso regenerates defaults safely.

### Complete Uninstall
1. Restore the native taskbar and exit:
   ```powershell
   .\restore-taskbar.bat
   ```
2. Delete the Kanso binary or repository directory.
3. *(Optional)* Remove user-space preferences and cache:
   ```powershell
   Remove-Item -Recurse -Force "$env:LOCALAPPDATA\Kanso" -ErrorAction SilentlyContinue
   ```
4. **No Windows Registry cleanup is required** — Kanso creates zero registry keys, zero shell extensions, zero services, and zero startup entries.

---

## 5. Native Taskbar Recovery Procedures

If the native Windows taskbar is ever hidden unexpectedly (for example, after killing both the daemon and its passive watchdog process tree):

1. **Preferred**: Run `.\restore-taskbar.bat` (terminates any leftover `kanso-daemon.exe` and runs `kanso-daemon.exe --restore`).
2. **Direct binary**: Run `target\release\kanso-daemon.exe --restore`.
3. **If `explorer.exe` restarted or crashed**: Restart Windows Explorer from Task Manager (or run `Stop-Process -Name explorer -Force`).
4. **Last resort**: Sign out or reboot Windows. Because Kanso makes zero Windows Registry writes and never passes `SPIF_UPDATEINIFILE`, Windows always boots cleanly with the default taskbar and work area intact.

For the complete failure-mode recovery matrix, see [TASKBAR_SPEC.md](TASKBAR_SPEC.md) Section 1.

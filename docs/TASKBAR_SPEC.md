# Replacement Taskbar Specification

This document describes the lifecycle, high-resolution icon pipeline, native D3D11 HLSL Liquid Glass compositor, and ergonomics of the **Kanso Replacement Taskbar** (`apps/kanso-daemon`).

---

## 1. Native Taskbar Replacement Lifecycle (`crates/kanso-win32/src/shell.rs`)

1. **DPI, Restore Hooks & Passive Watchdog**: Calls `init_dpi_awareness()` (Per-Monitor V2) and `install_emergency_restore_hooks()` (`SetConsoleCtrlHandler` + panic hook) on startup before querying monitor geometry, and spawns a passive out-of-process watchdog (`kanso-daemon.exe --watchdog <pid> <clean_event>`, opt-out via `--no-watchdog`) that blocks on kernel wait handles (`0%` CPU).
2. **Hide**: Locates `Shell_TrayWnd` (and `Shell_SecondaryTrayWnd` if enabled) and calls `ShowWindow(hwnd, SW_HIDE)`.
3. **Work Area Reservation**: Captures `MONITORINFO::rcWork` prior to modification and applies `SystemParametersInfoW(SPI_SETWORKAREA, 0, &rect, SPIF_SENDCHANGE)` (**never** `SPIF_UPDATEINIFILE`, zero Windows Registry writes).
4. **Taskbar Recovery Coverage & Limits**:
   In-process handlers cannot execute under every OS failure mode, so Kanso layers in-process restoration, a single-controller passive watchdog, and a zero-registry manual fallback:

| Scenario / Failure Mode | Covered Automatically? | Mechanism & Notes |
| :--- | :--- | :--- |
| Normal exit, tray/Studio **Restore Windows Taskbar & Quit**, `WM_ENDSESSION` (logoff/shutdown) | **Yes** (in-process) | Joins all background shell workers, unhooks `WH_KEYBOARD_LL`, calls `restore_native_taskbar_now()`, and signals `CleanExitSignal` so the passive watchdog exits without touching the shell. |
| Console `Ctrl+C`, `Ctrl+Break`, console window close (`SetConsoleCtrlHandler`) | **Yes** (in-process) | Console control handler restores native taskbar + work area and signals `CleanExitSignal`. |
| Unwinding Rust `panic!` | **Yes** (in-process) | Registered `std::panic::set_hook` restores native taskbar + work area and signals `CleanExitSignal` before delegating to the previous panic hook. |
| Forced daemon termination (`TerminateProcess` / Task Manager End Task), native SEH crash, `abort()` | **Yes** (out-of-process watchdog, when running) | Passive `--watchdog` helper detects parent exit with an unsignaled `CleanExitSignal`, acquires `Local\KansoDaemonSingleInstance` exclusively (skipping recovery if a new daemon already owns shell control), marks the event handled so sibling watchdogs cannot double-restore, and calls `restore_native_taskbar_now()`. |
| `explorer.exe` crash & restart while daemon is running | **Yes** (`TaskbarCreated`) | `OverlayWindow` translates `RegisterWindowMessageW("TaskbarCreated")` into `OverlayEvent::TaskbarCreated`, reinstalling the tray icon, invalidating the work-area cache, and re-syncing shell state via `ShellSyncWorker`. |
| OS power loss, BSOD, or hard reboot | **Yes** (by design, on next boot) | Kanso makes **zero Windows Registry writes** and never passes `SPIF_UPDATEINIFILE`; Windows always boots cleanly with the default native taskbar and work area intact. |
| **Uncovered**: Process-tree kill (daemon + watchdog both terminated), `--no-watchdog` or watchdog killed beforehand, `explorer.exe` dead when watchdog runs, or suspended/frozen daemon | **No** (manual fallback) | Run `kanso-daemon.exe --restore` (`restore-taskbar.bat`) or restart `explorer.exe` to restore `Shell_TrayWnd` and recalculate work area from the live tray rect. |

---

## 2. High-Resolution `64×64` Icon & Backdrop Pipeline (`crates/kanso-win32`, `crates/kanso-ui`)

- **Apps & Pinned `.lnk` Icons (`windows.rs`)**:
  - Resolves pinned `.lnk` targets and AUMIDs via COM `IShellLinkW` + `IPropertyStore` (`PKEY_AppUserModel_ID`), skipping DOS 8.3 short stems and reading `SHGetPropertyStoreForWindow` on live HWNDs.
  - Resolves UWP `ApplicationFrameHost.exe` child window PIDs via `EnumChildWindows` and caches resolved identity for minimized/suspended frames.
  - Queries `shell:AppsFolder\<AUMID>` first for UWP/`WindowsApps`/generic hosts, then `IShellItemImageFactory::GetImage(128×128, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK)`, falling back to `PrivateExtractIconsW(128×128)` and `SHGetFileInfoW`.
  - Downsamples via premultiplied-alpha box filtering (`downsample_rgba_box`) to crisp `64×64` straight RGBA, premultiplied and cached once per `icon_key` as GPU `ID2D1Bitmap1` textures in `D2dOverlayRenderer`.
- **Live Desktop Backdrop Capture (`backdrop.rs`, `apps/kanso-daemon/src/main.rs`)**:
  - Overlay toggles `WDA_EXCLUDEFROMCAPTURE` vs `WDA_NONE` live via `OverlayWindow::set_exclude_from_capture` when switching **Hide in Screenshots** (`hide_in_screenshots`, default `true`; CLI flag `--show-in-screenshots`).
  - Reuses persistent GDI DCs and a top-down `BGRA8` DIB section (`DesktopStripCapturer`, `COLORONCOLOR`, `BitBlt`/`StretchBlt`), uploading directly to a single reusable `ID3D11Texture2D` (`DXGI_FORMAT_B8G8R8A8_UNORM`).
  - `BackdropPacer` adapts capture cadence from active motion bursts down to calm idle (waking immediately on `foreground_window_id()` switches), and pauses completely whenever `hide_in_screenshots` is `false` or the bar is collapsed in `auto_hide` mode so the bar never enters a capture feedback loop.

---

## 3. Native D3D11 HLSL Liquid Glass & Direct2D Renderer (`crates/kanso-ui`)

- **Two-Stage Single-Swapchain Pass**:
  1. `LiquidGlassPass` (`liquid_glass.rs`) clears the `DXGI_ALPHA_MODE_PREMULTIPLIED` backbuffer and renders every `DrawCmd::GlassPill` using a rounded-rect SDF HLSL shader with Snell edge refraction, RGB chromatic dispersion, backdrop vibrancy boost, sheer architectural tint, and 360° Fresnel caustics.
  2. `D2dOverlayRenderer` (`renderer.rs`) draws foreground Direct2D shapes, DirectWrite text, and cached `64×64` icons on the exact same backbuffer and presents via `IDCompositionVisual`.
- **Parameters (`bar_view::glass_for_config`)**:
  - Reads `ReplacementTaskbarConfig::resolved_glass_params()` directly across `LiquidGlass`, `FrozenGlass`, `CrystalPrism`, and `SmokedGlass` so preset and custom frost/refraction overrides propagate cleanly.

---

## 4. Drag-to-Reorder, Hover Tooltips & Global `Win + 1..0` Shortcuts

- **Custom Icon Ordering & Legacy Migration (`crates/kanso-taskbar/src/lib.rs`)**:
  - Pinned apps receive position-independent IDs (`pin:<lowercase_name>`) alongside running group IDs (`exe:<stem>` / `aumid:<aumid>` / `pid:<pid>` / `hwnd:<hwnd>`), isolating shared-host processes (`javaw`, `pythonw`, `electron`, etc.) and persisting pinned-only order (`filter_persisted_pin_order`).
  - Horizontal drags (`>= 6 pt`) dynamically reorder slots while clicks (`< 6 pt`) activate via `resolve_entry_activation`; icon context menus also expose **Move Left** / **Move Right** and **Close All Windows** for multi-window groups.
  - Persists strictly to `%LOCALAPPDATA%\Kanso\taskbar_order.txt` with automatic first-run migration from legacy `%LOCALAPPDATA%\LappyTools\taskbar_order.txt` (**zero Windows Registry edits**).
- **Hover Tooltips & `Win + 1..0` Hook (`crates/kanso-win32/src/hotkeys.rs`)**:
  - Hovering any dock entry displays a click-through Liquid Glass tooltip pill with its `Win+1..0` shortcut badge (when enabled) and truncated window title.
  - Dedicated background `WH_KEYBOARD_LL` thread intercepts `Win + 1..9` / `Win + 0` (plus `Shift` for new instances) off-thread via an `mpsc` channel, leaving all other chords untouched, and unhooks strictly on process exit (`stop_win_number_hook()`).

---

## 5. Auto-Hide Floating Taskbar & Spring Transitions (`AutoHideController`, `Spring`)

- **Edge Proximity & Hysteresis (`crates/kanso-taskbar/src/lib.rs`, `crates/kanso-win32/src/shell.rs`)**:
  - Polls global cursor coordinates every `16 ms` against live monitor geometry (`AUTO_HIDE_REVEAL_ZONE_PT = 4 pt`, `AUTO_HIDE_KEEP_OPEN_PAD_PT = 10 pt`, collapse delay `AUTO_HIDE_DELAY_MS = 220 ms`).
  - Interaction hold guards (`hold_open_count`) and live foreground detection (`is_windows_shell_flyout_open()`) keep the bar revealed while dragging, browsing context menus, or using Start/Search/Quick Settings/Notifications flyouts.
- **Pre-Reveal Capture, Spring Pop-Out & Click-Through**:
  - Pre-captures live desktop pixels immediately before triggering `AutoHideTransition::Reveal`.
  - `Spring::snappy` glides the bar smoothly into/out of view (`render_with_transform`) and clears `WM_NCHITTEST` interactive regions whenever the bar is not nearly settled (`progress < 0.85`) so desktop apps beneath remain 100% clickable and `effective_reserve_work_area()` releases `SPI_SETWORKAREA`.

---

## 6. Multi-Monitor & Mixed-DPI Support Matrix

Kanso explicitly distinguishes **currently supported primary-monitor behavior** from planned full multi-monitor support:

| Capability / Scenario | Status | Notes & Boundaries |
| :--- | :--- | :--- |
| **Single monitor (any DPI: 100%–250%+)** | **Supported** | Per-Monitor V2 DPI initialized before monitor/cursor queries (`init_dpi_awareness()`). |
| **Multi-monitor with Kanso on primary display** | **Supported** | Replacement taskbar and Dynamic Notch attach to the primary monitor; secondary native taskbars remain visible and usable by default (`bar.include_secondary_monitors = false`). |
| **Display hot-plug, primary switch & DPI changes** | **Supported** | `WM_DISPLAYCHANGE` / `WM_DPICHANGED` invalidates cached work area and desktop backdrop capturer; `kanso_win32::shell` exposes `enumerate_monitors()`, `diff_display_topologies()`, `resolve_primary_monitor()`, `compute_taskbar_rect_for_monitor()`, and `compute_work_area_for_monitor()` with mixed-DPI unit & live tests. |
| **Hiding secondary native taskbars (`Shell_SecondaryTrayWnd`)** | **Opt-in (experimental)** | Controlled by `bar.include_secondary_monitors` (default `false`); hides native secondary bars without yet spawning secondary Kanso bars. |
| **Secondary Kanso replacement bars** | **Planned (Phase 4)** | Per-monitor overlay hosts and drag-to-monitor placement are not yet enabled in `kanso-daemon`. |
| **Independent secondary-monitor work-area reservation** | **Planned (Phase 4)** | Win32 `SPI_SETWORKAREA` targets the primary monitor; per-monitor work-area reservation requires AppBar or per-monitor shell registration in a future milestone. |

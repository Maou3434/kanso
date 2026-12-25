# Kanso Roadmap

**Kanso** is a lightweight, zero-registry, policy-compliant **Windows 10/11 desktop customization framework** built in Rust on native **Direct3D 11 + Direct2D + DirectWrite + DirectComposition**.

```mermaid
flowchart LR
    P1["Phase 1: Core & Zero-Registry Win32 (Done)"] --> P2["Phase 2: Native D3D11/D2D Engine & HLSL Liquid Glass (Done)"]
    P2 --> P3["Phase 3: Declarative Dotfiles & On-Demand Studio (In Progress)"]
    P3 --> P4["Phase 4: Dynamic Notch (Shipped) + DWM Styler & App Sync (Planned)"]
```

---

## Phase 1 — Core Workspace, Win32 Shell & Guardrails (`v0.1–v0.2` · Completed)
- [x] Modular Cargo workspace (`kanso-core`, `kanso-win32`, `kanso-taskbar`) with strict zero-registry discipline enforced by `scripts/check-registry-guard.ps1` and GitHub Actions CI.
- [x] Pure in-memory native taskbar hiding (`Shell_TrayWnd`), work-area reservation (`SPI_SETWORKAREA` + `SPIF_SENDCHANGE`), and automatic crash/Ctrl+C/quit restoration.
- [x] `64×64` premultiplied-alpha supersampled icon extraction across Win32, `.lnk` shortcuts, and UWP `ApplicationFrameHost` windows.
- [x] Drag-to-reorder with `%LOCALAPPDATA%\Kanso\taskbar_order.txt` persistence (and automatic legacy `%LOCALAPPDATA%\LappyTools` migration), global `Win+1..0` hook, auto-hide proximity controller, and screenshot privacy toggle.

---

## Phase 2 — Ultra-Lightweight Native Renderer & HLSL Liquid Glass (`v0.3` · Completed)
- [x] **Archived Heavy Prototype**: Moved the earlier Rune + `wgpu` DX12 prototype into standalone `legacy/lappy-taskbar/`.
- [x] **Native `kanso-ui` Engine**: Direct3D 11 + Direct2D + DirectWrite + DirectComposition + `taffy` flexbox layout with `WM_NCHITTEST` click-through islands, native Win32 popup menus, and system tray support.
- [x] **D3D11 HLSL Liquid Glass Shader**: Real-time Snell curved bevel refraction, RGB chromatic dispersion, backdrop vibrancy boost, 360° Fresnel caustics, and full `GlassParams` parity.
- [x] **Spring Pop-Out Transitions & Tooltips**: Damped spring slide/fade animations, hover tooltip pills with `Win+1..0` shortcut badges, and **`1.22 MiB`** thin-LTO release binary / **`~23–37 MB`** resident RAM.

---

## Phase 3 — Declarative Dotfiles & On-Demand Studio (`v0.4` · In Progress)

### Completed
- [x] **On-Demand Kanso Studio**: Two-pane native settings & diagnostics window integrated into `kanso-daemon` that exits cleanly (`0 MB` idle GPU/window overhead when closed).
- [x] **Local Settings Persistence**: Saves taskbar and Dynamic Notch preferences to `%LOCALAPPDATA%\Kanso\settings.toml` (zero Windows Registry writes).

### Planned
- [ ] **Declarative Multi-File Dotfiles (`~/.config/kanso/*.toml`)**: Hot-reloaded `config.toml`, `theme.toml`, and `bar.toml` via `ReadDirectoryChangesW`.
- [ ] **Precompiled HLSL Bytecode**: Compile Liquid Glass shaders at build time to remove runtime `d3dcompiler_47.dll` RAM overhead.

---

## Phase 4 — Dynamic Notch (Shipped) & Ecosystem Modules (`v0.5+` · Partially Shipped)

### Completed Deliverables
- [x] **Dynamic Notch / Island (`kanso-notch`)**: Top-center morphing MacBook Notch & Floating Island pill with faded click-through top-bezel indicator, `Win + A` shortcut, dedicated WinRT `GSMTC` Now Playing media controls with WIC album art, WASAPI master volume slider & HUD pills, charging/telemetry strip, fullscreen auto-hide, and Kanso Studio tab.

### Remaining Planned Scope
- [ ] **Dynamic Notch Step 2**: Local File Shelf and clipboard history pills inside the expanded Notch.
- [ ] **Global DWM Window Styler & Optional Tiling (`kanso-wm`)**: Zero-injection `DwmSetWindowAttribute` borders, titlebars, corners, Mica/Acrylic, and optional BSP tiling/workspaces across all Windows apps.
- [ ] **Wallpaper Palette & Safe App Theme Sync (`kanso-sync`)**: OKLCH palette extraction syncing Windows Terminal, VS Code, Zen/Firefox, and user templates.
- [ ] **Multi-Monitor Secondary Bars**: Per-monitor replacement bars and independent work-area reservation on secondary displays (see `docs/TASKBAR_SPEC.md` Section 6 for current boundaries).

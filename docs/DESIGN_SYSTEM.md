# Kanso Design System

Kanso pairs **real-time D3D11 HLSL Liquid Glass** desktop overlays with crisp native **Direct2D + DirectWrite** typography and spring-driven motion.

---

## 1. HLSL Liquid Glass Optical Calibration (`crates/kanso-ui/src/liquid_glass.rs`, `apps/kanso-daemon/src/bar_view.rs`)

- **Data-Driven Optics (`ReplacementTaskbarConfig::resolved_glass_params`)**:
  - `bar_view::glass_for_config` derives every shader parameter directly from `GlassParams` (`frost`, `bevel_pt`, `depth_pt`, `dispersion`, `magnification`, `rim`, `tint_amount`), so both presets and custom frost/refraction tuning propagate directly to the GPU pass:
    - **Blur radius**: tight optical clarity (`~1.1–4.5 pt`) for `CrystalPrism` / `LiquidGlass`, creamy diffusion (`~10–14 pt`) for `SmokedGlass` / `FrozenGlass`.
    - **Snell bevel refraction & lens curve**: analytical `sdRoundedBox` gradient bends and subtly magnifies desktop pixels along each island's curved rim.
    - **RGB chromatic dispersion**: subtle spectral edge separation scaled by `gp.dispersion` along the curved meniscus.
    - **Backdrop vibrancy (`1.12×–1.65×`)**: saturation lift so live wallpaper and window color changes shine vividly through sheer tints.
    - **360° Fresnel caustics**: directional top-left and bottom-right specular rim sheen plus subtle dome gloss and a `0.75 pt` outer hairline border.

---

## 2. Taskbar Geometry, Tooltips & Motion (`apps/kanso-daemon/src/bar_view.rs`, `crates/kanso-ui/src/anim.rs`)

- **Concentric Dock Geometry**:
  - Island radius clamps within `6.0 .. bar_height / 2.0` (`17 pt` default).
  - Box-free dock tiles use concentric inner radius `(outer_radius - 6.0).clamp(9.0, 13.0)`, uncropped `64 × 64` native icons, subtle focus/hover fills, and `1.0 pt` hairline dividers in the right telemetry cluster.
- **Hover Tooltips & Shortcut Keycaps**:
  - A `TOOLTIP_HEADROOM_PT` (`38 pt`) band above (or below for top-edge bars) hosts a click-through Liquid Glass tooltip pill showing the hovered window title and, when `enable_win_number_shortcuts` is active, its `Win+1..0` tabular keycap badge.
- **Spring Pop-Out Transitions (`Spring::snappy`)**:
  - Critically-tuned spring physics (`stiffness = 340`, `damping = 26`) drives smooth vertical slide and fade transitions on launch and auto-hide reveal/retract at `~120 Hz` while moving and `0%` idle animation overhead at rest.
- **Layout Modes (`BarLayout`) & Themes (`BarTheme`)**:
  - `SplitIslands` (3 floating glass islands with click-through gaps), `FloatingDock` (unified centered pill), `FullBar` (edge-to-edge bar with zero margin/radius).
  - Themes: `ObsidianGlass`, `MidnightFrost`, `EmeraldCarbon`, and `DaylightGlass` (light-mode glass parity).

---

## 3. Dedicated Two-Pane Kanso Studio (`apps/kanso-daemon/src/studio_view.rs`)

- **Viewport & On-Demand Lifecycle**: `940 × 640 pt` resizable `AppWindow` with native Windows 11 dark/light DWM titlebar parity (`DWMWA_USE_IMMERSIVE_DARK_MODE`). Opened via the **`⚙`** taskbar button, system tray, or `--settings`, and dropped completely (`0 MB` idle RAM) when closed.
- **Two-Pane Navigation**:
  - Left navigation rail (`216 pt`) grouped into **`TASKBAR`** (`Appearance`, `Dimensions`, `Shell & Privacy`, `Shortcuts`) and **`WORKSPACE`** (`Dynamic Notch`, `Modules`, `Diagnostics`) with a pinned `Zero Registry · In-Memory` status pill and **`Restore Taskbar & Quit`** escape hatch.
  - Right detail pane with live Liquid Glass preview stage, segmented pills, draggable sliders (`Bar Height`, `Corner Radius`, `Floating Margin`, `Glass Frost`, `Glass Refraction`), toggle switches, shortcut keycap reference, and an extensible **Modules** page for upcoming Kanso customizers.

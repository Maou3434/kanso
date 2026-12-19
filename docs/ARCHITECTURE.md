# Kanso Architecture

**Kanso** (`v0.3`) is an ultra-lightweight, zero-registry **Windows 10/11 desktop customization framework** written in Rust using native **Direct3D 11 + Direct2D + DirectWrite + DirectComposition** (`~23–37 MB` resident Private Working Set, `1.79 MB` release binary).

---

## Workspace Structure & Crate Graph

```mermaid
flowchart LR
    subgraph Daemon["apps/kanso-daemon (bin: kanso-daemon)"]
        MAIN["main.rs (Blocking Event Loop, Spring Pop-Out, Tray, Poller, Media Worker, Auto-Hide, Backdrop & Hotkeys)"]
        INTER["interaction.rs (Pure-Rust Taskbar, Notch & Studio Pointer/Drag State Machines)"]
        VIEW["bar_view.rs (Declarative UiNode Taskbar Tree, Tooltips & GlassParams Mapping)"]
        NVIEW["notch_view.rs (Declarative Dynamic Notch Tree & Minimal Top Indicator)"]
        STUDIO["studio_view.rs (On-Demand Two-Pane Kanso Studio Settings & Modules Window)"]
    end

    subgraph Bench["apps/kanso-bench (bin: kanso-bench)"]
        BENCH["main.rs (CPU, RAM, Storage & Latency Benchmarks + Budget Gates)"]
    end

    subgraph UI["crates/kanso-ui"]
        ANIM["anim.rs (Damped Spring Physics)"]
        LAY["layout.rs (Taffy Flexbox, Hit-Testing, Flattened DrawCmd)"]
        LG["liquid_glass.rs (D3D11 HLSL Snell Refraction, RGB Dispersion & Fresnel Caustics)"]
        REN["renderer.rs (D3D11 + Direct2D + DirectWrite + DirectComposition Swapchain)"]
        WIN["window.rs (OverlayWindow, AppWindow, SingleInstanceGuard, Win32 Menus, Tray)"]
    end

    subgraph Domain["crates/kanso-taskbar & crates/kanso-notch"]
        TB["kanso-taskbar (BarLayout, BarTheme, GlassStyle, AutoHideController, BackdropPacer, Order Migration)"]
        NOTCH["kanso-notch (NotchConfig, NotchStyle, NotchSurface, NotchController, Top-Bezel Trigger)"]
    end

    subgraph Indexer["crates/kanso-indexer (lib + bin: kanso-index-bench)"]
        IDX["store.rs / query.rs / signature.rs / persistence.rs / engine.rs / error.rs / pool.rs / reconcile.rs (SoA Index, AVX2, blake3 Snapshots)"]
    end

    subgraph Win32["crates/kanso-win32 (Zero Registry)"]
        SHELL["shell.rs (Per-Monitor V2 DPI, ShowWindow SW_HIDE/SW_SHOW, SPI_SETWORKAREA)"]
        WINS["windows.rs (EnumWindows, DWMWA_CLOAKED, UWP Child PID, 64x64 RGBA Icons)"]
        BKG["backdrop.rs (Persistent DesktopStripCapturer BGRA8 DIB + COLORONCOLOR StretchBlt)"]
        ACT["actions.rs (SetForegroundWindow, ShellExecuteW, SendInput Chords)"]
        HK["hotkeys.rs (Background WH_KEYBOARD_LL Hook for Win+1..0, Win+Shift+1..0 & Win+A)"]
        MEDIA["media.rs (Dedicated WinRT GSMTC Session Poller & Transport Command Executor)"]
        TEL["telemetry.rs (GetSystemTimes, GlobalMemoryStatusEx, GetSystemPowerStatus)"]
        MFT["mft.rs / fs_crawl.rs / process_metrics.rs (Raw MFT/USN, Parallel Crawl, Process CPU/RAM)"]
    end

    CORE["crates/kanso-core (RgbaColor, ThemeAccent, CustomizerModule)"]

    MAIN --> INTER
    MAIN --> VIEW
    MAIN --> NVIEW
    MAIN --> STUDIO
    MAIN --> UI
    MAIN --> TB
    MAIN --> NOTCH
    MAIN --> Win32
    INTER --> VIEW
    INTER --> STUDIO
    INTER --> UI
    INTER --> TB
    INTER --> NOTCH
    NVIEW --> UI
    NVIEW --> TB
    NVIEW --> NOTCH
    STUDIO --> UI
    STUDIO --> TB
    STUDIO --> NOTCH
    BENCH --> UI
    BENCH --> TB
    BENCH --> IDX
    BENCH --> Win32
    BENCH --> CORE
    VIEW --> UI
    VIEW --> TB
    REN --> LG
    REN --> LAY
    UI --> CORE
    TB --> CORE
    TB --> Win32
    IDX --> Win32
```

- **Strict Acyclic DAG**: `kanso-core`, `kanso-taskbar`, `kanso-notch`, `kanso-ui::anim`, `kanso-ui::layout`, and `kanso-daemon`'s pure view/interaction modules (`interaction.rs`, `bar_view.rs`, `notch_view.rs`, `studio_view.rs`) remain free of `unsafe` and raw Win32 FFI so domain logic, layout geometry, hit-testing, and spring invariants run headlessly in unit tests. Enforced by `scripts/check-architecture-guard.ps1`.
- **Native Low-RAM Composition**: `kanso-ui` allocates an exact-sized `DXGI_ALPHA_MODE_PREMULTIPLIED` swapchain bound to `IDCompositionVisual`, runs the D3D11 HLSL `LiquidGlassPass` directly on the backbuffer, and composites Direct2D + DirectWrite foreground UI on top (`~10–16 MB` GPU commit vs. `~231 MB` with `wgpu` DX12).
- **Zero-Registry Safety**: `kanso-win32` performs all shell visibility and work-area mutations strictly in memory (`ShowWindow` + `SPI_SETWORKAREA` with `SPIF_SENDCHANGE` only), enforced by `scripts/check-registry-guard.ps1`.
- **Legacy Archive (`legacy/`)**: The earlier Rune + `wgpu` DX12 prototype (`legacy/lappy-taskbar/`, `legacy/run-studio.bat`, `legacy/restore-taskbar.bat`) is preserved as a standalone buildable package outside the active workspace.

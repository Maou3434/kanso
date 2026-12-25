# Kanso Architecture

**Kanso** (`v0.3`) is an ultra-lightweight, zero-registry **Windows 10/11 desktop customization framework** written in Rust using native **Direct3D 11 + Direct2D + DirectWrite + DirectComposition** (`~23–37 MB` resident Private Working Set, `1.22 MiB` release binary).

---

## Workspace Structure & Crate Graph

```mermaid
flowchart LR
    subgraph Daemon["apps/kanso-daemon (bin: kanso-daemon)"]
        MAIN["main.rs (Component Wiring, Event Loop & Menu Dispatch)"]
        CLI["cli.rs (CLI Parsing & Passive Recovery Watchdog)"]
        SHOST["studio_host.rs (On-Demand Studio Host & Side Effects)"]
        QHOST["search_host.rs (On-Demand Quick Search Host & Background Index Service)"]
        NHOST["notch_host.rs (Dynamic Notch Host & Spring Controller)"]
        WORKERS["workers.rs (ShellSyncWorker, Polling, Media, Backdrop & Auto-Hide Threads)"]
        STORE["settings_store.rs (Atomic Local settings.conf Persistence)"]
        INTER["interaction.rs (Pure-Rust Taskbar, Notch, Search & Studio Pointer/Keyboard State Machines)"]
        VIEW["bar_view.rs (Declarative UiNode Taskbar Tree, Tooltips & GlassParams Mapping)"]
        QVIEW["search_view.rs (Declarative Liquid Glass Quick Search Tree & Filter Chips)"]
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
    MAIN --> IDX
    MAIN --> Win32
    QHOST --> QVIEW
    QHOST --> IDX
    QHOST --> UI
    QHOST --> Win32
    QVIEW --> VIEW
    QVIEW --> UI
    QVIEW --> TB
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

- **Strict Acyclic DAG**: `kanso-core`, `kanso-taskbar`, `kanso-notch`, `kanso-ui::anim`, `kanso-ui::layout`, and `kanso-daemon`'s pure view/interaction modules (`interaction.rs`, `bar_view.rs`, `notch_view.rs`, `search_view.rs`, `studio_view.rs`) remain free of `unsafe` and raw Win32 FFI so domain logic, layout geometry, hit-testing, and spring invariants run headlessly in unit tests. Enforced by `scripts/check-architecture-guard.ps1`.
- **Native Low-RAM Composition**: `kanso-ui` allocates an exact-sized `DXGI_ALPHA_MODE_PREMULTIPLIED` swapchain bound to `IDCompositionVisual`, runs the D3D11 HLSL `LiquidGlassPass` directly on the backbuffer, and composites Direct2D + DirectWrite foreground UI on top (`~10–16 MB` GPU commit vs. `~231 MB` with `wgpu` DX12).
- **Zero-Registry Safety**: `kanso-win32` performs all shell visibility and work-area mutations strictly in memory (`ShowWindow` + `SPI_SETWORKAREA` with `SPIF_SENDCHANGE` only), enforced by `scripts/check-registry-guard.ps1`.
- **Quick Search & Indexer (`kanso-indexer`, `search_host.rs`)**: Supports quote-aware filters (`path:"..."`, `!"..."`, `~"..."`), `path:` directory self-matching, exact-stem / `.lnk` / hidden / system ranking, multi-root unprivileged crawls (`USERPROFILE`, Start Menu Programs, non-OS system-drive folders) with cooperative cancellation, elevated multi-volume `$MFT`/`$UsnJrnl` polling, self-watch suppression (ignoring Kanso's snapshot dir, `Modified` events, and temp/cache noise), caret editing with `CF_UNICODETEXT` clipboard & UTF-16 surrogate pairs, and a scrollable top-100 Liquid Glass popup.
- **Legacy Archive (`legacy/`)**: The earlier Rune + `wgpu` DX12 prototype (`legacy/lappy-taskbar/`, `legacy/run-studio.bat`, `legacy/restore-taskbar.bat`) is preserved as a standalone buildable package outside the active workspace.

---

## Release Profile & Build Trade-offs

Measured on `x86_64-pc-windows-gnu` (`rustc 1.100.0`, clean isolated `CARGO_TARGET_DIR`, `kanso-bench --quick --check-budgets`):

| Metric | Baseline (`cgu=16, inc=true, no-lto`) | Selected (`lto="thin", cgu=1, inc=false`) | Delta |
| :--- | :---: | :---: | :---: |
| Clean build (`daemon`, `index-bench`, `bench`) | `105.91 s` | `120.24 s` | `+14.33 s` (`+13.5%`) |
| `kanso-daemon.exe` | `2,698,752 B` (`2.57 MiB`) | `1,275,904 B` (`1.22 MiB`) | **`-52.7%`** |
| `kanso-index-bench.exe` | `2,107,392 B` (`2.01 MiB`) | `842,752 B` (`0.80 MiB`) | **`-60.0%`** |
| `kanso-bench.exe` | `2,849,792 B` (`2.72 MiB`) | `1,117,696 B` (`1.07 MiB`) | **`-60.8%`** |
| Taskbar layout p50 | `59.1 us` | `99.1 us` | `< 0.1 ms` (budget `<= 5.0 ms`) |
| Studio layout p50 | `86.9 us` | `87.5 us` | `+0.7%` |
| Indexer query (`config ext:rs`) p50 | `0.513 ms` | `0.571 ms` | `< 0.6 ms` (budget `<= 25.0 ms`) |
| Snapshot save (50k entries) | `8.28 ms` | `10.12 ms` | `+1.84 ms` |
| `mmap` + `blake3` hydrate | `4.28 ms` | `4.51 ms` | `+0.23 ms` |
| GPU frame p50 (60 Hz paced) | `16.64 ms` | `16.65 ms` | vsync-bound |
| All budget checks | PASS | PASS | — |

**Rationale**: Enabling `lto = "thin"`, `codegen-units = 1`, and `incremental = false` (alongside `strip = "symbols"`) cuts all three release executables by **53–61%** and keeps `kanso-daemon.exe` at **`1.22 MiB`** (less than a quarter of the `5.0 MiB` budget) while adding only ~14 seconds to a clean release build and keeping dev/test builds untouched. All layout, indexer, snapshot, and GPU budgets pass comfortably.

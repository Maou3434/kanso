# Contributing to Kanso

Thank you for contributing to **Kanso** — a lightweight, zero-registry Windows 10/11 desktop customization framework written in Rust on native **Direct3D 11 + Direct2D + DirectWrite + DirectComposition**.

This guide defines the mandatory standards for both human contributors and AI coding agents. All core invariants are enforced mechanically by repo scripts, local Git hooks, and GitHub Actions CI.

---

## 1. Environment & Toolchain Setup (Windows 10/11)

- **Rust Toolchain**: Stable Rust (`edition = "2024"`, `resolver = "3"`).
- **GNU Linker / MSYS2 UCRT64**: Prepend Cargo and MSYS2 UCRT64 to `PATH` in Windows PowerShell 5.1:
  ```powershell
  $env:PATH = "$env:USERPROFILE\.cargo\bin;C:\msys64\ucrt64\bin;$env:PATH"
  ```
- **PowerShell 5.1 Syntax**: Do not use bash `&&` / `||` or POSIX utilities (`grep`, `head`, `rm -rf`) in scripts or commands; use PowerShell cmdlets and `;` with `$LASTEXITCODE` checks.
- **Install Local Git Hooks (Recommended)**:
  ```powershell
  powershell -ExecutionPolicy Bypass -File scripts/install-hooks.ps1
  ```
  This configures repo-local `core.hooksPath = .githooks`, activating:
  - `.githooks/pre-commit`: runs `check-registry-guard.ps1`, `check-architecture-guard.ps1`, and `cargo check --workspace --all-targets` (warnings denied via `[workspace.lints.rust]`).
  - `.githooks/commit-msg`: enforces Conventional Commits (`<= 72` chars, lowercase summary, no trailing period).

---

## 2. Workspace Architecture & Crate DAG

Dependencies MUST stay strictly acyclic (`top -> bottom`), enforced mechanically by `scripts/check-architecture-guard.ps1`:

```text
apps/kanso-daemon (resident overlay daemon & Kanso Studio)
apps/kanso-bench  (CPU, RAM, storage & latency benchmark suite)
  ├── crates/kanso-ui      (D3D11 + Direct2D + DirectWrite + DirectComposition + Taffy)
  ├── crates/kanso-taskbar (pure domain model, layout/glass config, auto-hide & order)
  ├── crates/kanso-notch   (pure Dynamic Notch domain model, MinimalIndicator & hover controller)
  ├── crates/kanso-indexer (SoA file index, AVX2 filtering, streaming blake3 snapshots)
  ├── crates/kanso-win32   (pure in-memory Win32 shell, icons, GDI capture, GSMTC media, MFT/USN, hotkeys)
  └── crates/kanso-core    (RgbaColor, ThemeAccent, ApplyReport, CustomizerModule)
```

| Crate / Path | Role & Allowed Internal Dependencies |
| :--- | :--- |
| `crates/kanso-core` | Core primitives (`RgbaColor`, `ThemeAccent`, `CustomizerModule`). **0 internal deps.** |
| `crates/kanso-win32` | Pure in-memory Win32 APIs (`shell`, `windows`, `backdrop`, `actions`, `telemetry`, `hotkeys`, `media`, `mft`, `fs_crawl`, `process_metrics`). **0 internal deps.** |
| `crates/kanso-ui` | Native D3D11/D2D/DirectComposition UI engine & `taffy` layout. Allowed: `kanso-core`. |
| `crates/kanso-taskbar` | Replacement taskbar domain model & state controllers. Allowed: `kanso-core`, `kanso-win32`. |
| `crates/kanso-notch` | Pure Dynamic Notch domain model & morphing state machine. **0 internal deps.** |
| `crates/kanso-indexer` | SoA file index, AVX2 pre-filtering & streaming `blake3` snapshot engine. Allowed: `kanso-win32`. |
| `apps/kanso-daemon` | Resident taskbar & notch overlay + on-demand Studio (`bin: kanso-daemon`). Allowed: all 6 library crates. |
| `apps/kanso-bench` | Standalone CPU/RAM/Storage/Latency benchmark & budget CLI (`bin: kanso-bench`). Allowed: all 6 library crates (never `kanso-daemon`). |
| `legacy/` | Archived Rune + `wgpu` DX12 prototype (excluded from active workspace). |

Never introduce circular dependencies or leak `unsafe`, `windows_sys`, or `windows::Win32` into pure-Rust modules (`kanso-core`, `kanso-taskbar`, `kanso-notch`, `kanso-ui/src/{anim,layout}.rs`, `kanso-daemon/src/{interaction,bar_view,notch_view,studio_view}.rs`).

---

## 3. Non-Negotiable Engineering Standards

1. **ZERO Windows Registry Writes**:
   - Never call `RegSetValue*`, `RegCreateKey*`, `RegOpenKeyEx*`, reference `StuckRects*`, add startup registry keys, or pass `SPIF_UPDATEINIFILE` to `SystemParametersInfoW`.
   - Shell mutations (`ShowWindow`, `SPI_SETWORKAREA` + `SPIF_SENDCHANGE`) must remain strictly in memory and restore cleanly on exit/panic/Ctrl+C.
   - User-space state belongs under `%LOCALAPPDATA%\Kanso\` (e.g. `taskbar_order.txt`, `file_index.bin`).
2. **Workspace Compiler Lints & Safety Comments**:
   - `unsafe_op_in_unsafe_fn = "deny"`, `unused_must_use = "deny"`, and `warnings = { level = "deny", priority = -1 }` are enabled workspace-wide in `Cargo.toml`.
   - `cargo clippy --workspace --all-targets -- -D warnings` is a **required** CI merge gate enforcing all `correctness`, `suspicious`, and `perf` lints (`style` and `complexity` are explicitly allowed in `[workspace.lints.clippy]`).
   - Every new or modified `unsafe` block MUST carry a concise `// SAFETY:` comment explaining why the invariants hold.
3. **Runtime & Win32 Invariants** (detailed in [AGENTS.md](AGENTS.md)):
   - Initialize Per-Monitor V2 DPI awareness (`init_dpi_awareness()`) before monitor/cursor queries.
   - Pause continuous desktop backdrop capture when `WDA_EXCLUDEFROMCAPTURE` is off or `auto_hide` is collapsed; pre-capture before `AutoHideTransition::Reveal`.
   - Never call `hotkeys::stop_win_number_hook()` inside `shell::restore_native_taskbar_now()`.
   - Bracket `ReleaseCapture()` in `WM_LBUTTONUP` with `releasing_capture` without holding a `RefCell` borrow across `ReleaseCapture()`.
   - `OverlayWindow::wait_for_events` must return immediately if `PeekMessageW` dispatched any message (avoid starving sibling `AppWindow` events).
   - Exclude overlay HWNDs by handle (`enumerate_taskbar_windows_excluding(&[hwnd_raw])`), never by `self_pid`.
4. **Update Documentation**: Keep `docs/` (`ARCHITECTURE.md`, `DESIGN_SYSTEM.md`, `TASKBAR_SPEC.md`, `ROADMAP.md`, `INDEXER_SECURITY.md`) and `AGENTS.md` in sync whenever architecture, tokens, specs, or crates change.

---

## 4. Testing & Regression Standards

Every feature, bug fix, UI control, or Win32 lifecycle change MUST ship with automated tests before merging:

- **Zero Live-Desktop Side Effects**: Automated tests (`cargo test --workspace`) MUST NEVER mutate the user's live desktop (never call `shell::hide_native_taskbar`, `shell::reserve_work_area`, `shell::expand_work_area_to_full_monitor`, or `actions::open_*`).
- **Isolated Temp Paths & Window Locks**: Use process-ID-scoped temp directories (`std::env::temp_dir()`) that clean up on completion, place test `OverlayWindow`s offscreen (`-32000, -32000`) and hidden, and serialize Win32 HWND/GPU tests with a `Mutex<()>`.
- **Hit-ID Exhaustiveness**: Any change to `bar_view.rs` or `studio_view.rs` must verify every `HitRegion` is unobstructed by `hit_test`, enclosed in `interactive_rects` / `compute_window_region_rects`, and triggers a valid action across all `BarLayout`s and `BarPosition`s.
- **Required Check Command**:
  ```powershell
  powershell -ExecutionPolicy Bypass -File scripts/verify.ps1
  ```

---

## 5. Performance & Resource Budgets

Kanso targets minimal resident CPU, RAM, and disk footprint. Measure changes with:

```powershell
powershell -ExecutionPolicy Bypass -File scripts/run-benchmarks.ps1 -Mode standard -CheckBudgets
```

- Modes: `-Mode quick` (CI / fast inner loop), `-Mode standard` (default), `-Mode full` (1M-entry indexer + 120-frame GPU stress).
- Exports structured metrics to `target/benchmarks/latest.json` (pass `-JsonOut <path>` to compare before/after runs).
- Budget gates (`--check-budgets`) enforce 13 multi-sample checks (full mapping & CI exclusions in [docs/BENCHMARKS.md](docs/BENCHMARKS.md)):
  - Process baseline Private Bytes (`<= 32.0` MB)
  - Indexer SoA RAM (`<= 120.0` bytes/entry)
  - Indexer snapshot storage (`<= 110.0` bytes/entry, verified `FILE_SHARE_READ` open 5-run median `<= 50.0` ms)
  - Taskbar & Studio layout latency (`p50 <= 5.0` ms release / `<= 25.0` ms debug)
  - Spring animation 10k-step wall time (5-run median `<= 5.0` ms release / `<= 25.0` ms debug)
  - Indexer query latency (`p50 <= 25.0` ms release / `<= 150.0` ms debug)
  - Idle IOCP watcher host CPU (`<= 10.0` %)
  - Offscreen D3D11/D2D/DComp overlay delta (`<= 128.0` MB), Studio open delta (3-cycle median `<= 128.0` MB), and Studio close residual (3-cycle median `<= 16.0` MB)
  - Release `kanso-daemon.exe` binary size on disk (`<= 5.0` MB)

---

## 6. Git Commits & Pull Request Checklist

1. **Atomic Commits**: One cohesive purpose per commit (never bundle unrelated refactors, CI, and features).
2. **Conventional Commits**: `<type>(<scope>): <lowercase imperative summary>` (`feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `ci`, `chore`, `build`), `<= 72` chars, no trailing period.
3. **Every Commit Passes Checks**: Run `powershell -ExecutionPolicy Bypass -File scripts/verify.ps1 -Bench` before opening a PR, and complete `.github/PULL_REQUEST_TEMPLATE.md`.

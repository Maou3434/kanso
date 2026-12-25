# Kanso Agent Guide (`AGENTS.md`)

This document is the authoritative operating manual and guardrail specification for AI coding agents working in `Kanso`. Follow these rules strictly to prevent hallucinations, silent OS mutations, or Win32/GPU regressions as the codebase grows.

> **Anti-Context-Rot Protocol (Re-Anchor Every Turn & Before Every Commit)**:
> Even in long sessions or after context compaction, NEVER rely on memory for pass/fail state or architectural rules. Before finishing any task or staging any commit:
> 1. Re-verify mechanically with `powershell -ExecutionPolicy Bypass -File scripts/verify.ps1 -Bench`.
> 2. Inspect `git status` and `git diff` to confirm clean, atomic, single-purpose changes.
> 3. Follow [CONTRIBUTING.md](CONTRIBUTING.md) for commit formatting (`.githooks/commit-msg`), `// SAFETY:` comments, and resource budgets.

---

## 1. Project Identity & Scope

- **Name**: Kanso (`v0.3.0`, Rust Edition `2024`, Cargo resolver `3`)
- **Platform**: Windows 10/11 native customization framework built on `windows-sys = 0.59` and `windows = 0.62`.
- **Legacy Archive**: The previous Rune + `wgpu` DX12 replacement taskbar prototype is archived in `legacy/` (excluded from the active Cargo workspace).

---

## 2. Workspace Directory Map & Dependency DAG

Dependency flow is strictly acyclic (`top -> bottom`):

```text
apps/kanso-daemon (lightweight resident overlay daemon, ~23–37 MB RAM)
apps/kanso-bench  (CPU, RAM, storage & latency benchmark + budget CLI)
  ├── crates/kanso-ui      (D3D11 + Direct2D + DirectWrite + DirectComposition + Taffy)
  ├── crates/kanso-taskbar (domain model, layout/glass config, order & auto-hide state)
  ├── crates/kanso-notch   (Dynamic Notch domain model, MinimalIndicator & top-bezel trigger)
  ├── crates/kanso-indexer (SoA file index, AVX2 SIMD filtering, streaming blake3 cache)
  ├── crates/kanso-win32   (pure in-memory Win32 shell, icons, GDI capture, GSMTC media, MFT/USN, hotkeys)
  └── crates/kanso-core    (RgbaColor, ThemeAccent, CustomizerModule abstractions)
```

| Path | Role |
| :--- | :--- |
| `apps/kanso-daemon/` | Lightweight native Windows customization daemon (`bin: kanso-daemon`) |
| `apps/kanso-bench/` | CPU, RAM, storage & latency benchmark runner + budget tests (`bin: kanso-bench`) |
| `crates/kanso-ui/` | Native D3D11 + Direct2D + DirectWrite + DirectComposition + `taffy` overlay UI engine |
| `crates/kanso-core/` | Framework primitives (`RgbaColor`, `ThemeAccent`, `ApplyReport`, `CustomizerModule`) |
| `crates/kanso-win32/` | Win32 APIs: `shell.rs`, `windows.rs`, `backdrop.rs`, `actions.rs`, `telemetry.rs`, `hotkeys.rs`, `media.rs`, `mft.rs`, `fs_crawl.rs`, `process_metrics.rs` |
| `crates/kanso-taskbar/` | Pure domain logic (`BarLayout`, `BarTheme`, `GlassStyle`, `AutoHideController`, `BackdropPacer`, order persistence) |
| `crates/kanso-notch/` | Pure Dynamic Notch domain model (`NotchConfig`, `NotchStyle`, `NotchSurface`, `NotchController`, top-bezel trigger) |
| `crates/kanso-indexer/` | Dual-mode Windows file indexer (`store.rs`, `query.rs`, `signature.rs`, `persistence.rs`, `pool.rs`, `engine.rs`) |
| `legacy/` | Archived Rune + `wgpu` DX12 prototype (`legacy/lappy-taskbar/`, `legacy/run-studio.bat`, `legacy/restore-taskbar.bat`) |
| `docs/` | `ARCHITECTURE.md`, `DESIGN_SYSTEM.md`, `TASKBAR_SPEC.md`, `ROADMAP.md`, `INDEXER_SECURITY.md` |
| `scripts/` | Automated guardrails & verification (`check-registry-guard.ps1`, `check-architecture-guard.ps1`, `verify.ps1`, `run-benchmarks.ps1`, `install-hooks.ps1`) |
| `.githooks/` | Repo-local Git hooks (`pre-commit`, `commit-msg`) |
| `.github/` | CI workflow (`workflows/ci.yml`), `copilot-instructions.md`, `PULL_REQUEST_TEMPLATE.md` |
| `CONTRIBUTING.md` | Contributor & agent standards, DAG rules, test isolation & resource budgets |

Never add circular dependencies or leak `unsafe`/Win32 FFI into pure-Rust modules (`crates/kanso-core`, `crates/kanso-taskbar`, `crates/kanso-notch`, `crates/kanso-ui/src/{anim,layout}.rs`, `apps/kanso-daemon/src/{interaction,bar_view,notch_view,studio_view}.rs`). Enforced mechanically by `scripts/check-architecture-guard.ps1`.

---

## 3. Hard Non-Negotiable Invariants

Violating any of these will break system safety or user trust:

1. **ZERO Windows Registry Writes**:
   - **NEVER** call `RegSetValue*`, `RegSetKeyValue*`, `RegCreateKey*`, `RegOpenKeyExW` (for writes), modify `StuckRects3`, add startup keys, or pass `SPIF_UPDATEINIFILE` to `SystemParametersInfoW`.
   - All taskbar visibility (`ShowWindow(SW_HIDE/SW_SHOW)`) and work-area reservation (`SPI_SETWORKAREA` with `SPIF_SENDCHANGE`) must remain strictly in-memory.
   - Non-OS user preference storage stays in user-space directories (e.g., `%LOCALAPPDATA%\Kanso\taskbar_order.txt`).
   - Enforced locally & in CI by `scripts/check-registry-guard.ps1`.

2. **Initialize DPI Awareness Before Querying Monitors**:
   - Call `kanso_win32::shell::init_dpi_awareness()` before `primary_monitor_geometry()` or cursor checks in live mode so `GetCursorPos` and monitor work rects operate in matching physical pixels.

3. **Prevent Screen-Capture Feedback Loops**:
   - Continuous `GetDC` backdrop capture MUST pause whenever screenshot exclusion (`WDA_EXCLUDEFROMCAPTURE`) is disabled or when `auto_hide` is collapsed.
   - Pre-capture a clean desktop strip before revealing an auto-hidden bar (`AutoHideTransition::Reveal`).

4. **Keep Keyboard Hook Unhook Separate from Toggle Restore**:
   - Call `hotkeys::stop_win_number_hook()` only on process exit paths.
   - **Never** stop the hook inside `shell::restore_native_taskbar_now()`, which is also triggered when toggling `hide_native_taskbar = false` at runtime.

5. **Workspace Compiler Lints**:
   - Both `unsafe_op_in_unsafe_fn = "deny"` and `unused_must_use = "deny"` are enforced workspace-wide in `Cargo.toml`.

6. **Guard Self-Initiated `ReleaseCapture()` Against Synchronous `WM_CAPTURECHANGED`**:
   - Always bracket `ReleaseCapture()` inside `WM_LBUTTONUP` with a `releasing_capture` flag (never holding a `RefCell` borrow across `ReleaseCapture()`), and suppress `CaptureLost` in `WM_CAPTURECHANGED` while `releasing_capture` is `true`. Otherwise `CaptureLost` fires ahead of `LeftUp` and silently swallows normal clicks.

7. **Never Starve Sibling Windows in `OverlayWindow::wait_for_events`**:
   - `PeekMessageW(..., None, ...)` dispatches messages for every window on the UI thread (including Kanso Studio's `AppWindow`). `OverlayWindow::wait_for_events` MUST return immediately whenever `PeekMessageW` dispatched any message, and the daemon main loop MUST check `studio.window.has_events()` before blocking in the kernel wait.

8. **Exclude Overlay HWNDs by Handle, Never `self_pid`, in Taskbar Enumeration**:
   - Use `kanso_win32::enumerate_taskbar_windows_excluding(&[hwnd_raw])` in `kanso-daemon` instead of `enumerate_taskbar_windows(self_pid)`, so open Kanso Studio windows appear as interactive apps on the taskbar while the overlay window stays excluded.

---

## 4. Anti-Hallucination & Verification Rules

Before referencing or calling an unfamiliar symbol from `windows-sys` or any new dependency:
1. **Verify exact signatures in the workspace or cargo cache** rather than guessing API names from memory.
2. **Known verified gotchas in this repo**:
   - `windows_sys::Win32::UI::WindowsAndMessaging::MSG` does not implement `Default`; initialize via `unsafe { std::mem::zeroed() }`.
   - `AtomicUsize::fetch_update` triggers deprecation warnings in newer Rust toolchains; use `try_update`.
3. **Shell Environment (Windows PowerShell 5.1)**:
   - Always prepend Cargo + MSYS2 UCRT64 GNU toolchain to `PATH`:
     ```powershell
     $env:PATH = "$env:USERPROFILE\.cargo\bin;C:\msys64\ucrt64\bin;$env:PATH"
     ```
   - Do not use bash `&&` or POSIX commands (`grep`, `head`, `rm -rf`). Use PowerShell cmdlets and `;`.

---

## 5. Required Verification Commands (Definition of Done)

Before finishing any change, run the canonical one-command verifier (which mirrors `.github/workflows/ci.yml`):

```powershell
powershell -ExecutionPolicy Bypass -File scripts/verify.ps1 -Bench
```

Or run individual stages manually in Windows PowerShell 5.1:

```powershell
$env:PATH = "$env:USERPROFILE\.cargo\bin;C:\msys64\ucrt64\bin;$env:PATH"
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/check-registry-guard.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/check-architecture-guard.ps1
cargo check --workspace --all-targets
cargo test --workspace
cargo build --workspace
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/run-benchmarks.ps1 -Mode quick -CheckBudgets
```

(CI and `scripts/verify.ps1` also enforce `cargo clippy --workspace --all-targets -- -D warnings` as a required merge gate covering `correctness`, `suspicious`, and `perf` lints; `style` and `complexity` are explicitly allowed in `[workspace.lints.clippy]`.)

### Testing Requirements for Future Features

Every new UI control, interaction flow, or Win32 windowing/shell behavior MUST ship with automated tests before merging:
1. **Pure-Rust Interaction Controllers (`apps/kanso-daemon/src/interaction.rs`)**: Keep pointer/click/drag/keyboard state machines pure Rust (zero Win32/GPU FFI) so full interaction sequences can be tested headlessly.
2. **Hit-ID Exhaustiveness & Layout Coverage**: Whenever adding or modifying controls in `studio_view.rs` or `bar_view.rs`, verify that every `HitRegion` is unobstructed by `hit_test`, enclosed in `interactive_rects` and `compute_window_region_rects` (for the taskbar), and produces a real non-no-op action across all `BarLayout`s and `BarPosition`s.
3. **Real Win32 Window Lifecycle & Message-Pump Tests**: Any change to `wnd_proc` (`OverlayWindow`/`AppWindow`), `ReleaseCapture`/`SetCapture`, `wait_for_events`, `EnumWindows` filtering, or window focus/restore MUST include or pass Win32 HWND tests in `crates/kanso-ui/src/window.rs` and `crates/kanso-win32/src/windows.rs`.

Update `docs/` whenever architecture, design tokens, or specs change, and verify `git status` is clean when asked to commit.

---

## 6. Git Commit Best Practices

1. **Atomic, Single-Purpose Commits**:
   - Every commit MUST serve **one clear, cohesive purpose** (e.g., a UI change, an invariant test addition, a CI workflow setup, or a documentation update).
   - **Never** dump unrelated features, refactors, CI configuration, and documentation updates into a single catch-all commit.
2. **Conventional Commits Format**:
   - Format subjects as `<type>(<scope>): <imperative summary>` (`feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `ci`, `chore`) with lowercase summary, no trailing period, and length `<= 72` characters.
3. **Every Commit Must Build & Pass Tests**:
   - Only group files together when they belong to the same logical change or compile dependency so every commit in history passes `cargo check --workspace --all-targets` and `cargo test --workspace`.
4. **History Hygiene**:
   - Never rewrite, amend, or force-push commits that have already been pushed to a shared remote without explicit user instruction; split unpushed local work into clean atomic commits before pushing.

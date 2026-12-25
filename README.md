# Kanso

**Kanso** (`v0.3`) is an ultra-lightweight, zero-registry **Windows 10/11 desktop customization framework** written in Rust — powered by native **Direct3D 11 + Direct2D + DirectWrite + DirectComposition** (`kanso-ui`, indicative `~23–37 MB` desktop Private Working Set — see [docs/BENCHMARKS.md](docs/BENCHMARKS.md), `1.22 MiB` thin-LTO release binary) with a custom **HLSL Liquid Glass** optical refraction shader and pure in-memory Win32 APIs (`kanso-win32`).

---

## Quickstart

### Launch the Lightweight Kanso Replacement Taskbar & Studio
```powershell
.\run-kanso.bat
```
- Click **`⚙`** on the right island (or click the system tray icon, or launch with `.\run-kanso.bat --settings`) to open the dedicated two-pane **Kanso Studio** window (`Appearance`, `Dimensions`, `Shell & Privacy`, `Shortcuts`, `Dynamic Notch`, `Modules`, `Diagnostics`). Closing Studio releases its window & GPU resources completely (`0 MB` idle overhead).
- Hover any dock icon for a Liquid Glass tooltip pill with its `Win + 1..0` shortcut badge; drag icons horizontally to reorder (persisted locally to `%LOCALAPPDATA%\Kanso\taskbar_order.txt`, with automatic migration from legacy `%LOCALAPPDATA%\LappyTools\taskbar_order.txt`), or right-click a dock icon for per-app actions.
- Optional CLI flags: `--settings`, `--no-notch`, `--no-watchdog`, `--restore`, `--auto-hide`, `--show-in-screenshots`, `--top`, `--layout split|dock|full`, `--glass liquid|frozen|prism|smoked`, `--theme obsidian|midnight|emerald|daylight`.

### Restore Native Windows Taskbar Anytime
```powershell
.\restore-taskbar.bat
```

---

## Workspace Crates

- **`apps/kanso-daemon`** (`bin: kanso-daemon`) — Always-on lightweight native Windows customization daemon (`~23–37 MB` RAM, `~10–16 MB` GPU commit, `1.22 MiB` release exe).
- **`apps/kanso-bench`** (`bin: kanso-bench`) — Comprehensive CPU, RAM, storage, and latency benchmark suite with automated `--check-budgets` verification.
- **`crates/kanso-ui`** — Native D3D11 + Direct2D + DirectWrite + DirectComposition + `taffy` flexbox overlay engine with a real-time **HLSL Liquid Glass** refraction pass (`liquid_glass.rs`), damped spring animations (`anim.rs`), click-through `WM_NCHITTEST` regions, native Win32 popup menus, and system tray support.
- **`crates/kanso-core`** — Framework primitives (`RgbaColor`, `ThemeAccent`, `ApplyReport`, `CustomizerModule`).
- **`crates/kanso-win32`** — Pure in-memory Win32 backend: Per-Monitor V2 DPI, `Shell_TrayWnd` hide/restore, `SPI_SETWORKAREA` work-area reservation, `EnumWindows` + UWP `ApplicationFrameHost` resolution, `64×64` supersampled icon extraction, `DesktopStripCapturer`, global `Win+1..0` hook, raw `$MFT` (`ntfs-reader`) + USN (`usn-journal-rs`) reader, parallel directory crawler with completeness diagnostics, process metrics, and live CPU/RAM/battery/clock telemetry.
- **`crates/kanso-taskbar`** — Pure domain logic: layouts, themes, optical glass presets, `AutoHideController`, `BackdropPacer`, and local icon ordering with automatic legacy migration.
- **`crates/kanso-notch`** — Pure Dynamic Notch domain model: `NotchConfig`, `NotchStyle` (`MacBookNotch` / `FloatingIsland`), `NotchSurface` (`Obsidian` / `LiquidGlass`), `NotchController`, and DPI-scaled top-bezel trigger geometry.
- **`crates/kanso-indexer`** — Ultra-fast encapsulated Structure-of-Arrays (SoA) file index with AVX2 signature pre-filtering, incremental keystroke prefix cache, watcher overflow reconciliation, and crash-safe zero-registry `tempfile` + `FILE_SHARE_READ` streaming `blake3` `KIDX` v2 snapshots.
- **`legacy/`** — Standalone archived Rune + `wgpu` DX12 prototype (`legacy/lappy-taskbar/`, `legacy/run-studio.bat`, `legacy/restore-taskbar.bat`; excluded from the root workspace).

---

## Verification, Guardrails & Benchmarks

```powershell
# Canonical full verification (Registry Guard + Architecture Guard + Warnings-as-Errors + Tests + Build + Quick Budgets)
powershell -ExecutionPolicy Bypass -File scripts/verify.ps1 -Bench

# Full CPU / RAM / Storage / Latency benchmark report
powershell -ExecutionPolicy Bypass -File scripts/run-benchmarks.ps1 -Mode standard -CheckBudgets
```

---

## Documentation Index

- **[CONTRIBUTING.md](CONTRIBUTING.md)** — Contributor workflow, crate DAG rules, Git hooks, regression testing & resource budgets
- **[AGENTS.md](AGENTS.md)** — AI agent operating manual, anti-context-rot protocol, hard invariants & verification workflow
- **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)** — Crate dependency DAG and runtime architecture
- **[docs/DESIGN_SYSTEM.md](docs/DESIGN_SYSTEM.md)** — Visual tokens, typography ramp & HLSL Liquid Glass calibration
- **[docs/TASKBAR_SPEC.md](docs/TASKBAR_SPEC.md)** — Detailed specification of shell lifecycle, backdrop streaming, auto-hide, hotkeys & multi-monitor boundaries
- **[docs/SUPPORT_AND_OPERATIONS.md](docs/SUPPORT_AND_OPERATIONS.md)** — Installation, safe update, rollback, uninstall, recovery & compatibility matrix
- **[docs/BENCHMARKS.md](docs/BENCHMARKS.md)** — Reproducible benchmark methodology, environment metadata & indicative vs. budget metrics
- **[docs/ROADMAP.md](docs/ROADMAP.md)** — Completed milestones & upcoming customization phases
- **[docs/SECURITY_AND_PRIVACY.md](docs/SECURITY_AND_PRIVACY.md)** — Threat model, data/privacy boundaries, zero-network posture & disable controls
- **[docs/INDEXER_SECURITY.md](docs/INDEXER_SECURITY.md)** — Snapshot integrity, authenticity & untrusted local-file threat model
- **[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)** — Open-source crate credits & architectural acknowledgements

---

## Open-Source Credits

Kanso's Windows indexing and persistence layer incorporates battle-tested MIT/Apache-2.0 Rust crates:
- **[`ntfs-reader`](https://github.com/kikijiki/ntfs-reader)** (Matteo Bernacchia, MIT/Apache-2.0) — streaming low-RAM raw `$MFT` scanning (`MftScan`) & USN journal reading
- **[`usn-journal-rs`](https://github.com/wangfu91/usn-journal-rs)** (Fu Wang, MIT) — safe `FSCTL_ENUM_USN_DATA` & read-only USN journal queries
- **[`tempfile`](https://github.com/Stebalien/tempfile)** (Steven Allen, MIT/Apache-2.0) — crash-safe atomic snapshot replacement on Windows
- **[`thiserror`](https://github.com/dtolnay/thiserror)** (David Tolnay, MIT/Apache-2.0) — structured error hierarchies

Volume coherence state modeling (`VolumeSyncState`) and lossless MFT→USN handoff semantics were also informed by **[`goz`](https://github.com/mustafaahci/goz)** (Mustafa Ahci, MIT). See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for full details.

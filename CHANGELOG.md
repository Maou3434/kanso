# Changelog

All notable changes to **Kanso** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `cargo-llvm-cov` coverage reporting (`lcov.info`) and `>= 80%` pure-crate coverage gate in CI and `scripts/verify.ps1 -Coverage`.
- Workspace `clippy.toml` complexity and argument thresholds (`CCN <= 10`, `<= 5` args, `<= 60` lines).
- Governance artifacts: `CHANGELOG.md`, `docs/adr/` Architecture Decision Records, `sonar-project.properties`, and `.coderabbit.yaml`.

### Changed
- Unified Win32 pointer/capture state machine across `OverlayWindow` and `AppWindow` (`PointerSink`), bundled `StudioEffectCtx`, and pruned dead Win32 backdrop code.
- Eliminated steady-state `CreateDIBSection` thrashing (dedicated bar/notch capturers), 60 Hz backdrop `Vec` allocations, and 30 Hz idle wakeups when Notch is pinned expanded.
- Scissor-clipped HLSL Liquid Glass pills, cached DirectWrite `IDWriteTextLayout`s, and split repaint-only vs. layout-dirty state in `kanso-daemon`.

### Fixed
- Acyclic area-sorted `collapse_contained_rects` preventing epsilon-close window region hulls from being mutually discarded (`#64`).
- Cooperative startup timeout cancellation and atomic `NOTCH_ENABLED` publication in `WH_KEYBOARD_LL` hotkey lifecycle (`#67`).
- `AppWindow` minimum client size enforcement via `WM_GETMINMAXINFO` and Liquid Glass Notch repaint on bar glass edits (`#86`).
- `StudioHost`/`NotchHost` renderer-before-HWND drop order, `d3d_ctx.Flush()` before `ResizeBuffers`, and bounds caching gated on successful resize (`#76`).

## [0.3.0] - 2026-12-12

### Added
- Native Windows 10/11 replacement taskbar daemon (`kanso-daemon`) built on **Direct3D 11 + Direct2D + DirectWrite + DirectComposition** + **Taffy** flexbox (~23–37 MB RAM, ~2.9 MB release binary).
- Real-time HLSL **Liquid Glass** optical refraction shader (`LiquidGlassPass`) with Snell bevel refraction, RGB chromatic dispersion, backdrop vibrancy, and Fresnel caustics.
- **Kanso Dynamic Notch** (`crates/kanso-notch`, `Win + A`, WinRT GSMTC media controls, top-bezel click-through `MinimalIndicator` mode, fullscreen auto-hide).
- Dedicated on-demand two-pane **Kanso Studio** settings window (`0 MB` idle RAM when closed).
- Dual-mode **Kanso File Indexer** (`crates/kanso-indexer`) with elevated raw NTFS `$MFT` + USN Journal ingestion, parallel unprivileged crawl, AVX2 SIMD signature filtering, and `blake3`-verified snapshots.
- Out-of-process crash recovery watchdog (`--watchdog`) and automated CI guardrails (`check-registry-guard.ps1`, `check-architecture-guard.ps1`, `kanso-bench --check-budgets`).
- Legacy Rune + `wgpu` DX12 prototype archived standalone in `legacy/`.

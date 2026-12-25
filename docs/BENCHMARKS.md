# Kanso Benchmark Methodology & Reference Results

This document describes how to reproduce **Kanso** benchmarks (`apps/kanso-bench`), what metadata and statistical distributions are reported (`schema_version = 2`), and clearly separates **indicative desktop measurements** from **hard CI budget gates**.

---

## 1. Reproducing Benchmarks

```powershell
# CI / fast verification (50k synthetic entries, 1,200 real-FS fixture files, 20 GPU frames)
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/run-benchmarks.ps1 -Mode quick -CheckBudgets

# Standard local suite (250k synthetic entries, 4,000 real-FS fixture files, 60 GPU frames)
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/run-benchmarks.ps1 -Mode standard -CheckBudgets

# Full stress suite (1M synthetic entries, 4,000 real-FS fixture files, 120 GPU frames)
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/run-benchmarks.ps1 -Mode full -CheckBudgets

# Headless / no-GPU mode (skips D3D11/Direct2D/HLSL lifecycle checks; emits null GPU fields)
target\release\kanso-bench.exe --quick --skip-gpu --json target/benchmarks/headless.json
```

All runs export a typed JSON report (`schema_version = 2`) containing:
- **`environment`**: `os`, `arch`, `logical_cpus`, `elevated`, `profile`, `gpu_adapter` (from `IDXGIAdapter::GetDesc`), and `gpu_backend` (`hardware_d3d11`, `warp_or_fallback`, or `skipped`).
- **Statistical distributions (`LatencyStats`)**: Explicit `warmup` count, measured `samples` count, `p50_us`, `p95_us`, `p99_us`, and population `stddev_us` for taskbar layout (`w20+x200`), Studio layout (`w10+x100`), GPU frame render (`w5+x20/60/120`), synthetic indexer queries (`w3+x15`), and real-FS fixture queries (`w3+x15`).
- **`real_fs_workload`**: Deterministic on-disk directory tree (`12×4×25 = 1,200` files in `quick`; `16×10×25 = 4,000` files in `standard`/`full` across `.rs`, `.toml`, `.md`, `.json`, `.png`, `.log`, `.txt`, `.cfg`) crawled via `index_directory()` and queried via `SearchSession`, plus a live crawl of the repository's `crates/` directory.

---

## 2. Indicative Measurements vs. Hard Guarantees

Published desktop figures (e.g., `~23–37 MB` resident Private Working Set and `~10–16 MB` GPU commit) are **indicative measurements** collected on a Windows desktop with a hardware GPU and thin-LTO release build — they are **not** hard guarantees across every driver, monitor scale, or Windows build.

### Reference Baseline (`quick` mode, release thin-LTO)
- **Toolchain / Host**: `x86_64-pc-windows-gnu`, `rustc 1.100.0`, `16` logical CPUs, non-elevated
- **Taskbar layout (15 apps)**: `p50 ≈ 0.088 ms` (hard limit `<= 5.0 ms`)
- **Studio layout (940×640)**: `p50 ≈ 0.091 ms` (hard limit `<= 5.0 ms`)
- **Spring physics (10k steps)**: `~0.14 ms` (`~14 ns/step`)
- **GPU overlay init + HLSL Liquid Glass**: `+52.8 MB` Private Bytes delta in-process (`<= 128.0 MB`)
- **SoA index density (50k entries)**: `73.02 B/entry` (`<= 120.0 B/entry`)
- **Snapshot size (`KIDX` v2)**: `61.92 B/entry` (`<= 110.0 B/entry`)
- **Indexer query (`config ext:rs`, 50k entries)**: `p50 ≈ 0.54 ms` (`<= 25.0 ms`)
- **IOCP watcher idle host CPU (500 ms)**: `0.00%` (`<= 10.0%`)
- **Release `kanso-daemon.exe`**: `1.22 MiB` (`<= 5.0 MB`)

## 3. Published Claims vs. CI Budget Gates

| Published Claim (`README.md` / `docs/`) | Enforcement Status | Budget Gate & Limit | Sampling |
| :--- | :--- | :--- | :--- |
| Process startup baseline footprint | **CI Gate** | `baseline_private_mb <= 32.0 MB` | Process sample |
| Taskbar layout & hit-testing latency | **CI Gate** | `taskbar_layout_p50_ms <= 5.0 ms` (`<= 25.0 ms` debug) | `w20 + x200` p50 |
| Studio layout latency | **CI Gate** | `studio_layout_p50_ms <= 5.0 ms` (`<= 25.0 ms` debug) | `w10 + x100` p50 |
| Spring animation physics (10k steps) | **CI Gate** | `spring_10k_wall_ms <= 5.0 ms` (`<= 25.0 ms` debug) | `w1 + x5` median |
| SoA index RAM density | **CI Gate** | `soa_bytes_per_entry <= 120.0 B/entry` | 50k entries (quick) |
| `KIDX` v2 snapshot size | **CI Gate** | `snapshot_disk_bytes_per_entry <= 110.0 B/entry` | 50k entries (quick) |
| Snapshot verified open latency | **CI Gate** | `mmap_open_ms <= 50.0 ms` | `w1 + x5` median |
| Indexer query (`config ext:rs`) | **CI Gate** | `indexer_query_config_ext_rs_p50_ms <= 25.0 ms` (`<= 150.0 ms` debug) | `w3 + x15` p50 |
| Idle IOCP watcher CPU | **CI Gate** | `iocp_watcher_idle_host_cpu_pct <= 10.0%` | 500 ms idle window |
| GPU overlay init Private Bytes delta | **CI Gate** | `gpu_overlay_private_delta_mb <= 128.0 MB` | Hardware/WARP D3D11 |
| Studio open Private Bytes delta | **CI Gate** | `studio_open_private_delta_mb <= 128.0 MB` | 3-cycle median |
| Studio close reclamation residual | **CI Gate** | `studio_post_drop_residual_mb <= 16.0 MB` | 3-cycle median |
| Release `kanso-daemon.exe` binary size | **CI Gate** | `kanso_daemon_release_exe_mb <= 5.0 MB` | Exact file size |
| Steady-state desktop `~23–37 MB` RAM / `~10–16 MB` GPU commit | **Indicative** | Hardware/driver dependent; not gated on WARP CI runners | Manual desktop check |
| 1M-entry full index stress suite | **Manual (`--full`)** | Excluded from quick CI to keep PR feedback fast | Run locally via `-Mode full` |

CI runs `scripts/run-benchmarks.ps1 -Mode quick -CheckBudgets -JsonOut target/benchmarks/ci-report.json` and uploads `target/benchmarks/ci-report.json` as the `benchmark-report-windows` artifact.

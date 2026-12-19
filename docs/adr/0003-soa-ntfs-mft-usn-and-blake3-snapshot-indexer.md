# ADR-0003: Dual-Mode SoA File Indexer with AVX2 Pre-Filtering and blake3 Snapshots

- **Status**: Accepted
- **Date**: 2026-12-12

## Context

Instant desktop file search across hundreds of thousands of files requires low memory overhead (`<= 120 B/entry`), sub-10 ms query latency, and safe operation both with and without administrator elevation.

## Decision

Implement `crates/kanso-indexer` around four core principles:

1. **Dual-mode ingestion**: Elevated raw NTFS `$MFT` + `FSCTL_ENUM_USN_DATA` incremental journal tracking when admin; parallel `FindFirstFileExW` crawl + IOCP `DirectoryWatcher` when unprivileged.
2. **Structure-of-Arrays (SoA) arena**: Contiguous hot/cold arrays achieving ~73 B/entry with explicit metadata-staleness tracking and cycle-safe ancestor resolution.
3. **AVX2 64-bit signature pre-filtering + prefix cache**: SIMD bitmask filtering narrows candidate scans before substring/fuzzy scoring, with cooperative cancellation across a persistent worker pool.
4. **Crash-safe `blake3`-verified snapshots**: Atomic `tempfile` replacement and `FILE_SHARE_READ` streaming verification (eliminating shared-write `mmap` UB/TOCTOU).

## Consequences

- **Positive**: `< 1 ms` typical queries on 50k entries, `~73 B/entry` RAM, `~62 B/entry` on disk, and `0%` idle IOCP watcher CPU.
- **Negative / Tradeoffs**: Unprivileged mode cannot read raw `$MFT` and relies on `FindFirstFileExW` + `DirectorySyncController` overflow reconciliation.
- **Enforcement**: `kanso-bench --check-budgets` enforces SoA RAM, snapshot storage, query latency, and idle watcher CPU budgets in CI.

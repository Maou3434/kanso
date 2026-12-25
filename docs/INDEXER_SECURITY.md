# Indexer Snapshot Integrity, Authenticity & Untrusted Local-File Model

This document records the threat model and design decision for persisted Kanso file-index snapshots (`%LOCALAPPDATA%\Kanso\file_index.bin`, format `KIDX` v3).

---

## 1. Threat Model

Kanso stores its local file index cache strictly in user-writable storage (`%LOCALAPPDATA%\Kanso\file_index.bin`) with **zero Windows Registry writes**.

We consider three classes of snapshot faults:
1. **Accidental corruption or crash truncation** — power loss, disk bit-rot, antivirus interference, or interrupted writes during save.
2. **Version / schema drift** — older `KIDX` v1 files or future format versions encountered across upgrades/rollbacks.
3. **Hostile or tampered local files** — a malicious or buggy local process modifies `file_index.bin` (including recomputing a valid `blake3` digest over crafted header counts, cyclic parent links, out-of-bounds slab offsets, invalid UTF-8, or oversized allocations).

---

## 2. Authenticity vs. Integrity Decision

- **Integrity (Implemented):** `KIDX` v3 protects both the 80-byte metadata header prefix and the full payload with an unkeyed **256-bit `blake3` digest** (header bytes `80..112`). This detects accidental corruption, truncation, and bit-flips in microseconds.
- **Authenticity (Deliberately Not Keyed):** An unkeyed digest does **not** prove authenticity against a local attacker running in the same Windows user session, because any process running as the same user already has direct filesystem access to the user's files and can read/modify `%LOCALAPPDATA%\Kanso\` or any key stored alongside the binary. Introducing a DPAPI/keychain-backed MAC would add privilege/OS-state coupling without meaningfully improving security within a single-user threat boundary.
- **Zero-Trust Hydration Rule:** Consequently, `load_snapshot_checked()` **never trusts checksum validity alone**. Every snapshot is treated as untrusted input even when its 256-bit `blake3` digest matches.

---

## 3. Structural Defense-in-Depth Guarantees

Before exposing a hydrated `FileIndex` to callers, `crates/kanso-indexer/src/persistence.rs` enforces:

1. **Pre-Allocation Caps & Remaining-Byte Validation:** Rejects hostile header counts (`entry_count > 50_000_000`, `lower_slab_len` / `orig_slab_len > 2 GiB`, `orig_refs_count > entry_count`, `ascii_case_count > entry_count`, `large_size_count > entry_count`, `ext_count > u16::MAX`, `volume_count > 64`, `total_mft_mappings > 50_000_000`, `file_bytes > 4 GiB`) *and* verifies remaining payload byte bounds before reserving any exact-sized SoA `Vec` via `try_reserve_exact`.
2. **Streaming Verification & No Shared-Write `mmap` UB or TOCTOU:** `load_snapshot_checked()` streams snapshot bytes directly through a `HashingReader<BufReader<File>>` (64 KiB buffer, zero full-file RAM allocation) while opening snapshot files on Windows with `FILE_SHARE_READ` only (denying concurrent `FILE_SHARE_WRITE` / `FILE_SHARE_DELETE`). `MmapSnapshotView::open()` likewise uses `FILE_SHARE_READ` only and closes the OS handle immediately so it never locks `file_index.bin` against subsequent atomic replacements.
3. **Exact Byte Accounting:** Rejects truncated sections, arithmetic overflows, non-zero reserved/padding bytes (including `OrigNameRef._pad == 0`), and **any unexpected trailing bytes** after the last section.
4. **Enum, Flag, Extension & UTF-8 Validation:** Rejects invalid `VolumeSyncState` discriminants, non-ASCII-alphabetic drive letters, unknown flag bits outside `ALL_KNOWN_FLAGS`, empty or duplicate `ext_table` entries, invalid UTF-8 in extension/name slabs, and out-of-range `ext_id`s.
5. **Cross-Field & Acyclic Graph Validation:** Verifies every `NameSpan` and `OrigNameRef` lies within its slab, `orig_refs` / `ascii_case` / `large_sizes` indices are strictly sorted and in-bounds, every `mft_to_slot` target and `volume.root_slot` is in-bounds, and runs an $O(n)$ cycle check over the entire `parents` graph.
6. **Safe Failure & Automatic Rebuild:** Any validation failure or older version (e.g. `KIDX` v2 -> `UnsupportedVersion(2)`) returns `PersistenceError` (`io::ErrorKind::InvalidData`), never panics, never exposes a half-hydrated `FileIndex`, and allows the caller to cleanly rebuild the index from scratch as `KIDX` v3.
7. **Crash-Safe Atomic Replacement:** `save_snapshot_checked()` writes to a unique sibling `.kanso_snap_*.tmp` file via `tempfile::NamedTempFile`, calls `sync_all()`, and atomically replaces the target via `persist()`, preserving the last known-good snapshot on failure.

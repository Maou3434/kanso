# Third-Party Open-Source Notices & Credits

**Kanso** is licensed under the MIT License and builds on outstanding open-source Rust crates and architectural research from the Windows/NTFS community.

---

## Direct Indexing & Win32 Dependencies

### `ntfs-reader`
- **Author:** Matteo Bernacchia (`kikijiki`)
- **Repository:** https://github.com/kikijiki/ntfs-reader
- **License:** Dual-licensed under MIT OR Apache-2.0
- **Role in Kanso:** Powers streaming low-memory raw NTFS `$MFT` scanning (`MftScan`) with full boot-sector, data-run, USA fixup, and extension-record validation, plus USN Change Journal reading (`Journal`) with `JournalIdMismatch` and wraparound (`JournalEntryDeleted`) detection in `crates/kanso-win32/src/mft.rs`. Optional behind the `mft` Cargo feature (enabled by `kanso-indexer` and omitted from `kanso-daemon` / `kanso-taskbar`).

### `usn-journal-rs`
- **Author:** Fu Wang (`wangfu91`)
- **Repository:** https://github.com/wangfu91/usn-journal-rs
- **License:** MIT
- **Role in Kanso:** Powers safe `FSCTL_ENUM_USN_DATA` MFT enumeration (`USN_RECORD_V2`/`V3`, NTFS & ReFS) and read-only `FSCTL_QUERY_USN_JOURNAL` checkpoint inspection in `crates/kanso-win32/src/mft.rs`. Optional behind the `mft` Cargo feature (enabled by `kanso-indexer` and omitted from `kanso-daemon` / `kanso-taskbar`).

### `tempfile`
- **Author:** Steven Allen (`Stebalien`) and contributors
- **Repository:** https://github.com/Stebalien/tempfile
- **License:** Dual-licensed under MIT OR Apache-2.0
- **Role in Kanso:** Provides crash-safe sibling temporary file creation (`NamedTempFile::new_in`) and Windows atomic replacement (`persist`) in `crates/kanso-indexer/src/persistence.rs`.

### `thiserror`
- **Author:** David Tolnay (`dtolnay`)
- **Repository:** https://github.com/dtolnay/thiserror
- **License:** Dual-licensed under MIT OR Apache-2.0
- **Role in Kanso:** Provides structured, zero-boilerplate error enums across `kanso-win32` and `kanso-indexer`.

### Core Performance & Layout Crates
- **`blake3`** (BLAKE3 team, CC0-1.0 OR Apache-2.0) — 256-bit cryptographic integrity digest for `KIDX` v2 index snapshots (`FILE_SHARE_READ` streaming verification).
- **`memchr`** (Andrew Gallant / BurntSushi, Unlicense OR MIT) — SIMD-accelerated substring search (`memmem`).
- **`rustc-hash`** (Rust project contributors, Apache-2.0 OR MIT) — Fast non-cryptographic `FxHashMap`/`FxHashSet` for internal ID tables.
- **`serde` & `serde_json`** (Erick Tryzelaar, David Tolnay, and contributors, MIT OR Apache-2.0) — Typed, schema-versioned JSON report serialization for `kanso-bench`.
- **`taffy`** (DioxusLabs / Taffy contributors, MIT) — Flexbox-only UI layout engine (`std`, `taffy_tree`, `flexbox`) for `kanso-ui`.
- **`windows`, `windows-numerics` & `windows-sys`** (Microsoft, MIT OR Apache-2.0) — Per-crate scoped Win32, Direct3D 11, Direct2D, DirectWrite, DirectComposition, WASAPI, WIC, numeric geometry types, and WinRT bindings.

---

## Architectural Inspirations

- **`goz`** by Mustafa Ahci (`mustafaahci`, MIT — https://github.com/mustafaahci/goz): Inspired Kanso's explicit volume coherence state model (`VolumeSyncState`: `InSync` / `NeedsRescan` / `Partial` / `Offline` — never silently reporting an incomplete or desynchronized index as current) and lossless scan-to-USN checkpoint handoff design.

//! Core Windows file indexing engine for **Kanso**.
//!
//! Combines:
//! - Dual-mode Win32 ingestion (elevated raw `$MFT` via `ntfs-reader` + `FSCTL_ENUM_USN_DATA` via
//!   `usn-journal-rs` + unprivileged parallel `FindFirstFileExW` with structured completeness diagnostics)
//! - Encapsulated Structure-of-Arrays (SoA) arena with checked slot/offset conversions, unlimited
//!   cycle-safe path resolution, explicit metadata-staleness tracking, and safe multi-volume compaction
//! - 64-bit AVX2 Bloom/char-bigram pre-filtering + panic-safe persistent worker pool
//! - Incremental keystroke prefix cache + cooperative cancellation
//! - Zero-registry crash-safe `tempfile` + `FILE_SHARE_READ` streaming 256-bit `blake3` `KIDX` v2 snapshot persistence
//! - Watcher overflow reconciliation controller (`DirectorySyncController`)
//!
//! ```
//! use kanso_indexer::{FileIndex, SearchMode, SearchSession, SortOrder};
//!
//! let idx = FileIndex::generate_synthetic(64);
//! let mut session = SearchSession::new();
//! let report = session.search(&idx, "config", SearchMode::Auto, SortOrder::Relevance, 10, None);
//! assert!(report.scanned_candidates <= idx.len());
//! ```

pub mod engine;
pub mod error;
pub mod persistence;
pub mod pool;
pub mod query;
pub mod reconcile;
pub mod signature;
pub mod store;

pub use engine::{
    IndexBuildInfo, IndexerMode, default_snapshot_path, index_all_ntfs_volumes,
    index_directories_cancellable, index_directory, index_directory_cancellable, index_volume,
    load_persisted_index, persist_index,
};
pub use error::{IndexerError, PathResolveError, PersistenceError, PoolError};
pub use persistence::{
    MAX_SNAPSHOT_ENTRIES, MAX_SNAPSHOT_EXT_COUNT, MAX_SNAPSHOT_MFT_MAPPINGS,
    MAX_SNAPSHOT_SLAB_BYTES, MAX_SNAPSHOT_VOLUMES, MmapSnapshotView, cleanup_stale_temp_snapshots,
    hydrate_snapshot_bytes, load_snapshot_checked, load_snapshot_mmap, save_snapshot,
    save_snapshot_checked,
};
pub use pool::SearchPool;
pub use query::{
    ParsedQuery, SearchMode, SearchReport, SearchResult, SearchSession, SortOrder, fuzzy_score,
};
pub use reconcile::{DirectorySyncController, DirectorySyncState, WatchAction};
pub use signature::{
    compute_signature, filter_signatures_indices, query_char_mask, query_substring_mask,
};
pub use store::{
    ALL_KNOWN_FLAGS, EntryMetadata, ExtensionInterner, FLAG_HIDDEN, FLAG_IS_DIR,
    FLAG_METADATA_STALE, FLAG_MIXED_CASE, FLAG_REPARSE, FLAG_SYSTEM, FLAG_TOMBSTONE, FileIndex,
    FsMetadataProvider, IndexMemoryBreakdown, IndexedVolumeMeta, MAX_SLOT_COUNT, MetadataProvider,
    MetadataRefreshReport, NameSpan, OrigNameRef, ROOT_PARENT, UsnApplyReport, VolumeSyncState,
    checked_name_len, checked_slab_offset, checked_slot_index,
};

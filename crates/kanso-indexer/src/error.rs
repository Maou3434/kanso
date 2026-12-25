//! Structured error types for `kanso-indexer`.
//!
//! Distinguishes recoverable operational errors (retry/reconcile/rescan) from fatal structural
//! or capacity errors without exposing sensitive full paths in default diagnostics.

use thiserror::Error;

/// Errors returned when reconstructing an entry's full path from the parent tree.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PathResolveError {
    #[error("entry slot {slot} is out of bounds (index length {len})")]
    SlotOutOfBounds { slot: u32, len: usize },
    #[error("entry slot {slot} references invalid parent slot {parent} (index length {len})")]
    InvalidParentReference { slot: u32, parent: u32, len: usize },
    #[error("parent cycle detected while resolving path for slot {slot}")]
    ParentCycleDetected { slot: u32 },
}

/// Errors returned when persisting or hydrating a `file_index.bin` snapshot.
#[derive(Debug, Error)]
pub enum PersistenceError {
    #[error("snapshot I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid snapshot data: {0}")]
    InvalidData(String),
    #[error("snapshot integrity checksum mismatch")]
    ChecksumMismatch,
    #[error("unsupported snapshot format version {0}")]
    UnsupportedVersion(u32),
    #[error("snapshot {field} count {count} exceeds safety limit {limit}")]
    AllocationLimitExceeded {
        field: &'static str,
        count: u64,
        limit: u64,
    },
    #[error("snapshot structural invariant violation: {0}")]
    InvariantViolation(String),
    #[error("atomic snapshot replacement failed (previous snapshot preserved): {message}")]
    AtomicReplaceFailed { message: String },
}

impl PersistenceError {
    /// Returns `true` when callers should discard the snapshot and rebuild from scratch.
    #[must_use]
    pub const fn requires_rebuild(&self) -> bool {
        !matches!(self, Self::AtomicReplaceFailed { .. })
    }

    /// Returns `true` when callers can recover cleanly (rebuild on load failure, keep previous on save failure).
    #[must_use]
    pub const fn is_recoverable(&self) -> bool {
        true
    }

    /// Converts this persistence error into a `std::io::Error` preserving `InvalidData` vs I/O kind.
    #[must_use]
    pub fn into_io_error(self) -> std::io::Error {
        match self {
            Self::Io(e) => e,
            other => std::io::Error::new(std::io::ErrorKind::InvalidData, other.to_string()),
        }
    }
}

/// Errors returned by [`crate::pool::SearchPool`] when a worker panics or state is poisoned.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PoolError {
    #[error("search pool worker panicked ({count} worker(s) failed)")]
    WorkerPanicked { count: usize },
    #[error("search pool synchronization state is poisoned")]
    Poisoned,
}

impl PoolError {
    /// Returns `true` when recreating the pool may restore service.
    #[must_use]
    pub const fn is_recoverable(&self) -> bool {
        true
    }
}

/// Top-level structured error type for `kanso-indexer`.
#[derive(Debug, Error)]
pub enum IndexerError {
    #[error("index capacity exceeded for {field}: {value} > {max}")]
    CapacityExceeded {
        field: &'static str,
        value: usize,
        max: usize,
    },
    #[error("invalid parent slot {parent} for entry slot {slot}")]
    InvalidParent { slot: u32, parent: u32 },
    #[error("volume index {volume_idx} out of range (indexed volumes: {count})")]
    InvalidVolumeIndex { volume_idx: usize, count: usize },
    #[error("incremental USN sync disabled for volume {drive}:\\ ({reason})")]
    IncrementalSyncDisabled { drive: char, reason: String },
    #[error(
        "USN journal ID changed (expected {expected:#x}, live {actual:#x}); full rescan required"
    )]
    JournalIdMismatch { expected: u64, actual: u64 },
    #[error(
        "USN journal wrapped past checkpoint (checkpoint {checkpoint_usn} < first_usn {first_usn}); full rescan required"
    )]
    JournalWrapped { checkpoint_usn: i64, first_usn: i64 },
    #[error(transparent)]
    PathResolve(#[from] PathResolveError),
    #[error(transparent)]
    Mft(#[from] kanso_win32::MftError),
    #[error(transparent)]
    UsnPoll(#[from] kanso_win32::UsnPollError),
    #[error(transparent)]
    Crawl(#[from] kanso_win32::CrawlError),
    #[error(transparent)]
    Watcher(#[from] kanso_win32::WatcherError),
    #[error(transparent)]
    Persistence(#[from] PersistenceError),
    #[error(transparent)]
    Pool(#[from] PoolError),
}

impl IndexerError {
    /// Returns `true` when callers can recover by triggering a full volume/directory rescan.
    #[must_use]
    pub fn requires_rescan(&self) -> bool {
        match self {
            Self::IncrementalSyncDisabled { .. }
            | Self::JournalIdMismatch { .. }
            | Self::JournalWrapped { .. } => true,
            Self::UsnPoll(e) => e.requires_full_rescan(),
            _ => false,
        }
    }

    /// Returns `true` when callers can retry, fall back, reconcile, or rebuild without crashing.
    #[must_use]
    pub fn is_recoverable(&self) -> bool {
        match self {
            Self::Mft(e) => e.is_recoverable(),
            Self::UsnPoll(e) => e.is_recoverable(),
            Self::Crawl(e) => e.is_recoverable(),
            Self::Watcher(e) => e.is_recoverable(),
            Self::Persistence(e) => e.is_recoverable(),
            Self::Pool(e) => e.is_recoverable(),
            Self::IncrementalSyncDisabled { .. }
            | Self::JournalIdMismatch { .. }
            | Self::JournalWrapped { .. } => true,
            Self::CapacityExceeded { .. }
            | Self::InvalidParent { .. }
            | Self::InvalidVolumeIndex { .. }
            | Self::PathResolve(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexer_errors_distinguish_recoverable_and_fatal_conditions() {
        let wrapped = IndexerError::JournalWrapped {
            checkpoint_usn: 10,
            first_usn: 50,
        };
        assert!(wrapped.requires_rescan());
        assert!(wrapped.is_recoverable());

        let cap = IndexerError::CapacityExceeded {
            field: "entries",
            value: 10,
            max: 5,
        };
        assert!(!cap.requires_rescan());
        assert!(!cap.is_recoverable());

        let p_checksum = PersistenceError::ChecksumMismatch;
        assert!(p_checksum.requires_rebuild());
        assert!(p_checksum.is_recoverable());

        let p_replace = PersistenceError::AtomicReplaceFailed {
            message: "sharing violation".to_owned(),
        };
        assert!(!p_replace.requires_rebuild());
        assert!(p_replace.is_recoverable());
        assert!(!p_replace.to_string().contains("C:\\"));
    }
}

//! High-level dual-mode indexing orchestrator (Raw `$MFT` via `ntfs-reader` /
//! `FSCTL_ENUM_USN_DATA` via `usn-journal-rs` / parallel unprivileged `FindFirstFileExW` crawler +
//! zero-registry `FILE_SHARE_READ` streaming `blake3` crash-safe snapshot persistence).

use crate::error::IndexerError;
use crate::persistence::{load_snapshot_mmap, save_snapshot};
use crate::store::FileIndex;
use kanso_win32::{
    CrawlCompleteness, CrawlDiagnostics, MftScanDiagnostics, ScanCompleteness,
    crawl_directory_parallel, is_process_elevated, logical_cpu_count, scan_volume_raw_mft,
    scan_volume_usn_enum,
};
use std::path::{Path, PathBuf};

/// Ingestion backend selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IndexerMode {
    /// Uses Raw `$MFT` when elevated on NTFS, or parallel `FindFirstFileExW` otherwise.
    #[default]
    Auto,
    /// Forces direct raw `$MFT` streaming (requires Administrator privileges).
    RawMft,
    /// Forces `FSCTL_ENUM_USN_DATA` (requires Administrator privileges).
    UsnEnum,
    /// Forces unprivileged parallel `FindFirstFileExW` traversal.
    ParallelCrawl,
}

/// Summary report emitted after indexing a drive or directory root, including explicit
/// completeness and backend diagnostics.
#[derive(Clone, Debug)]
pub struct IndexBuildInfo {
    pub backend_used: &'static str,
    pub elevated: bool,
    pub entries: usize,
    pub skipped_dirs: usize,
    pub is_complete: bool,
    pub mft_diagnostics: Option<MftScanDiagnostics>,
    pub crawl_diagnostics: Option<CrawlDiagnostics>,
}

/// Returns `%LOCALAPPDATA%\Kanso\file_index.bin` (strictly non-registry user storage).
#[must_use]
pub fn default_snapshot_path() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local).join("Kanso").join("file_index.bin")
    } else {
        std::env::temp_dir().join("Kanso").join("file_index.bin")
    }
}

/// Builds a [`FileIndex`] for a directory `root` using the parallel unprivileged crawler,
/// returning explicit completeness and skip diagnostics.
pub fn index_directory(
    root: &Path,
    threads: Option<usize>,
) -> Result<(FileIndex, IndexBuildInfo), IndexerError> {
    let n = threads.unwrap_or_else(|| logical_cpu_count().clamp(2, 16));
    let tree = crawl_directory_parallel(root, n)?;
    let skipped = tree.skipped_dirs;
    let crawl_diag = tree.diagnostics.clone();
    let is_complete = crawl_diag.completeness() == CrawlCompleteness::Complete;
    let index = FileIndex::try_from_crawled_tree(tree)?;
    let info = IndexBuildInfo {
        backend_used: "parallel-findfirstex-large-fetch",
        elevated: is_process_elevated(),
        entries: index.len(),
        skipped_dirs: skipped,
        is_complete,
        mft_diagnostics: None,
        crawl_diagnostics: Some(crawl_diag),
    };
    Ok((index, info))
}

/// Builds a [`FileIndex`] for an entire Windows volume (`drive_letter` e.g. `'C'`) using
/// the requested [`IndexerMode`].
pub fn index_volume(
    drive_letter: char,
    mode: IndexerMode,
) -> Result<(FileIndex, IndexBuildInfo), IndexerError> {
    let elevated = is_process_elevated();
    let use_mft = match mode {
        IndexerMode::RawMft => true,
        IndexerMode::UsnEnum | IndexerMode::ParallelCrawl => false,
        IndexerMode::Auto => elevated,
    };

    if use_mft {
        match scan_volume_raw_mft(drive_letter) {
            Ok(scan) => {
                let diag = scan.diagnostics.clone();
                let is_complete = diag.completeness == ScanCompleteness::Complete
                    && !scan.journal_invalidated_during_scan();
                let backend_used = diag.backend.as_str();
                let index = FileIndex::from_mft_scan_result(drive_letter, scan)?;
                let entries = index.len();
                return Ok((
                    index,
                    IndexBuildInfo {
                        backend_used,
                        elevated,
                        entries,
                        skipped_dirs: 0,
                        is_complete,
                        mft_diagnostics: Some(diag),
                        crawl_diagnostics: None,
                    },
                ));
            }
            // In Auto mode, gracefully fall back to unprivileged parallel crawling on non-NTFS
            // volumes (e.g. FAT32/exFAT -> InvalidVolumeGeometry) or restricted handles.
            Err(
                kanso_win32::MftError::InvalidVolumeGeometry { .. }
                | kanso_win32::MftError::AccessDenied { .. },
            ) if mode == IndexerMode::Auto => {}
            Err(err) => return Err(err.into()),
        }
    }

    if mode == IndexerMode::UsnEnum {
        let scan = scan_volume_usn_enum(drive_letter)?;
        let diag = scan.diagnostics.clone();
        let is_complete = diag.completeness == ScanCompleteness::Complete
            && !scan.journal_invalidated_during_scan();
        let backend_used = diag.backend.as_str();
        let index = FileIndex::from_mft_scan_result(drive_letter, scan)?;
        let entries = index.len();
        return Ok((
            index,
            IndexBuildInfo {
                backend_used,
                elevated,
                entries,
                skipped_dirs: 0,
                is_complete,
                mft_diagnostics: Some(diag),
                crawl_diagnostics: None,
            },
        ));
    }

    let root = PathBuf::from(format!("{}:\\", drive_letter.to_ascii_uppercase()));
    index_directory(&root, None)
}

/// Saves `index` atomically to `path` via `tempfile` + `sync_all()` + `persist()`.
pub fn persist_index(index: &FileIndex, path: &Path) -> std::io::Result<u64> {
    save_snapshot(index, path)
}

/// Loads and strictly validates a previously persisted `KIDX` v2 index via `FILE_SHARE_READ` streaming.
pub fn load_persisted_index(path: &Path) -> std::io::Result<FileIndex> {
    load_snapshot_mmap(path)
}

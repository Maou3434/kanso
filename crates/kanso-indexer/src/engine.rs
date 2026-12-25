//! High-level dual-mode indexing orchestrator (Raw `$MFT` via `ntfs-reader` /
//! `FSCTL_ENUM_USN_DATA` via `usn-journal-rs` / parallel unprivileged `FindFirstFileExW` crawler +
//! zero-registry `FILE_SHARE_READ` streaming `blake3` crash-safe snapshot persistence).

use crate::error::IndexerError;
use crate::persistence::{load_snapshot_mmap, save_snapshot};
use crate::store::{FileIndex, VolumeSyncState};
use kanso_win32::{
    CrawlCompleteness, CrawlDiagnostics, MftScanDiagnostics, ScanCompleteness,
    crawl_directory_compact_cancellable, crawl_directory_parallel, is_process_elevated,
    logical_cpu_count, scan_volume_raw_mft, scan_volume_raw_mft_streaming, scan_volume_usn_enum,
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

/// Builds a unified [`FileIndex`] across multiple directory roots with cooperative cancellation
/// and optional lowercase leaf directory names skipped from recursion.
pub fn index_directories_cancellable(
    roots: &[PathBuf],
    threads: Option<usize>,
    cancel: &std::sync::atomic::AtomicBool,
    skip_dir_names: &[&str],
) -> Result<(FileIndex, IndexBuildInfo), IndexerError> {
    if roots.is_empty() {
        return Err(IndexerError::Crawl(kanso_win32::CrawlError::RootNotFound));
    }
    let n = threads.unwrap_or_else(|| logical_cpu_count().clamp(2, 16));
    let mut index = FileIndex::new();
    let mut merged_diag = CrawlDiagnostics::default();
    let mut skipped_dirs = 0usize;
    let mut is_complete = true;
    let mut indexed_any = false;

    for root in roots {
        match crawl_directory_compact_cancellable(root, n, cancel, skip_dir_names) {
            Ok(tree) => {
                skipped_dirs = skipped_dirs.saturating_add(tree.skipped_dirs);
                merged_diag.skipped_access_denied += tree.diagnostics.skipped_access_denied;
                merged_diag.skipped_not_found += tree.diagnostics.skipped_not_found;
                merged_diag.skipped_reparse_points += tree.diagnostics.skipped_reparse_points;
                merged_diag.skipped_other_errors += tree.diagnostics.skipped_other_errors;
                for s in tree
                    .diagnostics
                    .samples
                    .iter()
                    .take(32usize.saturating_sub(merged_diag.samples.len()))
                {
                    merged_diag.samples.push(s.clone());
                }
                if tree.diagnostics.completeness() != CrawlCompleteness::Complete {
                    is_complete = false;
                }
                index.try_append_compact_tree(tree)?;
                indexed_any = true;
            }
            Err(kanso_win32::CrawlError::Cancelled) => {
                return Err(IndexerError::Crawl(kanso_win32::CrawlError::Cancelled));
            }
            Err(err) if !indexed_any && roots.len() == 1 => return Err(err.into()),
            Err(_) => {
                is_complete = false;
            }
        }
    }

    if !indexed_any {
        return Err(IndexerError::Crawl(kanso_win32::CrawlError::RootNotFound));
    }

    index.shrink_to_fit();
    let info = IndexBuildInfo {
        backend_used: "parallel-findfirstex-large-fetch",
        elevated: is_process_elevated(),
        entries: index.len(),
        skipped_dirs,
        is_complete,
        mft_diagnostics: None,
        crawl_diagnostics: Some(merged_diag),
    };
    Ok((index, info))
}

/// Builds a unified multi-volume [`FileIndex`] across all provided fixed NTFS drive letters.
pub fn index_all_ntfs_volumes(
    drives: &[char],
    mode: IndexerMode,
) -> Result<(FileIndex, IndexBuildInfo), IndexerError> {
    if drives.is_empty() {
        return Err(IndexerError::Mft(kanso_win32::MftError::Io {
            drive: 'C',
            message: "no NTFS volumes provided".to_owned(),
        }));
    }
    if drives.len() == 1 {
        return index_volume(drives[0], mode);
    }

    let elevated = is_process_elevated();
    let mut index = FileIndex::new();
    let mut last_backend: &'static str = "raw-ntfs-mft-ntfs-reader";
    let mut all_complete = true;
    let mut last_diag: Option<MftScanDiagnostics> = None;
    let mut indexed_any = false;

    for &drive in drives {
        match mode {
            IndexerMode::UsnEnum => match scan_volume_usn_enum(drive) {
                Ok(mut scan) => {
                    let diag = scan.diagnostics.clone();
                    let invalidated = scan.journal_invalidated_during_scan();
                    let checkpoint = scan.handoff_checkpoint();
                    let sync_state = if invalidated {
                        VolumeSyncState::NeedsRescan
                    } else if checkpoint.is_none() {
                        if diag.completeness == ScanCompleteness::Complete {
                            VolumeSyncState::Offline
                        } else {
                            VolumeSyncState::Partial
                        }
                    } else if diag.completeness == ScanCompleteness::Complete {
                        VolumeSyncState::InSync
                    } else {
                        VolumeSyncState::Partial
                    };
                    for rec in &mut scan.records {
                        if rec.file_id != kanso_win32::NTFS_ROOT_RECORD_ID {
                            rec.flags |= crate::store::FLAG_METADATA_STALE;
                        }
                    }
                    if let Ok(vol_idx) =
                        index.try_add_mft_volume(drive, scan.records, checkpoint, sync_state)
                    {
                        indexed_any = true;
                        last_backend = diag.backend.as_str();
                        if !mft_scan_is_complete(
                            diag.completeness == ScanCompleteness::Complete,
                            invalidated,
                            index.volume_sync_state(vol_idx),
                        ) {
                            all_complete = false;
                        }
                        last_diag = Some(diag);
                    } else {
                        all_complete = false;
                    }
                }
                Err(_) => {
                    all_complete = false;
                }
            },
            IndexerMode::RawMft | IndexerMode::Auto => {
                match index.try_add_mft_volume_streaming(drive, |cb| {
                    scan_volume_raw_mft_streaming(drive, cb)
                }) {
                    Ok((vol_idx, meta)) => {
                        indexed_any = true;
                        let diag = meta.diagnostics.clone();
                        let invalidated = meta.journal_invalidated_during_scan();
                        last_backend = diag.backend.as_str();
                        if !mft_scan_is_complete(
                            diag.completeness == ScanCompleteness::Complete,
                            invalidated,
                            index.volume_sync_state(vol_idx),
                        ) {
                            all_complete = false;
                        }
                        last_diag = Some(diag);
                    }
                    Err(_) => {
                        all_complete = false;
                    }
                }
            }
            IndexerMode::ParallelCrawl => continue,
        }
    }

    if !indexed_any {
        return index_volume(drives[0], mode);
    }

    Ok((
        index,
        IndexBuildInfo {
            backend_used: last_backend,
            elevated,
            entries: 0,
            skipped_dirs: 0,
            is_complete: all_complete,
            mft_diagnostics: last_diag,
            crawl_diagnostics: None,
        },
    ))
    .map(|(idx, mut info)| {
        info.entries = idx.len();
        (idx, info)
    })
}

/// Builds a [`FileIndex`] for a directory `root` with cooperative cancellation and optional
/// lowercase leaf directory names skipped from recursion.
pub fn index_directory_cancellable(
    root: &Path,
    threads: Option<usize>,
    cancel: &std::sync::atomic::AtomicBool,
    skip_dir_names: &[&str],
) -> Result<(FileIndex, IndexBuildInfo), IndexerError> {
    index_directories_cancellable(&[root.to_path_buf()], threads, cancel, skip_dir_names)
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

pub(crate) fn should_fallback_to_crawl(mode: IndexerMode, err: &kanso_win32::MftError) -> bool {
    mode == IndexerMode::Auto
        && matches!(
            err,
            kanso_win32::MftError::InvalidVolumeGeometry { .. }
                | kanso_win32::MftError::AccessDenied { .. }
                | kanso_win32::MftError::Io { .. }
                | kanso_win32::MftError::UnsupportedPlatform
        )
}

pub(crate) fn mft_scan_is_complete(
    diag_complete: bool,
    invalidated: bool,
    sync_state: Option<VolumeSyncState>,
) -> bool {
    diag_complete
        && !invalidated
        && matches!(
            sync_state,
            Some(VolumeSyncState::InSync | VolumeSyncState::Offline)
        )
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
        let mut index = FileIndex::new();
        match index
            .try_add_mft_volume_streaming(drive_letter, |cb| {
                scan_volume_raw_mft_streaming(drive_letter, cb)
            }) {
            Ok((vol_idx, meta)) => {
                let invalidated = meta.journal_invalidated_during_scan();
                let diag = meta.diagnostics;
                let backend_used = diag.backend.as_str();
                let is_complete = mft_scan_is_complete(
                    diag.completeness == ScanCompleteness::Complete,
                    invalidated,
                    index.volume_sync_state(vol_idx),
                );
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
            // volumes, mapped/subst drives, or restricted handles.
            Err(IndexerError::Mft(err)) if should_fallback_to_crawl(mode, &err) => {}
            Err(err) => return Err(err),
        }
        // Keep `scan_volume_raw_mft` referenced only in tests / direct callers.
        let _ = scan_volume_raw_mft;
    }

    if mode == IndexerMode::UsnEnum {
        let scan = scan_volume_usn_enum(drive_letter)?;
        let diag = scan.diagnostics.clone();
        let invalidated = scan.journal_invalidated_during_scan();
        let backend_used = diag.backend.as_str();
        let index = FileIndex::from_mft_scan_result(drive_letter, scan)?;
        let is_complete = mft_scan_is_complete(
            diag.completeness == ScanCompleteness::Complete,
            invalidated,
            index.volume_sync_state(0),
        );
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

#[cfg(test)]
mod tests {
    use super::*;
    use kanso_win32::{
        MftError, MftScanBackend, MftScanResult, RawFileRecord, UsnJournalCheckpoint,
    };

    #[test]
    fn issue88_index_volume_fallback_and_post_hydration_completeness() {
        let io_err = MftError::Io {
            drive: 'Z',
            message: "network path not found".to_owned(),
        };
        let geom_err = MftError::InvalidVolumeGeometry {
            drive: 'E',
            details: "FAT32".to_owned(),
        };
        let denied_err = MftError::AccessDenied { drive: 'C' };
        let plat_err = MftError::UnsupportedPlatform;

        for err in [&io_err, &geom_err, &denied_err, &plat_err] {
            assert!(should_fallback_to_crawl(IndexerMode::Auto, err));
            assert!(!should_fallback_to_crawl(IndexerMode::RawMft, err));
        }

        // Complete scan with a missing parent degrades to Partial on hydration;
        // `mft_scan_is_complete` must return false.
        let scan = MftScanResult {
            records: vec![RawFileRecord {
                file_id: 50,
                parent_id: 9999, // missing parent
                name: "orphan.bin".to_owned(),
                size: 16,
                mtime_unix_secs: 1_750_000_000,
                flags: 0,
            }],
            start_checkpoint: Some(UsnJournalCheckpoint {
                journal_id: 1,
                first_usn: 0,
                next_usn: 1,
            }),
            end_checkpoint: Some(UsnJournalCheckpoint {
                journal_id: 1,
                first_usn: 0,
                next_usn: 1,
            }),
            diagnostics: MftScanDiagnostics {
                backend: MftScanBackend::RawMftNtfsReader,
                completeness: ScanCompleteness::Complete,
                records_scanned: 1,
                malformed_records: 0,
                skipped_records: 0,
                extents_processed: 1,
                bytes_processed: 1024,
                fallback_reason: None,
                warnings: Vec::new(),
            },
        };
        let diag_ok = scan.diagnostics.completeness == ScanCompleteness::Complete;
        let invalidated = scan.journal_invalidated_during_scan();
        let idx = FileIndex::from_mft_scan_result('C', scan).expect("hydrate scan");
        assert_eq!(idx.volume_sync_state(0), Some(VolumeSyncState::Partial));
        assert!(!mft_scan_is_complete(
            diag_ok,
            invalidated,
            idx.volume_sync_state(0)
        ));
        assert!(mft_scan_is_complete(
            true,
            false,
            Some(VolumeSyncState::InSync)
        ));
        assert!(mft_scan_is_complete(
            true,
            false,
            Some(VolumeSyncState::Offline)
        ));
    }

    #[test]
    fn multi_root_index_directories_indexes_and_resolves_both_roots() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let base =
            std::env::temp_dir().join(format!("kanso_multi_root_{}_{nonce}", std::process::id()));
        let root_a = base.join("root_a");
        let root_b = base.join("root_b");
        std::fs::create_dir_all(root_a.join("sub")).expect("mkdir a");
        std::fs::create_dir_all(root_b.join("apps")).expect("mkdir b");
        std::fs::write(root_a.join("sub").join("alpha_doc.rs"), "a").expect("write a");
        std::fs::write(root_b.join("apps").join("beta_app.lnk"), "b").expect("write b");

        let cancel = std::sync::atomic::AtomicBool::new(false);
        let (idx, info) =
            index_directories_cancellable(&[root_a.clone(), root_b.clone()], Some(2), &cancel, &[])
                .expect("index two roots");
        assert!(info.is_complete);
        let mut session = crate::query::SearchSession::with_workers(1);
        let ra = session.search(
            &idx,
            "alpha_doc",
            crate::query::SearchMode::Substring,
            crate::query::SortOrder::Relevance,
            5,
            None,
        );
        let rb = session.search(
            &idx,
            "beta_app",
            crate::query::SearchMode::Substring,
            crate::query::SortOrder::Relevance,
            5,
            None,
        );
        assert_eq!(ra.total_matches, 1);
        assert!(ra.results[0].full_path.contains("root_a"));
        assert_eq!(rb.total_matches, 1);
        assert!(rb.results[0].full_path.contains("root_b"));

        let _ = std::fs::remove_dir_all(&base);
    }
}

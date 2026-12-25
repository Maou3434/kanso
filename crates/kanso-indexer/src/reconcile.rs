//! Filesystem watcher overflow reconciliation controller for unprivileged directory indexes.
//!
//! Whenever `ReadDirectoryChangesW` reports [`WatchEventKind::Overflow`] or [`WatchEventKind::Error`],
//! the controller immediately invalidates the watched scope (`DirectorySyncState::NeedsRescan`),
//! refuses to report the index as current until reconciliation finishes, buffers overlapping events
//! during rescan, and swaps in a clean re-crawled [`FileIndex`].

use crate::engine::{IndexBuildInfo, index_directory};
use crate::error::IndexerError;
use crate::store::{FileIndex, MetadataProvider, PathBufKey};
use kanso_win32::{
    CrawlCompleteness, DEFAULT_WATCHER_BUFFER_BYTES, DirectoryWatchEvent, WatchEventKind,
};
use std::path::{Path, PathBuf};

/// Explicit synchronization state of a watched directory index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectorySyncState {
    /// Index matches the watched directory and no unrecovered overflow has occurred.
    InSync,
    /// Initial scan or latest reconciliation was partial (e.g. access-denied subdirs).
    Partial,
    /// Notification buffer overflowed or watcher failed; index is **not** current until reconciled.
    NeedsRescan,
    /// Rescan / reconciliation is actively running.
    Reconciling,
}

/// Action the caller/daemon should take after feeding a watch event to [`DirectorySyncController`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchAction {
    /// Event was accepted (or buffered during reconciliation); no rescan needed.
    None,
    /// Watch scope was invalidated (overflow/error) — caller should schedule [`DirectorySyncController::reconcile_now`]
    /// and restart the watcher if it exited with [`WatchEventKind::Error`].
    ScheduleRescan { restart_watcher: bool },
}

/// Coordinates a directory-backed [`FileIndex`] with live [`DirectoryWatchEvent`]s and
/// overflow-triggered full reconciliation.
pub struct DirectorySyncController {
    root: PathBuf,
    index: FileIndex,
    state: DirectorySyncState,
    watcher_buffer_bytes: usize,
    overflow_count: usize,
    reconciliation_count: usize,
    needs_followup_rescan: bool,
    pending_rename: Option<(PathBufKey, u32)>,
}

impl DirectorySyncController {
    /// Performs an initial crawl of `root` and returns a ready [`DirectorySyncController`].
    pub fn build(
        root: PathBuf,
        threads: Option<usize>,
    ) -> Result<(Self, IndexBuildInfo), IndexerError> {
        let (index, info) = index_directory(&root, threads)?;
        let state = if info.is_complete {
            DirectorySyncState::InSync
        } else {
            DirectorySyncState::Partial
        };
        Ok((
            Self {
                root,
                index,
                state,
                watcher_buffer_bytes: DEFAULT_WATCHER_BUFFER_BYTES,
                overflow_count: 0,
                reconciliation_count: 0,
                needs_followup_rescan: false,
                pending_rename: None,
            },
            info,
        ))
    }

    /// Wraps an already-crawled `(index, info)` pair (e.g. from a cancellable or multi-root crawl)
    /// without running a second duplicate traversal.
    #[must_use]
    pub fn from_parts(root: PathBuf, index: FileIndex, info: &IndexBuildInfo) -> Self {
        let state = if info.is_complete {
            DirectorySyncState::InSync
        } else {
            DirectorySyncState::Partial
        };
        Self {
            root,
            index,
            state,
            watcher_buffer_bytes: DEFAULT_WATCHER_BUFFER_BYTES,
            overflow_count: 0,
            reconciliation_count: 0,
            needs_followup_rescan: false,
            pending_rename: None,
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn index(&self) -> &FileIndex {
        &self.index
    }

    #[must_use]
    pub fn index_mut(&mut self) -> &mut FileIndex {
        &mut self.index
    }

    #[must_use]
    pub const fn state(&self) -> DirectorySyncState {
        self.state
    }

    /// Returns `true` only when the index is completely in sync (never `true` after an overflow
    /// before reconciliation completes).
    #[must_use]
    pub const fn is_current(&self) -> bool {
        matches!(self.state, DirectorySyncState::InSync)
    }

    #[must_use]
    pub const fn overflow_count(&self) -> usize {
        self.overflow_count
    }

    #[must_use]
    pub const fn reconciliation_count(&self) -> usize {
        self.reconciliation_count
    }

    /// Recommended watcher buffer size (doubles up to 4 MiB after repeated overflows).
    #[must_use]
    pub const fn recommended_watcher_buffer_bytes(&self) -> usize {
        self.watcher_buffer_bytes
    }

    /// Applies a directory watch event incrementally when possible (`Added`, `Removed`, `Renamed*`),
    /// avoiding full re-crawls on routine filesystem activity. Falls back to `on_watch_event`
    /// (`ScheduleRescan`) on `Overflow`, `Error`, or if incremental resolution fails.
    pub fn apply_watch_event_incremental(
        &mut self,
        root: &Path,
        event: DirectoryWatchEvent,
        provider: &dyn MetadataProvider,
    ) -> WatchAction {
        if matches!(event.kind, WatchEventKind::Overflow | WatchEventKind::Error) {
            self.pending_rename = None;
            return self.on_watch_event(event);
        }
        if self.state == DirectorySyncState::Reconciling {
            self.needs_followup_rescan = true;
            return WatchAction::None;
        }
        if self
            .index
            .apply_directory_watch_event(root, &event, provider, &mut self.pending_rename)
        {
            WatchAction::None
        } else {
            self.on_watch_event(event)
        }
    }

    /// Feeds a live watch event from [`kanso_win32::DirectoryWatcher`].
    pub fn on_watch_event(&mut self, event: DirectoryWatchEvent) -> WatchAction {
        match event.kind {
            WatchEventKind::Overflow => {
                self.overflow_count += 1;
                // Grow recommended buffer size (capped at 4 MiB) and request a watcher restart
                // whenever the buffer actually expanded so callers apply the larger ring buffer.
                let prev_bytes = self.watcher_buffer_bytes;
                self.watcher_buffer_bytes = (self.watcher_buffer_bytes * 2).min(4 * 1024 * 1024);
                let grew = self.watcher_buffer_bytes > prev_bytes;
                if self.state == DirectorySyncState::Reconciling {
                    self.needs_followup_rescan = true;
                } else {
                    self.state = DirectorySyncState::NeedsRescan;
                }
                WatchAction::ScheduleRescan {
                    restart_watcher: grew,
                }
            }
            WatchEventKind::Error => {
                if self.state == DirectorySyncState::Reconciling {
                    self.needs_followup_rescan = true;
                } else {
                    self.state = DirectorySyncState::NeedsRescan;
                }
                WatchAction::ScheduleRescan {
                    restart_watcher: true,
                }
            }
            _ => {
                if self.state == DirectorySyncState::Reconciling {
                    self.needs_followup_rescan = true;
                    WatchAction::None
                } else {
                    // Incremental directory-watch mutation requires rescan/reconciliation for full accuracy.
                    self.state = DirectorySyncState::NeedsRescan;
                    WatchAction::ScheduleRescan {
                        restart_watcher: false,
                    }
                }
            }
        }
    }

    /// Transitions into [`DirectorySyncState::Reconciling`] explicitly (useful when running the
    /// crawl on a background thread while continuing to track overlapping watch events).
    pub fn begin_reconciliation(&mut self) {
        self.state = DirectorySyncState::Reconciling;
        self.needs_followup_rescan = false;
    }

    /// Aborts an in-flight reconciliation after an error or cancellation so the controller never
    /// sticks in [`DirectorySyncState::Reconciling`].
    pub fn abort_reconciliation(&mut self) {
        self.state = DirectorySyncState::NeedsRescan;
        self.needs_followup_rescan = false;
    }

    /// Returns `true` when the controller has invalidated its watched scope and requires rescan.
    #[must_use]
    pub const fn needs_rescan(&self) -> bool {
        matches!(self.state, DirectorySyncState::NeedsRescan)
    }

    /// Commits a freshly crawled `(FileIndex, IndexBuildInfo)` produced during reconciliation.
    ///
    /// If another overflow or mutating event arrived while reconciliation was in flight, keeps the
    /// controller in [`DirectorySyncState::NeedsRescan`] so the caller runs a follow-up pass.
    pub fn finish_reconciliation(&mut self, fresh_index: FileIndex, info: &IndexBuildInfo) {
        self.index = fresh_index;
        self.reconciliation_count += 1;
        if self.needs_followup_rescan {
            self.needs_followup_rescan = false;
            self.state = DirectorySyncState::NeedsRescan;
        } else if info
            .crawl_diagnostics
            .as_ref()
            .is_none_or(|d| d.completeness() == CrawlCompleteness::Complete)
        {
            self.state = DirectorySyncState::InSync;
        } else {
            self.state = DirectorySyncState::Partial;
        }
    }

    /// Synchronously reconciles the index against `self.root`, resetting state to
    /// [`DirectorySyncState::NeedsRescan`] if the crawl fails so the controller never sticks in
    /// [`DirectorySyncState::Reconciling`].
    pub fn reconcile_now(
        &mut self,
        threads: Option<usize>,
    ) -> Result<IndexBuildInfo, IndexerError> {
        const MAX_PASSES: usize = 4;
        let mut last_info = None;
        for _ in 0..MAX_PASSES {
            self.begin_reconciliation();
            match index_directory(&self.root, threads) {
                Ok((fresh, info)) => {
                    self.finish_reconciliation(fresh, &info);
                    last_info = Some(info);
                    if self.state != DirectorySyncState::NeedsRescan {
                        break;
                    }
                }
                Err(err) => {
                    self.state = DirectorySyncState::NeedsRescan;
                    self.needs_followup_rescan = false;
                    return Err(err);
                }
            }
        }
        Ok(last_info.expect("at least one reconciliation pass executes"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{SearchMode, SearchSession, SortOrder};
    use std::fs;

    #[test]
    fn forced_overflow_invalidates_scope_and_reconciles_index_to_filesystem() {
        let dir = std::env::temp_dir().join(format!(
            "kanso_reconcile_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("keep.txt"), "hello").unwrap();
        fs::write(dir.join("sub").join("delete_me.txt"), "bye").unwrap();

        let (mut ctrl, info) = DirectorySyncController::build(dir.clone(), Some(2)).unwrap();
        assert!(info.is_complete);
        assert!(ctrl.is_current());

        // Mutate filesystem while simulating a watcher ring-buffer overflow
        fs::remove_file(dir.join("sub").join("delete_me.txt")).unwrap();
        fs::write(
            dir.join("sub").join("created_during_overflow.rs"),
            "fn ok() {}",
        )
        .unwrap();

        let action = ctrl.on_watch_event(DirectoryWatchEvent {
            kind: WatchEventKind::Overflow,
            rel_path: String::new(),
        });
        assert_eq!(
            action,
            WatchAction::ScheduleRescan {
                restart_watcher: true
            }
        );
        // Must NOT report index as current before reconciliation completes!
        assert!(!ctrl.is_current());
        assert_eq!(ctrl.state(), DirectorySyncState::NeedsRescan);
        assert_eq!(ctrl.overflow_count(), 1);
        assert!(ctrl.recommended_watcher_buffer_bytes() > DEFAULT_WATCHER_BUFFER_BYTES);

        // Simulate an overlapping event arriving mid-reconciliation -> stays NeedsRescan until drained
        ctrl.begin_reconciliation();
        assert_eq!(ctrl.state(), DirectorySyncState::Reconciling);
        assert!(!ctrl.is_current());
        let _ = ctrl.on_watch_event(DirectoryWatchEvent {
            kind: WatchEventKind::Added,
            rel_path: "sub\\created_during_overflow.rs".to_owned(),
        });
        let (mid_idx, mid_info) = index_directory(&dir, Some(2)).unwrap();
        ctrl.finish_reconciliation(mid_idx, &mid_info);
        assert_eq!(
            ctrl.state(),
            DirectorySyncState::NeedsRescan,
            "overlapping event during reconciliation must require follow-up pass"
        );

        // Clean reconciliation returns to InSync and matches exact filesystem contents
        ctrl.reconcile_now(Some(2)).unwrap();
        assert!(ctrl.is_current());
        assert_eq!(ctrl.state(), DirectorySyncState::InSync);

        let mut session = SearchSession::new();
        let created = session.search(
            ctrl.index(),
            "created_during_overflow",
            SearchMode::Substring,
            SortOrder::Relevance,
            10,
            None,
        );
        assert_eq!(created.total_matches, 1);

        let deleted = session.search(
            ctrl.index(),
            "delete_me",
            SearchMode::Substring,
            SortOrder::Relevance,
            10,
            None,
        );
        assert_eq!(deleted.total_matches, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_now_resets_state_to_needs_rescan_when_directory_fails() {
        let dir = std::env::temp_dir().join(format!("kanso_reconcile_err_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("seed.txt"), "ok").unwrap();

        let (mut ctrl, _) = DirectorySyncController::build(dir.clone(), Some(1)).unwrap();
        assert_eq!(ctrl.state(), DirectorySyncState::InSync);

        // Remove the directory so reconcile_now fails with RootNotFound.
        fs::remove_dir_all(&dir).unwrap();
        assert!(ctrl.reconcile_now(Some(1)).is_err());
        assert_eq!(
            ctrl.state(),
            DirectorySyncState::NeedsRescan,
            "failed reconcile_now must reset state to NeedsRescan instead of sticking in Reconciling"
        );

        ctrl.begin_reconciliation();
        assert_eq!(ctrl.state(), DirectorySyncState::Reconciling);
        ctrl.abort_reconciliation();
        assert!(ctrl.needs_rescan());
        assert_eq!(ctrl.state(), DirectorySyncState::NeedsRescan);
    }

    #[test]
    fn issue131_incremental_watch_updates_add_rename_delete_without_rescan() {
        let dir = std::env::temp_dir().join(format!(
            "kanso_inc_watch_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("old.txt"), "hello").unwrap();

        let (mut ctrl, _) = DirectorySyncController::build(dir.clone(), Some(1)).unwrap();
        let prov = crate::store::FsMetadataProvider;

        // 1. Add file
        fs::write(dir.join("sub").join("new.rs"), "fn main() {}").unwrap();
        let act = ctrl.apply_watch_event_incremental(
            &dir,
            DirectoryWatchEvent {
                kind: WatchEventKind::Added,
                rel_path: r"sub\new.rs".to_owned(),
            },
            &prov,
        );
        assert_eq!(act, WatchAction::None);
        assert!(ctrl.is_current());

        let mut session = SearchSession::with_workers(1);
        assert_eq!(
            session
                .search(
                    ctrl.index(),
                    "new.rs",
                    SearchMode::Substring,
                    SortOrder::Relevance,
                    5,
                    None
                )
                .total_matches,
            1
        );

        // 2. Rename directory in place (preserves child paths!)
        fs::rename(dir.join("sub"), dir.join("renamed_sub")).unwrap();
        assert_eq!(
            ctrl.apply_watch_event_incremental(
                &dir,
                DirectoryWatchEvent {
                    kind: WatchEventKind::RenamedOld,
                    rel_path: "sub".to_owned(),
                },
                &prov,
            ),
            WatchAction::None
        );
        assert_eq!(
            ctrl.apply_watch_event_incremental(
                &dir,
                DirectoryWatchEvent {
                    kind: WatchEventKind::RenamedNew,
                    rel_path: "renamed_sub".to_owned(),
                },
                &prov,
            ),
            WatchAction::None
        );
        let found = session.search(
            ctrl.index(),
            "new.rs",
            SearchMode::Substring,
            SortOrder::Relevance,
            5,
            None,
        );
        assert_eq!(found.total_matches, 1);
        assert!(found.results[0].full_path.contains("renamed_sub"));

        // 3. Remove file
        fs::remove_file(dir.join("renamed_sub").join("old.txt")).unwrap();
        assert_eq!(
            ctrl.apply_watch_event_incremental(
                &dir,
                DirectoryWatchEvent {
                    kind: WatchEventKind::Removed,
                    rel_path: r"renamed_sub\old.txt".to_owned(),
                },
                &prov,
            ),
            WatchAction::None
        );
        assert_eq!(
            session
                .search(
                    ctrl.index(),
                    "old.txt",
                    SearchMode::Substring,
                    SortOrder::Relevance,
                    5,
                    None
                )
                .total_matches,
            0
        );

        // 4. Overflow still forces rescan
        let ov = ctrl.apply_watch_event_incremental(
            &dir,
            DirectoryWatchEvent {
                kind: WatchEventKind::Overflow,
                rel_path: String::new(),
            },
            &prov,
        );
        assert!(matches!(ov, WatchAction::ScheduleRescan { .. }));
        assert!(!ctrl.is_current());

        let _ = fs::remove_dir_all(&dir);
    }
}

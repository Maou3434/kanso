//! Zero-registry Windows desktop shell backend for **Kanso**.
//!
//! Provides pure in-memory Win32 APIs for:
//! - [`shell`]: hiding/restoring the native Windows taskbar & reserving work area (`SPIF_SENDCHANGE` only)
//! - [`windows`]: live window enumeration (`EnumWindows` + `DWMWA_CLOAKED`), pinned `.lnk` discovery, & `64×64` high-res `RGBA` icon extraction
//! - [`backdrop`]: live desktop background strip capture (`GetDC` + `StretchBlt(HALFTONE)`) for real Liquid Glass
//! - [`actions`]: window focus/minimize/close, `.lnk` launch, and native Windows Start/Search/TaskView/QuickSettings triggers
//! - [`telemetry`]: real-time CPU, RAM, Battery, Clock, and Date sampling

pub mod actions;
pub mod audio;
pub mod backdrop;
#[cfg(feature = "mft")]
pub mod fs_crawl;
pub mod hotkeys;
pub mod media;
#[cfg(feature = "mft")]
pub mod mft;
pub mod process_metrics;
pub mod shell;
pub mod telemetry;
pub mod windows;

pub use audio::{MasterAudioState, read_master_audio_state, set_master_volume_scalar};
pub use backdrop::{DesktopStripCapturer, bgra_has_non_black};
#[cfg(feature = "mft")]
pub use fs_crawl::{
    CompactCrawledEntry, CompactCrawledTree, CrawlCompleteness, CrawlDiagnostics, CrawlError,
    CrawlSkipReason, CrawlSkipSample, CrawledEntry, CrawledTree, DEFAULT_WATCHER_BUFFER_BYTES,
    DirectoryWatchEvent, DirectoryWatcher, MAX_WATCHER_BUFFER_BYTES, MIN_WATCHER_BUFFER_BYTES,
    MultiDirectoryWatcher, WatchEventKind, WatcherError, crawl_directory_compact_cancellable,
    crawl_directory_parallel, crawl_directory_parallel_cancellable,
};
pub use hotkeys::{
    HotkeyError, VK_NOTCH_TOGGLE, VK_SEARCH_TOGGLE, WinNumberHotkey, is_hook_active,
    map_vk_to_taskbar_slot, set_notch_toggle_handler, set_search_toggle_handler,
    start_win_number_hook, stop_win_number_hook, try_start_win_number_hook,
};
pub use media::{MediaCommand, MediaSessionPoller, MediaSnapshot, friendly_media_app_name};
#[cfg(feature = "mft")]
pub use mft::{
    DEFAULT_MAX_USN_POLL_EVENTS, MftError, MftRecordParseOutcome, MftScanBackend,
    MftScanDiagnostics, MftScanResult, MftStreamMeta, MftStreamRecord, NTFS_ROOT_RECORD_ID,
    RECORD_FLAG_HIDDEN, RECORD_FLAG_IS_DIR, RECORD_FLAG_REPARSE, RECORD_FLAG_SYSTEM, RawFileRecord,
    ScanCompleteness, UsnChangeEvent, UsnChangeKind, UsnJournalCheckpoint, UsnPollBatch,
    UsnPollError, VolumeInfo, apply_usa_fixup, enumerate_local_volumes, parse_data_runlist,
    parse_data_runlist_checked, parse_mft_record, parse_mft_record_checked, poll_usn_journal,
    poll_usn_journal_bounded, poll_usn_journal_lossless, query_usn_journal,
    scan_mft_extent_buffers, scan_volume_raw_mft, scan_volume_raw_mft_streaming,
    scan_volume_raw_mft_with_diagnostics, scan_volume_usn_enum,
    validate_usn_checkpoint_against_live,
};
pub use process_metrics::{
    CpuMemMeasurement, ProcessResourceSnapshot, ResourceTimer, is_process_elevated,
    logical_cpu_count, sample_process_resources, trim_process_working_set,
};
pub use shell::{
    DisplayTopologyChange, MonitorDescriptor, MonitorGeometry, ShellError,
    compute_reserved_work_area, compute_taskbar_rect_for_monitor, compute_work_area_for_monitor,
    cursor_position_px, diff_display_topologies, enumerate_monitors, foreground_window_id,
    hide_native_taskbar, init_dpi_awareness, install_emergency_restore_hooks,
    is_shell_flyout_exe_stem, is_windows_shell_flyout_open, keep_native_taskbar_hidden,
    primary_monitor_geometry, reserve_work_area, resolve_primary_monitor,
    restore_native_taskbar_if_modified, restore_native_taskbar_now, restore_work_area,
    restore_work_area_if_modified, try_expand_work_area_to_full_monitor, try_hide_native_taskbar,
    try_reserve_work_area,
};
pub use telemetry::{SystemMetricsSnapshot, SystemTelemetrySampler};
pub use windows::{
    DesktopWindow, ICON_EXPORT_SIZE, PinnedShortcut, discover_pinned_shortcuts,
    downsample_rgba_box, enumerate_taskbar_windows, enumerate_taskbar_windows_excluding,
    extract_app_icon_rgba, extract_file_icon_rgba, extract_window_icon_rgba, init_com_apartment,
    init_com_mta, is_dos_short_stem, is_generic_host_stem, is_windows_apps_exe,
};

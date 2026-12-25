//! Ultra-compact Structure-of-Arrays (SoA) file index arena.
//!
//! Splits **hot** search columns (`name_lower_slab`, `name_spans`, `sig_masks`) from **warm/cold**
//! metadata (`parents`, `sizes`, `mtimes`, `flags`, `orig_refs`) with zero per-file heap
//! allocations and lazy path reconstruction only for top-K displayed results.
//!
//! Coherence state modeling (`VolumeSyncState` — never silently pretending an incomplete or
//! desynchronized index is in sync) is inspired by `mustafaahci/goz` (MIT).

use crate::error::{IndexerError, PathResolveError};
use crate::signature::compute_signature;
use kanso_win32::{
    CompactCrawledTree, CrawledTree, DirectoryWatchEvent, MftScanBackend, MftScanResult,
    MftStreamMeta, MftStreamRecord, NTFS_ROOT_RECORD_ID, RECORD_FLAG_HIDDEN, RECORD_FLAG_IS_DIR,
    RECORD_FLAG_REPARSE, RECORD_FLAG_SYSTEM, RawFileRecord, ScanCompleteness, UsnChangeEvent,
    UsnChangeKind, UsnJournalCheckpoint, WatchEventKind,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::mem::size_of;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

static NEXT_INDEX_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_index_id() -> u64 {
    NEXT_INDEX_ID.fetch_add(1, Ordering::Relaxed)
}

/// Saved root path key for matching paired `RenamedOld` -> `RenamedNew` watch events.
pub type PathBufKey = String;

/// Sentinel parent slot for a volume or directory root entry.
pub const ROOT_PARENT: u32 = u32::MAX;

/// Maximum number of entries representable in a `FileIndex` (`u32::MAX` is reserved for `ROOT_PARENT`).
pub const MAX_SLOT_COUNT: usize = u32::MAX as usize;

pub const FLAG_IS_DIR: u16 = RECORD_FLAG_IS_DIR;
pub const FLAG_HIDDEN: u16 = RECORD_FLAG_HIDDEN;
pub const FLAG_SYSTEM: u16 = RECORD_FLAG_SYSTEM;
pub const FLAG_REPARSE: u16 = RECORD_FLAG_REPARSE;
pub const FLAG_TOMBSTONE: u16 = 1 << 4;
pub const FLAG_MIXED_CASE: u16 = 1 << 5;
/// Entry metadata (`size`, `mtime`, or attributes) was invalidated by a USN event and has not
/// yet been refreshed from the filesystem.
pub const FLAG_METADATA_STALE: u16 = 1 << 6;

/// Mask of all defined `FileIndex` entry flag bits (used for strict snapshot validation).
pub const ALL_KNOWN_FLAGS: u16 = FLAG_IS_DIR
    | FLAG_HIDDEN
    | FLAG_SYSTEM
    | FLAG_REPARSE
    | FLAG_TOMBSTONE
    | FLAG_MIXED_CASE
    | FLAG_METADATA_STALE;

/// USN reason bit constants used to recognize metadata-invalidating `Other` events.
const USN_REASON_DATA_OVERWRITE: u32 = 0x0000_0001;
const USN_REASON_DATA_EXTEND: u32 = 0x0000_0002;
const USN_REASON_DATA_TRUNCATION: u32 = 0x0000_0004;
const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
const USN_REASON_BASIC_INFO_CHANGE: u32 = 0x0000_8000;
const USN_REASON_HARD_LINK_CHANGE: u32 = 0x0001_0000;

/// Explicit synchronization / coherence state of an indexed volume.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VolumeSyncState {
    /// Complete scan + valid MFT mappings + journal checkpoint aligned.
    #[default]
    InSync = 0,
    /// Incremental sync cannot be trusted (missing MFT mappings, journal wrapped/recreated,
    /// or watcher overflowed) — a full rescan is required before advancing checkpoints.
    NeedsRescan = 1,
    /// Scan returned usable entries but was partial (e.g. skipped/corrupt records or fallback).
    Partial = 2,
    /// Volume has no active USN journal or is not tracked incrementally.
    Offline = 3,
}

impl VolumeSyncState {
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::InSync),
            1 => Some(Self::NeedsRescan),
            2 => Some(Self::Partial),
            3 => Some(Self::Offline),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Packed 8-byte hot slice descriptor into `name_lower_slab` + interned extension ID.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NameSpan {
    pub offset: u32,
    pub len: u16,
    pub ext_id: u16,
}

/// Sparse 12-byte original-case descriptor stored only for filenames containing uppercase ASCII.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrigNameRef {
    pub slot: u32,
    pub offset: u32,
    pub len: u16,
    pub _pad: u16,
}

/// Volume tracking metadata (used for USN Journal delta sync and mmap snapshot validation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedVolumeMeta {
    pub drive_letter: char,
    pub root_slot: u32,
    pub journal_id: u64,
    pub first_usn: i64,
    pub last_usn: i64,
    pub sync_state: VolumeSyncState,
}

/// Fresh filesystem metadata fetched when a USN event creates or modifies an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryMetadata {
    pub size: u64,
    pub mtime_unix_secs: u32,
    pub flags: Option<u16>,
}

/// Abstraction for refreshing entry metadata (size, mtime, attributes) from the filesystem or tests.
pub trait MetadataProvider {
    fn fetch_metadata(&self, full_path: &str) -> Result<EntryMetadata, std::io::Error>;
}

/// Production [`MetadataProvider`] backed by `std::fs::symlink_metadata` (never follows symlinks).
#[derive(Clone, Copy, Debug, Default)]
pub struct FsMetadataProvider;

impl MetadataProvider for FsMetadataProvider {
    fn fetch_metadata(&self, full_path: &str) -> Result<EntryMetadata, std::io::Error> {
        let meta = std::fs::symlink_metadata(full_path)?;
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { meta.len() };
        let mtime_unix_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs().min(u64::from(u32::MAX)) as u32);
        let flags = {
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
                const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
                const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
                let attrs = meta.file_attributes();
                let mut f = 0u16;
                if is_dir || (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                    f |= FLAG_IS_DIR;
                }
                if (attrs & FILE_ATTRIBUTE_HIDDEN) != 0 {
                    f |= FLAG_HIDDEN;
                }
                if (attrs & FILE_ATTRIBUTE_SYSTEM) != 0 {
                    f |= FLAG_SYSTEM;
                }
                if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    f |= FLAG_REPARSE;
                }
                Some(f)
            }
            #[cfg(not(target_os = "windows"))]
            {
                let mut f = 0u16;
                if is_dir {
                    f |= FLAG_IS_DIR;
                }
                if meta.file_type().is_symlink() {
                    f |= FLAG_REPARSE;
                }
                Some(f)
            }
        };
        Ok(EntryMetadata {
            size,
            mtime_unix_secs,
            flags,
        })
    }
}

/// Diagnostic summary returned after applying a batch of USN change events.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsnApplyReport {
    pub applied_events: usize,
    pub skipped_already_committed: usize,
    pub queued_orphans: usize,
    pub resolved_orphans: usize,
    pub metadata_refreshed: usize,
    pub metadata_refresh_failures: usize,
}

/// Diagnostic summary returned by [`FileIndex::refresh_stale_metadata`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetadataRefreshReport {
    pub refreshed: usize,
    pub failed: usize,
    pub remaining_stale: usize,
}

/// Saved state from a `RenameOld` USN record awaiting its paired `RenameNew` record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingRename {
    pub old_slot: u32,
    pub size: u64,
    pub mtime: u32,
    pub was_stale: bool,
    pub is_dir: bool,
    pub is_primary: bool,
}

/// Exact in-memory byte accounting of all SoA slabs and lookup tables.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct IndexMemoryBreakdown {
    pub entry_count: usize,
    pub live_count: usize,
    pub dir_count: usize,
    pub hot_bytes: usize,
    pub cold_bytes: usize,
    pub orig_bytes: usize,
    pub lookup_bytes: usize,
    pub total_bytes: usize,
    pub bytes_per_entry: f64,
}

/// Interned lowercase file extensions (`0` = no extension).
#[derive(Clone, Debug)]
pub struct ExtensionInterner {
    pub(crate) names: Vec<String>,
    pub(crate) map: FxHashMap<String, u16>,
}

impl Default for ExtensionInterner {
    fn default() -> Self {
        Self {
            names: vec![String::new()],
            map: FxHashMap::default(),
        }
    }
}

impl ExtensionInterner {
    /// Interns a lowercased extension (without leading `.`), returning `0` if empty or table full.
    pub fn intern(&mut self, ext_lower: &str) -> u16 {
        if ext_lower.is_empty() {
            return 0;
        }
        if let Some(&id) = self.map.get(ext_lower) {
            return id;
        }
        if self.names.len() >= u16::MAX as usize {
            return 0;
        }
        let id = self.names.len() as u16;
        let owned = ext_lower.to_owned();
        self.names.push(owned.clone());
        self.map.insert(owned, id);
        id
    }

    /// Looks up an existing lowercased extension ID (`0` if never seen).
    #[must_use]
    pub fn lookup(&self, ext_lower: &str) -> Option<u16> {
        if ext_lower.is_empty() {
            Some(0)
        } else {
            self.map.get(ext_lower).copied()
        }
    }

    /// Read-only view of interned extension strings (`index == ext_id`).
    #[must_use]
    pub fn names(&self) -> &[String] {
        &self.names
    }

    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        let vec_bytes = self.names.capacity() * size_of::<String>()
            + self.names.iter().map(String::capacity).sum::<usize>();
        let map_bytes = self.map.capacity() * (size_of::<String>() + size_of::<u16>() + 8)
            + self.map.keys().map(String::capacity).sum::<usize>();
        vec_bytes + map_bytes
    }
}

/// Checked conversion of an entry count into a `u32` slot index (`ROOT_PARENT == u32::MAX` reserved).
pub fn checked_slot_index(current_len: usize) -> Result<u32, IndexerError> {
    if current_len >= ROOT_PARENT as usize {
        return Err(IndexerError::CapacityExceeded {
            field: "slot_index",
            value: current_len,
            max: (ROOT_PARENT - 1) as usize,
        });
    }
    u32::try_from(current_len).map_err(|_| IndexerError::CapacityExceeded {
        field: "slot_index",
        value: current_len,
        max: (ROOT_PARENT - 1) as usize,
    })
}

/// Checked conversion of a slab start offset (`current_len`) verifying `current_len + add_bytes`
/// fits within `u32::MAX`.
pub fn checked_slab_offset(current_len: usize, add_bytes: usize) -> Result<u32, IndexerError> {
    let end = current_len
        .checked_add(add_bytes)
        .ok_or(IndexerError::CapacityExceeded {
            field: "name_slab_offset",
            value: usize::MAX,
            max: u32::MAX as usize,
        })?;
    if end > u32::MAX as usize {
        return Err(IndexerError::CapacityExceeded {
            field: "name_slab_offset",
            value: end,
            max: u32::MAX as usize,
        });
    }
    u32::try_from(current_len).map_err(|_| IndexerError::CapacityExceeded {
        field: "name_slab_offset",
        value: current_len,
        max: u32::MAX as usize,
    })
}

/// Checked conversion of a filename byte length into `u16` (never silently clipping/wrapping).
pub fn checked_name_len(byte_len: usize) -> Result<u16, IndexerError> {
    u16::try_from(byte_len).map_err(|_| IndexerError::CapacityExceeded {
        field: "name_byte_len",
        value: byte_len,
        max: u16::MAX as usize,
    })
}

/// Extracts the lowercased extension slice from a lowercased filename (`is_dir` -> `""`).
#[inline]
#[must_use]
pub fn extract_extension_lower(lower_name: &str, is_dir: bool) -> &str {
    if is_dir {
        return "";
    }
    match lower_name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < lower_name.len() => {
            let ext = &lower_name[dot + 1..];
            if ext.len() <= 16 { ext } else { "" }
        }
        _ => "",
    }
}

/// Sentinel stored in `sizes_u32` when the entry's full 64-bit size lives in `large_sizes`.
pub(crate) const LARGE_SIZE_SENTINEL: u32 = u32::MAX;

/// Compact sorted-array + delta-map replacement for `FxHashMap<u64, u32>`.
///
/// Stores bulk NTFS `file_id -> slot` mappings at **12 bytes/entry** (vs ~24–32 B/entry for a
/// power-of-two SwissTable) while preserving O(1) incremental USN mutations in `delta`.
#[derive(Clone, Debug, Default)]
pub(crate) struct MftSlotTable {
    sorted_fids: Vec<u64>,
    sorted_slots: Vec<u32>,
    delta: FxHashMap<u64, Option<u32>>,
    live_len: usize,
}

impl MftSlotTable {
    pub(crate) fn from_sorted_vecs(sorted_fids: Vec<u64>, sorted_slots: Vec<u32>) -> Self {
        let len = sorted_fids.len();
        debug_assert_eq!(len, sorted_slots.len());
        Self {
            sorted_fids,
            sorted_slots,
            delta: FxHashMap::default(),
            live_len: len,
        }
    }

    pub(crate) fn from_pairs(mut pairs: Vec<(u64, u32)>) -> Self {
        pairs.sort_unstable_by_key(|&(fid, _)| fid);
        pairs.dedup_by_key(|p| p.0);
        let mut sorted_fids = Vec::with_capacity(pairs.len());
        let mut sorted_slots = Vec::with_capacity(pairs.len());
        for (fid, slot) in pairs {
            sorted_fids.push(fid);
            sorted_slots.push(slot);
        }
        Self::from_sorted_vecs(sorted_fids, sorted_slots)
    }

    #[inline]
    pub(crate) fn get(&self, fid: &u64) -> Option<&u32> {
        if !self.delta.is_empty()
            && let Some(entry) = self.delta.get(fid)
        {
            return entry.as_ref();
        }
        self.sorted_fids
            .binary_search(fid)
            .ok()
            .map(|idx| &self.sorted_slots[idx])
    }

    #[inline]
    pub(crate) fn contains_key(&self, fid: &u64) -> bool {
        self.get(fid).is_some()
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.live_len == 0
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.live_len
    }

    pub(crate) fn insert(&mut self, fid: u64, slot: u32) -> Option<u32> {
        let prev = self.get(&fid).copied();
        if prev.is_none() {
            self.live_len += 1;
        }
        if let Ok(idx) = self.sorted_fids.binary_search(&fid) {
            self.sorted_slots[idx] = slot;
            self.delta.remove(&fid);
        } else {
            self.delta.insert(fid, Some(slot));
        }
        prev
    }

    pub(crate) fn remove(&mut self, fid: &u64) -> Option<u32> {
        let prev = self.get(fid).copied()?;
        self.live_len = self.live_len.saturating_sub(1);
        if self.sorted_fids.binary_search(fid).is_ok() {
            self.delta.insert(*fid, None);
        } else {
            self.delta.remove(fid);
        }
        Some(prev)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        let base = self
            .sorted_fids
            .iter()
            .copied()
            .zip(self.sorted_slots.iter().copied())
            .filter(move |(fid, _)| !self.delta.contains_key(fid));
        let added = self
            .delta
            .iter()
            .filter_map(|(&fid, &opt)| opt.map(|slot| (fid, slot)));
        base.chain(added)
    }

    pub(crate) fn for_each_slot(&self, mut f: impl FnMut(u64, u32)) {
        for (fid, slot) in self.iter() {
            f(fid, slot);
        }
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        self.sorted_fids.shrink_to_fit();
        self.sorted_slots.shrink_to_fit();
        self.delta.shrink_to_fit();
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.sorted_fids.capacity() * size_of::<u64>()
            + self.sorted_slots.capacity() * size_of::<u32>()
            + self.delta.capacity() * (size_of::<u64>() + size_of::<Option<u32>>() + 8)
    }
}

/// Cache-friendly Structure-of-Arrays (SoA) file index with encapsulated invariants.
#[derive(Debug)]
pub struct FileIndex {
    // Hot search arrays (16 B + variable name bytes per file, no trailing NUL byte)
    pub(crate) name_lower_slab: Vec<u8>,
    pub(crate) name_spans: Vec<NameSpan>,
    pub(crate) sig_masks: Vec<u64>,

    // Tree & cold metadata arrays (13 B/entry + sparse >=4 GiB overflow)
    pub(crate) parents: Vec<u32>,
    pub(crate) sizes_u32: Vec<u32>,
    pub(crate) large_sizes: FxHashMap<u32, u64>,
    pub(crate) mtimes: Vec<u32>,
    pub(crate) flags: Vec<u8>,

    // Inline ASCII case bitmasks (for mixed-case ASCII names <= 64 bytes; zero orig-slab bytes!)
    pub(crate) ascii_case_slots: Vec<u32>,
    pub(crate) ascii_case_masks: Vec<u64>,

    // Sparse original-case strings (only for non-ASCII or >64-byte mixed-case entries)
    pub(crate) orig_refs: Vec<OrigNameRef>,
    pub(crate) name_orig_slab: Vec<u8>,

    pub(crate) ext_table: ExtensionInterner,
    pub(crate) volumes: Vec<IndexedVolumeMeta>,
    pub(crate) mft_to_slot: Vec<MftSlotTable>,
    /// Sparse overflow table tracking additional slots for multi-hard-link NTFS `file_id`s
    /// (zero extra memory spent on single-link files).
    pub(crate) mft_extra_slots: Vec<FxHashMap<u64, Vec<u32>>>,
    pub(crate) pending_renames: Vec<FxHashMap<u64, PendingRename>>,
    pub(crate) pending_orphans: Vec<Vec<UsnChangeEvent>>,
    /// Remembers a volume's sync state before pending orphans forced it to `Partial`,
    /// so draining orphans never promotes a scan-level `Partial` volume to `InSync`.
    pub(crate) pre_orphan_sync_state: Vec<Option<VolumeSyncState>>,
    pub(crate) index_id: u64,
    pub(crate) version: u64,
    pub(crate) tombstone_count: usize,
    pub(crate) stale_metadata_count: usize,
}

impl Clone for FileIndex {
    fn clone(&self) -> Self {
        Self {
            name_lower_slab: self.name_lower_slab.clone(),
            name_spans: self.name_spans.clone(),
            sig_masks: self.sig_masks.clone(),
            parents: self.parents.clone(),
            sizes_u32: self.sizes_u32.clone(),
            large_sizes: self.large_sizes.clone(),
            mtimes: self.mtimes.clone(),
            flags: self.flags.clone(),
            ascii_case_slots: self.ascii_case_slots.clone(),
            ascii_case_masks: self.ascii_case_masks.clone(),
            orig_refs: self.orig_refs.clone(),
            name_orig_slab: self.name_orig_slab.clone(),
            ext_table: self.ext_table.clone(),
            volumes: self.volumes.clone(),
            mft_to_slot: self.mft_to_slot.clone(),
            mft_extra_slots: self.mft_extra_slots.clone(),
            pending_renames: self.pending_renames.clone(),
            pending_orphans: self.pending_orphans.clone(),
            pre_orphan_sync_state: self.pre_orphan_sync_state.clone(),
            index_id: next_index_id(),
            version: self.version,
            tombstone_count: self.tombstone_count,
            stale_metadata_count: self.stale_metadata_count,
        }
    }
}

impl Default for FileIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl FileIndex {
    #[must_use]
    pub fn new() -> Self {
        Self {
            name_lower_slab: Vec::new(),
            name_spans: Vec::new(),
            sig_masks: Vec::new(),
            parents: Vec::new(),
            sizes_u32: Vec::new(),
            large_sizes: FxHashMap::default(),
            mtimes: Vec::new(),
            flags: Vec::new(),
            ascii_case_slots: Vec::new(),
            ascii_case_masks: Vec::new(),
            orig_refs: Vec::new(),
            name_orig_slab: Vec::new(),
            ext_table: ExtensionInterner::default(),
            volumes: Vec::new(),
            mft_to_slot: Vec::new(),
            mft_extra_slots: Vec::new(),
            pending_renames: Vec::new(),
            pending_orphans: Vec::new(),
            pre_orphan_sync_state: Vec::new(),
            index_id: next_index_id(),
            version: 1,
            tombstone_count: 0,
            stale_metadata_count: 0,
        }
    }

    #[must_use]
    pub fn with_capacity(entries: usize, avg_name_len: usize) -> Self {
        Self {
            name_lower_slab: Vec::with_capacity(entries.saturating_mul(avg_name_len)),
            name_spans: Vec::with_capacity(entries),
            sig_masks: Vec::with_capacity(entries),
            parents: Vec::with_capacity(entries),
            sizes_u32: Vec::with_capacity(entries),
            large_sizes: FxHashMap::default(),
            mtimes: Vec::with_capacity(entries),
            flags: Vec::with_capacity(entries),
            ascii_case_slots: Vec::with_capacity(entries / 5),
            ascii_case_masks: Vec::with_capacity(entries / 5),
            orig_refs: Vec::new(),
            name_orig_slab: Vec::new(),
            ext_table: ExtensionInterner::default(),
            volumes: Vec::new(),
            mft_to_slot: Vec::new(),
            mft_extra_slots: Vec::new(),
            pending_renames: Vec::new(),
            pending_orphans: Vec::new(),
            pre_orphan_sync_state: Vec::new(),
            index_id: next_index_id(),
            version: 1,
            tombstone_count: 0,
            stale_metadata_count: 0,
        }
    }

    /// Reclaims unused geometric `Vec` spare capacity across all SoA slabs and lookup tables.
    pub fn shrink_to_fit(&mut self) {
        self.name_lower_slab.shrink_to_fit();
        self.name_spans.shrink_to_fit();
        self.sig_masks.shrink_to_fit();
        self.parents.shrink_to_fit();
        self.sizes_u32.shrink_to_fit();
        self.large_sizes.shrink_to_fit();
        self.mtimes.shrink_to_fit();
        self.flags.shrink_to_fit();
        self.ascii_case_slots.shrink_to_fit();
        self.ascii_case_masks.shrink_to_fit();
        self.orig_refs.shrink_to_fit();
        self.name_orig_slab.shrink_to_fit();
        self.ext_table.names.shrink_to_fit();
        self.ext_table.map.shrink_to_fit();
        self.volumes.shrink_to_fit();
        for t in &mut self.mft_to_slot {
            t.shrink_to_fit();
        }
        self.mft_to_slot.shrink_to_fit();
        for m in &mut self.mft_extra_slots {
            m.shrink_to_fit();
        }
        self.mft_extra_slots.shrink_to_fit();
        self.pending_renames.shrink_to_fit();
        self.pending_orphans.shrink_to_fit();
        self.pre_orphan_sync_state.shrink_to_fit();
    }

    /// Returns the ratio of allocated column/slab capacity to used bytes (`1.0` = zero waste).
    #[must_use]
    pub fn spare_capacity_ratio(&self) -> f64 {
        let cap = self.name_lower_slab.capacity()
            + self.name_spans.capacity() * size_of::<NameSpan>()
            + self.sig_masks.capacity() * size_of::<u64>()
            + self.parents.capacity() * size_of::<u32>()
            + self.sizes_u32.capacity() * size_of::<u32>()
            + self.mtimes.capacity() * size_of::<u32>()
            + self.flags.capacity() * size_of::<u8>()
            + self.ascii_case_slots.capacity() * size_of::<u32>()
            + self.ascii_case_masks.capacity() * size_of::<u64>()
            + self.orig_refs.capacity() * size_of::<OrigNameRef>()
            + self.name_orig_slab.capacity();
        let used = self.name_lower_slab.len()
            + self.name_spans.len() * size_of::<NameSpan>()
            + self.sig_masks.len() * size_of::<u64>()
            + self.parents.len() * size_of::<u32>()
            + self.sizes_u32.len() * size_of::<u32>()
            + self.mtimes.len() * size_of::<u32>()
            + self.flags.len() * size_of::<u8>()
            + self.ascii_case_slots.len() * size_of::<u32>()
            + self.ascii_case_masks.len() * size_of::<u64>()
            + self.orig_refs.len() * size_of::<OrigNameRef>()
            + self.name_orig_slab.len();
        if used == 0 {
            1.0
        } else {
            cap as f64 / used as f64
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn size_at(&self, idx: usize) -> u64 {
        let raw = self.sizes_u32[idx];
        if raw == LARGE_SIZE_SENTINEL {
            self.large_sizes
                .get(&(idx as u32))
                .copied()
                .unwrap_or(u64::from(raw))
        } else {
            u64::from(raw)
        }
    }

    #[inline]
    pub(crate) fn set_size_at(&mut self, idx: usize, size: u64) {
        if size >= u64::from(LARGE_SIZE_SENTINEL) {
            self.sizes_u32[idx] = LARGE_SIZE_SENTINEL;
            self.large_sizes.insert(idx as u32, size);
        } else {
            if self.sizes_u32[idx] == LARGE_SIZE_SENTINEL {
                self.large_sizes.remove(&(idx as u32));
            }
            self.sizes_u32[idx] = size as u32;
        }
    }

    #[inline]
    fn push_size(&mut self, slot: u32, size: u64) {
        if size >= u64::from(LARGE_SIZE_SENTINEL) {
            self.sizes_u32.push(LARGE_SIZE_SENTINEL);
            self.large_sizes.insert(slot, size);
        } else {
            self.sizes_u32.push(size as u32);
        }
    }

    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.name_spans.len()
    }

    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.name_spans.is_empty()
    }

    #[inline]
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.index_id
    }

    #[inline]
    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    #[inline]
    #[must_use]
    pub const fn tombstone_count(&self) -> usize {
        self.tombstone_count
    }

    #[inline]
    #[must_use]
    pub const fn stale_metadata_count(&self) -> usize {
        self.stale_metadata_count
    }

    #[inline]
    #[must_use]
    pub fn volumes(&self) -> &[IndexedVolumeMeta] {
        &self.volumes
    }

    #[inline]
    #[must_use]
    pub fn ext_table(&self) -> &ExtensionInterner {
        &self.ext_table
    }

    /// Returns whether `volume_idx` has a populated MFT file-ID-to-slot table suitable for
    /// incremental USN replay.
    #[must_use]
    pub fn has_mft_mappings(&self, volume_idx: usize) -> bool {
        self.mft_to_slot
            .get(volume_idx)
            .is_some_and(|m| !m.is_empty())
    }

    /// Returns the primary slot currently mapped to NTFS `file_id` on `volume_idx`, if known.
    #[must_use]
    pub fn slot_for_file_id(&self, volume_idx: usize, file_id: u64) -> Option<u32> {
        self.mft_to_slot.get(volume_idx)?.get(&file_id).copied()
    }

    /// Returns all slots (primary + any additional hard-link slots) mapped to NTFS `file_id`.
    #[must_use]
    pub fn slots_for_file_id(&self, volume_idx: usize, file_id: u64) -> Vec<u32> {
        let mut out = Vec::new();
        if let Some(primary) = self
            .mft_to_slot
            .get(volume_idx)
            .and_then(|m| m.get(&file_id))
            .copied()
        {
            out.push(primary);
        }
        if let Some(extra) = self
            .mft_extra_slots
            .get(volume_idx)
            .and_then(|m| m.get(&file_id))
        {
            out.extend_from_slice(extra);
        }
        out
    }

    /// Returns the number of queued USN events whose parent directory has not yet been resolved.
    #[must_use]
    pub fn unresolved_orphan_count(&self, volume_idx: usize) -> usize {
        self.pending_orphans.get(volume_idx).map_or(0, Vec::len)
    }

    /// Returns the explicit coherence state of `volume_idx`.
    #[must_use]
    pub fn volume_sync_state(&self, volume_idx: usize) -> Option<VolumeSyncState> {
        self.volumes.get(volume_idx).map(|v| v.sync_state)
    }

    #[inline]
    #[must_use]
    pub fn entry_flags(&self, slot: u32) -> Option<u16> {
        self.flags.get(slot as usize).copied().map(u16::from)
    }

    #[inline]
    #[must_use]
    pub fn entry_size(&self, slot: u32) -> Option<u64> {
        let idx = slot as usize;
        if idx >= self.sizes_u32.len() {
            return None;
        }
        Some(self.size_at(idx))
    }

    #[inline]
    #[must_use]
    pub fn entry_mtime(&self, slot: u32) -> Option<u32> {
        self.mtimes.get(slot as usize).copied()
    }

    #[inline]
    #[must_use]
    pub fn entry_parent(&self, slot: u32) -> Option<u32> {
        self.parents.get(slot as usize).copied()
    }

    /// Validates all internal SoA array lengths, UTF-8 spans, extension IDs, parent bounds,
    /// cycle freedom, volume root slots, MFT mapping bounds, and flag counters.
    pub fn validate_invariants(&self) -> Result<(), String> {
        let n = self.name_spans.len();
        if self.sig_masks.len() != n
            || self.parents.len() != n
            || self.sizes_u32.len() != n
            || self.mtimes.len() != n
            || self.flags.len() != n
        {
            return Err("parallel SoA column lengths diverge".to_owned());
        }
        if self.ascii_case_slots.len() != self.ascii_case_masks.len() {
            return Err("ascii_case_slots and ascii_case_masks lengths diverge".to_owned());
        }
        for (&slot, &sz) in &self.large_sizes {
            if (slot as usize) >= n {
                return Err(format!("large_sizes slot {slot} out of bounds"));
            }
            if self.sizes_u32[slot as usize] != LARGE_SIZE_SENTINEL {
                return Err(format!(
                    "large_sizes slot {slot} missing LARGE_SIZE_SENTINEL"
                ));
            }
            if sz < u64::from(LARGE_SIZE_SENTINEL) {
                return Err(format!("large_sizes slot {slot} value {sz} < sentinel"));
            }
        }

        let ext_len = self.ext_table.names.len();
        if ext_len == 0 {
            return Err("ext_table missing sentinel 0 entry".to_owned());
        }

        let mut tombstones = 0usize;
        let mut stale = 0usize;
        for i in 0..n {
            let f = u16::from(self.flags[i]);
            if (f & !ALL_KNOWN_FLAGS) != 0 {
                return Err(format!("slot {i} has unknown flag bits {f:#x}"));
            }
            if (f & FLAG_TOMBSTONE) != 0 {
                tombstones += 1;
            } else if (f & FLAG_METADATA_STALE) != 0 {
                stale += 1;
            }

            let span = self.name_spans[i];
            let start = span.offset as usize;
            let end = start
                .checked_add(span.len as usize)
                .ok_or_else(|| format!("slot {i} lower span offset overflow"))?;
            if end > self.name_lower_slab.len() {
                return Err(format!("slot {i} lower span out of bounds"));
            }
            if std::str::from_utf8(&self.name_lower_slab[start..end]).is_err() {
                return Err(format!("slot {i} lower name is not valid UTF-8"));
            }
            if (span.ext_id as usize) >= ext_len {
                return Err(format!("slot {i} ext_id {} out of range", span.ext_id));
            }

            let parent = self.parents[i];
            if parent != ROOT_PARENT && (parent as usize) >= n {
                return Err(format!("slot {i} parent {parent} out of bounds (len {n})"));
            }
            if parent == i as u32 {
                return Err(format!("slot {i} self-parent cycle"));
            }
        }

        // O(N) 3-color cycle detection across the entire parent graph.
        // State: 0 = unvisited, 1 = visiting, 2 = verified acyclic.
        let mut color = vec![0u8; n];
        let mut trail: Vec<usize> = Vec::with_capacity(64);
        for start in 0..n {
            if color[start] != 0 {
                continue;
            }
            trail.clear();
            let mut cur = start;
            loop {
                if color[cur] == 2 {
                    break;
                }
                if color[cur] == 1 {
                    return Err(format!("parent cycle detected involving slot {cur}"));
                }
                color[cur] = 1;
                trail.push(cur);
                let p = self.parents[cur];
                if p == ROOT_PARENT {
                    break;
                }
                cur = p as usize;
            }
            for &node in &trail {
                color[node] = 2;
            }
        }

        if tombstones != self.tombstone_count {
            return Err(format!(
                "tombstone_count mismatch: stored {}, actual {tombstones}",
                self.tombstone_count
            ));
        }
        if stale != self.stale_metadata_count {
            return Err(format!(
                "stale_metadata_count mismatch: stored {}, actual {stale}",
                self.stale_metadata_count
            ));
        }

        let mut prev_ascii_slot: Option<u32> = None;
        for (&s, &mask) in self
            .ascii_case_slots
            .iter()
            .zip(self.ascii_case_masks.iter())
        {
            if (s as usize) >= n {
                return Err(format!("ascii_case slot {s} out of bounds"));
            }
            if let Some(prev) = prev_ascii_slot
                && s <= prev
            {
                return Err("ascii_case_slots is not strictly sorted".to_owned());
            }
            prev_ascii_slot = Some(s);
            let len = self.name_spans[s as usize].len as usize;
            if len > 64 {
                return Err(format!("ascii_case slot {s} length {len} exceeds 64"));
            }
            let valid_mask = if len == 64 {
                u64::MAX
            } else {
                (1u64 << len) - 1
            };
            if (mask & !valid_mask) != 0 {
                return Err(format!("ascii_case slot {s} mask has out-of-range bits"));
            }
        }

        let mut prev_orig_slot: Option<u32> = None;
        for r in &self.orig_refs {
            if (r.slot as usize) >= n {
                return Err(format!("orig_ref slot {} out of bounds", r.slot));
            }
            if let Some(prev) = prev_orig_slot {
                if r.slot <= prev {
                    return Err("orig_refs is not strictly sorted by slot".to_owned());
                }
            }
            prev_orig_slot = Some(r.slot);
            let start = r.offset as usize;
            let end = start
                .checked_add(r.len as usize)
                .ok_or_else(|| "orig_ref offset overflow".to_owned())?;
            if end > self.name_orig_slab.len() {
                return Err(format!("orig_ref slot {} out of orig slab bounds", r.slot));
            }
            if std::str::from_utf8(&self.name_orig_slab[start..end]).is_err() {
                return Err(format!("orig_ref slot {} invalid UTF-8", r.slot));
            }
        }

        if self.volumes.len() != self.mft_to_slot.len()
            || self.volumes.len() != self.mft_extra_slots.len()
            || self.volumes.len() != self.pending_renames.len()
            || self.volumes.len() != self.pending_orphans.len()
            || self.volumes.len() != self.pre_orphan_sync_state.len()
        {
            return Err("volume metadata tables length mismatch".to_owned());
        }

        for (vi, extra_map) in self.mft_extra_slots.iter().enumerate() {
            for (&fid, slots) in extra_map {
                for &slot in slots {
                    if (slot as usize) >= n {
                        return Err(format!(
                            "volume {vi} extra hard-link slot {slot} for file_id {fid} out of bounds"
                        ));
                    }
                }
            }
        }

        for (vi, vol) in self.volumes.iter().enumerate() {
            if (vol.root_slot as usize) >= n {
                return Err(format!(
                    "volume {vi} root_slot {} out of bounds",
                    vol.root_slot
                ));
            }
            if self.parents[vol.root_slot as usize] != ROOT_PARENT {
                return Err(format!(
                    "volume {vi} root_slot {} does not have ROOT_PARENT",
                    vol.root_slot
                ));
            }
            self.mft_to_slot[vi].for_each_slot(|_fid, slot| {
                let _ = (vi, slot);
            });
            for (_fid, slot) in self.mft_to_slot[vi].iter() {
                if (slot as usize) >= n {
                    return Err(format!(
                        "volume {vi} mft_to_slot entry {slot} out of bounds"
                    ));
                }
            }
        }

        Ok(())
    }

    /// Checked insertion of a single file/directory entry into the SoA arenas.
    ///
    /// Validates parent slot bounds, slot capacity, name length, and slab offset bounds **before**
    /// mutating any parallel array so failure leaves the index completely unchanged, and bumps
    /// [`Self::version`] so cached search sessions stay coherent.
    pub fn try_push_entry(
        &mut self,
        parent: u32,
        name: &str,
        size: u64,
        mtime_unix_secs: u32,
        base_flags: u16,
    ) -> Result<u32, IndexerError> {
        let slot = checked_slot_index(self.name_spans.len())?;
        if parent != ROOT_PARENT && (parent as usize) >= self.name_spans.len() {
            return Err(IndexerError::InvalidParent { slot, parent });
        }
        let slot = self.try_push_entry_raw(parent, name, size, mtime_unix_secs, base_flags)?;
        self.version = self.version.wrapping_add(1);
        Ok(slot)
    }

    /// Internal insertion helper used by bulk builders and compaction (which temporarily stores
    /// pre-remap parent slots and bumps `version` once per logical mutation).
    fn try_push_entry_raw(
        &mut self,
        parent: u32,
        name: &str,
        size: u64,
        mtime_unix_secs: u32,
        base_flags: u16,
    ) -> Result<u32, IndexerError> {
        let slot = checked_slot_index(self.name_spans.len())?;
        let name_bytes = name.as_bytes();
        let orig_name_len = checked_name_len(name_bytes.len())?;

        // Fast zero-allocation ASCII path; full Unicode case-folding for non-ASCII filenames.
        let lower_unicode: Option<String> = if name.is_ascii() {
            None
        } else {
            Some(name.to_lowercase())
        };
        let lower_byte_len = lower_unicode.as_ref().map_or(name_bytes.len(), String::len);
        let name_len = checked_name_len(lower_byte_len)?;
        let lower_offset = checked_slab_offset(self.name_lower_slab.len(), lower_byte_len)?;
        let differs_from_lower = match lower_unicode {
            Some(ref l) => l.as_bytes() != name_bytes,
            None => name_bytes.iter().any(u8::is_ascii_uppercase),
        };
        let inline_ascii_mask: Option<u64> =
            if differs_from_lower && lower_unicode.is_none() && name_bytes.len() <= 64 {
                let mut mask = 0u64;
                for (i, &b) in name_bytes.iter().enumerate() {
                    if b.is_ascii_uppercase() {
                        mask |= 1u64 << i;
                    }
                }
                Some(mask)
            } else {
                None
            };
        let orig_offset = if differs_from_lower && inline_ascii_mask.is_none() {
            Some(checked_slab_offset(
                self.name_orig_slab.len(),
                name_bytes.len(),
            )?)
        } else {
            None
        };

        let is_dir = (base_flags & FLAG_IS_DIR) != 0;

        self.name_lower_slab.reserve(lower_byte_len);
        if let Some(ref lower_str) = lower_unicode {
            self.name_lower_slab.extend_from_slice(lower_str.as_bytes());
        } else {
            for &b in name_bytes {
                if b.is_ascii_uppercase() {
                    self.name_lower_slab.push(b + 32);
                } else {
                    self.name_lower_slab.push(b);
                }
            }
        }
        let lower_slice = &self.name_lower_slab[lower_offset as usize..];
        let sig = compute_signature(lower_slice);
        let ext_id = {
            let lower_str = std::str::from_utf8(lower_slice).unwrap_or("");
            let ext = extract_extension_lower(lower_str, is_dir);
            self.ext_table.intern(ext)
        };

        let mut flags = base_flags & ALL_KNOWN_FLAGS;
        if let Some(mask) = inline_ascii_mask {
            flags |= FLAG_MIXED_CASE;
            self.ascii_case_slots.push(slot);
            self.ascii_case_masks.push(mask);
        } else if let Some(orig_off) = orig_offset {
            flags |= FLAG_MIXED_CASE;
            self.name_orig_slab.extend_from_slice(name_bytes);
            self.orig_refs.push(OrigNameRef {
                slot,
                offset: orig_off,
                len: orig_name_len,
                _pad: 0,
            });
        } else {
            flags &= !FLAG_MIXED_CASE;
        }

        if (flags & FLAG_TOMBSTONE) != 0 {
            self.tombstone_count += 1;
        } else if (flags & FLAG_METADATA_STALE) != 0 {
            self.stale_metadata_count += 1;
        }

        self.name_spans.push(NameSpan {
            offset: lower_offset,
            len: name_len,
            ext_id,
        });
        self.sig_masks.push(sig);
        self.parents.push(parent);
        self.push_size(slot, size);
        self.mtimes.push(mtime_unix_secs);
        self.flags.push(flags as u8);

        Ok(slot)
    }

    /// Returns the lowercased UTF-8 filename slice for `slot`.
    #[inline]
    #[must_use]
    pub fn lower_name_bytes(&self, slot: u32) -> &[u8] {
        let span = self.name_spans[slot as usize];
        let start = span.offset as usize;
        &self.name_lower_slab[start..start + span.len as usize]
    }

    /// Writes the original-case display name for `slot` directly into `out` (zero allocation).
    pub fn write_display_name(&self, slot: u32, out: &mut String) {
        let idx = slot as usize;
        if (u16::from(self.flags[idx]) & FLAG_MIXED_CASE) != 0 {
            if let Ok(pos) = self.ascii_case_slots.binary_search(&slot) {
                let mask = self.ascii_case_masks[pos];
                let lower = self.lower_name_bytes(slot);
                out.reserve(lower.len());
                for (i, &b) in lower.iter().enumerate() {
                    let ch = if i < 64 && (mask & (1u64 << i)) != 0 {
                        b.to_ascii_uppercase()
                    } else {
                        b
                    };
                    out.push(ch as char);
                }
                return;
            }
            if let Ok(pos) = self.orig_refs.binary_search_by_key(&slot, |r| r.slot) {
                let r = self.orig_refs[pos];
                let start = r.offset as usize;
                if let Ok(s) =
                    std::str::from_utf8(&self.name_orig_slab[start..start + r.len as usize])
                {
                    out.push_str(s);
                    return;
                }
            }
        }
        if let Ok(s) = std::str::from_utf8(self.lower_name_bytes(slot)) {
            out.push_str(s);
        }
    }

    /// Returns the original-case display name for `slot` (borrowed for all-lowercase and
    /// `orig_refs` entries; reconstructed for inline ASCII case-bitmask entries).
    #[must_use]
    pub fn display_name(&self, slot: u32) -> Cow<'_, str> {
        let idx = slot as usize;
        if (u16::from(self.flags[idx]) & FLAG_MIXED_CASE) != 0 {
            if let Ok(pos) = self.ascii_case_slots.binary_search(&slot) {
                let mask = self.ascii_case_masks[pos];
                let lower = self.lower_name_bytes(slot);
                let mut s = String::with_capacity(lower.len());
                for (i, &b) in lower.iter().enumerate() {
                    let ch = if i < 64 && (mask & (1u64 << i)) != 0 {
                        b.to_ascii_uppercase()
                    } else {
                        b
                    };
                    s.push(ch as char);
                }
                return Cow::Owned(s);
            }
            if let Ok(pos) = self.orig_refs.binary_search_by_key(&slot, |r| r.slot) {
                let r = self.orig_refs[pos];
                let start = r.offset as usize;
                if let Ok(s) =
                    std::str::from_utf8(&self.name_orig_slab[start..start + r.len as usize])
                {
                    return Cow::Borrowed(s);
                }
            }
        }
        Cow::Borrowed(std::str::from_utf8(self.lower_name_bytes(slot)).unwrap_or(""))
    }

    /// Lazily reconstructs the complete Windows path for `slot` into `out` with **no silent
    /// depth truncation**, rejecting out-of-bounds parents and parent cycles explicitly.
    pub fn try_resolve_path(&self, slot: u32, out: &mut String) -> Result<(), PathResolveError> {
        out.clear();
        let n = self.parents.len();
        if (slot as usize) >= n {
            return Err(PathResolveError::SlotOutOfBounds { slot, len: n });
        }

        // Fast zero-allocation stack path for typical trees (<= 64 levels); spills to a dynamic
        // Vec + FxHashSet automatically for arbitrary deep hierarchies (> 64 levels).
        let mut stack_chain: [u32; 64] = [0; 64];
        let mut depth = 0usize;
        let mut cur = slot;

        while depth < stack_chain.len() {
            if stack_chain[..depth].contains(&cur) {
                return Err(PathResolveError::ParentCycleDetected { slot });
            }
            stack_chain[depth] = cur;
            depth += 1;

            let parent = self.parents[cur as usize];
            if parent == ROOT_PARENT {
                for i in (0..depth).rev() {
                    if i + 1 < depth {
                        out.push('\\');
                    }
                    self.write_display_name(stack_chain[i], out);
                }
                return Ok(());
            }
            if (parent as usize) >= n {
                return Err(PathResolveError::InvalidParentReference {
                    slot: cur,
                    parent,
                    len: n,
                });
            }
            cur = parent;
        }

        // Spill to dynamic ancestry chain + visited set for depths > 64.
        let mut dyn_chain = Vec::with_capacity(128);
        let mut visited: FxHashSet<u32> = FxHashSet::default();
        visited.reserve(128);
        for &s in &stack_chain {
            dyn_chain.push(s);
            visited.insert(s);
        }

        loop {
            if !visited.insert(cur) {
                return Err(PathResolveError::ParentCycleDetected { slot });
            }
            dyn_chain.push(cur);

            let parent = self.parents[cur as usize];
            if parent == ROOT_PARENT {
                break;
            }
            if (parent as usize) >= n {
                return Err(PathResolveError::InvalidParentReference {
                    slot: cur,
                    parent,
                    len: n,
                });
            }
            cur = parent;
        }

        for i in (0..dyn_chain.len()).rev() {
            if i + 1 < dyn_chain.len() {
                out.push('\\');
            }
            self.write_display_name(dyn_chain[i], out);
        }
        Ok(())
    }

    /// Reconstructs the complete path into `out`, returning `true` on success or `false` (leaving
    /// `out` empty) if the slot/parent chain is invalid or cyclic. Never silently truncates.
    pub fn resolve_path(&self, slot: u32, out: &mut String) -> bool {
        if self.try_resolve_path(slot, out).is_ok() {
            true
        } else {
            out.clear();
            false
        }
    }

    /// Builds a [`FileIndex`] from a [`CrawledTree`] with checked slot/offset conversions.
    pub fn try_from_crawled_tree(tree: CrawledTree) -> Result<Self, IndexerError> {
        Self::try_from_crawled_trees(vec![tree])
    }

    /// Builds a single [`FileIndex`] merging multiple [`CrawledTree`] roots cleanly by remapping
    /// each tree's local `parent_slot` indices to its base offset so every root coexists with
    /// accurate full-path resolution.
    pub fn try_from_crawled_trees(trees: Vec<CrawledTree>) -> Result<Self, IndexerError> {
        let total: usize = trees.iter().map(|t| t.entries.len()).sum();
        let mut index = Self::with_capacity(total, 22);
        for tree in trees {
            let base = checked_slot_index(index.len())?;
            let tree_len = tree.entries.len();
            for entry in tree.entries {
                let remapped_parent = if entry.parent_slot == ROOT_PARENT {
                    ROOT_PARENT
                } else {
                    if (entry.parent_slot as usize) >= tree_len {
                        return Err(IndexerError::InvalidParent {
                            slot: base.saturating_add(entry.parent_slot),
                            parent: entry.parent_slot,
                        });
                    }
                    base.checked_add(entry.parent_slot)
                        .ok_or(IndexerError::CapacityExceeded {
                            field: "slot_index",
                            value: usize::MAX,
                            max: (ROOT_PARENT - 1) as usize,
                        })?
                };
                index.try_push_entry_raw(
                    remapped_parent,
                    &entry.name,
                    entry.size,
                    entry.mtime_unix_secs,
                    entry.flags,
                )?;
            }
        }
        index.shrink_to_fit();
        debug_assert!(index.validate_invariants().is_ok());
        Ok(index)
    }

    /// Appends a slab-backed [`CompactCrawledTree`] directly into this index with zero per-entry
    /// heap `String` allocation and checked parent remapping.
    pub fn try_append_compact_tree(
        &mut self,
        tree: CompactCrawledTree,
    ) -> Result<(), IndexerError> {
        let base = checked_slot_index(self.len())?;
        let tree_len = tree.entries.len();
        self.name_spans.reserve(tree_len);
        self.sig_masks.reserve(tree_len);
        self.parents.reserve(tree_len);
        self.sizes_u32.reserve(tree_len);
        self.mtimes.reserve(tree_len);
        self.flags.reserve(tree_len);
        self.name_lower_slab.reserve(tree.name_slab.len());

        for entry in &tree.entries {
            let remapped_parent = if entry.parent_slot == ROOT_PARENT {
                ROOT_PARENT
            } else {
                if (entry.parent_slot as usize) >= tree_len {
                    return Err(IndexerError::InvalidParent {
                        slot: base.saturating_add(entry.parent_slot),
                        parent: entry.parent_slot,
                    });
                }
                base.checked_add(entry.parent_slot)
                    .ok_or(IndexerError::CapacityExceeded {
                        field: "slot_index",
                        value: usize::MAX,
                        max: (ROOT_PARENT - 1) as usize,
                    })?
            };
            let name = tree.name_at(entry);
            self.try_push_entry_raw(
                remapped_parent,
                name,
                entry.size,
                entry.mtime_unix_secs,
                entry.flags,
            )?;
        }
        self.version = self.version.wrapping_add(1);
        debug_assert!(self.validate_invariants().is_ok());
        Ok(())
    }

    /// Ingests an NTFS volume via streaming callback (zero intermediate `Vec<RawFileRecord>`).
    pub fn try_add_mft_volume_streaming<F>(
        &mut self,
        drive_letter: char,
        mut stream_fn: F,
    ) -> Result<(usize, MftStreamMeta), IndexerError>
    where
        F: FnMut(
            &mut dyn FnMut(MftStreamRecord<'_>),
        ) -> Result<MftStreamMeta, kanso_win32::MftError>,
    {
        let orig_len = self.name_spans.len();
        let orig_lower_len = self.name_lower_slab.len();
        let orig_orig_len = self.name_orig_slab.len();
        let orig_orig_refs_len = self.orig_refs.len();
        let orig_ascii_len = self.ascii_case_slots.len();
        let orig_tombstones = self.tombstone_count;
        let orig_stale = self.stale_metadata_count;

        let drive = drive_letter.to_ascii_uppercase();
        let root_name = format!("{drive}:");
        let root_slot = self.try_push_entry_raw(ROOT_PARENT, &root_name, 0, 0, FLAG_IS_DIR)?;

        let mut pairs: Vec<(u64, u32)> = Vec::new();
        let mut extra_map: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
        let mut inserted_slots: Vec<(u32, u64)> = Vec::new();
        let mut seen_fids: FxHashSet<u64> = FxHashSet::default();
        let mut push_err: Option<IndexerError> = None;

        pairs.push((NTFS_ROOT_RECORD_ID, root_slot));
        seen_fids.insert(NTFS_ROOT_RECORD_ID);

        let meta_res = stream_fn(&mut |rec| {
            if push_err.is_some() || rec.file_id == NTFS_ROOT_RECORD_ID {
                return;
            }
            match self.try_push_entry_raw(
                root_slot,
                rec.name,
                rec.size,
                rec.mtime_unix_secs,
                rec.flags,
            ) {
                Ok(slot) => {
                    if seen_fids.insert(rec.file_id) {
                        pairs.push((rec.file_id, slot));
                    } else {
                        extra_map.entry(rec.file_id).or_default().push(slot);
                    }
                    inserted_slots.push((slot, rec.parent_id));
                }
                Err(e) => {
                    push_err = Some(e);
                }
            }
        });
        drop(seen_fids);

        let meta = match (meta_res, push_err) {
            (Ok(m), None) => m,
            (Err(e), _) => {
                self.rollback_volume(
                    orig_len,
                    orig_lower_len,
                    orig_orig_len,
                    orig_orig_refs_len,
                    orig_ascii_len,
                    orig_tombstones,
                    orig_stale,
                );
                return Err(e.into());
            }
            (_, Some(e)) => {
                self.rollback_volume(
                    orig_len,
                    orig_lower_len,
                    orig_orig_len,
                    orig_orig_refs_len,
                    orig_ascii_len,
                    orig_tombstones,
                    orig_stale,
                );
                return Err(e);
            }
        };

        let invalidated = meta.journal_invalidated_during_scan();
        let checkpoint = meta.handoff_checkpoint();
        let sync_state = if invalidated {
            VolumeSyncState::NeedsRescan
        } else if checkpoint.is_none() {
            if meta.diagnostics.completeness == ScanCompleteness::Complete {
                VolumeSyncState::Offline
            } else {
                VolumeSyncState::Partial
            }
        } else if meta.diagnostics.completeness == ScanCompleteness::Complete {
            VolumeSyncState::InSync
        } else {
            VolumeSyncState::Partial
        };

        if matches!(
            meta.diagnostics.backend,
            MftScanBackend::UsnEnum | MftScanBackend::RawMftFallbackToUsnEnum
        ) {
            for s in (orig_len + 1)..self.len() {
                self.mark_stale_slot(s as u32);
            }
        }

        let mut id_table = MftSlotTable::from_pairs(pairs);
        let vol_idx = self.finalize_mft_volume(
            drive,
            root_slot,
            orig_len,
            inserted_slots,
            &mut id_table,
            &mut extra_map,
            checkpoint,
            sync_state,
        );
        self.mft_to_slot.push(id_table);
        self.mft_extra_slots.push(extra_map);
        self.pending_renames.push(FxHashMap::default());
        self.pending_orphans.push(Vec::new());
        self.pre_orphan_sync_state.push(None);
        self.version = self.version.wrapping_add(1);
        self.shrink_to_fit();
        debug_assert!(self.validate_invariants().is_ok());
        Ok((vol_idx, meta))
    }

    #[allow(clippy::too_many_arguments)]
    fn rollback_volume(
        &mut self,
        orig_len: usize,
        orig_lower_len: usize,
        orig_orig_len: usize,
        orig_orig_refs_len: usize,
        orig_ascii_len: usize,
        orig_tombstones: usize,
        orig_stale: usize,
    ) {
        self.name_spans.truncate(orig_len);
        self.sig_masks.truncate(orig_len);
        self.parents.truncate(orig_len);
        self.sizes_u32.truncate(orig_len);
        self.large_sizes.retain(|&k, _| (k as usize) < orig_len);
        self.mtimes.truncate(orig_len);
        self.flags.truncate(orig_len);
        self.name_lower_slab.truncate(orig_lower_len);
        self.name_orig_slab.truncate(orig_orig_len);
        self.orig_refs.truncate(orig_orig_refs_len);
        self.ascii_case_slots.truncate(orig_ascii_len);
        self.ascii_case_masks.truncate(orig_ascii_len);
        self.tombstone_count = orig_tombstones;
        self.stale_metadata_count = orig_stale;
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_mft_volume(
        &mut self,
        drive: char,
        root_slot: u32,
        orig_len: usize,
        inserted_slots: Vec<(u32, u64)>,
        id_table: &mut MftSlotTable,
        extra_map: &mut FxHashMap<u64, Vec<u32>>,
        checkpoint: Option<UsnJournalCheckpoint>,
        sync_state: VolumeSyncState,
    ) -> usize {
        let mut had_graph_anomaly = false;
        for (slot, parent_fid) in inserted_slots {
            if let Some(&parent_slot) = id_table.get(&parent_fid) {
                if parent_slot == slot {
                    had_graph_anomaly = true;
                    self.parents[slot as usize] = root_slot;
                    self.mark_tombstone_slot(slot);
                } else {
                    self.parents[slot as usize] = parent_slot;
                }
            } else if parent_fid == NTFS_ROOT_RECORD_ID {
                self.parents[slot as usize] = root_slot;
            } else {
                had_graph_anomaly = true;
                self.parents[slot as usize] = root_slot;
                self.mark_tombstone_slot(slot);
            }
        }

        let vol_len = self.len() - orig_len;
        let mut state = vec![0u8; vol_len];
        state[(root_slot as usize) - orig_len] = 2;
        for offset in 0..vol_len {
            let slot = orig_len + offset;
            if (u16::from(self.flags[slot]) & FLAG_TOMBSTONE) != 0 {
                state[offset] = 3;
            }
        }
        let mut trail: Vec<usize> = Vec::with_capacity(64);
        for start_off in 0..vol_len {
            if state[start_off] != 0 {
                continue;
            }
            trail.clear();
            let mut cur_off = start_off;
            let outcome = loop {
                if state[cur_off] == 2 {
                    break 2u8;
                }
                if state[cur_off] == 1 || state[cur_off] == 3 {
                    break 3u8;
                }
                state[cur_off] = 1;
                trail.push(cur_off);
                let p = self.parents[orig_len + cur_off];
                if p == ROOT_PARENT || (p as usize) < orig_len || (p as usize) >= self.len() {
                    break 3u8;
                }
                cur_off = (p as usize) - orig_len;
            };
            for &off in &trail {
                state[off] = outcome;
            }
        }
        for (off, &st) in state.iter().enumerate() {
            let slot = orig_len + off;
            if st == 3 && slot != root_slot as usize {
                had_graph_anomaly = true;
                self.parents[slot] = root_slot;
                self.mark_tombstone_slot(slot as u32);
            }
        }

        if had_graph_anomaly {
            let dead_fids: Vec<u64> = id_table
                .iter()
                .filter_map(|(fid, s)| {
                    ((u16::from(self.flags[s as usize]) & FLAG_TOMBSTONE) != 0).then_some(fid)
                })
                .collect();
            for fid in dead_fids {
                id_table.remove(&fid);
            }
            let mut promote: Vec<(u64, u32)> = Vec::new();
            extra_map.retain(|&fid, slots| {
                slots.retain(|&s| (u16::from(self.flags[s as usize]) & FLAG_TOMBSTONE) == 0);
                if slots.is_empty() {
                    return false;
                }
                if !id_table.contains_key(&fid) {
                    let first = slots.remove(0);
                    promote.push((fid, first));
                }
                !slots.is_empty()
            });
            for (fid, s) in promote {
                id_table.insert(fid, s);
            }
        }

        let final_state = if had_graph_anomaly
            && matches!(
                sync_state,
                VolumeSyncState::InSync | VolumeSyncState::Offline
            ) {
            VolumeSyncState::Partial
        } else {
            sync_state
        };

        let (journal_id, first_usn, last_usn) =
            checkpoint.map_or((0, 0, 0), |c| (c.journal_id, c.first_usn, c.next_usn));
        let vol_idx = self.volumes.len();
        self.volumes.push(IndexedVolumeMeta {
            drive_letter: drive,
            root_slot,
            journal_id,
            first_usn,
            last_usn,
            sync_state: final_state,
        });
        vol_idx
    }

    /// Builds a [`FileIndex`] from a [`CrawledTree`].
    #[must_use]
    pub fn from_crawled_tree(tree: CrawledTree) -> Self {
        Self::try_from_crawled_tree(tree).expect("crawled tree exceeded u32 index capacity")
    }

    /// Builds a [`FileIndex`] from a full [`MftScanResult`], preserving pre-scan USN checkpoint
    /// handoff semantics and explicit [`VolumeSyncState`] diagnostics.
    pub fn from_mft_scan_result(
        drive_letter: char,
        mut scan: MftScanResult,
    ) -> Result<Self, IndexerError> {
        let invalidated = scan.journal_invalidated_during_scan();
        let checkpoint = scan.handoff_checkpoint();
        let sync_state = if invalidated {
            VolumeSyncState::NeedsRescan
        } else if checkpoint.is_none() {
            if scan.diagnostics.completeness == ScanCompleteness::Complete {
                VolumeSyncState::Offline
            } else {
                VolumeSyncState::Partial
            }
        } else if scan.diagnostics.completeness == ScanCompleteness::Complete {
            VolumeSyncState::InSync
        } else {
            VolumeSyncState::Partial
        };

        // `FSCTL_ENUM_USN_DATA` omits file sizes and timestamps (`size = 0, mtime_unix_secs = 0`).
        // Mark ingested entries `FLAG_METADATA_STALE` so `size:`/`dm:` queries never trust
        // fabricated zeros and `SearchSession::search_fresh` lazily hydrates real metadata.
        if matches!(
            scan.diagnostics.backend,
            MftScanBackend::UsnEnum | MftScanBackend::RawMftFallbackToUsnEnum
        ) {
            for rec in &mut scan.records {
                if rec.file_id != NTFS_ROOT_RECORD_ID {
                    rec.flags |= FLAG_METADATA_STALE;
                }
            }
        }

        let mut index = Self::new();
        index.try_add_mft_volume(drive_letter, scan.records, checkpoint, sync_state)?;
        Ok(index)
    }

    /// Appends an NTFS volume (records + optional USN checkpoint) into this index (multi-volume safe).
    ///
    /// Atomic on capacity/validation errors: if any insertion fails mid-volume, all partially
    /// appended SoA entries and counters are rolled back cleanly.
    pub fn try_add_mft_volume(
        &mut self,
        drive_letter: char,
        records: Vec<RawFileRecord>,
        checkpoint: Option<UsnJournalCheckpoint>,
        sync_state: VolumeSyncState,
    ) -> Result<usize, IndexerError> {
        let orig_len = self.name_spans.len();
        let orig_lower_len = self.name_lower_slab.len();
        let orig_orig_len = self.name_orig_slab.len();
        let orig_orig_refs_len = self.orig_refs.len();
        let orig_ascii_len = self.ascii_case_slots.len();
        let orig_tombstones = self.tombstone_count;
        let orig_stale = self.stale_metadata_count;

        let drive = drive_letter.to_ascii_uppercase();
        let root_name = format!("{drive}:");
        let root_slot = match self.try_push_entry_raw(ROOT_PARENT, &root_name, 0, 0, FLAG_IS_DIR) {
            Ok(s) => s,
            Err(e) => {
                self.rollback_volume(
                    orig_len,
                    orig_lower_len,
                    orig_orig_len,
                    orig_orig_refs_len,
                    orig_ascii_len,
                    orig_tombstones,
                    orig_stale,
                );
                return Err(e);
            }
        };

        let mut pairs: Vec<(u64, u32)> = Vec::with_capacity(records.len() + 1);
        let mut seen_fids: FxHashSet<u64> = FxHashSet::default();
        seen_fids.reserve(records.len() + 1);
        pairs.push((NTFS_ROOT_RECORD_ID, root_slot));
        seen_fids.insert(NTFS_ROOT_RECORD_ID);
        let mut extra_map: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
        let mut inserted_slots: Vec<(u32, u64)> = Vec::with_capacity(records.len());

        for rec in &records {
            if rec.file_id == NTFS_ROOT_RECORD_ID {
                continue;
            }
            let slot = match self.try_push_entry_raw(
                root_slot,
                &rec.name,
                rec.size,
                rec.mtime_unix_secs,
                rec.flags,
            ) {
                Ok(s) => s,
                Err(e) => {
                    self.rollback_volume(
                        orig_len,
                        orig_lower_len,
                        orig_orig_len,
                        orig_orig_refs_len,
                        orig_ascii_len,
                        orig_tombstones,
                        orig_stale,
                    );
                    return Err(e);
                }
            };
            if seen_fids.insert(rec.file_id) {
                pairs.push((rec.file_id, slot));
            } else {
                extra_map.entry(rec.file_id).or_default().push(slot);
            }
            inserted_slots.push((slot, rec.parent_id));
        }
        drop(seen_fids);

        let mut id_table = MftSlotTable::from_pairs(pairs);
        let vol_idx = self.finalize_mft_volume(
            drive,
            root_slot,
            orig_len,
            inserted_slots,
            &mut id_table,
            &mut extra_map,
            checkpoint,
            sync_state,
        );
        self.mft_to_slot.push(id_table);
        self.mft_extra_slots.push(extra_map);
        self.pending_renames.push(FxHashMap::default());
        self.pending_orphans.push(Vec::new());
        self.pre_orphan_sync_state.push(None);
        self.version = self.version.wrapping_add(1);
        self.shrink_to_fit();
        debug_assert!(self.validate_invariants().is_ok());
        Ok(vol_idx)
    }

    /// Builds a [`FileIndex`] from raw NTFS `$MFT` or `FSCTL_ENUM_USN_DATA` records.
    #[must_use]
    pub fn from_mft_records(
        drive_letter: char,
        records: Vec<RawFileRecord>,
        checkpoint: Option<UsnJournalCheckpoint>,
    ) -> Self {
        let mut index = Self::with_capacity(records.len() + 1, 22);
        let sync_state = if checkpoint.is_some() {
            VolumeSyncState::InSync
        } else {
            VolumeSyncState::Offline
        };
        index
            .try_add_mft_volume(drive_letter, records, checkpoint, sync_state)
            .expect("MFT records exceeded u32 index capacity");
        index
    }

    fn mark_tombstone_slot(&mut self, slot: u32) {
        let idx = slot as usize;
        let f = u16::from(self.flags[idx]);
        if (f & FLAG_TOMBSTONE) == 0 {
            if (f & FLAG_METADATA_STALE) != 0 {
                self.flags[idx] &= !(FLAG_METADATA_STALE as u8);
                self.stale_metadata_count = self.stale_metadata_count.saturating_sub(1);
            }
            self.flags[idx] |= FLAG_TOMBSTONE as u8;
            self.tombstone_count += 1;
        }
    }

    fn mark_stale_slot(&mut self, slot: u32) {
        let idx = slot as usize;
        let f = u16::from(self.flags[idx]);
        if (f & FLAG_TOMBSTONE) == 0 && (f & FLAG_METADATA_STALE) == 0 {
            self.flags[idx] |= FLAG_METADATA_STALE as u8;
            self.stale_metadata_count += 1;
        }
    }

    fn clear_stale_slot(&mut self, slot: u32) {
        let idx = slot as usize;
        if (u16::from(self.flags[idx]) & FLAG_METADATA_STALE) != 0 {
            self.flags[idx] &= !(FLAG_METADATA_STALE as u8);
            self.stale_metadata_count = self.stale_metadata_count.saturating_sub(1);
        }
    }

    fn refresh_slot_metadata(
        &mut self,
        slot: u32,
        provider: Option<&dyn MetadataProvider>,
        path_buf: &mut String,
    ) -> bool {
        let Some(prov) = provider else {
            self.mark_stale_slot(slot);
            return false;
        };
        if self.try_resolve_path(slot, path_buf).is_err() {
            self.mark_stale_slot(slot);
            return false;
        }
        match prov.fetch_metadata(path_buf) {
            Ok(meta) => {
                let idx = slot as usize;
                self.set_size_at(idx, meta.size);
                self.mtimes[idx] = meta.mtime_unix_secs;
                self.clear_stale_slot(slot);
                if let Some(attr_flags) = meta.flags {
                    let preserved = u16::from(self.flags[idx]) & (FLAG_TOMBSTONE | FLAG_MIXED_CASE);
                    let safe_attrs =
                        attr_flags & (FLAG_IS_DIR | FLAG_HIDDEN | FLAG_SYSTEM | FLAG_REPARSE);
                    self.flags[idx] = (preserved | safe_attrs) as u8;
                }
                true
            }
            Err(_) => {
                self.mark_stale_slot(slot);
                false
            }
        }
    }

    fn is_ancestor_or_self(&self, candidate_ancestor: u32, mut node: u32) -> bool {
        let limit = self.len();
        for _ in 0..=limit {
            if node == candidate_ancestor {
                return true;
            }
            if node == ROOT_PARENT || (node as usize) >= limit {
                return false;
            }
            node = self.parents[node as usize];
        }
        true // conservatively treat a pre-existing cycle as an ancestor match
    }

    fn try_update_slot_in_place(
        &mut self,
        slot: u32,
        parent: u32,
        name: &str,
        size: u64,
        mtime_unix_secs: u32,
        base_flags: u16,
    ) -> Result<(), IndexerError> {
        let name_bytes = name.as_bytes();
        let orig_name_len = checked_name_len(name_bytes.len())?;

        let lower_unicode: Option<String> = if name.is_ascii() {
            None
        } else {
            Some(name.to_lowercase())
        };
        let lower_byte_len = lower_unicode.as_ref().map_or(name_bytes.len(), String::len);
        let name_len = checked_name_len(lower_byte_len)?;
        let lower_offset = checked_slab_offset(self.name_lower_slab.len(), lower_byte_len)?;
        let differs_from_lower = match lower_unicode {
            Some(ref l) => l.as_bytes() != name_bytes,
            None => name_bytes.iter().any(u8::is_ascii_uppercase),
        };
        let inline_ascii_mask: Option<u64> =
            if differs_from_lower && lower_unicode.is_none() && name_bytes.len() <= 64 {
                let mut mask = 0u64;
                for (i, &b) in name_bytes.iter().enumerate() {
                    if b.is_ascii_uppercase() {
                        mask |= 1u64 << i;
                    }
                }
                Some(mask)
            } else {
                None
            };
        let orig_offset = if differs_from_lower && inline_ascii_mask.is_none() {
            Some(checked_slab_offset(
                self.name_orig_slab.len(),
                name_bytes.len(),
            )?)
        } else {
            None
        };

        let is_dir = (base_flags & FLAG_IS_DIR) != 0;

        self.name_lower_slab.reserve(lower_byte_len);
        if let Some(ref lower_str) = lower_unicode {
            self.name_lower_slab.extend_from_slice(lower_str.as_bytes());
        } else {
            for &b in name_bytes {
                if b.is_ascii_uppercase() {
                    self.name_lower_slab.push(b + 32);
                } else {
                    self.name_lower_slab.push(b);
                }
            }
        }
        let lower_slice = &self.name_lower_slab[lower_offset as usize..];
        let sig = compute_signature(lower_slice);
        let ext_id = {
            let lower_str = std::str::from_utf8(lower_slice).unwrap_or("");
            let ext = extract_extension_lower(lower_str, is_dir);
            self.ext_table.intern(ext)
        };

        let mut flags = base_flags & ALL_KNOWN_FLAGS;
        if let Some(mask) = inline_ascii_mask {
            flags |= FLAG_MIXED_CASE;
            match self.ascii_case_slots.binary_search(&slot) {
                Ok(pos) => self.ascii_case_masks[pos] = mask,
                Err(pos) => {
                    self.ascii_case_slots.insert(pos, slot);
                    self.ascii_case_masks.insert(pos, mask);
                }
            }
            if let Ok(pos) = self.orig_refs.binary_search_by_key(&slot, |r| r.slot) {
                self.orig_refs.remove(pos);
            }
        } else if let Some(orig_off) = orig_offset {
            flags |= FLAG_MIXED_CASE;
            if let Ok(pos) = self.ascii_case_slots.binary_search(&slot) {
                self.ascii_case_slots.remove(pos);
                self.ascii_case_masks.remove(pos);
            }
            self.name_orig_slab.extend_from_slice(name_bytes);
            let new_ref = OrigNameRef {
                slot,
                offset: orig_off,
                len: orig_name_len,
                _pad: 0,
            };
            match self.orig_refs.binary_search_by_key(&slot, |r| r.slot) {
                Ok(pos) => self.orig_refs[pos] = new_ref,
                Err(pos) => self.orig_refs.insert(pos, new_ref),
            }
        } else {
            flags &= !FLAG_MIXED_CASE;
            if let Ok(pos) = self.ascii_case_slots.binary_search(&slot) {
                self.ascii_case_slots.remove(pos);
                self.ascii_case_masks.remove(pos);
            }
            if let Ok(pos) = self.orig_refs.binary_search_by_key(&slot, |r| r.slot) {
                self.orig_refs.remove(pos);
            }
        }

        let idx = slot as usize;
        let old_flags = u16::from(self.flags[idx]);
        if (old_flags & FLAG_TOMBSTONE) != 0 {
            self.tombstone_count = self.tombstone_count.saturating_sub(1);
        } else if (old_flags & FLAG_METADATA_STALE) != 0 {
            self.stale_metadata_count = self.stale_metadata_count.saturating_sub(1);
        }
        if (flags & FLAG_TOMBSTONE) != 0 {
            self.tombstone_count += 1;
        } else if (flags & FLAG_METADATA_STALE) != 0 {
            self.stale_metadata_count += 1;
        }

        self.name_spans[idx] = NameSpan {
            offset: lower_offset,
            len: name_len,
            ext_id,
        };
        self.sig_masks[idx] = sig;
        self.parents[idx] = parent;
        self.set_size_at(idx, size);
        self.mtimes[idx] = mtime_unix_secs;
        self.flags[idx] = flags as u8;
        Ok(())
    }

    fn lower_name_for_match(name: &str) -> std::borrow::Cow<'_, [u8]> {
        if name.is_ascii() {
            if name.bytes().any(|b| b.is_ascii_uppercase()) {
                std::borrow::Cow::Owned(name.bytes().map(|b| b.to_ascii_lowercase()).collect())
            } else {
                std::borrow::Cow::Borrowed(name.as_bytes())
            }
        } else {
            std::borrow::Cow::Owned(name.to_lowercase().into_bytes())
        }
    }

    /// Finds a live slot matching `(file_id, parent_slot, Unicode-lowercased name)` across both
    /// primary `mft_to_slot` and secondary `mft_extra_slots`. Returns `(slot, is_primary)`.
    fn find_matching_slot(
        &self,
        volume_idx: usize,
        file_id: u64,
        parent_slot: Option<u32>,
        name: &str,
    ) -> Option<(u32, bool)> {
        let p_slot = parent_slot?;
        let needle = Self::lower_name_for_match(name);
        if let Some(&slot) = self.mft_to_slot[volume_idx].get(&file_id) {
            let idx = slot as usize;
            if (u16::from(self.flags[idx]) & FLAG_TOMBSTONE) == 0
                && self.parents[idx] == p_slot
                && self.lower_name_bytes(slot) == needle.as_ref()
            {
                return Some((slot, true));
            }
        }
        if let Some(extras) = self.mft_extra_slots[volume_idx].get(&file_id) {
            for &slot in extras {
                let idx = slot as usize;
                if (u16::from(self.flags[idx]) & FLAG_TOMBSTONE) == 0
                    && self.parents[idx] == p_slot
                    && self.lower_name_bytes(slot) == needle.as_ref()
                {
                    return Some((slot, false));
                }
            }
        }
        None
    }

    fn replace_extra_slot(
        &mut self,
        volume_idx: usize,
        file_id: u64,
        old_slot: u32,
        new_slot: u32,
    ) {
        let extras = self.mft_extra_slots[volume_idx].entry(file_id).or_default();
        if let Some(pos) = extras.iter().position(|&s| s == old_slot) {
            extras[pos] = new_slot;
        } else {
            extras.push(new_slot);
        }
    }

    fn remove_link_slot_and_promote(
        &mut self,
        volume_idx: usize,
        file_id: u64,
        slot: u32,
        root_slot: u32,
    ) {
        if slot != root_slot {
            self.mark_tombstone_slot(slot);
        }
        let is_primary = self.mft_to_slot[volume_idx].get(&file_id).copied() == Some(slot);
        if is_primary {
            self.mft_to_slot[volume_idx].remove(&file_id);
            let mut promoted = None;
            if let Some(extras) = self.mft_extra_slots[volume_idx].get_mut(&file_id) {
                while let Some(cand) = extras.first().copied() {
                    extras.remove(0);
                    if (u16::from(self.flags[cand as usize]) & FLAG_TOMBSTONE) == 0 {
                        promoted = Some(cand);
                        break;
                    }
                }
                if extras.is_empty() {
                    self.mft_extra_slots[volume_idx].remove(&file_id);
                }
            }
            if let Some(p) = promoted {
                self.mft_to_slot[volume_idx].insert(file_id, p);
            }
        } else if let Some(extras) = self.mft_extra_slots[volume_idx].get_mut(&file_id) {
            extras.retain(|&s| s != slot);
            if extras.is_empty() {
                self.mft_extra_slots[volume_idx].remove(&file_id);
            }
        }
    }

    fn apply_single_usn_event(
        &mut self,
        volume_idx: usize,
        ev: &UsnChangeEvent,
        provider: Option<&dyn MetadataProvider>,
        path_buf: &mut String,
        report: &mut UsnApplyReport,
        allow_queue_orphan: bool,
    ) -> Result<bool, IndexerError> {
        let root_slot = self.volumes[volume_idx].root_slot;

        // Guard the NTFS volume root (`file_id == 5`) from structural deletion/overwrite so a
        // stray USN event can never tombstone `root_slot` and wipe the entire volume on compact.
        if ev.file_id == NTFS_ROOT_RECORD_ID
            && matches!(
                ev.kind,
                UsnChangeKind::Delete
                    | UsnChangeKind::RenameOld
                    | UsnChangeKind::Create
                    | UsnChangeKind::RenameNew
            )
        {
            return Ok(true);
        }

        match ev.kind {
            UsnChangeKind::Delete => {
                // Tombstone primary AND all tracked NTFS hard-link slots for `ev.file_id`.
                let all_slots = self.slots_for_file_id(volume_idx, ev.file_id);
                for slot in all_slots {
                    if slot != root_slot {
                        self.mark_tombstone_slot(slot);
                    }
                }
                self.mft_to_slot[volume_idx].remove(&ev.file_id);
                self.mft_extra_slots[volume_idx].remove(&ev.file_id);
                self.pending_renames[volume_idx].remove(&ev.file_id);
                // Drop any queued orphan for the deleted file_id.
                self.pending_orphans[volume_idx].retain(|o| o.file_id != ev.file_id);
                Ok(true)
            }
            UsnChangeKind::RenameOld => {
                let old_parent_slot = if ev.parent_id == NTFS_ROOT_RECORD_ID {
                    Some(root_slot)
                } else {
                    self.mft_to_slot[volume_idx].get(&ev.parent_id).copied()
                };
                let has_extra = self.mft_extra_slots[volume_idx]
                    .get(&ev.file_id)
                    .is_some_and(|v| !v.is_empty());
                let matched = self
                    .find_matching_slot(volume_idx, ev.file_id, old_parent_slot, &ev.name)
                    .or_else(|| {
                        if !has_extra {
                            self.mft_to_slot[volume_idx]
                                .get(&ev.file_id)
                                .copied()
                                .map(|s| (s, true))
                        } else {
                            None
                        }
                    });
                if let Some((old_slot, is_primary)) = matched {
                    if old_slot != root_slot {
                        let idx = old_slot as usize;
                        let f = u16::from(self.flags[idx]);
                        let saved = PendingRename {
                            old_slot,
                            size: self.size_at(idx),
                            mtime: self.mtimes[idx],
                            was_stale: (f & FLAG_METADATA_STALE) != 0,
                            is_dir: (f & FLAG_IS_DIR) != 0,
                            is_primary,
                        };
                        self.pending_renames[volume_idx].insert(ev.file_id, saved);
                        self.mark_tombstone_slot(old_slot);
                    }
                }
                Ok(true)
            }
            UsnChangeKind::Create | UsnChangeKind::RenameNew => {
                // Distinguish genuine root-level entries from unresolved parents.
                let parent_slot = if ev.parent_id == NTFS_ROOT_RECORD_ID {
                    Some(root_slot)
                } else {
                    self.mft_to_slot[volume_idx].get(&ev.parent_id).copied()
                };

                let Some(resolved_parent) = parent_slot else {
                    if allow_queue_orphan {
                        self.pending_orphans[volume_idx].push(ev.clone());
                        report.queued_orphans += 1;
                    }
                    return Ok(false);
                };

                enum LinkTarget {
                    Primary,
                    NewExtra,
                    ReplaceExtra(u32),
                }

                let paired_rename = if ev.kind == UsnChangeKind::RenameNew {
                    self.pending_renames[volume_idx].remove(&ev.file_id)
                } else {
                    // An unpaired `RenameOld` followed by `Create` replaces the slot identity;
                    // drop the stale pending rename so tombstones never leak indefinitely.
                    self.pending_renames[volume_idx].remove(&ev.file_id);
                    None
                };

                let (init_size, init_mtime, mut init_flags, old_slot_to_reparent, link_target) =
                    if let Some(pr) = paired_rename {
                        let f = if pr.was_stale {
                            ev.flags | FLAG_METADATA_STALE
                        } else {
                            ev.flags
                        };
                        let target = if pr.is_primary {
                            LinkTarget::Primary
                        } else {
                            LinkTarget::ReplaceExtra(pr.old_slot)
                        };
                        (pr.size, pr.mtime, f, Some((pr.old_slot, pr.is_dir)), target)
                    } else if let Some((matched_slot, is_primary)) = self.find_matching_slot(
                        volume_idx,
                        ev.file_id,
                        Some(resolved_parent),
                        &ev.name,
                    ) {
                        // Replay/in-place update of an existing primary or secondary hard link
                        // matching exact `(parent_slot, Unicode-lowercased name)`.
                        let idx = matched_slot as usize;
                        let mf = u16::from(self.flags[idx]);
                        let is_dir = (mf & FLAG_IS_DIR) != 0;
                        let sz = self.size_at(idx);
                        let mt = self.mtimes[idx];
                        let stale = (mf & FLAG_METADATA_STALE) != 0;
                        if matched_slot != root_slot {
                            self.mark_tombstone_slot(matched_slot);
                        }
                        let f = if stale || ev.kind == UsnChangeKind::Create {
                            ev.flags | FLAG_METADATA_STALE
                        } else {
                            ev.flags
                        };
                        let target = if is_primary {
                            LinkTarget::Primary
                        } else {
                            LinkTarget::ReplaceExtra(matched_slot)
                        };
                        (sz, mt, f, Some((matched_slot, is_dir)), target)
                    } else if let Some(old_slot) =
                        self.mft_to_slot[volume_idx].get(&ev.file_id).copied()
                    {
                        let idx = old_slot as usize;
                        let of = u16::from(self.flags[idx]);
                        let is_dir = (of & FLAG_IS_DIR) != 0;
                        let sz = self.size_at(idx);
                        let mt = self.mtimes[idx];
                        let stale = (of & FLAG_METADATA_STALE) != 0;
                        if ev.kind == UsnChangeKind::Create
                            && !is_dir
                            && !ev.is_dir
                            && (of & FLAG_TOMBSTONE) == 0
                        {
                            // New NTFS hard link at a distinct path for an existing live file_id.
                            let f = if stale {
                                ev.flags | FLAG_METADATA_STALE
                            } else {
                                ev.flags
                            };
                            (sz, mt, f, None, LinkTarget::NewExtra)
                        } else {
                            if old_slot != root_slot {
                                self.mark_tombstone_slot(old_slot);
                            }
                            let f = if stale || ev.kind == UsnChangeKind::Create {
                                ev.flags | FLAG_METADATA_STALE
                            } else {
                                ev.flags
                            };
                            (sz, mt, f, Some((old_slot, is_dir)), LinkTarget::Primary)
                        }
                    } else {
                        // Brand-new entry: never leave silent zero-valued metadata marked current!
                        (
                            0,
                            0,
                            ev.flags | FLAG_METADATA_STALE,
                            None,
                            LinkTarget::Primary,
                        )
                    };

                if ev.is_dir {
                    init_flags |= FLAG_IS_DIR;
                }

                // Prevent moving/reparenting a directory under itself or one of its descendants.
                if let Some((old_slot, true)) = old_slot_to_reparent
                    && (old_slot == resolved_parent
                        || self.is_ancestor_or_self(old_slot, resolved_parent))
                {
                    if old_slot != root_slot {
                        self.mark_tombstone_slot(old_slot);
                    }
                    self.mft_to_slot[volume_idx].remove(&ev.file_id);
                    self.volumes[volume_idx].sync_state = VolumeSyncState::NeedsRescan;
                    return Ok(false);
                }

                // Preserve directory slots on rename/move/replay so child parent pointers stay valid
                // without an O(N) full-column `reparent_children` scan.
                let new_slot = if let Some((old_slot, true)) = old_slot_to_reparent
                    && old_slot != root_slot
                    && matches!(link_target, LinkTarget::Primary)
                {
                    self.try_update_slot_in_place(
                        old_slot,
                        resolved_parent,
                        &ev.name,
                        init_size,
                        init_mtime,
                        init_flags,
                    )?;
                    self.mft_to_slot[volume_idx].insert(ev.file_id, old_slot);
                    old_slot
                } else {
                    let s = self.try_push_entry_raw(
                        resolved_parent,
                        &ev.name,
                        init_size,
                        init_mtime,
                        init_flags,
                    )?;
                    match link_target {
                        LinkTarget::Primary => {
                            self.mft_to_slot[volume_idx].insert(ev.file_id, s);
                        }
                        LinkTarget::NewExtra => {
                            self.mft_extra_slots[volume_idx]
                                .entry(ev.file_id)
                                .or_default()
                                .push(s);
                        }
                        LinkTarget::ReplaceExtra(old_slot) => {
                            self.replace_extra_slot(volume_idx, ev.file_id, old_slot, s);
                        }
                    }
                    s
                };

                // Refresh metadata immediately if stale or Create (when a MetadataProvider is present).
                if (u16::from(self.flags[new_slot as usize]) & FLAG_METADATA_STALE) != 0 {
                    if self.refresh_slot_metadata(new_slot, provider, path_buf) {
                        report.metadata_refreshed += 1;
                    } else {
                        report.metadata_refresh_failures += 1;
                    }
                }

                Ok(true)
            }
            UsnChangeKind::DataModified | UsnChangeKind::BasicInfoChange => {
                let all_slots = self.slots_for_file_id(volume_idx, ev.file_id);
                for slot in all_slots {
                    if (u16::from(self.flags[slot as usize]) & FLAG_TOMBSTONE) == 0 {
                        if self.refresh_slot_metadata(slot, provider, path_buf) {
                            report.metadata_refreshed += 1;
                        } else {
                            report.metadata_refresh_failures += 1;
                        }
                    }
                }
                Ok(true)
            }
            UsnChangeKind::Other => {
                if (ev.reason & USN_REASON_HARD_LINK_CHANGE) != 0 {
                    // Reconcile existing hard-link slots: refresh live links and tombstone
                    // unlinked paths returning `NotFound` (promoting an extra slot if primary died).
                    let all_slots = self.slots_for_file_id(volume_idx, ev.file_id);
                    for slot in all_slots {
                        if (u16::from(self.flags[slot as usize]) & FLAG_TOMBSTONE) != 0 {
                            continue;
                        }
                        if let Some(prov) = provider
                            && self.try_resolve_path(slot, path_buf).is_ok()
                        {
                            match prov.fetch_metadata(path_buf) {
                                Ok(meta) => {
                                    let idx = slot as usize;
                                    self.set_size_at(idx, meta.size);
                                    self.mtimes[idx] = meta.mtime_unix_secs;
                                    self.clear_stale_slot(slot);
                                    if let Some(attr_flags) = meta.flags {
                                        let preserved = u16::from(self.flags[idx])
                                            & (FLAG_TOMBSTONE | FLAG_MIXED_CASE);
                                        let safe_attrs = attr_flags
                                            & (FLAG_IS_DIR
                                                | FLAG_HIDDEN
                                                | FLAG_SYSTEM
                                                | FLAG_REPARSE);
                                        self.flags[idx] = (preserved | safe_attrs) as u8;
                                    }
                                    report.metadata_refreshed += 1;
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                    self.remove_link_slot_and_promote(
                                        volume_idx, ev.file_id, slot, root_slot,
                                    );
                                }
                                Err(_) => {
                                    self.mark_stale_slot(slot);
                                    report.metadata_refresh_failures += 1;
                                }
                            }
                        } else {
                            self.mark_stale_slot(slot);
                            report.metadata_refresh_failures += 1;
                        }
                    }

                    // If `(ev.parent_id, ev.name)` describes a newly added hard link present on disk,
                    // insert it into `mft_to_slot` (or `mft_extra_slots` when a primary already exists).
                    if !ev.name.is_empty() && !ev.is_dir {
                        let parent_slot = if ev.parent_id == NTFS_ROOT_RECORD_ID {
                            Some(root_slot)
                        } else {
                            self.mft_to_slot[volume_idx].get(&ev.parent_id).copied()
                        };
                        if let Some(p_slot) = parent_slot
                            && self
                                .find_matching_slot(volume_idx, ev.file_id, Some(p_slot), &ev.name)
                                .is_none()
                            && let Some(prov) = provider
                            && self.try_resolve_path(p_slot, path_buf).is_ok()
                        {
                            path_buf.push('\\');
                            path_buf.push_str(&ev.name);
                            if let Ok(meta) = prov.fetch_metadata(path_buf) {
                                let safe_attrs = meta.flags.unwrap_or(0)
                                    & (FLAG_IS_DIR | FLAG_HIDDEN | FLAG_SYSTEM | FLAG_REPARSE);
                                let new_flags = (ev.flags
                                    & !(FLAG_TOMBSTONE | FLAG_METADATA_STALE))
                                    | safe_attrs;
                                let new_slot = self.try_push_entry_raw(
                                    p_slot,
                                    &ev.name,
                                    meta.size,
                                    meta.mtime_unix_secs,
                                    new_flags,
                                )?;
                                if !self.mft_to_slot[volume_idx].contains_key(&ev.file_id) {
                                    self.mft_to_slot[volume_idx].insert(ev.file_id, new_slot);
                                } else {
                                    self.mft_extra_slots[volume_idx]
                                        .entry(ev.file_id)
                                        .or_default()
                                        .push(new_slot);
                                }
                                report.metadata_refreshed += 1;
                            }
                        }
                    }
                    return Ok(true);
                }

                let invalidates_meta = (ev.reason
                    & (USN_REASON_DATA_OVERWRITE
                        | USN_REASON_DATA_EXTEND
                        | USN_REASON_DATA_TRUNCATION
                        | USN_REASON_FILE_CREATE
                        | USN_REASON_BASIC_INFO_CHANGE))
                    != 0;
                if invalidates_meta {
                    let all_slots = self.slots_for_file_id(volume_idx, ev.file_id);
                    for slot in all_slots {
                        if (u16::from(self.flags[slot as usize]) & FLAG_TOMBSTONE) == 0 {
                            if self.refresh_slot_metadata(slot, provider, path_buf) {
                                report.metadata_refreshed += 1;
                            } else {
                                report.metadata_refresh_failures += 1;
                            }
                        }
                    }
                }
                Ok(true)
            }
        }
    }

    fn drain_resolvable_orphans(
        &mut self,
        volume_idx: usize,
        provider: Option<&dyn MetadataProvider>,
        path_buf: &mut String,
        report: &mut UsnApplyReport,
    ) -> Result<(), IndexerError> {
        loop {
            if self.pending_orphans[volume_idx].is_empty() {
                break;
            }
            let queued = std::mem::take(&mut self.pending_orphans[volume_idx]);
            let mut still_pending = Vec::new();
            let mut progress = false;

            for ev in queued {
                if self
                    .apply_single_usn_event(volume_idx, &ev, provider, path_buf, report, false)?
                {
                    report.resolved_orphans += 1;
                    progress = true;
                } else {
                    still_pending.push(ev);
                }
            }
            self.pending_orphans[volume_idx] = still_pending;
            if !progress {
                break;
            }
        }
        Ok(())
    }

    /// Validates journal identity and USN continuity before replaying incremental events,
    /// ensuring lossless scan-to-USN handoff and advancing the checkpoint **only** after commit.
    pub fn apply_usn_handoff(
        &mut self,
        volume_idx: usize,
        live_journal: UsnJournalCheckpoint,
        events: &[UsnChangeEvent],
        commit_next_usn: i64,
        provider: Option<&dyn MetadataProvider>,
    ) -> Result<UsnApplyReport, IndexerError> {
        let Some(vol) = self.volumes.get(volume_idx) else {
            return Err(IndexerError::InvalidVolumeIndex {
                volume_idx,
                count: self.volumes.len(),
            });
        };
        let drive = vol.drive_letter;
        if vol.sync_state == VolumeSyncState::NeedsRescan {
            return Err(IndexerError::IncrementalSyncDisabled {
                drive,
                reason: "volume requires full rescan".to_owned(),
            });
        }
        if !self.has_mft_mappings(volume_idx) {
            self.volumes[volume_idx].sync_state = VolumeSyncState::NeedsRescan;
            return Err(IndexerError::IncrementalSyncDisabled {
                drive,
                reason: "MFT-to-slot mappings are missing".to_owned(),
            });
        }
        if vol.journal_id != 0 && live_journal.journal_id != vol.journal_id {
            let expected = vol.journal_id;
            self.volumes[volume_idx].sync_state = VolumeSyncState::NeedsRescan;
            return Err(IndexerError::JournalIdMismatch {
                expected,
                actual: live_journal.journal_id,
            });
        }
        if vol.last_usn < live_journal.first_usn {
            let checkpoint_usn = vol.last_usn;
            self.volumes[volume_idx].sync_state = VolumeSyncState::NeedsRescan;
            return Err(IndexerError::JournalWrapped {
                checkpoint_usn,
                first_usn: live_journal.first_usn,
            });
        }

        let committed_usn = self.volumes[volume_idx].last_usn;
        let prev_len = self.len();
        let prev_tombstones = self.tombstone_count;
        let prev_orphans = self.pending_orphans[volume_idx].len();
        let mut report = UsnApplyReport::default();
        let mut path_buf = String::with_capacity(256);
        let mut max_processed_usn: Option<i64> = None;

        for ev in events {
            if ev.usn < committed_usn {
                report.skipped_already_committed += 1;
                continue;
            }
            let step_res = (|| -> Result<(), IndexerError> {
                let applied = self.apply_single_usn_event(
                    volume_idx,
                    ev,
                    provider,
                    &mut path_buf,
                    &mut report,
                    true,
                )?;
                if applied {
                    report.applied_events += 1;
                }
                max_processed_usn = Some(max_processed_usn.map_or(ev.usn, |m| m.max(ev.usn)));
                if !self.pending_orphans[volume_idx].is_empty()
                    && applied
                    && (ev.is_dir || (ev.flags & FLAG_IS_DIR) != 0)
                    && matches!(ev.kind, UsnChangeKind::Create | UsnChangeKind::RenameNew)
                {
                    self.drain_resolvable_orphans(
                        volume_idx,
                        provider,
                        &mut path_buf,
                        &mut report,
                    )?;
                }
                Ok(())
            })();
            if let Err(err) = step_res {
                let mutated = self.len() != prev_len
                    || self.tombstone_count != prev_tombstones
                    || self.pending_orphans[volume_idx].len() != prev_orphans
                    || report.applied_events > 0
                    || report.metadata_refreshed > 0;
                if mutated {
                    self.volumes[volume_idx].sync_state = VolumeSyncState::NeedsRescan;
                    self.version = self.version.wrapping_add(1);
                }
                return Err(err);
            }
        }

        // Advance journal checkpoint ONLY AFTER all mutations succeeded, strictly past the
        // highest processed USN so replaying the exact same batch is a true idempotent no-op.
        let min_next_usn = max_processed_usn
            .map(|u| u.saturating_add(1))
            .unwrap_or(committed_usn);
        let new_last_usn = commit_next_usn.max(min_next_usn).max(committed_usn);
        let v = &mut self.volumes[volume_idx];
        if v.journal_id == 0 {
            v.journal_id = live_journal.journal_id;
        }
        v.first_usn = live_journal.first_usn;
        v.last_usn = new_last_usn;
        if !self.pending_orphans[volume_idx].is_empty() {
            if self.pre_orphan_sync_state[volume_idx].is_none() {
                self.pre_orphan_sync_state[volume_idx] = Some(v.sync_state);
            }
            v.sync_state = VolumeSyncState::Partial;
        } else if let Some(prev_state) = self.pre_orphan_sync_state[volume_idx].take()
            && v.sync_state == VolumeSyncState::Partial
        {
            v.sync_state = prev_state;
        }

        self.version = self.version.wrapping_add(1);
        debug_assert!(self.validate_invariants().is_ok());
        Ok(report)
    }

    /// Applies incremental NTFS `$UsnJrnl` change events with an optional [`MetadataProvider`].
    ///
    /// Rejects volumes with missing MFT mappings (`IndexerError::IncrementalSyncDisabled`) instead
    /// of silently corrupting paths or advancing checkpoints.
    pub fn apply_usn_events_with_metadata(
        &mut self,
        volume_idx: usize,
        events: &[UsnChangeEvent],
        provider: Option<&dyn MetadataProvider>,
    ) -> Result<UsnApplyReport, IndexerError> {
        let Some(vol) = self.volumes.get(volume_idx) else {
            return Err(IndexerError::InvalidVolumeIndex {
                volume_idx,
                count: self.volumes.len(),
            });
        };
        let live_journal = UsnJournalCheckpoint {
            journal_id: vol.journal_id,
            first_usn: vol.first_usn,
            next_usn: vol.last_usn,
        };
        let commit_next = events
            .iter()
            .map(|e| e.usn.saturating_add(1))
            .max()
            .unwrap_or(vol.last_usn);
        self.apply_usn_handoff(volume_idx, live_journal, events, commit_next, provider)
    }

    /// Convenience wrapper applying USN events without a filesystem metadata provider (marks
    /// newly created / modified entries explicitly stale via [`FLAG_METADATA_STALE`]).
    pub fn apply_usn_events(&mut self, volume_idx: usize, events: &[UsnChangeEvent]) {
        let _ = self.apply_usn_events_with_metadata(volume_idx, events, None);
    }

    /// Refreshes all live entries marked [`FLAG_METADATA_STALE`] using `provider`.
    pub fn refresh_stale_metadata(
        &mut self,
        provider: &dyn MetadataProvider,
    ) -> MetadataRefreshReport {
        if self.stale_metadata_count == 0 {
            return MetadataRefreshReport::default();
        }
        let mut report = MetadataRefreshReport::default();
        let mut path_buf = String::with_capacity(256);
        for slot in 0..self.len() {
            let f = u16::from(self.flags[slot]);
            if (f & FLAG_TOMBSTONE) == 0 && (f & FLAG_METADATA_STALE) != 0 {
                if self.refresh_slot_metadata(slot as u32, Some(provider), &mut path_buf) {
                    report.refreshed += 1;
                } else {
                    report.failed += 1;
                }
            }
        }
        report.remaining_stale = self.stale_metadata_count;
        if report.refreshed > 0 {
            self.version = self.version.wrapping_add(1);
        }
        report
    }

    fn find_root_slot_for_path(&self, root: &Path) -> Option<u32> {
        let needle_raw = root.to_string_lossy();
        let needle_norm = needle_raw.replace('/', "\\");
        let needle = needle_norm.trim_end_matches('\\');
        let needle_lower = Self::lower_name_for_match(needle);
        for (idx, &p) in self.parents.iter().enumerate() {
            if p != ROOT_PARENT || (u16::from(self.flags[idx]) & FLAG_TOMBSTONE) != 0 {
                continue;
            }
            if self.lower_name_bytes(idx as u32) == needle_lower.as_ref() {
                return Some(idx as u32);
            }
        }
        None
    }

    fn find_child_slot(&self, parent_slot: u32, name: &str) -> Option<u32> {
        let needle = Self::lower_name_for_match(name);
        for (idx, &p) in self.parents.iter().enumerate() {
            if p == parent_slot
                && (u16::from(self.flags[idx]) & FLAG_TOMBSTONE) == 0
                && self.lower_name_bytes(idx as u32) == needle.as_ref()
            {
                return Some(idx as u32);
            }
        }
        None
    }

    fn resolve_dir_watch_parts(rel_path: &str) -> Vec<&str> {
        rel_path
            .split(['\\', '/'])
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .collect()
    }

    /// Applies a single unprivileged `ReadDirectoryChangesW` event incrementally to `self`,
    /// avoiding 30 s full-volume re-crawls on normal file creates, deletes, and renames.
    ///
    /// Returns `true` when handled cleanly (or harmlessly ignored for `Modified`), and `false`
    /// when caller must schedule a full reconciliation (`Overflow`, `Error`, or unresolved root).
    pub fn apply_directory_watch_event(
        &mut self,
        root: &Path,
        ev: &DirectoryWatchEvent,
        provider: &dyn MetadataProvider,
        pending_rename: &mut Option<(PathBufKey, u32)>,
    ) -> bool {
        match ev.kind {
            WatchEventKind::Overflow | WatchEventKind::Error => {
                *pending_rename = None;
                return false;
            }
            WatchEventKind::Modified => return true,
            WatchEventKind::Added
            | WatchEventKind::Removed
            | WatchEventKind::RenamedOld
            | WatchEventKind::RenamedNew => {}
        }

        let Some(root_slot) = self.find_root_slot_for_path(root) else {
            return false;
        };
        let parts = Self::resolve_dir_watch_parts(&ev.rel_path);
        let Some((&leaf, dir_parts)) = parts.split_last() else {
            return true;
        };

        // Resolve parent chain, creating missing intermediate directory nodes on Added/RenamedNew.
        let mut parent_slot = root_slot;
        let create_parents = matches!(ev.kind, WatchEventKind::Added | WatchEventKind::RenamedNew);
        let mut cur_path = root.to_path_buf();
        for seg in dir_parts {
            cur_path.push(seg);
            if let Some(child) = self.find_child_slot(parent_slot, seg) {
                parent_slot = child;
            } else if create_parents {
                let s = match self.try_push_entry_raw(parent_slot, seg, 0, 0, FLAG_IS_DIR) {
                    Ok(s) => s,
                    Err(_) => return false,
                };
                parent_slot = s;
            } else {
                // Parent not indexed on a remove/rename-old: nothing to drop.
                if ev.kind == WatchEventKind::RenamedOld {
                    *pending_rename = None;
                }
                return true;
            }
        }
        cur_path.push(leaf);

        match ev.kind {
            WatchEventKind::Added => {
                let full_str = cur_path.to_string_lossy();
                let Ok(meta) = provider.fetch_metadata(&full_str) else {
                    return true;
                };
                let flags = meta.flags.unwrap_or(0) & ALL_KNOWN_FLAGS;
                if let Some(existing) = self.find_child_slot(parent_slot, leaf) {
                    if self
                        .try_update_slot_in_place(
                            existing,
                            parent_slot,
                            leaf,
                            meta.size,
                            meta.mtime_unix_secs,
                            flags,
                        )
                        .is_err()
                    {
                        return false;
                    }
                } else if self
                    .try_push_entry_raw(parent_slot, leaf, meta.size, meta.mtime_unix_secs, flags)
                    .is_err()
                {
                    return false;
                }
                self.version = self.version.wrapping_add(1);
                true
            }
            WatchEventKind::Removed => {
                if let Some(slot) = self.find_child_slot(parent_slot, leaf)
                    && slot != root_slot
                {
                    self.mark_tombstone_slot(slot);
                    self.version = self.version.wrapping_add(1);
                    if self.tombstone_count >= 1024 {
                        self.compact_tombstones();
                    }
                }
                true
            }
            WatchEventKind::RenamedOld => {
                *pending_rename = self
                    .find_child_slot(parent_slot, leaf)
                    .filter(|&s| s != root_slot)
                    .map(|s| (root.to_string_lossy().into_owned(), s));
                true
            }
            WatchEventKind::RenamedNew => {
                let full_str = cur_path.to_string_lossy();
                let meta_opt = provider.fetch_metadata(&full_str).ok();
                let root_key = root.to_string_lossy();
                let paired = pending_rename
                    .take()
                    .filter(|(rk, _)| rk.eq_ignore_ascii_case(root_key.as_ref()))
                    .map(|(_, slot)| slot);
                if let Some(old_slot) = paired {
                    let is_dir = (u16::from(self.flags[old_slot as usize]) & FLAG_IS_DIR) != 0;
                    if is_dir && self.is_ancestor_or_self(old_slot, parent_slot) {
                        return false;
                    }
                    let (sz, mt, fl) = match meta_opt {
                        Some(m) => (m.size, m.mtime_unix_secs, m.flags.unwrap_or(0)),
                        None => (
                            self.size_at(old_slot as usize),
                            self.mtimes[old_slot as usize],
                            u16::from(self.flags[old_slot as usize])
                                & !(FLAG_TOMBSTONE | FLAG_MIXED_CASE),
                        ),
                    };
                    if let Some(dup) = self.find_child_slot(parent_slot, leaf)
                        && dup != old_slot
                        && dup != root_slot
                    {
                        self.mark_tombstone_slot(dup);
                    }
                    // Preserve slot in-place so child parent links stay intact on directory rename!
                    if self
                        .try_update_slot_in_place(old_slot, parent_slot, leaf, sz, mt, fl)
                        .is_err()
                    {
                        return false;
                    }
                    self.version = self.version.wrapping_add(1);
                } else if let Some(meta) = meta_opt {
                    let flags = meta.flags.unwrap_or(0) & ALL_KNOWN_FLAGS;
                    if let Some(existing) = self.find_child_slot(parent_slot, leaf) {
                        let _ = self.try_update_slot_in_place(
                            existing,
                            parent_slot,
                            leaf,
                            meta.size,
                            meta.mtime_unix_secs,
                            flags,
                        );
                    } else if self
                        .try_push_entry_raw(
                            parent_slot,
                            leaf,
                            meta.size,
                            meta.mtime_unix_secs,
                            flags,
                        )
                        .is_err()
                    {
                        return false;
                    }
                    self.version = self.version.wrapping_add(1);
                }
                true
            }
            WatchEventKind::Overflow | WatchEventKind::Error | WatchEventKind::Modified => true,
        }
    }

    /// Reclaims tombstone slots and cascade-removes any descendants whose ancestor was deleted,
    /// preserving exact multi-volume root and parent relationships (never attaching orphans to slot `0`).
    pub fn compact_tombstones(&mut self) {
        if self.tombstone_count == 0 {
            return;
        }
        let n = self.len();

        // Slots still referenced by an in-flight `pending_renames` entry (`RenameOld` seen,
        // `RenameNew` not yet processed) must be retained across compaction so their live
        // descendants are not cascade-deleted and `reparent_children` still finds them.
        let mut pinned_pending = vec![false; n];
        for renames in &self.pending_renames {
            for pr in renames.values() {
                if (pr.old_slot as usize) < n {
                    pinned_pending[pr.old_slot as usize] = true;
                }
            }
        }

        // Determine transitive liveness: an entry is alive iff neither it nor any ancestor is
        // genuinely tombstoned (excluding pinned pending-rename placeholders), out-of-bounds,
        // or cyclic.
        // State: 0 = unknown, 1 = visiting (cycle guard), 2 = alive, 3 = dead.
        let mut state = vec![0u8; n];
        for i in 0..n {
            if (u16::from(self.flags[i]) & FLAG_TOMBSTONE) != 0 && !pinned_pending[i] {
                state[i] = 3;
            }
        }

        let mut trail: Vec<usize> = Vec::with_capacity(64);
        for start in 0..n {
            if state[start] != 0 {
                continue;
            }
            trail.clear();
            let mut cur = start;
            let outcome = loop {
                if state[cur] == 2 {
                    break 2u8;
                }
                if state[cur] == 3 || state[cur] == 1 {
                    break 3u8;
                }
                state[cur] = 1;
                trail.push(cur);
                let p = self.parents[cur];
                if p == ROOT_PARENT {
                    break 2u8;
                }
                if (p as usize) >= n {
                    break 3u8;
                }
                cur = p as usize;
            };
            for &node in &trail {
                state[node] = outcome;
            }
        }

        let live_count = state.iter().filter(|&&s| s == 2).count();
        if live_count == n {
            // Every tombstone is currently pinned by an unresolved pending rename; nothing to reclaim.
            return;
        }
        let mut rebuilt = Self::with_capacity(live_count, 22);
        let mut remap = vec![ROOT_PARENT; n];
        let mut name_buf = String::with_capacity(64);

        for old_slot in 0..n {
            if state[old_slot] != 2 {
                continue;
            }
            name_buf.clear();
            self.write_display_name(old_slot as u32, &mut name_buf);
            let old_flags = u16::from(self.flags[old_slot]);
            let base_flags = old_flags & !(FLAG_TOMBSTONE | FLAG_MIXED_CASE);
            let new_slot = rebuilt
                .try_push_entry_raw(
                    self.parents[old_slot],
                    &name_buf,
                    self.size_at(old_slot),
                    self.mtimes[old_slot],
                    base_flags,
                )
                .expect("compaction shrinks index and cannot exceed capacity");
            if pinned_pending[old_slot] && (old_flags & FLAG_TOMBSTONE) != 0 {
                rebuilt.mark_tombstone_slot(new_slot);
            }
            remap[old_slot] = new_slot;
        }

        // Every live non-root entry is guaranteed to have a live remapped parent (`!= ROOT_PARENT`).
        for p in &mut rebuilt.parents {
            if *p != ROOT_PARENT {
                let mapped = remap[*p as usize];
                debug_assert_ne!(mapped, ROOT_PARENT, "live entry cannot have dead parent");
                *p = mapped;
            }
        }

        let mut new_volumes = Vec::with_capacity(self.volumes.len());
        let mut new_mft_maps = Vec::with_capacity(self.mft_to_slot.len());
        let mut new_extra_maps = Vec::with_capacity(self.mft_extra_slots.len());
        let mut new_pending_renames = Vec::with_capacity(self.pending_renames.len());
        let mut new_pending_orphans = Vec::with_capacity(self.pending_orphans.len());
        let mut new_pre_orphan_sync_state = Vec::with_capacity(self.pre_orphan_sync_state.len());

        for vi in 0..self.volumes.len() {
            let mut v = self.volumes[vi].clone();
            let remapped_root = remap
                .get(v.root_slot as usize)
                .copied()
                .unwrap_or(ROOT_PARENT);
            if remapped_root == ROOT_PARENT {
                // Volume root itself was removed — drop this volume cleanly instead of pointing it
                // at another volume's slot 0.
                continue;
            }
            v.root_slot = remapped_root;
            new_volumes.push(v);

            let mut pairs: Vec<(u64, u32)> = self.mft_to_slot[vi]
                .iter()
                .filter_map(|(fid, old_slot)| {
                    let ns = *remap.get(old_slot as usize)?;
                    (ns != ROOT_PARENT).then_some((fid, ns))
                })
                .collect();

            let mut extra_map: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
            for (&fid, old_slots) in &self.mft_extra_slots[vi] {
                let mut live_extra: Vec<u32> = old_slots
                    .iter()
                    .filter_map(|&os| {
                        let ns = *remap.get(os as usize)?;
                        (ns != ROOT_PARENT).then_some(ns)
                    })
                    .collect();
                if live_extra.is_empty() {
                    continue;
                }
                if !pairs.iter().any(|&(pfid, _)| pfid == fid) {
                    let promoted = live_extra.remove(0);
                    pairs.push((fid, promoted));
                }
                if !live_extra.is_empty() {
                    extra_map.insert(fid, live_extra);
                }
            }

            new_mft_maps.push(MftSlotTable::from_pairs(pairs));
            new_extra_maps.push(extra_map);

            let renames = self.pending_renames[vi]
                .iter()
                .filter_map(|(&fid, &pr)| {
                    let ns = *remap.get(pr.old_slot as usize)?;
                    (ns != ROOT_PARENT).then_some((fid, PendingRename { old_slot: ns, ..pr }))
                })
                .collect();
            new_pending_renames.push(renames);
            new_pending_orphans.push(self.pending_orphans[vi].clone());
            new_pre_orphan_sync_state.push(self.pre_orphan_sync_state[vi]);
        }

        rebuilt.volumes = new_volumes;
        rebuilt.mft_to_slot = new_mft_maps;
        rebuilt.mft_extra_slots = new_extra_maps;
        rebuilt.pending_renames = new_pending_renames;
        rebuilt.pending_orphans = new_pending_orphans;
        rebuilt.pre_orphan_sync_state = new_pre_orphan_sync_state;
        rebuilt.index_id = self.index_id;
        rebuilt.version = self.version.wrapping_add(1);
        rebuilt.shrink_to_fit();
        debug_assert!(rebuilt.validate_invariants().is_ok());
        *self = rebuilt;
    }

    /// Computes exact SoA RAM footprint across hot, cold, original-case, and lookup tables.
    #[must_use]
    pub fn memory_breakdown(&self) -> IndexMemoryBreakdown {
        let entry_count = self.len();
        let dir_count = self
            .flags
            .iter()
            .filter(|&&f| {
                let fu = u16::from(f);
                (fu & FLAG_IS_DIR) != 0 && (fu & FLAG_TOMBSTONE) == 0
            })
            .count();

        let hot_bytes = self.name_lower_slab.capacity()
            + self.name_spans.capacity() * size_of::<NameSpan>()
            + self.sig_masks.capacity() * size_of::<u64>();
        let cold_bytes = self.parents.capacity() * size_of::<u32>()
            + self.sizes_u32.capacity() * size_of::<u32>()
            + self.large_sizes.capacity() * (size_of::<u32>() + size_of::<u64>() + 8)
            + self.mtimes.capacity() * size_of::<u32>()
            + self.flags.capacity() * size_of::<u8>();
        let orig_bytes = self.ascii_case_slots.capacity() * size_of::<u32>()
            + self.ascii_case_masks.capacity() * size_of::<u64>()
            + self.orig_refs.capacity() * size_of::<OrigNameRef>()
            + self.name_orig_slab.capacity();
        let mft_map_bytes: usize = self.mft_to_slot.iter().map(MftSlotTable::heap_bytes).sum();
        let extra_map_bytes: usize = self
            .mft_extra_slots
            .iter()
            .map(|m| {
                m.capacity() * (size_of::<u64>() + size_of::<Vec<u32>>() + 8)
                    + m.values()
                        .map(|v| v.capacity() * size_of::<u32>())
                        .sum::<usize>()
            })
            .sum();
        let pending_bytes: usize = self
            .pending_renames
            .iter()
            .map(|m| m.capacity() * (size_of::<u64>() + size_of::<PendingRename>() + 8))
            .sum::<usize>()
            + self
                .pending_orphans
                .iter()
                .map(|v| v.capacity() * size_of::<UsnChangeEvent>())
                .sum::<usize>()
            + self.volumes.capacity() * size_of::<IndexedVolumeMeta>();
        let lookup_bytes =
            self.ext_table.heap_bytes() + mft_map_bytes + extra_map_bytes + pending_bytes;
        let total_bytes = hot_bytes + cold_bytes + orig_bytes + lookup_bytes;

        IndexMemoryBreakdown {
            entry_count,
            live_count: entry_count.saturating_sub(self.tombstone_count),
            dir_count,
            hot_bytes,
            cold_bytes,
            orig_bytes,
            lookup_bytes,
            total_bytes,
            bytes_per_entry: if entry_count > 0 {
                total_bytes as f64 / entry_count as f64
            } else {
                0.0
            },
        }
    }

    /// Generates a deterministic, realistic Windows directory tree of `count` entries for benchmarking.
    #[must_use]
    pub fn generate_synthetic(count: usize) -> Self {
        const TOP_DIRS: [&str; 8] = [
            "Windows",
            "Program Files",
            "Users",
            "ML_Projects",
            "Games",
            "Tools",
            "Data",
            "SDKs",
        ];
        const SUB_DIRS: [&str; 12] = [
            "src", "target", "assets", "docs", "include", "bin", "shaders", "tests", "cache",
            "config", "models", "scripts",
        ];
        const PREFIXES: [&str; 16] = [
            "config",
            "LappyTaskbar",
            "readme",
            "Cargo",
            "compositor",
            "invoice",
            "System32",
            "backdrop",
            "telemetry",
            "window_mgr",
            "kernel_log",
            "AppSettings",
            "shader_glass",
            "database",
            "benchmark",
            "UserProfile",
        ];
        const EXTS: [&str; 12] = [
            "rs", "toml", "json", "md", "exe", "dll", "png", "wgsl", "log", "pdf", "txt", "bin",
        ];

        let mut index = Self::with_capacity(count, 22);
        if count == 0 {
            return index;
        }
        let root_slot = index
            .try_push_entry_raw(ROOT_PARENT, "C:", 0, 1_750_000_000, FLAG_IS_DIR)
            .expect("synthetic root");
        if count == 1 {
            return index;
        }

        let mut dir_slots = Vec::with_capacity((count / 10).max(64));
        for d in TOP_DIRS {
            if index.len() >= count {
                break;
            }
            let s = index
                .try_push_entry_raw(root_slot, d, 0, 1_750_000_000, FLAG_IS_DIR)
                .expect("synthetic top dir");
            dir_slots.push(s);
        }

        let target_dirs = (count / 12).max(dir_slots.len());
        let mut dir_seq = 0usize;
        while index.len() < count && dir_slots.len() < target_dirs {
            let parent = dir_slots[dir_seq % dir_slots.len()];
            let sub = SUB_DIRS[dir_seq % SUB_DIRS.len()];
            let name = if dir_seq < 64 {
                sub.to_owned()
            } else {
                format!("{sub}_{}", dir_seq / SUB_DIRS.len())
            };
            let s = index
                .try_push_entry_raw(
                    parent,
                    &name,
                    0,
                    1_750_000_000 + (dir_seq as u32 % 100_000),
                    FLAG_IS_DIR,
                )
                .expect("synthetic sub dir");
            dir_slots.push(s);
            dir_seq += 1;
        }

        let mut file_seq = 0usize;
        while index.len() < count {
            let parent = dir_slots[file_seq % dir_slots.len()];
            let prefix = PREFIXES[(file_seq * 7 + 3) % PREFIXES.len()];
            let ext = EXTS[(file_seq * 5 + 1) % EXTS.len()];
            let name = format!("{prefix}_{file_seq}.{ext}");
            let size = (((file_seq as u64).wrapping_mul(2654435761)) % 25_000_000) + 128;
            let mtime = 1_740_000_000 + ((file_seq as u32).wrapping_mul(17) % 25_000_000);
            index
                .try_push_entry_raw(parent, &name, size, mtime, 0)
                .expect("synthetic file");
            file_seq += 1;
        }

        index.shrink_to_fit();
        index
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct MockMetadata(HashMap<String, EntryMetadata>);

    impl MetadataProvider for MockMetadata {
        fn fetch_metadata(&self, full_path: &str) -> Result<EntryMetadata, std::io::Error> {
            self.0
                .get(full_path)
                .copied()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
        }
    }

    #[test]
    fn checked_conversion_helpers_guard_u16_and_u32_boundaries() {
        assert_eq!(checked_slot_index(0).unwrap(), 0);
        assert_eq!(
            checked_slot_index((ROOT_PARENT - 1) as usize).unwrap(),
            ROOT_PARENT - 1
        );
        assert!(matches!(
            checked_slot_index(ROOT_PARENT as usize),
            Err(IndexerError::CapacityExceeded {
                field: "slot_index",
                ..
            })
        ));

        assert_eq!(checked_name_len(u16::MAX as usize).unwrap(), u16::MAX);
        assert!(matches!(
            checked_name_len(u16::MAX as usize + 1),
            Err(IndexerError::CapacityExceeded {
                field: "name_byte_len",
                ..
            })
        ));

        assert_eq!(
            checked_slab_offset(u32::MAX as usize - 10, 10).unwrap(),
            u32::MAX - 10
        );
        assert!(matches!(
            checked_slab_offset(u32::MAX as usize - 10, 11),
            Err(IndexerError::CapacityExceeded {
                field: "name_slab_offset",
                ..
            })
        ));
    }

    #[test]
    fn resolve_path_handles_deep_trees_beyond_64_levels_and_rejects_cycles() {
        let mut idx = FileIndex::new();
        let mut parent = idx
            .try_push_entry(ROOT_PARENT, "C:", 0, 100, FLAG_IS_DIR)
            .unwrap();
        for level in 0..80 {
            parent = idx
                .try_push_entry(parent, &format!("d{level}"), 0, 100, FLAG_IS_DIR)
                .unwrap();
        }
        let leaf = idx.try_push_entry(parent, "deep.txt", 42, 100, 0).unwrap();

        let mut path = String::new();
        idx.try_resolve_path(leaf, &mut path)
            .expect("depth 82 must resolve without truncation");
        assert!(path.starts_with("C:\\d0\\d1\\"));
        assert!(path.ends_with("\\d79\\deep.txt"));
        assert_eq!(path.matches('\\').count(), 81);

        // Inject a parent cycle internally and verify explicit cycle error
        idx.parents[2] = 5;
        idx.parents[5] = 2;
        assert_eq!(
            idx.try_resolve_path(5, &mut path),
            Err(PathResolveError::ParentCycleDetected { slot: 5 })
        );
        assert!(!idx.resolve_path(5, &mut path));
        assert!(path.is_empty());

        // Inject an out-of-bounds parent and verify explicit error
        idx.parents[1] = 999_999;
        assert!(matches!(
            idx.try_resolve_path(1, &mut path),
            Err(PathResolveError::InvalidParentReference { .. })
        ));
    }

    #[test]
    fn compaction_cascades_deleted_parent_descendants_across_multiple_volumes() {
        let c_recs = vec![
            RawFileRecord {
                file_id: 10,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "DeleteMe".to_owned(),
                size: 0,
                mtime_unix_secs: 100,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 11,
                parent_id: 10,
                name: "Nested".to_owned(),
                size: 0,
                mtime_unix_secs: 100,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 12,
                parent_id: 11,
                name: "orphan.txt".to_owned(),
                size: 12,
                mtime_unix_secs: 100,
                flags: 0,
            },
            RawFileRecord {
                file_id: 13,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "KeepC.txt".to_owned(),
                size: 50,
                mtime_unix_secs: 100,
                flags: 0,
            },
        ];
        let d_recs = vec![RawFileRecord {
            file_id: 20,
            parent_id: NTFS_ROOT_RECORD_ID,
            name: "KeepD.txt".to_owned(),
            size: 77,
            mtime_unix_secs: 200,
            flags: 0,
        }];

        let mut idx = FileIndex::from_mft_records('C', c_recs, None);
        idx.try_add_mft_volume('D', d_recs, None, VolumeSyncState::Offline)
            .unwrap();

        // Delete parent directory "DeleteMe" on C:
        idx.apply_usn_events_with_metadata(
            0,
            &[UsnChangeEvent {
                usn: 10,
                file_id: 10,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "DeleteMe".to_owned(),
                is_dir: true,
                flags: FLAG_IS_DIR,
                reason: 0,
                kind: UsnChangeKind::Delete,
            }],
            None,
        )
        .unwrap();

        idx.compact_tombstones();
        idx.validate_invariants()
            .expect("valid invariants after compaction");

        // C:, KeepC.txt, D:, KeepD.txt = 4 live entries; Nested and orphan.txt must be gone!
        assert_eq!(idx.len(), 4);
        let mut p = String::new();
        let d_slot = idx.slot_for_file_id(1, 20).expect("D: file preserved");
        idx.try_resolve_path(d_slot, &mut p).unwrap();
        assert_eq!(p, "D:\\KeepD.txt");
    }

    #[test]
    fn usn_unresolved_parents_queue_and_resolve_when_parent_arrives() {
        let mut idx = FileIndex::from_mft_records('C', Vec::new(), None);

        // Child arrives BEFORE parent directory (out-of-order): must NOT attach to C:\!
        let rep1 = idx
            .apply_usn_events_with_metadata(
                0,
                &[UsnChangeEvent {
                    usn: 10,
                    file_id: 50,
                    parent_id: 40,
                    name: "child.rs".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: 0,
                    kind: UsnChangeKind::Create,
                }],
                None,
            )
            .unwrap();
        assert_eq!(rep1.queued_orphans, 1);
        assert_eq!(idx.unresolved_orphan_count(0), 1);
        assert!(idx.slot_for_file_id(0, 50).is_none());

        // Parent directory arrives later -> queued child resolves under C:\ParentDir\child.rs!
        let rep2 = idx
            .apply_usn_events_with_metadata(
                0,
                &[UsnChangeEvent {
                    usn: 11,
                    file_id: 40,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "ParentDir".to_owned(),
                    is_dir: true,
                    flags: FLAG_IS_DIR,
                    reason: 0,
                    kind: UsnChangeKind::Create,
                }],
                None,
            )
            .unwrap();
        assert_eq!(rep2.resolved_orphans, 1);
        assert_eq!(idx.unresolved_orphan_count(0), 0);

        let child_slot = idx.slot_for_file_id(0, 50).expect("child resolved");
        let mut path = String::new();
        idx.try_resolve_path(child_slot, &mut path).unwrap();
        assert_eq!(path, "C:\\ParentDir\\child.rs");
    }

    #[test]
    fn usn_metadata_updates_refresh_or_mark_stale_and_handoff_validates_journal() {
        let cp = UsnJournalCheckpoint {
            journal_id: 0xAA11,
            first_usn: 100,
            next_usn: 500,
        };
        let recs = vec![RawFileRecord {
            file_id: 20,
            parent_id: NTFS_ROOT_RECORD_ID,
            name: "doc.txt".to_owned(),
            size: 10,
            mtime_unix_secs: 1_700_000_000,
            flags: 0,
        }];
        let mut idx = FileIndex::from_mft_records('C', recs, Some(cp));

        // 1. DataModified without provider marks entry explicitly stale
        let rep = idx
            .apply_usn_handoff(
                0,
                cp,
                &[UsnChangeEvent {
                    usn: 510,
                    file_id: 20,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "doc.txt".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: USN_REASON_DATA_EXTEND,
                    kind: UsnChangeKind::DataModified,
                }],
                520,
                None,
            )
            .unwrap();
        assert_eq!(rep.metadata_refresh_failures, 1);
        assert_eq!(idx.stale_metadata_count(), 1);
        assert_eq!(idx.volumes()[0].last_usn, 520);

        // 2. Refresh stale metadata via MockMetadata clears stale flag & updates size/mtime
        let mut map = HashMap::new();
        map.insert(
            "C:\\doc.txt".to_owned(),
            EntryMetadata {
                size: 4096,
                mtime_unix_secs: 1_750_000_000,
                flags: None,
            },
        );
        let provider = MockMetadata(map);
        let ref_rep = idx.refresh_stale_metadata(&provider);
        assert_eq!(ref_rep.refreshed, 1);
        assert_eq!(ref_rep.remaining_stale, 0);
        let slot = idx.slot_for_file_id(0, 20).unwrap();
        assert_eq!(idx.entry_size(slot), Some(4096));
        assert_eq!(idx.entry_mtime(slot), Some(1_750_000_000));

        // 3. Journal wraparound must fail with JournalWrapped and mark volume NeedsRescan
        let wrapped = UsnJournalCheckpoint {
            journal_id: 0xAA11,
            first_usn: 900,
            next_usn: 1000,
        };
        assert!(matches!(
            idx.apply_usn_handoff(0, wrapped, &[], 1000, None),
            Err(IndexerError::JournalWrapped { .. })
        ));
        assert_eq!(idx.volume_sync_state(0), Some(VolumeSyncState::NeedsRescan));
        assert_eq!(idx.volumes()[0].last_usn, 520); // checkpoint must NOT advance!
    }

    #[test]
    fn directory_rename_reparents_children_and_preserves_paths() {
        let recs = vec![
            RawFileRecord {
                file_id: 10,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "OldDir".to_owned(),
                size: 0,
                mtime_unix_secs: 100,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 11,
                parent_id: 10,
                name: "inside.rs".to_owned(),
                size: 512,
                mtime_unix_secs: 101,
                flags: 0,
            },
        ];
        let mut idx = FileIndex::from_mft_records('C', recs, None);
        idx.apply_usn_events_with_metadata(
            0,
            &[
                UsnChangeEvent {
                    usn: 1,
                    file_id: 10,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "OldDir".to_owned(),
                    is_dir: true,
                    flags: FLAG_IS_DIR,
                    reason: 0,
                    kind: UsnChangeKind::RenameOld,
                },
                UsnChangeEvent {
                    usn: 2,
                    file_id: 10,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "NewDir".to_owned(),
                    is_dir: true,
                    flags: FLAG_IS_DIR,
                    reason: 0,
                    kind: UsnChangeKind::RenameNew,
                },
            ],
            None,
        )
        .unwrap();

        let child_slot = idx.slot_for_file_id(0, 11).unwrap();
        let mut path = String::new();
        idx.try_resolve_path(child_slot, &mut path).unwrap();
        assert_eq!(path, "C:\\NewDir\\inside.rs");

        idx.compact_tombstones();
        let child_slot2 = idx.slot_for_file_id(0, 11).unwrap();
        idx.try_resolve_path(child_slot2, &mut path).unwrap();
        assert_eq!(path, "C:\\NewDir\\inside.rs");
    }

    #[test]
    fn compact_tombstones_between_split_rename_old_and_new_preserves_subtree() {
        let recs = vec![
            RawFileRecord {
                file_id: 9,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "doomed.tmp".to_owned(),
                size: 10,
                mtime_unix_secs: 90,
                flags: 0,
            },
            RawFileRecord {
                file_id: 10,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "Projects".to_owned(),
                size: 0,
                mtime_unix_secs: 100,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 11,
                parent_id: 10,
                name: "Nested".to_owned(),
                size: 0,
                mtime_unix_secs: 101,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 12,
                parent_id: 11,
                name: "deep.rs".to_owned(),
                size: 2048,
                mtime_unix_secs: 102,
                flags: 0,
            },
        ];
        let mut idx = FileIndex::from_mft_records('C', recs, None);

        // Batch 1: delete an unrelated file (so compaction genuinely shrinks slots) AND emit
        // RenameOld for `Projects` without its matching RenameNew yet.
        idx.apply_usn_events_with_metadata(
            0,
            &[
                UsnChangeEvent {
                    usn: 1,
                    file_id: 9,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "doomed.tmp".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: 0,
                    kind: UsnChangeKind::Delete,
                },
                UsnChangeEvent {
                    usn: 2,
                    file_id: 10,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "Projects".to_owned(),
                    is_dir: true,
                    flags: FLAG_IS_DIR,
                    reason: 0,
                    kind: UsnChangeKind::RenameOld,
                },
            ],
            None,
        )
        .unwrap();

        // Compact tombstones while `Projects` rename is in flight: `doomed.tmp` is reclaimed,
        // while `Projects`'s placeholder and its entire subtree MUST remain intact.
        idx.compact_tombstones();
        assert!(idx.slot_for_file_id(0, 9).is_none());
        assert!(idx.slot_for_file_id(0, 11).is_some());
        assert!(idx.slot_for_file_id(0, 12).is_some());

        // Batch 2: matching RenameNew arrives and renames `Projects` -> `Workspace`.
        idx.apply_usn_events_with_metadata(
            0,
            &[UsnChangeEvent {
                usn: 3,
                file_id: 10,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "Workspace".to_owned(),
                is_dir: true,
                flags: FLAG_IS_DIR,
                reason: 0,
                kind: UsnChangeKind::RenameNew,
            }],
            None,
        )
        .unwrap();

        let deep_slot = idx
            .slot_for_file_id(0, 12)
            .expect("descendant must survive");
        let mut path = String::new();
        idx.try_resolve_path(deep_slot, &mut path).unwrap();
        assert_eq!(path, "C:\\Workspace\\Nested\\deep.rs");

        // Next compaction cleanly reclaims the now-resolved placeholder tombstone.
        idx.compact_tombstones();
        assert_eq!(idx.tombstone_count(), 0);
        let deep_slot2 = idx
            .slot_for_file_id(0, 12)
            .expect("descendant after final compact");
        idx.try_resolve_path(deep_slot2, &mut path).unwrap();
        assert_eq!(path, "C:\\Workspace\\Nested\\deep.rs");
    }

    #[test]
    fn from_mft_scan_result_usn_enum_marks_entries_stale_and_search_fresh_hydrates() {
        use crate::query::{SearchMode, SearchSession, SortOrder};

        let cp = UsnJournalCheckpoint {
            journal_id: 99,
            first_usn: 0,
            next_usn: 500,
        };
        let scan = MftScanResult {
            records: vec![RawFileRecord {
                file_id: 42,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "report.pdf".to_owned(),
                size: 0,
                mtime_unix_secs: 0,
                flags: 0,
            }],
            start_checkpoint: Some(cp),
            end_checkpoint: Some(cp),
            diagnostics: kanso_win32::MftScanDiagnostics {
                backend: MftScanBackend::UsnEnum,
                completeness: ScanCompleteness::Complete,
                records_scanned: 1,
                malformed_records: 0,
                skipped_records: 0,
                extents_processed: 0,
                bytes_processed: 0,
                fallback_reason: None,
                warnings: Vec::new(),
            },
        };

        let mut idx = FileIndex::from_mft_scan_result('C', scan).expect("build UsnEnum index");
        assert_eq!(idx.stale_metadata_count(), 1);
        let slot = idx.slot_for_file_id(0, 42).unwrap();
        assert_ne!(u16::from(idx.flags[slot as usize]) & FLAG_METADATA_STALE, 0);

        struct MockProvider;
        impl MetadataProvider for MockProvider {
            fn fetch_metadata(&self, path: &str) -> Result<EntryMetadata, std::io::Error> {
                if path.eq_ignore_ascii_case("C:\\report.pdf") {
                    Ok(EntryMetadata {
                        size: 250_000,
                        mtime_unix_secs: 1_750_000_000,
                        flags: None,
                    })
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "not found",
                    ))
                }
            }
        }

        let mut session = SearchSession::with_workers(1);
        let stale_report = session.search(
            &idx,
            "size:>100kb",
            SearchMode::Auto,
            SortOrder::Relevance,
            10,
            None,
        );
        assert_eq!(stale_report.total_matches, 0);
        assert_eq!(stale_report.stale_metadata_encountered, 1);

        let fresh_report = session.search_fresh(
            &mut idx,
            "size:>100kb",
            SearchMode::Auto,
            SortOrder::Relevance,
            10,
            None,
            &MockProvider,
        );
        assert_eq!(idx.stale_metadata_count(), 0);
        assert_eq!(fresh_report.total_matches, 1);
        assert_eq!(fresh_report.results[0].name, "report.pdf");
        assert_eq!(fresh_report.results[0].size, 250_000);
    }

    #[test]
    fn usn_replay_is_idempotent_protects_root_slot_and_tracks_hard_links() {
        let cp = UsnJournalCheckpoint {
            journal_id: 777,
            first_usn: 0,
            next_usn: 100,
        };
        let recs = vec![
            // Malformed/unusual non-dot record with file_id == 5 must NEVER overwrite root_slot!
            RawFileRecord {
                file_id: NTFS_ROOT_RECORD_ID,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "ImpostorRoot".to_owned(),
                size: 0,
                mtime_unix_secs: 1,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 20,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "Sys".to_owned(),
                size: 0,
                mtime_unix_secs: 1,
                flags: FLAG_IS_DIR,
            },
            // Two NTFS hard links sharing file_id = 30!
            RawFileRecord {
                file_id: 30,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "link_a.dll".to_owned(),
                size: 100,
                mtime_unix_secs: 10,
                flags: 0,
            },
            RawFileRecord {
                file_id: 30,
                parent_id: 20,
                name: "link_b.dll".to_owned(),
                size: 100,
                mtime_unix_secs: 10,
                flags: 0,
            },
        ];

        let mut idx = FileIndex::from_mft_records('C', recs, Some(cp));
        assert!(idx.validate_invariants().is_ok());
        assert_eq!(idx.slots_for_file_id(0, 30).len(), 2);

        // 1. Idempotent batch replay: applying batch twice must skip ALL events on second call.
        let batch = vec![UsnChangeEvent {
            usn: 120,
            file_id: 40,
            parent_id: NTFS_ROOT_RECORD_ID,
            name: "once.txt".to_owned(),
            is_dir: false,
            flags: 0,
            reason: USN_REASON_FILE_CREATE,
            kind: UsnChangeKind::Create,
        }];
        let r1 = idx.apply_usn_events_with_metadata(0, &batch, None).unwrap();
        assert_eq!(r1.applied_events, 1);
        assert_eq!(r1.skipped_already_committed, 0);
        assert_eq!(idx.volumes()[0].last_usn, 121);

        let r2 = idx.apply_usn_events_with_metadata(0, &batch, None).unwrap();
        assert_eq!(r2.applied_events, 0);
        assert_eq!(r2.skipped_already_committed, 1);

        // 2. USN Delete on NTFS_ROOT_RECORD_ID (5) must NOT tombstone root_slot or wipe volume.
        idx.apply_usn_events_with_metadata(
            0,
            &[UsnChangeEvent {
                usn: 130,
                file_id: NTFS_ROOT_RECORD_ID,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: ".".to_owned(),
                is_dir: true,
                flags: FLAG_IS_DIR,
                reason: 0,
                kind: UsnChangeKind::Delete,
            }],
            None,
        )
        .unwrap();
        idx.compact_tombstones();
        assert_eq!(idx.volumes().len(), 1);
        assert_eq!(idx.slots_for_file_id(0, 30).len(), 2);

        // 3. Hard-link DataModified updates BOTH links; Delete tombstones BOTH links.
        struct LinkMeta;
        impl MetadataProvider for LinkMeta {
            fn fetch_metadata(&self, _path: &str) -> Result<EntryMetadata, std::io::Error> {
                Ok(EntryMetadata {
                    size: 9999,
                    mtime_unix_secs: 555,
                    flags: Some(FLAG_HIDDEN),
                })
            }
        }
        idx.apply_usn_events_with_metadata(
            0,
            &[UsnChangeEvent {
                usn: 140,
                file_id: 30,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "link_a.dll".to_owned(),
                is_dir: false,
                flags: 0,
                reason: USN_REASON_DATA_EXTEND,
                kind: UsnChangeKind::DataModified,
            }],
            Some(&LinkMeta),
        )
        .unwrap();
        for s in idx.slots_for_file_id(0, 30) {
            assert_eq!(idx.entry_size(s), Some(9999));
            assert_ne!(idx.entry_flags(s).unwrap() & FLAG_HIDDEN, 0);
        }

        idx.apply_usn_events_with_metadata(
            0,
            &[UsnChangeEvent {
                usn: 150,
                file_id: 30,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "link_a.dll".to_owned(),
                is_dir: false,
                flags: 0,
                reason: 0,
                kind: UsnChangeKind::Delete,
            }],
            None,
        )
        .unwrap();
        assert!(idx.slots_for_file_id(0, 30).is_empty());
        idx.compact_tombstones();
        assert_eq!(idx.tombstone_count(), 0);
        // Neither link_a.dll nor link_b.dll may remain ghosted after compaction.
        for s in 0..idx.len() as u32 {
            assert!(!idx.display_name(s).contains("link_"));
        }
    }

    #[test]
    fn orphan_accounting_sync_recovery_fs_attrs_and_atomic_mft_volume_add() {
        let cp = UsnJournalCheckpoint {
            journal_id: 88,
            first_usn: 0,
            next_usn: 10,
        };
        let mut idx = FileIndex::from_mft_records('C', Vec::new(), Some(cp));
        assert_eq!(idx.volume_sync_state(0), Some(VolumeSyncState::InSync));

        // Queued orphan must NOT be counted in `applied_events` and marks volume Partial.
        let r_orphan = idx
            .apply_usn_events_with_metadata(
                0,
                &[UsnChangeEvent {
                    usn: 20,
                    file_id: 101,
                    parent_id: 100, // parent not yet created
                    name: "child.txt".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: USN_REASON_FILE_CREATE,
                    kind: UsnChangeKind::Create,
                }],
                None,
            )
            .unwrap();
        assert_eq!(r_orphan.applied_events, 0);
        assert_eq!(r_orphan.queued_orphans, 1);
        assert_eq!(idx.volume_sync_state(0), Some(VolumeSyncState::Partial));

        // Creating parent 100 resolves the orphan and restores `VolumeSyncState::InSync`!
        let r_parent = idx
            .apply_usn_events_with_metadata(
                0,
                &[UsnChangeEvent {
                    usn: 21,
                    file_id: 100,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "Parent".to_owned(),
                    is_dir: true,
                    flags: FLAG_IS_DIR,
                    reason: USN_REASON_FILE_CREATE,
                    kind: UsnChangeKind::Create,
                }],
                None,
            )
            .unwrap();
        assert_eq!(r_parent.applied_events, 1);
        assert_eq!(r_parent.resolved_orphans, 1);
        assert_eq!(idx.unresolved_orphan_count(0), 0);
        assert_eq!(idx.volume_sync_state(0), Some(VolumeSyncState::InSync));

        // FsMetadataProvider must return populated `flags: Some(...)` for real filesystem paths.
        let dir = std::env::temp_dir().join(format!("kanso_fsmeta_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let meta = FsMetadataProvider
            .fetch_metadata(&dir.to_string_lossy())
            .expect("fetch dir metadata");
        assert!(meta.flags.is_some());
        assert_ne!(meta.flags.unwrap() & FLAG_IS_DIR, 0);
        let _ = std::fs::remove_dir_all(&dir);

        // Atomic try_add_mft_volume rollback: oversized name mid-loop leaves index completely unchanged.
        let before_len = idx.len();
        let before_vols = idx.volumes().len();
        let bad_recs = vec![
            RawFileRecord {
                file_id: 200,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "ok_before_err.txt".to_owned(),
                size: 1,
                mtime_unix_secs: 1,
                flags: 0,
            },
            RawFileRecord {
                file_id: 201,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "x".repeat(u16::MAX as usize + 5),
                size: 1,
                mtime_unix_secs: 1,
                flags: 0,
            },
        ];
        assert!(
            idx.try_add_mft_volume('D', bad_recs, None, VolumeSyncState::Offline)
                .is_err()
        );
        assert_eq!(idx.len(), before_len);
        assert_eq!(idx.volumes().len(), before_vols);
        assert!(idx.validate_invariants().is_ok());
    }

    #[test]
    fn issue61_refresh_stale_slot_with_flags_preserves_invariants_and_snapshot() {
        // 1. Mock provider returning `flags: Some(...)` on a `FLAG_METADATA_STALE` slot.
        struct MockFlagsProvider;
        impl MetadataProvider for MockFlagsProvider {
            fn fetch_metadata(&self, _path: &str) -> Result<EntryMetadata, std::io::Error> {
                Ok(EntryMetadata {
                    size: 4096,
                    mtime_unix_secs: 1_700_000_000,
                    flags: Some(FLAG_HIDDEN | FLAG_SYSTEM),
                })
            }
        }

        let mut idx = FileIndex::new();
        idx.try_add_mft_volume('C', Vec::new(), None, VolumeSyncState::InSync)
            .unwrap();
        idx.apply_usn_events_with_metadata(
            0,
            &[UsnChangeEvent {
                usn: 10,
                file_id: 42,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "stale.bin".to_owned(),
                is_dir: false,
                flags: 0,
                reason: USN_REASON_FILE_CREATE,
                kind: UsnChangeKind::Create,
            }],
            None,
        )
        .unwrap();
        assert_eq!(idx.stale_metadata_count(), 1);
        let slot = idx.slots_for_file_id(0, 42)[0];

        let report = idx.refresh_stale_metadata(&MockFlagsProvider);
        assert_eq!(report.refreshed, 1);
        assert_eq!(report.remaining_stale, 0);
        assert_eq!(idx.stale_metadata_count(), 0);
        let flags = idx.entry_flags(slot).unwrap();
        assert_eq!(flags & FLAG_METADATA_STALE, 0);
        assert_ne!(flags & FLAG_HIDDEN, 0);
        assert_ne!(flags & FLAG_SYSTEM, 0);
        assert_eq!(idx.entry_size(slot), Some(4096));
        assert!(idx.validate_invariants().is_ok());

        let base = std::env::temp_dir().join(format!("kanso_issue61_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let snap_mock = base.join("mock.kidx");
        crate::persistence::save_snapshot_checked(&idx, &snap_mock)
            .expect("snapshot save after mock flags refresh must succeed");

        // 2. Real `FsMetadataProvider` against a real temp file.
        let file_path = base.join("real_payload.txt");
        let payload = b"hello kanso issue 61";
        std::fs::write(&file_path, payload).unwrap();

        let tree = kanso_win32::crawl_directory_parallel(&base, 2).expect("crawl temp dir");
        let mut real_idx = FileIndex::from_crawled_tree(tree);
        let file_slot = (0..real_idx.len() as u32)
            .find(|&s| real_idx.display_name(s) == "real_payload.txt")
            .expect("real_payload.txt slot");
        real_idx.set_size_at(file_slot as usize, 0);
        real_idx.mark_stale_slot(file_slot);
        assert_eq!(real_idx.stale_metadata_count(), 1);

        let real_report = real_idx.refresh_stale_metadata(&FsMetadataProvider);
        assert_eq!(real_report.refreshed, 1);
        assert_eq!(real_report.remaining_stale, 0);
        assert_eq!(real_idx.stale_metadata_count(), 0);
        assert_eq!(real_idx.entry_size(file_slot), Some(payload.len() as u64));
        assert!(real_idx.validate_invariants().is_ok());

        let snap_real = base.join("real.kidx");
        crate::persistence::save_snapshot_checked(&real_idx, &snap_real)
            .expect("snapshot save after FsMetadataProvider refresh must succeed");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn issue70_raw_mft_fallback_to_usn_enum_marks_entries_stale_and_hydrates() {
        struct MockHydrator;
        impl MetadataProvider for MockHydrator {
            fn fetch_metadata(&self, _path: &str) -> Result<EntryMetadata, std::io::Error> {
                Ok(EntryMetadata {
                    size: 1234,
                    mtime_unix_secs: 1_700_000_000,
                    flags: Some(0),
                })
            }
        }

        let scan = MftScanResult {
            records: vec![
                RawFileRecord {
                    file_id: NTFS_ROOT_RECORD_ID,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: ".".to_owned(),
                    size: 0,
                    mtime_unix_secs: 0,
                    flags: FLAG_IS_DIR,
                },
                RawFileRecord {
                    file_id: 10,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "fallback_a.txt".to_owned(),
                    size: 0,
                    mtime_unix_secs: 0,
                    flags: 0,
                },
                RawFileRecord {
                    file_id: 11,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "fallback_b.txt".to_owned(),
                    size: 0,
                    mtime_unix_secs: 0,
                    flags: 0,
                },
            ],
            diagnostics: kanso_win32::MftScanDiagnostics {
                backend: MftScanBackend::RawMftFallbackToUsnEnum,
                completeness: ScanCompleteness::Complete,
                records_scanned: 3,
                malformed_records: 0,
                skipped_records: 0,
                extents_processed: 0,
                bytes_processed: 0,
                fallback_reason: Some("access denied".to_owned()),
                warnings: Vec::new(),
            },
            start_checkpoint: None,
            end_checkpoint: None,
        };

        let mut idx = FileIndex::from_mft_scan_result('C', scan).expect("ingest fallback scan");
        assert_eq!(idx.stale_metadata_count(), 2);
        assert!(idx.validate_invariants().is_ok());

        let report = idx.refresh_stale_metadata(&MockHydrator);
        assert_eq!(report.refreshed, 2);
        assert_eq!(report.remaining_stale, 0);
        assert_eq!(idx.stale_metadata_count(), 0);
        assert!(idx.validate_invariants().is_ok());
    }

    #[test]
    fn issue71_hard_link_rename_unicode_create_dedup_and_hard_link_change() {
        let cp = UsnJournalCheckpoint {
            journal_id: 500,
            first_usn: 0,
            next_usn: 10,
        };
        let recs = vec![
            RawFileRecord {
                file_id: 20,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "Sys".to_owned(),
                size: 0,
                mtime_unix_secs: 1,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 30,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "link_a.dll".to_owned(),
                size: 200,
                mtime_unix_secs: 10,
                flags: 0,
            },
            RawFileRecord {
                file_id: 30,
                parent_id: 20,
                name: "link_b.dll".to_owned(),
                size: 200,
                mtime_unix_secs: 10,
                flags: 0,
            },
            RawFileRecord {
                file_id: 40,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "Café.txt".to_owned(),
                size: 50,
                mtime_unix_secs: 10,
                flags: 0,
            },
        ];
        let mut idx = FileIndex::from_mft_records('C', recs, Some(cp));

        // 1. Renaming secondary hard link `C:\Sys\link_b.dll` -> `C:\Sys\link_b_new.dll`
        //    must preserve primary `C:\link_a.dll`.
        idx.apply_usn_events_with_metadata(
            0,
            &[
                UsnChangeEvent {
                    usn: 11,
                    file_id: 30,
                    parent_id: 20,
                    name: "link_b.dll".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: 0,
                    kind: UsnChangeKind::RenameOld,
                },
                UsnChangeEvent {
                    usn: 12,
                    file_id: 30,
                    parent_id: 20,
                    name: "link_b_new.dll".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: 0,
                    kind: UsnChangeKind::RenameNew,
                },
            ],
            None,
        )
        .unwrap();
        let mut paths: Vec<String> = idx
            .slots_for_file_id(0, 30)
            .into_iter()
            .map(|s| {
                let mut p = String::new();
                idx.resolve_path(s, &mut p);
                p
            })
            .collect();
        paths.sort();
        assert_eq!(paths, vec!["C:\\Sys\\link_b_new.dll", "C:\\link_a.dll"]);

        // 2. Replaying Create for secondary link and Unicode case variant must NOT duplicate slots.
        idx.apply_usn_events_with_metadata(
            0,
            &[
                UsnChangeEvent {
                    usn: 13,
                    file_id: 30,
                    parent_id: 20,
                    name: "LINK_B_NEW.DLL".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: USN_REASON_FILE_CREATE,
                    kind: UsnChangeKind::Create,
                },
                UsnChangeEvent {
                    usn: 14,
                    file_id: 40,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "CAFÉ.TXT".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: USN_REASON_FILE_CREATE,
                    kind: UsnChangeKind::Create,
                },
            ],
            None,
        )
        .unwrap();
        assert_eq!(idx.slots_for_file_id(0, 30).len(), 2);
        assert_eq!(idx.slots_for_file_id(0, 40).len(), 1);

        // 3. `USN_REASON_HARD_LINK_CHANGE` adds a new link present on disk and tombstones an
        //    unlinked primary link returning NotFound (promoting the surviving secondary link).
        struct HardLinkFs;
        impl MetadataProvider for HardLinkFs {
            fn fetch_metadata(&self, path: &str) -> Result<EntryMetadata, std::io::Error> {
                if path.eq_ignore_ascii_case("C:\\Sys\\link_c.dll")
                    || path.eq_ignore_ascii_case("C:\\Sys\\link_b_new.dll")
                {
                    Ok(EntryMetadata {
                        size: 200,
                        mtime_unix_secs: 20,
                        flags: Some(0),
                    })
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "unlinked",
                    ))
                }
            }
        }
        idx.apply_usn_events_with_metadata(
            0,
            &[UsnChangeEvent {
                usn: 15,
                file_id: 30,
                parent_id: 20,
                name: "link_c.dll".to_owned(),
                is_dir: false,
                flags: 0,
                reason: USN_REASON_HARD_LINK_CHANGE,
                kind: UsnChangeKind::Other,
            }],
            Some(&HardLinkFs),
        )
        .unwrap();
        let mut after_hl: Vec<String> = idx
            .slots_for_file_id(0, 30)
            .into_iter()
            .map(|s| {
                let mut p = String::new();
                idx.resolve_path(s, &mut p);
                p
            })
            .collect();
        after_hl.sort_by_key(|p| p.to_ascii_lowercase());
        assert_eq!(after_hl.len(), 2);
        assert!(after_hl[0].eq_ignore_ascii_case("C:\\Sys\\link_b_new.dll"));
        assert!(after_hl[1].eq_ignore_ascii_case("C:\\Sys\\link_c.dll"));
        assert!(idx.validate_invariants().is_ok());
    }

    #[test]
    fn issue72_cycles_missing_parent_descendants_parent_bounds_and_version_bumps() {
        // 1. `validate_invariants` detects multi-node parent cycles (`1 <-> 2`).
        let mut cyc = FileIndex::new();
        let root = cyc
            .try_push_entry(ROOT_PARENT, "C:", 0, 0, FLAG_IS_DIR)
            .unwrap();
        let a = cyc.try_push_entry(root, "A", 0, 0, FLAG_IS_DIR).unwrap();
        let b = cyc.try_push_entry(a, "B", 0, 0, FLAG_IS_DIR).unwrap();
        cyc.parents[a as usize] = b;
        assert!(
            cyc.validate_invariants().unwrap_err().contains("cycle"),
            "validate_invariants must reject multi-node cycles"
        );

        // 2. `try_add_mft_volume` tombstones self-parent, 2-node cycles, and descendants of
        //    missing-parent directories, removes them from `mft_to_slot`, and degrades to Partial.
        let mut idx = FileIndex::new();
        let recs = vec![
            RawFileRecord {
                file_id: 10,
                parent_id: 10,
                name: "self_loop".to_owned(),
                size: 0,
                mtime_unix_secs: 1,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 20,
                parent_id: 21,
                name: "cyc_a".to_owned(),
                size: 0,
                mtime_unix_secs: 1,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 21,
                parent_id: 20,
                name: "cyc_b".to_owned(),
                size: 0,
                mtime_unix_secs: 1,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 30,
                parent_id: 999, // missing parent
                name: "missing_dir".to_owned(),
                size: 0,
                mtime_unix_secs: 1,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 31,
                parent_id: 30, // child of missing-parent dir
                name: "orphan_child.txt".to_owned(),
                size: 42,
                mtime_unix_secs: 1,
                flags: 0,
            },
            RawFileRecord {
                file_id: 40,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "ok.txt".to_owned(),
                size: 7,
                mtime_unix_secs: 1,
                flags: 0,
            },
        ];
        idx.try_add_mft_volume(
            'C',
            recs,
            Some(UsnJournalCheckpoint {
                journal_id: 77,
                first_usn: 0,
                next_usn: 10,
            }),
            VolumeSyncState::InSync,
        )
        .unwrap();
        assert_eq!(idx.volume_sync_state(0), Some(VolumeSyncState::Partial));
        assert!(idx.validate_invariants().is_ok());
        for bad_fid in [10u64, 20, 21, 30, 31] {
            assert!(
                idx.slots_for_file_id(0, bad_fid).is_empty(),
                "anomalous file_id {bad_fid} must be removed from mft_to_slot"
            );
        }
        assert_eq!(idx.slots_for_file_id(0, 40).len(), 1);

        let dir = std::env::temp_dir().join(format!("kanso_issue72_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let snap = dir.join("acyclic.kidx");
        crate::persistence::save_snapshot_checked(&idx, &snap).unwrap();
        let reloaded = crate::persistence::load_snapshot_checked(&snap).unwrap();
        assert!(reloaded.validate_invariants().is_ok());
        let _ = std::fs::remove_dir_all(&dir);

        // 3. USN directory move under its own descendant must NOT create a cycle.
        let mut usn_idx = FileIndex::from_mft_records(
            'C',
            vec![
                RawFileRecord {
                    file_id: 100,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "ParentDir".to_owned(),
                    size: 0,
                    mtime_unix_secs: 1,
                    flags: FLAG_IS_DIR,
                },
                RawFileRecord {
                    file_id: 101,
                    parent_id: 100,
                    name: "ChildDir".to_owned(),
                    size: 0,
                    mtime_unix_secs: 1,
                    flags: FLAG_IS_DIR,
                },
            ],
            Some(UsnJournalCheckpoint {
                journal_id: 88,
                first_usn: 0,
                next_usn: 10,
            }),
        );
        usn_idx
            .apply_usn_events_with_metadata(
                0,
                &[UsnChangeEvent {
                    usn: 11,
                    file_id: 100,
                    parent_id: 101, // move ParentDir under its own child!
                    name: "ParentDir".to_owned(),
                    is_dir: true,
                    flags: FLAG_IS_DIR,
                    reason: 0,
                    kind: UsnChangeKind::RenameNew,
                }],
                None,
            )
            .unwrap();
        assert!(usn_idx.validate_invariants().is_ok());
        assert_eq!(
            usn_idx.volume_sync_state(0),
            Some(VolumeSyncState::NeedsRescan)
        );

        // 4. `pub fn try_push_entry` rejects invalid/self parent and bumps `version`.
        let mut push_idx = FileIndex::new();
        let v0 = push_idx.version();
        let root2 = push_idx
            .try_push_entry(ROOT_PARENT, "D:", 0, 0, FLAG_IS_DIR)
            .unwrap();
        assert_ne!(push_idx.version(), v0);
        assert!(matches!(
            push_idx.try_push_entry(999, "bad_oob.txt", 0, 0, 0),
            Err(IndexerError::InvalidParent { parent: 999, .. })
        ));
        let next_slot = push_idx.len() as u32;
        assert!(matches!(
            push_idx.try_push_entry(next_slot, "bad_self.txt", 0, 0, 0),
            Err(IndexerError::InvalidParent { .. })
        ));
        let v_before_push = push_idx.version();
        let _ = push_idx
            .try_push_entry(root2, "good.txt", 10, 1, 0)
            .unwrap();
        assert_ne!(push_idx.version(), v_before_push);

        // 5. `apply_usn_handoff` bumps `version` and degrades to `NeedsRescan` on mid-batch error
        //    after partial mutation.
        let mut mid = FileIndex::from_mft_records(
            'C',
            Vec::new(),
            Some(UsnJournalCheckpoint {
                journal_id: 55,
                first_usn: 0,
                next_usn: 1,
            }),
        );
        let v_mid = mid.version();
        let err = mid.apply_usn_handoff(
            0,
            UsnJournalCheckpoint {
                journal_id: 55,
                first_usn: 0,
                next_usn: 5,
            },
            &[
                UsnChangeEvent {
                    usn: 2,
                    file_id: 200,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "committed_before_err.txt".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: USN_REASON_FILE_CREATE,
                    kind: UsnChangeKind::Create,
                },
                UsnChangeEvent {
                    usn: 3,
                    file_id: 201,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "x".repeat(u16::MAX as usize + 5),
                    is_dir: false,
                    flags: 0,
                    reason: USN_REASON_FILE_CREATE,
                    kind: UsnChangeKind::Create,
                },
            ],
            5,
            None,
        );
        assert!(err.is_err());
        assert_ne!(mid.version(), v_mid);
        assert_eq!(mid.volume_sync_state(0), Some(VolumeSyncState::NeedsRescan));
        assert!(mid.validate_invariants().is_ok());
    }

    #[test]
    fn issue88_resolving_orphan_on_scan_partial_volume_never_promotes_to_insync() {
        let scan_partial = MftScanResult {
            records: vec![RawFileRecord {
                file_id: 10,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "base.txt".to_owned(),
                size: 10,
                mtime_unix_secs: 1_750_000_000,
                flags: 0,
            }],
            start_checkpoint: Some(UsnJournalCheckpoint {
                journal_id: 77,
                first_usn: 0,
                next_usn: 1,
            }),
            end_checkpoint: Some(UsnJournalCheckpoint {
                journal_id: 77,
                first_usn: 0,
                next_usn: 1,
            }),
            diagnostics: kanso_win32::MftScanDiagnostics {
                backend: MftScanBackend::RawMftNtfsReader,
                completeness: ScanCompleteness::Partial,
                records_scanned: 1,
                malformed_records: 0,
                skipped_records: 1,
                extents_processed: 1,
                bytes_processed: 1024,
                fallback_reason: None,
                warnings: vec!["incomplete scan".to_owned()],
            },
        };
        let mut idx = FileIndex::from_mft_scan_result('C', scan_partial).expect("build partial");
        assert_eq!(idx.volume_sync_state(0), Some(VolumeSyncState::Partial));

        let live = UsnJournalCheckpoint {
            journal_id: 77,
            first_usn: 0,
            next_usn: 10,
        };
        // Queue orphan child under directory 500 (not yet created).
        let r1 = idx
            .apply_usn_handoff(
                0,
                live,
                &[UsnChangeEvent {
                    usn: 2,
                    file_id: 501,
                    parent_id: 500,
                    name: "orphan.txt".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: USN_REASON_FILE_CREATE,
                    kind: UsnChangeKind::Create,
                }],
                3,
                None,
            )
            .expect("queue orphan");
        assert_eq!(r1.queued_orphans, 1);
        assert_eq!(idx.volume_sync_state(0), Some(VolumeSyncState::Partial));

        // Resolve orphan by creating directory 500; scan-level Partial must stay Partial.
        let r2 = idx
            .apply_usn_handoff(
                0,
                live,
                &[UsnChangeEvent {
                    usn: 3,
                    file_id: 500,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "late_dir".to_owned(),
                    is_dir: true,
                    flags: FLAG_IS_DIR,
                    reason: USN_REASON_FILE_CREATE,
                    kind: UsnChangeKind::Create,
                }],
                4,
                None,
            )
            .expect("resolve orphan");
        assert_eq!(r2.resolved_orphans, 1);
        assert_eq!(idx.volume_sync_state(0), Some(VolumeSyncState::Partial));

        // On an initially InSync volume, draining an orphan restores InSync cleanly.
        let mut synced = FileIndex::from_mft_records(
            'C',
            vec![RawFileRecord {
                file_id: 10,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "ok.txt".to_owned(),
                size: 10,
                mtime_unix_secs: 1_750_000_000,
                flags: 0,
            }],
            Some(UsnJournalCheckpoint {
                journal_id: 88,
                first_usn: 0,
                next_usn: 1,
            }),
        );
        let live_s = UsnJournalCheckpoint {
            journal_id: 88,
            first_usn: 0,
            next_usn: 10,
        };
        synced
            .apply_usn_handoff(
                0,
                live_s,
                &[UsnChangeEvent {
                    usn: 2,
                    file_id: 601,
                    parent_id: 600,
                    name: "wait.txt".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: USN_REASON_FILE_CREATE,
                    kind: UsnChangeKind::Create,
                }],
                3,
                None,
            )
            .expect("queue orphan");
        assert_eq!(synced.volume_sync_state(0), Some(VolumeSyncState::Partial));
        synced
            .apply_usn_handoff(
                0,
                live_s,
                &[UsnChangeEvent {
                    usn: 3,
                    file_id: 600,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "parent_dir".to_owned(),
                    is_dir: true,
                    flags: FLAG_IS_DIR,
                    reason: USN_REASON_FILE_CREATE,
                    kind: UsnChangeKind::Create,
                }],
                4,
                None,
            )
            .expect("resolve orphan");
        assert_eq!(synced.volume_sync_state(0), Some(VolumeSyncState::InSync));
    }

    #[test]
    fn issue88_create_after_unpaired_rename_old_clears_pending_rename() {
        let mut idx = FileIndex::from_mft_records(
            'C',
            vec![RawFileRecord {
                file_id: 42,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "old.txt".to_owned(),
                size: 10,
                mtime_unix_secs: 1_750_000_000,
                flags: 0,
            }],
            Some(UsnJournalCheckpoint {
                journal_id: 99,
                first_usn: 0,
                next_usn: 1,
            }),
        );
        let live = UsnJournalCheckpoint {
            journal_id: 99,
            first_usn: 0,
            next_usn: 10,
        };
        idx.apply_usn_handoff(
            0,
            live,
            &[
                UsnChangeEvent {
                    usn: 2,
                    file_id: 42,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "old.txt".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: 0x0000_1000, // USN_REASON_RENAME_OLD_NAME
                    kind: UsnChangeKind::RenameOld,
                },
                UsnChangeEvent {
                    usn: 3,
                    file_id: 42,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "recreated.txt".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: USN_REASON_FILE_CREATE,
                    kind: UsnChangeKind::Create,
                },
            ],
            4,
            None,
        )
        .expect("apply unpaired rename + create");
        assert!(idx.pending_renames[0].is_empty());
        idx.compact_tombstones();
        assert_eq!(idx.tombstone_count(), 0);
        assert_eq!(idx.volume_sync_state(0), Some(VolumeSyncState::InSync));

        let tmp_dir = tempfile::tempdir().expect("tempdir");
        let snap = tmp_dir.path().join("idx.bin");
        crate::persistence::save_snapshot_checked(&idx, &snap).expect("save");
        let loaded = crate::persistence::load_snapshot_checked(&snap).expect("reload");
        assert_eq!(loaded.volume_sync_state(0), Some(VolumeSyncState::InSync));
    }

    #[test]
    fn issue52_directory_rename_preserves_slot_in_place_without_tombstones() {
        let mut idx = FileIndex::from_mft_records(
            'C',
            vec![
                RawFileRecord {
                    file_id: 100,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "old_dir".to_owned(),
                    size: 0,
                    mtime_unix_secs: 100,
                    flags: FLAG_IS_DIR,
                },
                RawFileRecord {
                    file_id: 101,
                    parent_id: 100,
                    name: "child.rs".to_owned(),
                    size: 42,
                    mtime_unix_secs: 100,
                    flags: 0,
                },
            ],
            Some(UsnJournalCheckpoint {
                journal_id: 7,
                first_usn: 0,
                next_usn: 1,
            }),
        );
        let orig_dir_slot = idx.slot_for_file_id(0, 100).expect("dir slot");
        let child_slot = idx.slot_for_file_id(0, 101).expect("child slot");

        // Rename lowercase -> MixedCase in place.
        idx.apply_usn_events(
            0,
            &[
                UsnChangeEvent {
                    usn: 2,
                    file_id: 100,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "old_dir".to_owned(),
                    is_dir: true,
                    flags: FLAG_IS_DIR,
                    reason: 0x0000_1000,
                    kind: UsnChangeKind::RenameOld,
                },
                UsnChangeEvent {
                    usn: 3,
                    file_id: 100,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "NewDir".to_owned(),
                    is_dir: true,
                    flags: FLAG_IS_DIR,
                    reason: 0x0000_2000,
                    kind: UsnChangeKind::RenameNew,
                },
            ],
        );
        assert_eq!(idx.slot_for_file_id(0, 100), Some(orig_dir_slot));
        assert_eq!(idx.tombstone_count(), 0);
        assert_eq!(idx.display_name(orig_dir_slot), "NewDir");
        let mut p = String::new();
        idx.resolve_path(child_slot, &mut p);
        assert_eq!(p, r"C:\NewDir\child.rs");
        assert!(idx.validate_invariants().is_ok());

        // Rename MixedCase -> lowercase in place (removes orig_refs entry cleanly).
        idx.apply_usn_events(
            0,
            &[
                UsnChangeEvent {
                    usn: 4,
                    file_id: 100,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "NewDir".to_owned(),
                    is_dir: true,
                    flags: FLAG_IS_DIR,
                    reason: 0x0000_1000,
                    kind: UsnChangeKind::RenameOld,
                },
                UsnChangeEvent {
                    usn: 5,
                    file_id: 100,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "final_dir".to_owned(),
                    is_dir: true,
                    flags: FLAG_IS_DIR,
                    reason: 0x0000_2000,
                    kind: UsnChangeKind::RenameNew,
                },
            ],
        );
        assert_eq!(idx.slot_for_file_id(0, 100), Some(orig_dir_slot));
        assert_eq!(idx.tombstone_count(), 0);
        idx.resolve_path(child_slot, &mut p);
        assert_eq!(p, r"C:\final_dir\child.rs");
        assert!(idx.validate_invariants().is_ok());
    }
}

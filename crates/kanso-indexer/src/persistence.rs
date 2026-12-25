//! Zero-registry `FILE_SHARE_READ` streaming `blake3` snapshot persistence (`%LOCALAPPDATA%\Kanso\file_index.bin`).
//!
//! Uses `tempfile::NamedTempFile` (Steven Allen, MIT/Apache-2.0) for crash-safe durable
//! write -> `sync_all()` -> atomic replacement on Windows so interrupted writes or failed
//! replacements never destroy the last known-good snapshot.
//!
//! Format `KIDX` v2 stores all SoA columns plus per-volume `mft_to_slot` lookup tables and
//! `VolumeSyncState`, protected by a full 256-bit `blake3` digest over both header fields and
//! payload. All counts, offsets, UTF-8 spans, extension IDs, flags, parent chains, cycle freedom,
//! and trailing bytes are validated before exposing a hydrated [`FileIndex`].

use crate::error::PersistenceError;
use crate::store::{
    ALL_KNOWN_FLAGS, ExtensionInterner, FLAG_METADATA_STALE, FLAG_TOMBSTONE, FileIndex,
    IndexedVolumeMeta, NameSpan, OrigNameRef, ROOT_PARENT, VolumeSyncState,
};
use rustc_hash::FxHashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::mem::size_of;
use std::path::Path;
use tempfile::Builder;

const MAGIC: &[u8; 4] = b"KIDX";
const FORMAT_VERSION: u32 = 2;
const HEADER_PREFIX_SIZE: usize = 64;
const HEADER_SIZE: usize = 96; // 64 bytes metadata + 32-byte blake3 digest
const TEMP_PREFIX: &str = ".kanso_snap_";
const TEMP_SUFFIX: &str = ".tmp";

// Hard allocation ceilings defending against hostile or corrupted local snapshot files.
pub const MAX_SNAPSHOT_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub const MAX_SNAPSHOT_ENTRIES: u64 = 50_000_000;
pub const MAX_SNAPSHOT_SLAB_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_SNAPSHOT_EXT_COUNT: u64 = u16::MAX as u64;
pub const MAX_SNAPSHOT_VOLUMES: u64 = 64;
pub const MAX_SNAPSHOT_MFT_MAPPINGS: u64 = 50_000_000;

/// Opens a snapshot file strictly for reading while denying concurrent writers and deleters
/// on Windows (`FILE_SHARE_READ` only), preventing TOCTOU or concurrent-modification races.
fn open_snapshot_readonly(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ (0x1) only: deny FILE_SHARE_WRITE and FILE_SHARE_DELETE while open.
        opts.share_mode(1);
    }
    opts.open(path)
}

/// Verified metadata view over a persisted `file_index.bin` snapshot.
///
/// Streams header and full 256-bit `blake3` verification without retaining an OS file mapping,
/// so holding a view never blocks subsequent atomic `save_snapshot` replacements on Windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MmapSnapshotView {
    pub entry_count: usize,
    pub hot_slab_len: usize,
    pub volume_count: usize,
    pub mft_mapping_count: usize,
}

impl MmapSnapshotView {
    /// Opens, streams full 256-bit `blake3` integrity verification, validates header bounds, and
    /// immediately releases the underlying OS file handle.
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = open_snapshot_readonly(path)?;
        let file_len = file.metadata()?.len();
        if file_len > MAX_SNAPSHOT_FILE_BYTES {
            return Err(PersistenceError::AllocationLimitExceeded {
                field: "file_bytes",
                count: file_len,
                limit: MAX_SNAPSHOT_FILE_BYTES,
            }
            .into_io_error());
        }
        if (file_len as usize) < HEADER_SIZE {
            return Err(PersistenceError::InvalidData(
                "snapshot shorter than 96-byte KIDX v2 header".to_owned(),
            )
            .into_io_error());
        }

        let mut header = [0u8; HEADER_SIZE];
        file.read_exact(&mut header)?;

        let mut hasher = blake3::Hasher::new();
        hasher.update(&header[0..HEADER_PREFIX_SIZE]);
        let mut chunk = [0u8; 64 * 1024];
        let mut payload_bytes = 0u64;
        loop {
            let read = file.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            payload_bytes = payload_bytes.saturating_add(read as u64);
            if payload_bytes + HEADER_SIZE as u64 > MAX_SNAPSHOT_FILE_BYTES {
                return Err(PersistenceError::AllocationLimitExceeded {
                    field: "file_bytes",
                    count: payload_bytes + HEADER_SIZE as u64,
                    limit: MAX_SNAPSHOT_FILE_BYTES,
                }
                .into_io_error());
            }
            hasher.update(&chunk[..read]);
        }
        drop(file);

        let computed = *hasher.finalize().as_bytes();
        let hdr = parse_and_verify_header_with_digest(&header, computed)
            .map_err(PersistenceError::into_io_error)?;
        Ok(Self {
            entry_count: hdr.entry_count as usize,
            hot_slab_len: hdr.lower_slab_len as usize,
            volume_count: hdr.volume_count as usize,
            mft_mapping_count: hdr.total_mft_mappings as usize,
        })
    }
}

struct SnapshotHeader {
    entry_count: u64,
    lower_slab_len: u64,
    orig_refs_count: u64,
    orig_slab_len: u64,
    ext_count: u64,
    volume_count: u64,
    total_mft_mappings: u64,
    digest: [u8; 32],
}

fn compute_snapshot_digest(header_prefix: &[u8; HEADER_PREFIX_SIZE], payload: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(header_prefix);
    hasher.update(payload);
    *hasher.finalize().as_bytes()
}

fn check_limit(field: &'static str, count: u64, limit: u64) -> Result<usize, PersistenceError> {
    if count > limit {
        return Err(PersistenceError::AllocationLimitExceeded {
            field,
            count,
            limit,
        });
    }
    usize::try_from(count).map_err(|_| PersistenceError::AllocationLimitExceeded {
        field,
        count,
        limit,
    })
}

fn parse_and_verify_header_with_digest(
    header: &[u8; HEADER_SIZE],
    computed_digest: [u8; 32],
) -> Result<SnapshotHeader, PersistenceError> {
    if &header[0..4] != MAGIC {
        return Err(PersistenceError::InvalidData(
            "invalid KIDX magic".to_owned(),
        ));
    }
    let ver = u32::from_le_bytes(header[4..8].try_into().unwrap());
    if ver != FORMAT_VERSION {
        return Err(PersistenceError::UnsupportedVersion(ver));
    }

    let mut stored_digest = [0u8; 32];
    stored_digest.copy_from_slice(&header[HEADER_PREFIX_SIZE..HEADER_SIZE]);
    if computed_digest != stored_digest {
        return Err(PersistenceError::ChecksumMismatch);
    }

    let hdr = SnapshotHeader {
        entry_count: u64::from_le_bytes(header[8..16].try_into().unwrap()),
        lower_slab_len: u64::from_le_bytes(header[16..24].try_into().unwrap()),
        orig_refs_count: u64::from_le_bytes(header[24..32].try_into().unwrap()),
        orig_slab_len: u64::from_le_bytes(header[32..40].try_into().unwrap()),
        ext_count: u64::from_le_bytes(header[40..48].try_into().unwrap()),
        volume_count: u64::from_le_bytes(header[48..56].try_into().unwrap()),
        total_mft_mappings: u64::from_le_bytes(header[56..64].try_into().unwrap()),
        digest: stored_digest,
    };

    // Enforce strict allocation bounds before allocating any hydration Vec.
    let _ = check_limit("entry_count", hdr.entry_count, MAX_SNAPSHOT_ENTRIES)?;
    let _ = check_limit(
        "lower_slab_len",
        hdr.lower_slab_len,
        MAX_SNAPSHOT_SLAB_BYTES,
    )?;
    let _ = check_limit("orig_refs_count", hdr.orig_refs_count, hdr.entry_count)?;
    let _ = check_limit("orig_slab_len", hdr.orig_slab_len, MAX_SNAPSHOT_SLAB_BYTES)?;
    let _ = check_limit("ext_count", hdr.ext_count, MAX_SNAPSHOT_EXT_COUNT)?;
    let _ = check_limit("volume_count", hdr.volume_count, MAX_SNAPSHOT_VOLUMES)?;
    let _ = check_limit(
        "total_mft_mappings",
        hdr.total_mft_mappings,
        MAX_SNAPSHOT_MFT_MAPPINGS,
    )?;

    let _ = hdr.digest;
    Ok(hdr)
}

fn parse_and_verify_header(data: &[u8]) -> Result<SnapshotHeader, PersistenceError> {
    if data.len() < HEADER_SIZE {
        return Err(PersistenceError::InvalidData(
            "snapshot shorter than 96-byte KIDX v2 header".to_owned(),
        ));
    }
    let mut header = [0u8; HEADER_SIZE];
    header.copy_from_slice(&data[0..HEADER_SIZE]);
    let mut prefix = [0u8; HEADER_PREFIX_SIZE];
    prefix.copy_from_slice(&header[0..HEADER_PREFIX_SIZE]);
    let computed = compute_snapshot_digest(&prefix, &data[HEADER_SIZE..]);
    parse_and_verify_header_with_digest(&header, computed)
}

fn slice_as_bytes<T>(slice: &[T]) -> &[u8] {
    // SAFETY: All SoA structs (`NameSpan`, `OrigNameRef`, primitives) are plain-old-data `#[repr(C)]` types.
    unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), std::mem::size_of_val(slice)) }
}

fn read_pod_vec<T: Copy>(
    data: &[u8],
    off: &mut usize,
    count: usize,
) -> Result<Vec<T>, PersistenceError> {
    let byte_len = count
        .checked_mul(size_of::<T>())
        .ok_or_else(|| PersistenceError::InvalidData("snapshot byte-length overflow".to_owned()))?;
    let end = off
        .checked_add(byte_len)
        .ok_or_else(|| PersistenceError::InvalidData("snapshot offset overflow".to_owned()))?;
    if end > data.len() {
        return Err(PersistenceError::InvalidData(
            "truncated snapshot payload".to_owned(),
        ));
    }
    let mut vec: Vec<T> = Vec::new();
    if count > 0 {
        vec.try_reserve_exact(count).map_err(|_| {
            PersistenceError::InvalidData("snapshot vector allocation failed".to_owned())
        })?;
        // SAFETY: `vec` has spare capacity for `count` elements (`byte_len` bytes), `T` is `Copy`,
        // and `data[*off..end]` contains exactly `byte_len` valid initialized bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                data[*off..end].as_ptr(),
                vec.as_mut_ptr().cast::<u8>(),
                byte_len,
            );
            vec.set_len(count);
        }
    }
    *off = end;
    Ok(vec)
}

fn read_exact_slice<'a>(
    data: &'a [u8],
    off: &mut usize,
    len: usize,
) -> Result<&'a [u8], PersistenceError> {
    let end = off.checked_add(len).ok_or_else(|| {
        PersistenceError::InvalidData("snapshot slice offset overflow".to_owned())
    })?;
    if end > data.len() {
        return Err(PersistenceError::InvalidData(
            "truncated snapshot section".to_owned(),
        ));
    }
    let slice = &data[*off..end];
    *off = end;
    Ok(slice)
}

struct HashingWriter<W> {
    inner: W,
    hasher: blake3::Hasher,
    written: u64,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            self.written = self.written.saturating_add(n as u64);
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

type VolumeMftPairs = Vec<Vec<(u64, bool, u32)>>;

fn prepare_snapshot_plan(
    index: &FileIndex,
) -> Result<([u8; HEADER_PREFIX_SIZE], VolumeMftPairs), PersistenceError> {
    index
        .validate_invariants()
        .map_err(PersistenceError::InvariantViolation)?;

    let mut per_vol_pairs: VolumeMftPairs = Vec::with_capacity(index.volumes.len());
    let mut total_mft_mappings: usize = 0;
    for vi in 0..index.volumes.len() {
        let map = &index.mft_to_slot[vi];
        let extra = &index.mft_extra_slots[vi];
        let mut pairs: Vec<(u64, bool, u32)> =
            Vec::with_capacity(map.len() + extra.values().map(Vec::len).sum::<usize>());
        for (&fid, &slot) in map {
            pairs.push((fid, false, slot));
        }
        for (&fid, slots) in extra {
            let primary = map.get(&fid).copied();
            for &slot in slots {
                if Some(slot) != primary {
                    pairs.push((fid, true, slot));
                }
            }
        }
        pairs.sort_unstable_by_key(|&(fid, is_extra, slot)| (fid, is_extra, slot));
        pairs.dedup_by(|a, b| a.0 == b.0 && a.2 == b.2);
        total_mft_mappings = total_mft_mappings.checked_add(pairs.len()).ok_or_else(|| {
            PersistenceError::InvalidData("total MFT mapping count overflow".to_owned())
        })?;
        per_vol_pairs.push(pairs);
    }

    let mut prefix = [0u8; HEADER_PREFIX_SIZE];
    prefix[0..4].copy_from_slice(MAGIC);
    prefix[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    prefix[8..16].copy_from_slice(&(index.len() as u64).to_le_bytes());
    prefix[16..24].copy_from_slice(&(index.name_lower_slab.len() as u64).to_le_bytes());
    prefix[24..32].copy_from_slice(&(index.orig_refs.len() as u64).to_le_bytes());
    prefix[32..40].copy_from_slice(&(index.name_orig_slab.len() as u64).to_le_bytes());
    prefix[40..48].copy_from_slice(&(index.ext_table.names.len() as u64).to_le_bytes());
    prefix[48..56].copy_from_slice(&(index.volumes.len() as u64).to_le_bytes());
    prefix[56..64].copy_from_slice(&(total_mft_mappings as u64).to_le_bytes());

    Ok((prefix, per_vol_pairs))
}

fn write_snapshot_payload<W: Write>(
    index: &FileIndex,
    per_vol_pairs: &[Vec<(u64, bool, u32)>],
    w: &mut W,
) -> Result<(), PersistenceError> {
    w.write_all(&index.name_lower_slab)?;
    w.write_all(slice_as_bytes(&index.name_spans))?;
    w.write_all(slice_as_bytes(&index.sig_masks))?;
    w.write_all(slice_as_bytes(&index.parents))?;
    w.write_all(slice_as_bytes(&index.sizes))?;
    w.write_all(slice_as_bytes(&index.mtimes))?;
    w.write_all(slice_as_bytes(&index.flags))?;
    w.write_all(slice_as_bytes(&index.orig_refs))?;
    w.write_all(&index.name_orig_slab)?;

    for ext in &index.ext_table.names {
        let bytes = ext.as_bytes();
        let len = u16::try_from(bytes.len()).map_err(|_| {
            PersistenceError::InvalidData("extension length exceeds u16::MAX".to_owned())
        })?;
        w.write_all(&len.to_le_bytes())?;
        w.write_all(bytes)?;
    }

    for (vi, vol) in index.volumes.iter().enumerate() {
        let map_len = u32::try_from(per_vol_pairs[vi].len()).map_err(|_| {
            PersistenceError::InvalidData("mft_to_slot length exceeds u32::MAX".to_owned())
        })?;
        let mut rec = [0u8; 40];
        rec[0..4].copy_from_slice(&(vol.drive_letter as u32).to_le_bytes());
        rec[4..8].copy_from_slice(&vol.root_slot.to_le_bytes());
        rec[8..16].copy_from_slice(&vol.journal_id.to_le_bytes());
        rec[16..24].copy_from_slice(&vol.first_usn.to_le_bytes());
        rec[24..32].copy_from_slice(&vol.last_usn.to_le_bytes());
        // KIDX v2 does not serialize transient in-flight pending renames/orphans; degrade
        // persisted sync_state to NeedsRescan if any are unresolved so reload never claims InSync.
        let has_unresolved_pending =
            !index.pending_renames[vi].is_empty() || !index.pending_orphans[vi].is_empty();
        let persisted_sync_state = if has_unresolved_pending {
            VolumeSyncState::NeedsRescan
        } else {
            vol.sync_state
        };
        rec[32] = persisted_sync_state.as_u8();
        rec[36..40].copy_from_slice(&map_len.to_le_bytes());
        w.write_all(&rec)?;
    }

    // Persist deterministic sorted `(file_id, slot)` pairs (primary before extra hard-link slots)
    // per volume so warm restarts preserve full hard-link tracking for incremental USN replay.
    for pairs in per_vol_pairs {
        for &(fid, _is_extra, slot) in pairs {
            let mut buf = [0u8; 12];
            buf[0..8].copy_from_slice(&fid.to_le_bytes());
            buf[8..12].copy_from_slice(&slot.to_le_bytes());
            w.write_all(&buf)?;
        }
    }

    Ok(())
}

#[cfg(test)]
fn encode_snapshot_bytes(
    index: &FileIndex,
) -> Result<([u8; HEADER_SIZE], Vec<u8>), PersistenceError> {
    let (prefix, per_vol_pairs) = prepare_snapshot_plan(index)?;
    let mut payload = Vec::new();
    write_snapshot_payload(index, &per_vol_pairs, &mut payload)?;
    let digest = compute_snapshot_digest(&prefix, &payload);
    let mut header = [0u8; HEADER_SIZE];
    header[0..HEADER_PREFIX_SIZE].copy_from_slice(&prefix);
    header[HEADER_PREFIX_SIZE..HEADER_SIZE].copy_from_slice(&digest);
    Ok((header, payload))
}

/// Removes any leftover `.kanso_snap_*.tmp` files in `dir` from an interrupted process crash.
///
/// Skips individual locked or in-use files so a single busy temp file never prevents cleaning up
/// the remaining stale files.
pub fn cleanup_stale_temp_snapshots(dir: &Path) -> io::Result<usize> {
    if !dir.exists() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for entry_res in fs::read_dir(dir)? {
        let Ok(entry) = entry_res else {
            continue;
        };
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with(TEMP_PREFIX) && s.ends_with(TEMP_SUFFIX) {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_file() && fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// Atomically persists `index` to `path` by streaming SoA columns through `blake3::Hasher` and
/// a 1 MiB `BufWriter`, seeking back to write the digest, flushing via `sync_all()`, and
/// replacing via `tempfile::NamedTempFile::persist`.
pub fn save_snapshot_checked(index: &FileIndex, path: &Path) -> Result<u64, PersistenceError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let (prefix, per_vol_pairs) = prepare_snapshot_plan(index)?;

    let mut tmp = Builder::new()
        .prefix(TEMP_PREFIX)
        .suffix(TEMP_SUFFIX)
        .tempfile_in(parent)?;

    let (payload_len, digest) = {
        let mut buf_writer = BufWriter::with_capacity(1024 * 1024, tmp.as_file());
        let mut placeholder = [0u8; HEADER_SIZE];
        placeholder[0..HEADER_PREFIX_SIZE].copy_from_slice(&prefix);
        buf_writer.write_all(&placeholder)?;

        let mut hasher = blake3::Hasher::new();
        hasher.update(&prefix);
        let mut hw = HashingWriter {
            inner: buf_writer,
            hasher,
            written: 0,
        };
        write_snapshot_payload(index, &per_vol_pairs, &mut hw)?;
        hw.flush()?;
        (hw.written, hw.hasher.finalize())
    };

    // Seek back to patch the 32-byte blake3 digest into header bytes `64..96`.
    {
        let file = tmp.as_file_mut();
        file.seek(SeekFrom::Start(HEADER_PREFIX_SIZE as u64))?;
        file.write_all(digest.as_bytes())?;
        file.sync_all()?;
    }

    let total_bytes = HEADER_SIZE as u64 + payload_len;

    // Atomically replace `path` without ever unlinking the previous known-good snapshot first.
    // On failure, `PersistError` drops the `NamedTempFile`, removing the stale temp file cleanly.
    tmp.persist(path)
        .map_err(|pe| PersistenceError::AtomicReplaceFailed {
            message: pe.error.to_string(),
        })?;

    Ok(total_bytes)
}

/// Atomically writes `index` to `path` via `tempfile` + `sync_all()` + `persist()`.
pub fn save_snapshot(index: &FileIndex, path: &Path) -> io::Result<u64> {
    save_snapshot_checked(index, path).map_err(PersistenceError::into_io_error)
}

/// Reads `path` into a bounded owned buffer (denying concurrent writers on Windows),
/// verifies full 256-bit `blake3` digest and all structural invariants without TOCTOU or
/// shared-write mmap UB, restores `mft_to_slot` lookup maps, and returns a validated [`FileIndex`].
pub fn load_snapshot_checked(path: &Path) -> Result<FileIndex, PersistenceError> {
    let file = open_snapshot_readonly(path)?;
    let file_len = file.metadata()?.len();
    if file_len > MAX_SNAPSHOT_FILE_BYTES {
        return Err(PersistenceError::AllocationLimitExceeded {
            field: "file_bytes",
            count: file_len,
            limit: MAX_SNAPSHOT_FILE_BYTES,
        });
    }
    let mut raw = Vec::new();
    let cap = usize::try_from(file_len).map_err(|_| PersistenceError::AllocationLimitExceeded {
        field: "file_bytes",
        count: file_len,
        limit: MAX_SNAPSHOT_FILE_BYTES,
    })?;
    raw.try_reserve_exact(cap).map_err(|_| {
        PersistenceError::InvalidData("insufficient memory to buffer snapshot".to_owned())
    })?;
    file.take(MAX_SNAPSHOT_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut raw)?;
    if (raw.len() as u64) > MAX_SNAPSHOT_FILE_BYTES {
        return Err(PersistenceError::AllocationLimitExceeded {
            field: "file_bytes",
            count: raw.len() as u64,
            limit: MAX_SNAPSHOT_FILE_BYTES,
        });
    }
    hydrate_snapshot_bytes(&raw)
}

/// Hydrates and strictly validates a raw `KIDX` v2 byte slice (factored for fuzz/property tests).
pub fn hydrate_snapshot_bytes(data: &[u8]) -> Result<FileIndex, PersistenceError> {
    let hdr = parse_and_verify_header(data)?;
    let payload = &data[HEADER_SIZE..];

    let n = hdr.entry_count as usize;
    let slab_len = hdr.lower_slab_len as usize;
    let orig_refs_count = hdr.orig_refs_count as usize;
    let orig_slab_len = hdr.orig_slab_len as usize;
    let ext_count = hdr.ext_count as usize;
    let volume_count = hdr.volume_count as usize;
    let total_mft_mappings = hdr.total_mft_mappings as usize;

    let mut off = 0usize;
    let name_lower_slab = read_exact_slice(payload, &mut off, slab_len)?.to_vec();

    #[derive(Clone, Copy, Default)]
    #[repr(C)]
    struct RawSpan(u32, u16, u16);
    #[derive(Clone, Copy, Default)]
    #[repr(C)]
    struct RawOrig(u32, u32, u16, u16);

    let raw_spans: Vec<RawSpan> = read_pod_vec(payload, &mut off, n)?;
    let name_spans: Vec<NameSpan> = raw_spans
        .into_iter()
        .map(|s| NameSpan {
            offset: s.0,
            len: s.1,
            ext_id: s.2,
        })
        .collect();
    let sig_masks: Vec<u64> = read_pod_vec(payload, &mut off, n)?;
    let parents: Vec<u32> = read_pod_vec(payload, &mut off, n)?;
    let sizes: Vec<u64> = read_pod_vec(payload, &mut off, n)?;
    let mtimes: Vec<u32> = read_pod_vec(payload, &mut off, n)?;
    let flags: Vec<u16> = read_pod_vec(payload, &mut off, n)?;

    let raw_orig: Vec<RawOrig> = read_pod_vec(payload, &mut off, orig_refs_count)?;
    let orig_refs: Vec<OrigNameRef> = raw_orig
        .into_iter()
        .map(|r| OrigNameRef {
            slot: r.0,
            offset: r.1,
            len: r.2,
            _pad: r.3,
        })
        .collect();
    let name_orig_slab = read_exact_slice(payload, &mut off, orig_slab_len)?.to_vec();

    if ext_count == 0 {
        return Err(PersistenceError::InvalidData(
            "ext_count must be >= 1 (sentinel 0 required)".to_owned(),
        ));
    }
    let min_ext_bytes = ext_count.checked_mul(2).ok_or_else(|| {
        PersistenceError::InvalidData("ext_count byte length overflow".to_owned())
    })?;
    if payload.len().saturating_sub(off) < min_ext_bytes {
        return Err(PersistenceError::InvalidData(
            "truncated snapshot extension table".to_owned(),
        ));
    }
    let mut ext_names = Vec::new();
    ext_names.try_reserve_exact(ext_count).map_err(|_| {
        PersistenceError::InvalidData("extension table allocation failed".to_owned())
    })?;
    let mut ext_table = ExtensionInterner {
        names: ext_names,
        map: FxHashMap::default(),
    };
    for i in 0..ext_count {
        let len_bytes = read_exact_slice(payload, &mut off, 2)?;
        let len = u16::from_le_bytes([len_bytes[0], len_bytes[1]]) as usize;
        let str_bytes = read_exact_slice(payload, &mut off, len)?;
        let s = std::str::from_utf8(str_bytes)
            .map_err(|_| PersistenceError::InvalidData("invalid UTF-8 extension".to_owned()))?
            .to_owned();
        if i == 0 && !s.is_empty() {
            return Err(PersistenceError::InvalidData(
                "extension sentinel 0 must be empty string".to_owned(),
            ));
        }
        if i > 0 && !s.is_empty() {
            ext_table.map.insert(s.clone(), i as u16);
        }
        ext_table.names.push(s);
    }

    let min_vol_bytes = volume_count.checked_mul(40).ok_or_else(|| {
        PersistenceError::InvalidData("volume_count byte length overflow".to_owned())
    })?;
    if payload.len().saturating_sub(off) < min_vol_bytes {
        return Err(PersistenceError::InvalidData(
            "truncated snapshot volume table".to_owned(),
        ));
    }
    let mut volumes = Vec::with_capacity(volume_count);
    let mut expected_map_lens = Vec::with_capacity(volume_count);
    let mut sum_map_lens = 0usize;

    for _ in 0..volume_count {
        let rec = read_exact_slice(payload, &mut off, 40)?;
        let ch_u32 = u32::from_le_bytes(rec[0..4].try_into().unwrap());
        let drive_letter = char::from_u32(ch_u32)
            .filter(|c| c.is_ascii_alphabetic())
            .ok_or_else(|| {
                PersistenceError::InvalidData("invalid volume drive letter".to_owned())
            })?;
        let root_slot = u32::from_le_bytes(rec[4..8].try_into().unwrap());
        let journal_id = u64::from_le_bytes(rec[8..16].try_into().unwrap());
        let first_usn = i64::from_le_bytes(rec[16..24].try_into().unwrap());
        let last_usn = i64::from_le_bytes(rec[24..32].try_into().unwrap());
        let sync_state = VolumeSyncState::from_u8(rec[32]).ok_or_else(|| {
            PersistenceError::InvalidData(format!("invalid VolumeSyncState byte {}", rec[32]))
        })?;
        if rec[33..36] != [0, 0, 0] {
            return Err(PersistenceError::InvalidData(
                "non-zero reserved bytes in volume record".to_owned(),
            ));
        }
        let map_len = u32::from_le_bytes(rec[36..40].try_into().unwrap()) as usize;
        sum_map_lens = sum_map_lens
            .checked_add(map_len)
            .ok_or_else(|| PersistenceError::InvalidData("mft map length overflow".to_owned()))?;

        volumes.push(IndexedVolumeMeta {
            drive_letter: drive_letter.to_ascii_uppercase(),
            root_slot,
            journal_id,
            first_usn,
            last_usn,
            sync_state,
        });
        expected_map_lens.push(map_len);
    }

    if sum_map_lens != total_mft_mappings {
        return Err(PersistenceError::InvalidData(format!(
            "mft mapping count mismatch: header {total_mft_mappings}, volumes sum {sum_map_lens}"
        )));
    }

    let min_map_bytes = total_mft_mappings.checked_mul(12).ok_or_else(|| {
        PersistenceError::InvalidData("mft mapping byte length overflow".to_owned())
    })?;
    if payload.len().saturating_sub(off) < min_map_bytes {
        return Err(PersistenceError::InvalidData(
            "truncated snapshot mft_to_slot table".to_owned(),
        ));
    }

    let mut mft_to_slot = Vec::with_capacity(volume_count);
    let mut mft_extra_slots: Vec<FxHashMap<u64, Vec<u32>>> = Vec::with_capacity(volume_count);
    for (vi, map_len) in expected_map_lens.into_iter().enumerate() {
        let vol_map_bytes = map_len.checked_mul(12).ok_or_else(|| {
            PersistenceError::InvalidData("mft map byte length overflow".to_owned())
        })?;
        if payload.len().saturating_sub(off) < vol_map_bytes {
            return Err(PersistenceError::InvalidData(
                "truncated snapshot volume mft_to_slot entries".to_owned(),
            ));
        }
        let mut map = FxHashMap::default();
        let mut extra: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
        map.try_reserve(map_len).map_err(|_| {
            PersistenceError::InvalidData("mft_to_slot map allocation failed".to_owned())
        })?;
        for _ in 0..map_len {
            let pair = read_exact_slice(payload, &mut off, 12)?;
            let fid = u64::from_le_bytes(pair[0..8].try_into().unwrap());
            let slot = u32::from_le_bytes(pair[8..12].try_into().unwrap());
            if (slot as usize) >= n {
                return Err(PersistenceError::InvariantViolation(format!(
                    "volume {vi} mft_to_slot entry slot {slot} >= entry_count {n}"
                )));
            }
            if let Some(&primary) = map.get(&fid) {
                if slot != primary {
                    let list = extra.entry(fid).or_default();
                    if !list.contains(&slot) {
                        list.push(slot);
                    }
                }
            } else {
                map.insert(fid, slot);
            }
        }
        // If mappings are missing on a volume that expects incremental sync, disable sync explicitly!
        if map.is_empty() && volumes[vi].sync_state == VolumeSyncState::InSync {
            volumes[vi].sync_state = VolumeSyncState::NeedsRescan;
        }
        mft_to_slot.push(map);
        mft_extra_slots.push(extra);
    }

    // Reject unexpected trailing payload bytes.
    if off != payload.len() {
        return Err(PersistenceError::InvalidData(format!(
            "unexpected {} trailing byte(s) in snapshot",
            payload.len() - off
        )));
    }

    // Validate flags and compute exact counters before constructing FileIndex.
    let mut tombstone_count = 0usize;
    let mut stale_metadata_count = 0usize;
    for (i, &f) in flags.iter().enumerate() {
        if (f & !ALL_KNOWN_FLAGS) != 0 {
            return Err(PersistenceError::InvariantViolation(format!(
                "slot {i} contains unknown flag bits {f:#x}"
            )));
        }
        if (f & FLAG_TOMBSTONE) != 0 {
            tombstone_count += 1;
        } else if (f & FLAG_METADATA_STALE) != 0 {
            stale_metadata_count += 1;
        }
    }

    // Validate cycle freedom of the entire parent graph in O(n) before returning.
    validate_parent_graph_acyclic(&parents)?;

    let pending_renames = (0..volume_count).map(|_| FxHashMap::default()).collect();
    let pending_orphans = (0..volume_count).map(|_| Vec::new()).collect();

    let index = FileIndex {
        name_lower_slab,
        name_spans,
        sig_masks,
        parents,
        sizes,
        mtimes,
        flags,
        orig_refs,
        name_orig_slab,
        ext_table,
        volumes,
        mft_to_slot,
        mft_extra_slots,
        pending_renames,
        pending_orphans,
        pre_orphan_sync_state: vec![None; volume_count],
        index_id: crate::store::next_index_id(),
        version: 1,
        tombstone_count,
        stale_metadata_count,
    };

    // Final comprehensive cross-field invariant check before exposing `index` to callers.
    index
        .validate_invariants()
        .map_err(PersistenceError::InvariantViolation)?;

    Ok(index)
}

fn validate_parent_graph_acyclic(parents: &[u32]) -> Result<(), PersistenceError> {
    let n = parents.len();
    // 0 = unvisited, 1 = visiting (on current path), 2 = verified acyclic
    let mut color = vec![0u8; n];
    let mut stack = Vec::with_capacity(64);
    for start in 0..n {
        if color[start] == 2 {
            continue;
        }
        stack.clear();
        let mut cur = start;
        loop {
            if color[cur] == 2 {
                break;
            }
            if color[cur] == 1 {
                return Err(PersistenceError::InvariantViolation(format!(
                    "parent cycle detected involving slot {cur}"
                )));
            }
            color[cur] = 1;
            stack.push(cur);
            let p = parents[cur];
            if p == ROOT_PARENT {
                break;
            }
            if (p as usize) >= n {
                return Err(PersistenceError::InvariantViolation(format!(
                    "slot {cur} parent {p} out of bounds (len {n})"
                )));
            }
            cur = p as usize;
        }
        for &node in &stack {
            color[node] = 2;
        }
    }
    Ok(())
}

/// Streams `path` via `FILE_SHARE_READ`, verifies full `blake3` integrity digest and all structural invariants,
/// and hydrates a [`FileIndex`].
pub fn load_snapshot_mmap(path: &Path) -> io::Result<FileIndex> {
    load_snapshot_checked(path).map_err(PersistenceError::into_io_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{FLAG_IS_DIR, FsMetadataProvider};
    use kanso_win32::{
        NTFS_ROOT_RECORD_ID, RawFileRecord, UsnChangeEvent, UsnChangeKind, UsnJournalCheckpoint,
    };

    fn unique_test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kanso_persist_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn round_trips_snapshot_via_streaming_read_and_preserves_mft_mappings_for_usn_replay() {
        let dir = unique_test_dir("roundtrip");
        let path = dir.join("test_index.bin");

        let cp = UsnJournalCheckpoint {
            journal_id: 0xDEAD_BEEF,
            first_usn: 100,
            next_usn: 200,
        };
        let recs = vec![
            RawFileRecord {
                file_id: 10,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "Src".to_owned(),
                size: 0,
                mtime_unix_secs: 1_700_000_000,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 11,
                parent_id: 10,
                name: "Main.rs".to_owned(),
                size: 1234,
                mtime_unix_secs: 1_700_000_010,
                flags: 0,
            },
            RawFileRecord {
                file_id: 12,
                parent_id: 10,
                name: "Remove.rs".to_owned(),
                size: 55,
                mtime_unix_secs: 1_700_000_020,
                flags: 0,
            },
        ];

        let mut clean = FileIndex::from_mft_records('C', recs, Some(cp));
        let written = save_snapshot(&clean, &path).expect("save should succeed");
        assert!(written > HEADER_SIZE as u64);

        let view = MmapSnapshotView::open(&path).expect("mmap view should open");
        assert_eq!(view.entry_count, clean.len());
        assert_eq!(view.volume_count, 1);
        assert_eq!(view.mft_mapping_count, 4); // root + 3 entries

        let mut warm = load_snapshot_mmap(&path).expect("hydrate should succeed");
        assert!(warm.has_mft_mappings(0));

        // Replay Create, Rename, Modify, Delete on BOTH clean and warm-loaded index -> identical result!
        let events = vec![
            UsnChangeEvent {
                usn: 205,
                file_id: 13,
                parent_id: 10,
                name: "Added.rs".to_owned(),
                is_dir: false,
                flags: 0,
                reason: 0,
                kind: UsnChangeKind::Create,
            },
            UsnChangeEvent {
                usn: 206,
                file_id: 11,
                parent_id: 10,
                name: "Main.rs".to_owned(),
                is_dir: false,
                flags: 0,
                reason: 0,
                kind: UsnChangeKind::RenameOld,
            },
            UsnChangeEvent {
                usn: 207,
                file_id: 11,
                parent_id: 10,
                name: "App.rs".to_owned(),
                is_dir: false,
                flags: 0,
                reason: 0,
                kind: UsnChangeKind::RenameNew,
            },
            UsnChangeEvent {
                usn: 208,
                file_id: 12,
                parent_id: 10,
                name: "Remove.rs".to_owned(),
                is_dir: false,
                flags: 0,
                reason: 0,
                kind: UsnChangeKind::Delete,
            },
        ];

        clean
            .apply_usn_handoff(0, cp, &events, 210, None)
            .expect("clean replay");
        warm.apply_usn_handoff(0, cp, &events, 210, None)
            .expect("warm replay");

        let mut p_clean = String::new();
        let mut p_warm = String::new();
        for fid in [10u64, 11, 13] {
            let sc = clean.slot_for_file_id(0, fid).unwrap();
            let sw = warm.slot_for_file_id(0, fid).unwrap();
            clean.try_resolve_path(sc, &mut p_clean).unwrap();
            warm.try_resolve_path(sw, &mut p_warm).unwrap();
            assert_eq!(p_clean, p_warm);
        }
        assert!(clean.slot_for_file_id(0, 12).is_none());
        assert!(warm.slot_for_file_id(0, 12).is_none());
        assert_eq!(clean.volumes()[0].last_usn, warm.volumes()[0].last_usn);

        let _ = FsMetadataProvider;
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_save_preserves_existing_snapshot_on_replacement_failure_and_cleans_stale_temps() {
        let dir = unique_test_dir("atomic");
        let path = dir.join("index.bin");

        let idx1 = FileIndex::generate_synthetic(100);
        save_snapshot(&idx1, &path).expect("first save");

        // Overwrite with idx2 succeeds cleanly
        let idx2 = FileIndex::generate_synthetic(250);
        save_snapshot(&idx2, &path).expect("overwrite save");
        let loaded = load_snapshot_mmap(&path).expect("load overwritten");
        assert_eq!(loaded.len(), 250);

        // Hold an active MmapSnapshotView (open file mapping on Windows prevents overwriting `path`
        // or make a directory target to inject deterministic replacement failure).
        let dir_target = dir.join("cannot_replace_dir");
        fs::create_dir_all(&dir_target).expect("mkdir target");
        let err = save_snapshot_checked(&idx1, &dir_target)
            .expect_err("persisting over a directory must fail");
        assert!(matches!(err, PersistenceError::AtomicReplaceFailed { .. }));

        // No stale temp files left behind by failed persist, and original `path` still intact!
        let leftover = cleanup_stale_temp_snapshots(&dir).expect("cleanup");
        assert_eq!(leftover, 0);
        assert_eq!(load_snapshot_mmap(&path).unwrap().len(), 250);

        // Explicitly verify cleanup_stale_temp_snapshots sweeps crash-abandoned temp files
        fs::write(dir.join(".kanso_snap_crash123.tmp"), b"partial").unwrap();
        assert_eq!(cleanup_stale_temp_snapshots(&dir).unwrap(), 1);
        assert_eq!(cleanup_stale_temp_snapshots(&dir).unwrap(), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    fn resign_snapshot(mut raw: Vec<u8>) -> Vec<u8> {
        let mut prefix = [0u8; HEADER_PREFIX_SIZE];
        prefix.copy_from_slice(&raw[0..HEADER_PREFIX_SIZE]);
        let digest = compute_snapshot_digest(&prefix, &raw[HEADER_SIZE..]);
        raw[HEADER_PREFIX_SIZE..HEADER_SIZE].copy_from_slice(&digest);
        raw
    }

    #[test]
    fn rejects_hostile_allocation_counts_trailing_bytes_and_corrupt_cross_references() {
        let idx = FileIndex::generate_synthetic(64);
        let (hdr, payload) = encode_snapshot_bytes(&idx).unwrap();
        let mut valid = Vec::with_capacity(HEADER_SIZE + payload.len());
        valid.extend_from_slice(&hdr);
        valid.extend_from_slice(&payload);
        assert!(hydrate_snapshot_bytes(&valid).is_ok());

        // 1. Hostile entry_count exceeding MAX_SNAPSHOT_ENTRIES (re-signed so checksum passes!)
        let mut hostile = valid.clone();
        hostile[8..16].copy_from_slice(&(MAX_SNAPSHOT_ENTRIES + 1).to_le_bytes());
        let hostile = resign_snapshot(hostile);
        assert!(matches!(
            hydrate_snapshot_bytes(&hostile),
            Err(PersistenceError::AllocationLimitExceeded {
                field: "entry_count",
                ..
            })
        ));

        // 2. Unexpected trailing byte (re-signed so checksum passes!)
        let mut trailing = valid.clone();
        trailing.push(0xAA);
        let trailing = resign_snapshot(trailing);
        assert!(matches!(
            hydrate_snapshot_bytes(&trailing),
            Err(PersistenceError::InvalidData(_))
        ));

        // 3. Corrupt parent reference pointing out of bounds (re-signed!)
        let mut bad_idx = idx.clone();
        bad_idx.parents[5] = 999_999;
        // Build bytes bypassing validate_invariants by mutating `valid` directly:
        // parents start after lower_slab + spans (8*n) + sig_masks (8*n)
        let parents_off = HEADER_SIZE + idx.name_lower_slab.len() + 64 * 8 + 64 * 8;
        let mut bad_parent = valid.clone();
        bad_parent[parents_off + 5 * 4..parents_off + 6 * 4]
            .copy_from_slice(&999_999u32.to_le_bytes());
        let bad_parent = resign_snapshot(bad_parent);
        assert!(matches!(
            hydrate_snapshot_bytes(&bad_parent),
            Err(PersistenceError::InvariantViolation(_))
        ));

        // 4. Parent cycle injected in snapshot (slot 1 -> 2, slot 2 -> 1, re-signed!)
        let mut cyclic = valid.clone();
        cyclic[parents_off + 4..parents_off + 8].copy_from_slice(&2u32.to_le_bytes());
        cyclic[parents_off + 8..parents_off + 12].copy_from_slice(&1u32.to_le_bytes());
        let cyclic = resign_snapshot(cyclic);
        assert!(matches!(
            hydrate_snapshot_bytes(&cyclic),
            Err(PersistenceError::InvariantViolation(_))
        ));

        // 5. Invalid ext_id in NameSpan (re-signed!)
        let spans_off = HEADER_SIZE + idx.name_lower_slab.len();
        let mut bad_ext = valid.clone();
        bad_ext[spans_off + 6..spans_off + 8].copy_from_slice(&9999u16.to_le_bytes());
        let bad_ext = resign_snapshot(bad_ext);
        assert!(matches!(
            hydrate_snapshot_bytes(&bad_ext),
            Err(PersistenceError::InvariantViolation(_))
        ));

        // 6. Unknown flag bit (re-signed!)
        let flags_off =
            HEADER_SIZE + idx.name_lower_slab.len() + 64 * 8 + 64 * 8 + 64 * 4 + 64 * 8 + 64 * 4;
        let mut bad_flag = valid.clone();
        bad_flag[flags_off..flags_off + 2].copy_from_slice(&0x8000u16.to_le_bytes());
        let bad_flag = resign_snapshot(bad_flag);
        assert!(matches!(
            hydrate_snapshot_bytes(&bad_flag),
            Err(PersistenceError::InvariantViolation(_))
        ));
    }

    #[test]
    fn rejects_tiny_crafted_snapshots_with_huge_ext_count_or_mft_map_len_without_oom() {
        // Case 1: Tiny valid-checksum snapshot claiming ext_count = 65_535 with only 2 payload bytes.
        let mut ext_bomb = vec![0u8; HEADER_SIZE + 2];
        ext_bomb[0..4].copy_from_slice(MAGIC);
        ext_bomb[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        ext_bomb[40..48].copy_from_slice(&(u16::MAX as u64).to_le_bytes()); // ext_count = 65_535
        let ext_bomb = resign_snapshot(ext_bomb);
        assert!(matches!(
            hydrate_snapshot_bytes(&ext_bomb),
            Err(PersistenceError::InvalidData(_))
        ));

        // Case 2: ~138-byte valid-checksum snapshot claiming map_len = 50_000_000 (>1.2 GiB if reserved).
        let mut map_bomb = vec![0u8; HEADER_SIZE + 2 + 40];
        map_bomb[0..4].copy_from_slice(MAGIC);
        map_bomb[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        map_bomb[40..48].copy_from_slice(&1u64.to_le_bytes()); // ext_count = 1
        map_bomb[48..56].copy_from_slice(&1u64.to_le_bytes()); // volume_count = 1
        map_bomb[56..64].copy_from_slice(&MAX_SNAPSHOT_MFT_MAPPINGS.to_le_bytes());
        // Payload: 2-byte empty sentinel extension (0u16) + 40-byte volume record
        let vol_off = HEADER_SIZE + 2;
        map_bomb[vol_off..vol_off + 4].copy_from_slice(&(b'C' as u32).to_le_bytes());
        map_bomb[vol_off + 36..vol_off + 40]
            .copy_from_slice(&(MAX_SNAPSHOT_MFT_MAPPINGS as u32).to_le_bytes());
        let map_bomb = resign_snapshot(map_bomb);
        assert!(matches!(
            hydrate_snapshot_bytes(&map_bomb),
            Err(PersistenceError::InvalidData(_))
        ));
    }

    #[test]
    fn mmap_snapshot_view_does_not_lock_file_against_subsequent_save() {
        let dir = unique_test_dir("view_no_lock");
        let path = dir.join("live_snap.bin");
        let idx1 = FileIndex::generate_synthetic(40);
        let idx2 = FileIndex::generate_synthetic(80);
        save_snapshot(&idx1, &path).expect("initial save");

        // Keep `view` alive across a subsequent atomic save_snapshot overwrite.
        let view = MmapSnapshotView::open(&path).expect("open view");
        assert_eq!(view.entry_count, 40);
        save_snapshot(&idx2, &path).expect("overwrite while MmapSnapshotView is live must succeed");
        assert_eq!(view.entry_count, 40);

        let loaded = load_snapshot_checked(&path).expect("load updated snapshot");
        assert_eq!(loaded.len(), 80);

        // On Windows, opening a snapshot while another handle holds write access must be rejected
        // by FILE_SHARE_READ-only sharing rather than racing with an active writer.
        #[cfg(target_os = "windows")]
        {
            let _writer = OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("open writer");
            assert!(load_snapshot_checked(&path).is_err());
            assert!(MmapSnapshotView::open(&path).is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_marks_volume_needs_rescan_when_saved_with_unresolved_pending_rename() {
        let dir = unique_test_dir("pending_rename_save");
        let path = dir.join("split_rename.bin");
        let cp = UsnJournalCheckpoint {
            journal_id: 42,
            first_usn: 0,
            next_usn: 10,
        };
        let recs = vec![RawFileRecord {
            file_id: 10,
            parent_id: NTFS_ROOT_RECORD_ID,
            name: "Folder".to_owned(),
            size: 0,
            mtime_unix_secs: 100,
            flags: FLAG_IS_DIR,
        }];
        let mut idx = FileIndex::from_mft_records('C', recs, Some(cp));
        idx.apply_usn_events_with_metadata(
            0,
            &[UsnChangeEvent {
                usn: 11,
                file_id: 10,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "Folder".to_owned(),
                is_dir: true,
                flags: FLAG_IS_DIR,
                reason: 0,
                kind: UsnChangeKind::RenameOld,
            }],
            None,
        )
        .unwrap();
        assert_eq!(idx.volume_sync_state(0), Some(VolumeSyncState::InSync));

        save_snapshot(&idx, &path).expect("save snapshot with pending rename");
        let reloaded = load_snapshot_checked(&path).expect("load snapshot");
        assert_eq!(
            reloaded.volume_sync_state(0),
            Some(VolumeSyncState::NeedsRescan)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue71_snapshot_roundtrip_preserves_hard_link_extra_slots() {
        let dir = unique_test_dir("hard_links_roundtrip");
        let path = dir.join("hard_links.bin");
        let cp = UsnJournalCheckpoint {
            journal_id: 99,
            first_usn: 0,
            next_usn: 100,
        };
        let recs = vec![
            RawFileRecord {
                file_id: 20,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "Sys".to_owned(),
                size: 0,
                mtime_unix_secs: 10,
                flags: FLAG_IS_DIR,
            },
            RawFileRecord {
                file_id: 30,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "link_a.dll".to_owned(),
                size: 512,
                mtime_unix_secs: 50,
                flags: 0,
            },
            RawFileRecord {
                file_id: 30,
                parent_id: 20,
                name: "link_b.dll".to_owned(),
                size: 512,
                mtime_unix_secs: 50,
                flags: 0,
            },
        ];
        let idx = FileIndex::from_mft_records('C', recs, Some(cp));
        assert_eq!(idx.slots_for_file_id(0, 30).len(), 2);

        save_snapshot_checked(&idx, &path).expect("save hard-link snapshot");
        let mut reloaded = load_snapshot_checked(&path).expect("load hard-link snapshot");
        assert_eq!(reloaded.slots_for_file_id(0, 30).len(), 2);

        // USN Delete after reload must tombstone BOTH primary and secondary hard-link slots.
        reloaded
            .apply_usn_events_with_metadata(
                0,
                &[UsnChangeEvent {
                    usn: 105,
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
            .expect("delete hard links after reload");
        assert!(reloaded.slots_for_file_id(0, 30).is_empty());
        reloaded.compact_tombstones();
        assert_eq!(reloaded.tombstone_count(), 0);
        for s in 0..reloaded.len() as u32 {
            assert!(!reloaded.display_name(s).contains("link_"));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue52_streaming_snapshot_matches_reference_bytes_and_cleanup_skips_locked_temp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let idx = FileIndex::generate_synthetic(256);
        let snap_path = dir.path().join("stream.bin");

        let written = save_snapshot_checked(&idx, &snap_path).expect("streaming save");
        let disk_bytes = fs::read(&snap_path).expect("read saved snapshot");
        assert_eq!(written as usize, disk_bytes.len());

        let (hdr, payload) = encode_snapshot_bytes(&idx).expect("reference encode");
        assert_eq!(&disk_bytes[..HEADER_SIZE], &hdr[..]);
        assert_eq!(&disk_bytes[HEADER_SIZE..], &payload[..]);

        // Cleanup removes unlocked stale temp files even if another temp file is exclusively locked.
        let locked_path = dir.path().join(".kanso_snap_locked.tmp");
        let stale_path = dir.path().join(".kanso_snap_stale.tmp");
        fs::write(&stale_path, b"stale").expect("write stale");
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0); // deny all sharing so remove_file fails on Windows
        }
        let _locked_file = opts.open(&locked_path).expect("lock temp file");
        let removed = cleanup_stale_temp_snapshots(dir.path()).expect("cleanup");
        assert!(!stale_path.exists());
        assert!(removed >= 1);
    }
}

//! Zero-registry `FILE_SHARE_READ` streaming `blake3` snapshot persistence (`%LOCALAPPDATA%\Kanso\file_index.bin`).
//!
//! Uses `tempfile::NamedTempFile` (Steven Allen, MIT/Apache-2.0) for crash-safe durable
//! write -> `sync_all()` -> atomic replacement on Windows so interrupted writes or failed
//! replacements never destroy the last known-good snapshot.
//!
//! Format `KIDX` v3 stores compact SoA columns (`flags: u8`, `sizes_u32` + sparse `large_sizes`,
//! inline ASCII case bitmasks, no trailing NUL bytes in `name_lower_slab`) plus sorted per-volume
//! `mft_to_slot` lookup tables and `VolumeSyncState`, protected by a full 256-bit `blake3`
//! digest over both header fields and payload. Hydration streams directly from a 64 KiB
//! `BufReader` into exact-sized SoA columns (eliminating the 2× full-file RAM buffer).

use crate::error::PersistenceError;
use crate::store::{
    ALL_KNOWN_FLAGS, ExtensionInterner, FLAG_METADATA_STALE, FLAG_TOMBSTONE, FileIndex,
    IndexedVolumeMeta, LARGE_SIZE_SENTINEL, MftSlotTable, NameSpan, OrigNameRef, ROOT_PARENT,
    VolumeSyncState,
};
use rustc_hash::FxHashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::mem::size_of;
use std::path::Path;
use tempfile::Builder;

const MAGIC: &[u8; 4] = b"KIDX";
const FORMAT_VERSION: u32 = 3;
const HEADER_PREFIX_SIZE: usize = 80;
const HEADER_SIZE: usize = 112; // 80 bytes metadata + 32-byte blake3 digest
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
                "snapshot shorter than 112-byte KIDX v3 header".to_owned(),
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
    ascii_case_count: u64,
    large_size_count: u64,
    digest: [u8; 32],
}

#[cfg(test)]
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

fn parse_header_fields(header: &[u8; HEADER_SIZE]) -> Result<SnapshotHeader, PersistenceError> {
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

    let hdr = SnapshotHeader {
        entry_count: u64::from_le_bytes(header[8..16].try_into().unwrap()),
        lower_slab_len: u64::from_le_bytes(header[16..24].try_into().unwrap()),
        orig_refs_count: u64::from_le_bytes(header[24..32].try_into().unwrap()),
        orig_slab_len: u64::from_le_bytes(header[32..40].try_into().unwrap()),
        ext_count: u64::from_le_bytes(header[40..48].try_into().unwrap()),
        volume_count: u64::from_le_bytes(header[48..56].try_into().unwrap()),
        total_mft_mappings: u64::from_le_bytes(header[56..64].try_into().unwrap()),
        ascii_case_count: u64::from_le_bytes(header[64..72].try_into().unwrap()),
        large_size_count: u64::from_le_bytes(header[72..80].try_into().unwrap()),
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
    let _ = check_limit("ascii_case_count", hdr.ascii_case_count, hdr.entry_count)?;
    let _ = check_limit("large_size_count", hdr.large_size_count, hdr.entry_count)?;

    Ok(hdr)
}

fn parse_and_verify_header_with_digest(
    header: &[u8; HEADER_SIZE],
    computed_digest: [u8; 32],
) -> Result<SnapshotHeader, PersistenceError> {
    let hdr = parse_header_fields(header)?;
    if computed_digest != hdr.digest {
        return Err(PersistenceError::ChecksumMismatch);
    }
    Ok(hdr)
}

fn slice_as_bytes<T>(slice: &[T]) -> &[u8] {
    // SAFETY: All SoA structs (`NameSpan`, `OrigNameRef`, primitives) are plain-old-data `#[repr(C)]` types.
    unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), std::mem::size_of_val(slice)) }
}

struct HashingReader<R> {
    inner: R,
    hasher: blake3::Hasher,
    bytes_read: u64,
    total_limit: u64,
}

impl<R: Read> HashingReader<R> {
    fn remaining(&self) -> u64 {
        self.total_limit.saturating_sub(self.bytes_read)
    }

    fn read_exact_checked(&mut self, buf: &mut [u8]) -> Result<(), PersistenceError> {
        if (buf.len() as u64) > self.remaining() {
            return Err(PersistenceError::InvalidData(
                "truncated snapshot payload".to_owned(),
            ));
        }
        let mut filled = 0usize;
        while filled < buf.len() {
            let n = self.inner.read(&mut buf[filled..])?;
            if n == 0 {
                return Err(PersistenceError::InvalidData(
                    "truncated snapshot payload".to_owned(),
                ));
            }
            self.hasher.update(&buf[filled..filled + n]);
            filled += n;
            self.bytes_read = self.bytes_read.saturating_add(n as u64);
        }
        Ok(())
    }

    fn read_byte_vec(&mut self, len: usize) -> Result<Vec<u8>, PersistenceError> {
        if (len as u64) > self.remaining() {
            return Err(PersistenceError::InvalidData(
                "truncated snapshot section".to_owned(),
            ));
        }
        let mut vec = Vec::new();
        if len > 0 {
            vec.try_reserve_exact(len).map_err(|_| {
                PersistenceError::InvalidData("snapshot byte vector allocation failed".to_owned())
            })?;
            // SAFETY: `vec` has spare capacity for `len` bytes and `set_len` executes ONLY after
            // `read_exact_checked` fills every byte completely.
            unsafe {
                let dst = std::slice::from_raw_parts_mut(vec.as_mut_ptr(), len);
                self.read_exact_checked(dst)?;
                vec.set_len(len);
            }
        }
        Ok(vec)
    }

    fn read_pod_vec<T: Copy>(&mut self, count: usize) -> Result<Vec<T>, PersistenceError> {
        let byte_len = count.checked_mul(size_of::<T>()).ok_or_else(|| {
            PersistenceError::InvalidData("snapshot byte-length overflow".to_owned())
        })?;
        if (byte_len as u64) > self.remaining() {
            return Err(PersistenceError::InvalidData(
                "truncated snapshot payload".to_owned(),
            ));
        }
        let mut vec: Vec<T> = Vec::new();
        if count > 0 {
            vec.try_reserve_exact(count).map_err(|_| {
                PersistenceError::InvalidData("snapshot vector allocation failed".to_owned())
            })?;
            // SAFETY: `T` is a packed POD `#[repr(C)]` type (no invalid bit patterns), `vec` has
            // capacity for `count` elements (`byte_len` bytes), and `set_len` executes strictly
            // after `read_exact_checked` initializes all `byte_len` bytes.
            unsafe {
                let dst = std::slice::from_raw_parts_mut(vec.as_mut_ptr().cast::<u8>(), byte_len);
                self.read_exact_checked(dst)?;
                vec.set_len(count);
            }
        }
        Ok(vec)
    }

    fn check_eof_and_digest(&mut self, expected: [u8; 32]) -> Result<(), PersistenceError> {
        let mut extra = [0u8; 1];
        if self.inner.read(&mut extra)? != 0 {
            return Err(PersistenceError::InvalidData(
                "unexpected trailing byte(s) in snapshot".to_owned(),
            ));
        }
        let computed = *self.hasher.finalize().as_bytes();
        if computed != expected {
            return Err(PersistenceError::ChecksumMismatch);
        }
        Ok(())
    }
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
        let table = &index.mft_to_slot[vi];
        let extra = &index.mft_extra_slots[vi];
        let mut pairs: Vec<(u64, bool, u32)> =
            Vec::with_capacity(table.len() + extra.values().map(Vec::len).sum::<usize>());
        for (fid, slot) in table.iter() {
            pairs.push((fid, false, slot));
        }
        for (&fid, slots) in extra {
            let primary = table.get(&fid).copied();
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
    prefix[64..72].copy_from_slice(&(index.ascii_case_slots.len() as u64).to_le_bytes());
    prefix[72..80].copy_from_slice(&(index.large_sizes.len() as u64).to_le_bytes());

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
    w.write_all(slice_as_bytes(&index.sizes_u32))?;
    w.write_all(slice_as_bytes(&index.mtimes))?;
    w.write_all(&index.flags)?;

    // Deterministic sorted sparse >= 4 GiB sizes.
    if !index.large_sizes.is_empty() {
        let mut large: Vec<(u32, u64)> = index.large_sizes.iter().map(|(&k, &v)| (k, v)).collect();
        large.sort_unstable_by_key(|&(k, _)| k);
        for (slot, size) in large {
            let mut rec = [0u8; 12];
            rec[0..4].copy_from_slice(&slot.to_le_bytes());
            rec[4..12].copy_from_slice(&size.to_le_bytes());
            w.write_all(&rec)?;
        }
    }

    w.write_all(slice_as_bytes(&index.ascii_case_slots))?;
    w.write_all(slice_as_bytes(&index.ascii_case_masks))?;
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

    {
        let file = tmp.as_file_mut();
        file.seek(SeekFrom::Start(HEADER_PREFIX_SIZE as u64))?;
        file.write_all(digest.as_bytes())?;
        file.sync_all()?;
    }

    let total_bytes = HEADER_SIZE as u64 + payload_len;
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

/// Streams `path` through a 64 KiB `BufReader` directly into exact-sized SoA columns (zero
/// full-file RAM buffer), denying concurrent writers on Windows (`FILE_SHARE_READ` only), and
/// verifies the full 256-bit `blake3` digest and all structural invariants before returning.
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
    let mut reader = BufReader::with_capacity(64 * 1024, file.take(MAX_SNAPSHOT_FILE_BYTES + 1));
    hydrate_snapshot_reader(&mut reader, file_len)
}

/// Hydrates and strictly validates a raw `KIDX` v3 byte slice (factored for fuzz/property tests).
pub fn hydrate_snapshot_bytes(data: &[u8]) -> Result<FileIndex, PersistenceError> {
    let total_len = data.len() as u64;
    if total_len > MAX_SNAPSHOT_FILE_BYTES {
        return Err(PersistenceError::AllocationLimitExceeded {
            field: "file_bytes",
            count: total_len,
            limit: MAX_SNAPSHOT_FILE_BYTES,
        });
    }
    let mut cursor = Cursor::new(data);
    hydrate_snapshot_reader(&mut cursor, total_len)
}

fn hydrate_snapshot_reader<R: Read>(
    source: &mut R,
    total_file_len: u64,
) -> Result<FileIndex, PersistenceError> {
    if total_file_len < HEADER_SIZE as u64 {
        return Err(PersistenceError::InvalidData(
            "snapshot shorter than 112-byte KIDX v3 header".to_owned(),
        ));
    }

    let mut header = [0u8; HEADER_SIZE];
    source.read_exact(&mut header).map_err(|_| {
        PersistenceError::InvalidData("snapshot shorter than 112-byte KIDX v3 header".to_owned())
    })?;
    let hdr = parse_header_fields(&header)?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(&header[0..HEADER_PREFIX_SIZE]);
    let mut hr = HashingReader {
        inner: source,
        hasher,
        bytes_read: 0,
        total_limit: total_file_len - HEADER_SIZE as u64,
    };

    let n = hdr.entry_count as usize;
    let slab_len = hdr.lower_slab_len as usize;
    let orig_refs_count = hdr.orig_refs_count as usize;
    let orig_slab_len = hdr.orig_slab_len as usize;
    let ext_count = hdr.ext_count as usize;
    let volume_count = hdr.volume_count as usize;
    let total_mft_mappings = hdr.total_mft_mappings as usize;
    let ascii_case_count = hdr.ascii_case_count as usize;
    let large_size_count = hdr.large_size_count as usize;

    let name_lower_slab = hr.read_byte_vec(slab_len)?;
    let name_spans: Vec<NameSpan> = hr.read_pod_vec(n)?;
    let sig_masks: Vec<u64> = hr.read_pod_vec(n)?;
    let parents: Vec<u32> = hr.read_pod_vec(n)?;
    let sizes_u32: Vec<u32> = hr.read_pod_vec(n)?;
    let mtimes: Vec<u32> = hr.read_pod_vec(n)?;
    let flags: Vec<u8> = hr.read_byte_vec(n)?;

    let mut large_sizes: FxHashMap<u32, u64> = FxHashMap::default();
    if large_size_count > 0 {
        let large_bytes = (large_size_count as u64)
            .checked_mul(12)
            .ok_or_else(|| PersistenceError::InvalidData("large_sizes overflow".to_owned()))?;
        if large_bytes > hr.remaining() {
            return Err(PersistenceError::InvalidData(
                "truncated snapshot large_sizes".to_owned(),
            ));
        }
        large_sizes.try_reserve(large_size_count).map_err(|_| {
            PersistenceError::InvalidData("large_sizes map allocation failed".to_owned())
        })?;
        for _ in 0..large_size_count {
            let mut rec = [0u8; 12];
            hr.read_exact_checked(&mut rec)?;
            let slot = u32::from_le_bytes(rec[0..4].try_into().unwrap());
            let sz = u64::from_le_bytes(rec[4..12].try_into().unwrap());
            if (slot as usize) >= n || sz < u64::from(LARGE_SIZE_SENTINEL) {
                return Err(PersistenceError::InvariantViolation(format!(
                    "invalid large_size entry slot={slot} size={sz}"
                )));
            }
            if large_sizes.insert(slot, sz).is_some() {
                return Err(PersistenceError::InvalidData(format!(
                    "duplicate large_size slot {slot}"
                )));
            }
        }
    }

    let ascii_case_slots: Vec<u32> = hr.read_pod_vec(ascii_case_count)?;
    let ascii_case_masks: Vec<u64> = hr.read_pod_vec(ascii_case_count)?;
    let orig_refs: Vec<OrigNameRef> = hr.read_pod_vec(orig_refs_count)?;
    for r in &orig_refs {
        if r._pad != 0 {
            return Err(PersistenceError::InvalidData(
                "non-zero _pad bytes in OrigNameRef".to_owned(),
            ));
        }
    }
    let name_orig_slab = hr.read_byte_vec(orig_slab_len)?;

    if ext_count == 0 {
        return Err(PersistenceError::InvalidData(
            "ext_count must be >= 1 (sentinel 0 required)".to_owned(),
        ));
    }
    let min_ext_bytes = (ext_count as u64).checked_mul(2).ok_or_else(|| {
        PersistenceError::InvalidData("ext_count byte length overflow".to_owned())
    })?;
    if hr.remaining() < min_ext_bytes {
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
        let mut len_bytes = [0u8; 2];
        hr.read_exact_checked(&mut len_bytes)?;
        let len = u16::from_le_bytes(len_bytes) as usize;
        let str_bytes = hr.read_byte_vec(len)?;
        let s = String::from_utf8(str_bytes)
            .map_err(|_| PersistenceError::InvalidData("invalid UTF-8 extension".to_owned()))?;
        if i == 0 && !s.is_empty() {
            return Err(PersistenceError::InvalidData(
                "extension sentinel 0 must be empty string".to_owned(),
            ));
        }
        if i > 0 {
            if s.is_empty() {
                return Err(PersistenceError::InvalidData(
                    "empty extension entry at index > 0".to_owned(),
                ));
            }
            if ext_table.map.insert(s.clone(), i as u16).is_some() {
                return Err(PersistenceError::InvalidData(format!(
                    "duplicate extension entry '{s}'"
                )));
            }
        }
        ext_table.names.push(s);
    }

    let min_vol_bytes = (volume_count as u64).checked_mul(40).ok_or_else(|| {
        PersistenceError::InvalidData("volume_count byte length overflow".to_owned())
    })?;
    if hr.remaining() < min_vol_bytes {
        return Err(PersistenceError::InvalidData(
            "truncated snapshot volume table".to_owned(),
        ));
    }
    let mut volumes = Vec::with_capacity(volume_count);
    let mut expected_map_lens = Vec::with_capacity(volume_count);
    let mut sum_map_lens = 0usize;

    for _ in 0..volume_count {
        let mut rec = [0u8; 40];
        hr.read_exact_checked(&mut rec)?;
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

    let min_map_bytes = (total_mft_mappings as u64).checked_mul(12).ok_or_else(|| {
        PersistenceError::InvalidData("mft mapping byte length overflow".to_owned())
    })?;
    if hr.remaining() < min_map_bytes {
        return Err(PersistenceError::InvalidData(
            "truncated snapshot mft_to_slot table".to_owned(),
        ));
    }

    let mut mft_to_slot = Vec::with_capacity(volume_count);
    let mut mft_extra_slots: Vec<FxHashMap<u64, Vec<u32>>> = Vec::with_capacity(volume_count);
    for (vi, map_len) in expected_map_lens.into_iter().enumerate() {
        let mut sorted_fids: Vec<u64> = Vec::new();
        let mut sorted_slots: Vec<u32> = Vec::new();
        let mut extra: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
        let mut prev_fid: Option<u64> = None;

        sorted_fids.try_reserve(map_len).map_err(|_| {
            PersistenceError::InvalidData("mft_to_slot allocation failed".to_owned())
        })?;
        sorted_slots.try_reserve(map_len).map_err(|_| {
            PersistenceError::InvalidData("mft_to_slot allocation failed".to_owned())
        })?;

        for _ in 0..map_len {
            let mut pair = [0u8; 12];
            hr.read_exact_checked(&mut pair)?;
            let fid = u64::from_le_bytes(pair[0..8].try_into().unwrap());
            let slot = u32::from_le_bytes(pair[8..12].try_into().unwrap());
            if (slot as usize) >= n {
                return Err(PersistenceError::InvariantViolation(format!(
                    "volume {vi} mft_to_slot entry slot {slot} >= entry_count {n}"
                )));
            }
            if prev_fid == Some(fid) {
                let primary = *sorted_slots.last().expect("prev_fid implies non-empty");
                if slot != primary {
                    let list = extra.entry(fid).or_default();
                    if !list.contains(&slot) {
                        list.push(slot);
                    }
                }
            } else if prev_fid.is_some_and(|p| fid < p) {
                // Out-of-order fallback: sort later via `from_pairs`.
                sorted_fids.push(fid);
                sorted_slots.push(slot);
                prev_fid = None;
            } else {
                sorted_fids.push(fid);
                sorted_slots.push(slot);
                prev_fid = Some(fid);
            }
        }
        sorted_fids.shrink_to_fit();
        sorted_slots.shrink_to_fit();
        let is_strictly_sorted = sorted_fids.windows(2).all(|w| w[0] < w[1]);
        let table = if is_strictly_sorted {
            MftSlotTable::from_sorted_vecs(sorted_fids, sorted_slots)
        } else {
            let pairs: Vec<(u64, u32)> = sorted_fids.into_iter().zip(sorted_slots).collect();
            MftSlotTable::from_pairs(pairs)
        };
        if table.is_empty() && volumes[vi].sync_state == VolumeSyncState::InSync {
            volumes[vi].sync_state = VolumeSyncState::NeedsRescan;
        }
        mft_to_slot.push(table);
        mft_extra_slots.push(extra);
    }

    // Verify EOF (no trailing bytes) AND full 256-bit blake3 integrity BEFORE returning!
    hr.check_eof_and_digest(hdr.digest)?;

    let mut tombstone_count = 0usize;
    let mut stale_metadata_count = 0usize;
    for (i, &f) in flags.iter().enumerate() {
        let fu = u16::from(f);
        if (fu & !ALL_KNOWN_FLAGS) != 0 {
            return Err(PersistenceError::InvariantViolation(format!(
                "slot {i} contains unknown flag bits {fu:#x}"
            )));
        }
        if (fu & FLAG_TOMBSTONE) != 0 {
            tombstone_count += 1;
        } else if (fu & FLAG_METADATA_STALE) != 0 {
            stale_metadata_count += 1;
        }
    }

    validate_parent_graph_acyclic(&parents)?;

    let pending_renames = (0..volume_count).map(|_| FxHashMap::default()).collect();
    let pending_orphans = (0..volume_count).map(|_| Vec::new()).collect();

    let mut index = FileIndex {
        name_lower_slab,
        name_spans,
        sig_masks,
        parents,
        sizes_u32,
        large_sizes,
        mtimes,
        flags,
        ascii_case_slots,
        ascii_case_masks,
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

    index
        .validate_invariants()
        .map_err(PersistenceError::InvariantViolation)?;
    index.shrink_to_fit();

    Ok(index)
}

fn validate_parent_graph_acyclic(parents: &[u32]) -> Result<(), PersistenceError> {
    let n = parents.len();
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
        assert_eq!(view.mft_mapping_count, 4);

        let mut warm = load_snapshot_mmap(&path).expect("hydrate should succeed");
        assert!(warm.has_mft_mappings(0));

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
    fn round_trips_large_sizes_inline_ascii_long_ascii_and_unicode_case() {
        let dir = unique_test_dir("compact_features");
        let path = dir.join("compact_v3.bin");

        let mut idx = FileIndex::new();
        let root = idx
            .try_push_entry(ROOT_PARENT, "C:", 0, 1, FLAG_IS_DIR)
            .unwrap();
        let s_huge = idx
            .try_push_entry(root, "BigDiskImage.vhdx", 12_345_678_901u64, 100, 0)
            .unwrap();
        let long_name = format!(
            "VeryLongMixedCaseFileName_{}.bin",
            "AbCdEfGhIjKlMnOpQrStUvWxYz".repeat(3)
        );
        assert!(long_name.len() > 64);
        let s_long = idx.try_push_entry(root, &long_name, 777, 101, 0).unwrap();
        let s_uni = idx
            .try_push_entry(root, "ÜberReport.pdf", 888, 102, 0)
            .unwrap();
        let s_ascii = idx.try_push_entry(root, "Cargo.toml", 999, 103, 0).unwrap();
        let s_lower = idx.try_push_entry(root, "readme.md", 111, 104, 0).unwrap();
        idx.shrink_to_fit();

        assert!(idx.spare_capacity_ratio() <= 1.05);
        assert_eq!(idx.large_sizes.len(), 1);
        assert_eq!(idx.orig_refs.len(), 2); // long ASCII + Unicode only
        assert_eq!(idx.ascii_case_slots.len(), 3); // C: + BigDiskImage.vhdx + Cargo.toml

        save_snapshot_checked(&idx, &path).expect("save v3");
        let loaded = load_snapshot_checked(&path).expect("load v3");
        assert!(loaded.spare_capacity_ratio() <= 1.05);
        assert_eq!(loaded.entry_size(s_huge), Some(12_345_678_901u64));
        assert_eq!(loaded.display_name(s_huge), "BigDiskImage.vhdx");
        assert_eq!(loaded.display_name(s_long), long_name.as_str());
        assert_eq!(loaded.display_name(s_uni), "ÜberReport.pdf");
        assert_eq!(loaded.display_name(s_ascii), "Cargo.toml");
        assert_eq!(loaded.display_name(s_lower), "readme.md");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_save_preserves_existing_snapshot_on_replacement_failure_and_cleans_stale_temps() {
        let dir = unique_test_dir("atomic");
        let path = dir.join("index.bin");

        let idx1 = FileIndex::generate_synthetic(100);
        save_snapshot(&idx1, &path).expect("first save");

        let idx2 = FileIndex::generate_synthetic(250);
        save_snapshot(&idx2, &path).expect("overwrite save");
        let loaded = load_snapshot_mmap(&path).expect("load overwritten");
        assert_eq!(loaded.len(), 250);

        let dir_target = dir.join("cannot_replace_dir");
        fs::create_dir_all(&dir_target).expect("mkdir target");
        let err = save_snapshot_checked(&idx1, &dir_target)
            .expect_err("persisting over a directory must fail");
        assert!(matches!(err, PersistenceError::AtomicReplaceFailed { .. }));

        let leftover = cleanup_stale_temp_snapshots(&dir).expect("cleanup");
        assert_eq!(leftover, 0);
        assert_eq!(load_snapshot_mmap(&path).unwrap().len(), 250);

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

        // 1. Hostile entry_count exceeding MAX_SNAPSHOT_ENTRIES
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

        // 2. Unexpected trailing byte
        let mut trailing = valid.clone();
        trailing.push(0xAA);
        let trailing = resign_snapshot(trailing);
        assert!(matches!(
            hydrate_snapshot_bytes(&trailing),
            Err(PersistenceError::InvalidData(_))
        ));

        // 3. Corrupt parent reference pointing out of bounds
        let parents_off = HEADER_SIZE + idx.name_lower_slab.len() + 64 * 8 + 64 * 8;
        let mut bad_parent = valid.clone();
        bad_parent[parents_off + 5 * 4..parents_off + 6 * 4]
            .copy_from_slice(&999_999u32.to_le_bytes());
        let bad_parent = resign_snapshot(bad_parent);
        assert!(matches!(
            hydrate_snapshot_bytes(&bad_parent),
            Err(PersistenceError::InvariantViolation(_))
        ));

        // 4. Parent cycle injected in snapshot (slot 1 -> 2, slot 2 -> 1)
        let mut cyclic = valid.clone();
        cyclic[parents_off + 4..parents_off + 8].copy_from_slice(&2u32.to_le_bytes());
        cyclic[parents_off + 8..parents_off + 12].copy_from_slice(&1u32.to_le_bytes());
        let cyclic = resign_snapshot(cyclic);
        assert!(matches!(
            hydrate_snapshot_bytes(&cyclic),
            Err(PersistenceError::InvariantViolation(_))
        ));

        // 5. Invalid ext_id in NameSpan
        let spans_off = HEADER_SIZE + idx.name_lower_slab.len();
        let mut bad_ext = valid.clone();
        bad_ext[spans_off + 6..spans_off + 8].copy_from_slice(&9999u16.to_le_bytes());
        let bad_ext = resign_snapshot(bad_ext);
        assert!(matches!(
            hydrate_snapshot_bytes(&bad_ext),
            Err(PersistenceError::InvariantViolation(_))
        ));

        // 6. Unknown flag bit (flags is Vec<u8> in KIDX v3)
        let flags_off =
            HEADER_SIZE + idx.name_lower_slab.len() + 64 * 8 + 64 * 8 + 64 * 4 + 64 * 4 + 64 * 4;
        let mut bad_flag = valid.clone();
        bad_flag[flags_off] = 0x80;
        let bad_flag = resign_snapshot(bad_flag);
        assert!(matches!(
            hydrate_snapshot_bytes(&bad_flag),
            Err(PersistenceError::InvariantViolation(_))
        ));
    }

    #[test]
    fn rejects_tiny_crafted_snapshots_with_huge_ext_count_or_mft_map_len_without_oom() {
        let mut ext_bomb = vec![0u8; HEADER_SIZE + 2];
        ext_bomb[0..4].copy_from_slice(MAGIC);
        ext_bomb[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        ext_bomb[40..48].copy_from_slice(&(u16::MAX as u64).to_le_bytes());
        let ext_bomb = resign_snapshot(ext_bomb);
        assert!(matches!(
            hydrate_snapshot_bytes(&ext_bomb),
            Err(PersistenceError::InvalidData(_))
        ));

        let mut map_bomb = vec![0u8; HEADER_SIZE + 2 + 40];
        map_bomb[0..4].copy_from_slice(MAGIC);
        map_bomb[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        map_bomb[40..48].copy_from_slice(&1u64.to_le_bytes());
        map_bomb[48..56].copy_from_slice(&1u64.to_le_bytes());
        map_bomb[56..64].copy_from_slice(&MAX_SNAPSHOT_MFT_MAPPINGS.to_le_bytes());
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

        let view = MmapSnapshotView::open(&path).expect("open view");
        assert_eq!(view.entry_count, 40);
        save_snapshot(&idx2, &path).expect("overwrite while MmapSnapshotView is live must succeed");
        assert_eq!(view.entry_count, 40);

        let loaded = load_snapshot_checked(&path).expect("load updated snapshot");
        assert_eq!(loaded.len(), 80);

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

        let locked_path = dir.path().join(".kanso_snap_locked.tmp");
        let stale_path = dir.path().join(".kanso_snap_stale.tmp");
        fs::write(&stale_path, b"stale").expect("write stale");
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0);
        }
        let _locked_file = opts.open(&locked_path).expect("lock temp file");
        let removed = cleanup_stale_temp_snapshots(dir.path()).expect("cleanup");
        assert!(!stale_path.exists());
        assert!(removed >= 1);
    }
}

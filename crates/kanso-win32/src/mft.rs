//! Direct NTFS Master File Table (`$MFT`) scanning, `FSCTL_ENUM_USN_DATA` enumeration,
//! and real-time `$UsnJrnl` (`FSCTL_READ_USN_JOURNAL`) change streaming.
//!
//! Powered by open-source Rust NTFS/USN libraries:
//! - [`ntfs_reader`] (Matteo Bernacchia, MIT/Apache-2.0): low-memory streaming raw `$MFT`
//!   scanner (`MftScan`) with full boot-sector, runlist, fixup, and extension-record validation,
//!   plus USN journal reading with `JournalIdMismatch` / wraparound detection.
//! - [`usn_journal_rs`] (Fu Wang, MIT): safe `FSCTL_ENUM_USN_DATA` enumeration and read-only
//!   `FSCTL_QUERY_USN_JOURNAL` metadata queries across NTFS and ReFS (`USN_RECORD_V2`/`V3`).
//!
//! Pure byte-level validation helpers (`apply_usa_fixup`, `parse_data_runlist_checked`,
//! `parse_mft_record_checked`, `validate_mft_extent_buffer`) are also provided so truncated reads,
//! malformed runlists, malformed `FILE` records, and fragmented extents can be deterministically
//! unit-tested without Administrator privileges.

use thiserror::Error;

pub const RECORD_FLAG_IS_DIR: u16 = 1 << 0;
pub const RECORD_FLAG_HIDDEN: u16 = 1 << 1;
pub const RECORD_FLAG_SYSTEM: u16 = 1 << 2;
pub const RECORD_FLAG_REPARSE: u16 = 1 << 3;

/// NTFS root directory MFT record index (`\`).
pub const NTFS_ROOT_RECORD_ID: u64 = 5;

/// NTFS `FILE_NAME` namespace value for DOS 8.3 short aliases.
const NAMESPACE_DOS: u8 = 2;

/// Local Windows volume metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeInfo {
    pub letter: char,
    pub root_path: String,
    pub fs_name: String,
    pub is_ntfs: bool,
    pub is_fixed: bool,
    pub serial: u32,
}

/// Checkpoint for incremental `$UsnJrnl` synchronization and streaming `blake3` snapshot validation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsnJournalCheckpoint {
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
}

/// Single file/directory record extracted from raw `$MFT` or `FSCTL_ENUM_USN_DATA`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawFileRecord {
    pub file_id: u64,
    pub parent_id: u64,
    pub name: String,
    pub size: u64,
    pub mtime_unix_secs: u32,
    pub flags: u16,
}

/// High-level classification of an NTFS USN change record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsnChangeKind {
    Create,
    Delete,
    RenameOld,
    RenameNew,
    DataModified,
    BasicInfoChange,
    Other,
}

/// Incremental change event emitted by `FSCTL_READ_USN_JOURNAL`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsnChangeEvent {
    pub usn: i64,
    pub file_id: u64,
    pub parent_id: u64,
    pub name: String,
    pub is_dir: bool,
    pub flags: u16,
    pub reason: u32,
    pub kind: UsnChangeKind,
}

/// Which NTFS/Win32 backend produced a volume scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MftScanBackend {
    /// Direct raw `$MFT` streaming via `ntfs-reader::MftScan`.
    RawMftNtfsReader,
    /// `FSCTL_ENUM_USN_DATA` via `usn-journal-rs`.
    UsnEnum,
    /// Raw `$MFT` failed and explicitly fell back to `FSCTL_ENUM_USN_DATA`.
    RawMftFallbackToUsnEnum,
}

impl MftScanBackend {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RawMftNtfsReader => "raw-ntfs-mft-ntfs-reader",
            Self::UsnEnum => "fsctl-enum-usn-data-usn-journal-rs",
            Self::RawMftFallbackToUsnEnum => "raw-mft-fallback-fsctl-enum-usn-data",
        }
    }
}

/// Explicit completeness classification for volume scans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanCompleteness {
    /// All expected extents/records were read and validated without truncation or skipped entries.
    Complete,
    /// Scan produced usable records, but some records were malformed, skipped, or fell back.
    Partial,
}

/// Structured diagnostics describing how a volume scan executed and whether it is complete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MftScanDiagnostics {
    pub backend: MftScanBackend,
    pub completeness: ScanCompleteness,
    pub records_scanned: u64,
    pub malformed_records: u64,
    pub skipped_records: u64,
    pub extents_processed: u64,
    pub bytes_processed: u64,
    pub fallback_reason: Option<String>,
    pub warnings: Vec<String>,
}

impl MftScanDiagnostics {
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        matches!(self.completeness, ScanCompleteness::Complete)
    }
}

/// Output of a raw `$MFT` or `FSCTL_ENUM_USN_DATA` scan.
///
/// Captures both `start_checkpoint` (taken **before** scanning so concurrent filesystem changes
/// are never missed during replay) and `end_checkpoint` (taken **after** scanning so journal
/// wraparound or recreation during the scan is immediately observable).
#[derive(Clone, Debug)]
pub struct MftScanResult {
    pub records: Vec<RawFileRecord>,
    pub start_checkpoint: Option<UsnJournalCheckpoint>,
    pub end_checkpoint: Option<UsnJournalCheckpoint>,
    pub diagnostics: MftScanDiagnostics,
}

impl MftScanResult {
    /// Returns the safest checkpoint for lossless USN replay (preferring the pre-scan checkpoint
    /// so changes made while scanning are replayed rather than skipped).
    #[must_use]
    pub fn handoff_checkpoint(&self) -> Option<UsnJournalCheckpoint> {
        self.start_checkpoint.or(self.end_checkpoint)
    }

    /// Returns `true` if the USN journal was deleted/recreated or wrapped past `start_checkpoint`
    /// while the scan was in progress.
    #[must_use]
    pub fn journal_invalidated_during_scan(&self) -> bool {
        match (self.start_checkpoint, self.end_checkpoint) {
            (Some(start), Some(end)) => {
                start.journal_id != end.journal_id || start.next_usn < end.first_usn
            }
            _ => false,
        }
    }
}

/// Structured errors returned by raw `$MFT` / `FSCTL_ENUM_USN_DATA` scanning and record parsers.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum MftError {
    #[error("access denied opening volume {drive}:\\ (Administrator privileges required)")]
    AccessDenied { drive: char },
    #[error("invalid volume geometry or boot sector on {drive}:\\: {details}")]
    InvalidVolumeGeometry { drive: char, details: String },
    #[error("malformed NTFS data runlist: {details}")]
    MalformedRunlist { details: String },
    #[error("truncated MFT read: expected {expected_bytes} bytes, got {actual_bytes}")]
    TruncatedRead {
        expected_bytes: usize,
        actual_bytes: usize,
    },
    #[error("malformed MFT FILE record: {details}")]
    MalformedRecord { details: String },
    #[error("MFT allocation or limit exceeded ({size} bytes)")]
    AllocationTooLarge { size: u64 },
    #[error("unsupported platform: NTFS MFT scanning requires Windows")]
    UnsupportedPlatform,
    #[error("I/O error on {drive}:\\: {message}")]
    Io { drive: char, message: String },
}

impl MftError {
    /// Returns `true` if retrying or falling back to an alternate backend may recover.
    #[must_use]
    pub const fn is_recoverable(&self) -> bool {
        matches!(
            self,
            Self::InvalidVolumeGeometry { .. }
                | Self::TruncatedRead { .. }
                | Self::Io { .. }
                | Self::MalformedRunlist { .. }
        )
    }
}

/// Errors returned when querying or tailing the NTFS USN Journal.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum UsnPollError {
    #[error("access denied reading USN journal (Administrator privileges required)")]
    AccessDenied,
    #[error("USN journal is not active on this volume")]
    JournalNotActive,
    #[error("USN journal wrapped past checkpoint (full rescan required)")]
    JournalWrapped,
    #[error("USN journal ID changed (journal recreated; full rescan required)")]
    JournalIdMismatch,
    #[error("USN journal is currently being deleted")]
    JournalDeleteInProgress,
    #[error("malformed USN journal record: {0}")]
    InvalidRecord(String),
    #[error("USN journal I/O error: {0}")]
    Io(String),
}

impl UsnPollError {
    /// Returns `true` when incremental replay can no longer be trusted and a full rescan is required.
    #[must_use]
    pub const fn requires_full_rescan(&self) -> bool {
        matches!(
            self,
            Self::JournalWrapped
                | Self::JournalIdMismatch
                | Self::JournalNotActive
                | Self::JournalDeleteInProgress
        )
    }

    /// Returns `true` when callers can recover by retrying or performing a full rescan.
    #[must_use]
    pub const fn is_recoverable(&self) -> bool {
        self.requires_full_rescan() || matches!(self, Self::InvalidRecord(_) | Self::Io(_))
    }
}

/// Outcome of parsing a single raw NTFS `FILE` record buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MftRecordParseOutcome {
    /// Record is live and base; zero or more hard-link entries were emitted.
    Parsed { emitted: usize },
    /// Record is unused/freed (bit 0 clear) and intentionally skipped.
    Unused,
    /// Record is an extension record (`base_ref != 0`) handled via its base record.
    ExtensionRecord,
}

/// Converts a Windows `FILETIME` (100-ns intervals since 1601-01-01) to Unix seconds (`u32`).
#[inline]
#[must_use]
pub fn ntfs_filetime_to_unix_secs(filetime_100ns: u64) -> u32 {
    const WINDOWS_TO_UNIX_EPOCH_SECS: u64 = 11_644_473_600;
    let secs = filetime_100ns / 10_000_000;
    secs.saturating_sub(WINDOWS_TO_UNIX_EPOCH_SECS)
        .min(u32::MAX as u64) as u32
}

/// Applies the NTFS Update Sequence Array (USA) fixup in-place on a single MFT record buffer.
///
/// Restores the last 2 bytes of each sector overwritten with the sequence check word.
pub fn apply_usa_fixup(record: &mut [u8], sector_size: usize) -> Result<(), MftError> {
    if record.len() < 48 || sector_size < 64 || !sector_size.is_power_of_two() {
        return Err(MftError::MalformedRecord {
            details: "mft record or sector size invalid".to_owned(),
        });
    }
    if record.len() % sector_size != 0 {
        return Err(MftError::MalformedRecord {
            details: "mft record length is not a multiple of sector size".to_owned(),
        });
    }
    if &record[0..4] != b"FILE" {
        return Err(MftError::MalformedRecord {
            details: "missing FILE signature".to_owned(),
        });
    }

    let usa_offset = u16::from_le_bytes([record[4], record[5]]) as usize;
    let usa_count = u16::from_le_bytes([record[6], record[7]]) as usize;
    let expected_usa_count = (record.len() / sector_size) + 1;

    if usa_count < 2 || usa_offset < 42 {
        return Err(MftError::MalformedRecord {
            details: "invalid USA header".to_owned(),
        });
    }
    if usa_count != expected_usa_count {
        return Err(MftError::MalformedRecord {
            details: "USA count does not cover all sectors in record".to_owned(),
        });
    }
    let Some(usa_bytes) = usa_count.checked_mul(2) else {
        return Err(MftError::MalformedRecord {
            details: "USA byte length overflow".to_owned(),
        });
    };
    let Some(usa_end) = usa_offset.checked_add(usa_bytes) else {
        return Err(MftError::MalformedRecord {
            details: "USA offset overflow".to_owned(),
        });
    };
    if usa_end > record.len() {
        return Err(MftError::MalformedRecord {
            details: "USA array exceeds record length".to_owned(),
        });
    }

    let usn = [record[usa_offset], record[usa_offset + 1]];
    let num_sectors = usa_count - 1;
    let mut array_idx = usa_offset + 2;

    for sector_idx in 1..=num_sectors {
        let Some(tail_offset) = sector_idx.checked_mul(sector_size) else {
            return Err(MftError::MalformedRecord {
                details: "sector tail offset overflow".to_owned(),
            });
        };
        if tail_offset < 2 || tail_offset > record.len() {
            return Err(MftError::MalformedRecord {
                details: "sector tail outside record".to_owned(),
            });
        }
        let pos = tail_offset - 2;
        if record[pos] != usn[0] || record[pos + 1] != usn[1] {
            return Err(MftError::MalformedRecord {
                details: "USA sequence number mismatch".to_owned(),
            });
        }
        record[pos] = record[array_idx];
        record[pos + 1] = record[array_idx + 1];
        array_idx += 2;
    }

    Ok(())
}

/// Strictly decodes an NTFS non-resident `$DATA` runlist into `(absolute_lcn, cluster_count)` extents.
///
/// Rejects truncated runs, invalid header field sizes, negative LCN underflow, zero-length runs,
/// and missing NUL terminators.
pub fn parse_data_runlist_checked(runlist: &[u8]) -> Result<Vec<(i64, u64)>, MftError> {
    let (extents, err) = decode_data_runlist_inner(runlist);
    if let Some(e) = err {
        Err(e)
    } else {
        Ok(extents)
    }
}

/// Decodes an NTFS non-resident `$DATA` runlist, returning any valid prefix extents decoded before
/// termination or truncation. Prefer [`parse_data_runlist_checked`] for strict validation.
#[must_use]
pub fn parse_data_runlist(runlist: &[u8]) -> Vec<(i64, u64)> {
    decode_data_runlist_inner(runlist).0
}

fn decode_data_runlist_inner(runlist: &[u8]) -> (Vec<(i64, u64)>, Option<MftError>) {
    let mut extents = Vec::new();
    let mut idx = 0usize;
    let mut current_lcn: i64 = 0;
    let mut saw_terminator = false;

    while idx < runlist.len() {
        let header = runlist[idx];
        idx += 1;
        if header == 0 {
            saw_terminator = true;
            break;
        }
        let len_bytes = (header & 0x0F) as usize;
        let off_bytes = ((header >> 4) & 0x0F) as usize;

        if len_bytes == 0 || len_bytes > 8 || off_bytes > 8 {
            return (
                extents,
                Some(MftError::MalformedRunlist {
                    details: format!(
                        "invalid runlist field widths len={len_bytes}, off={off_bytes}"
                    ),
                }),
            );
        }
        let Some(need) = len_bytes.checked_add(off_bytes) else {
            return (
                extents,
                Some(MftError::MalformedRunlist {
                    details: "runlist entry size overflow".to_owned(),
                }),
            );
        };
        if idx.checked_add(need).is_none_or(|end| end > runlist.len()) {
            return (
                extents,
                Some(MftError::MalformedRunlist {
                    details: "truncated runlist entry".to_owned(),
                }),
            );
        }

        let mut cluster_count = 0u64;
        for b in 0..len_bytes {
            cluster_count |= u64::from(runlist[idx + b]) << (b * 8);
        }
        idx += len_bytes;
        if cluster_count == 0 {
            return (
                extents,
                Some(MftError::MalformedRunlist {
                    details: "zero-length data run".to_owned(),
                }),
            );
        }

        if off_bytes == 0 {
            // Sparse run: no physical LCN.
            continue;
        }

        let mut rel_lcn: i64 = 0;
        for b in 0..off_bytes {
            rel_lcn |= i64::from(runlist[idx + b]) << (b * 8);
        }
        let sign_bit = 1i64 << (off_bytes * 8 - 1);
        if (rel_lcn & sign_bit) != 0 && off_bytes < 8 {
            rel_lcn |= !((1i64 << (off_bytes * 8)) - 1);
        }
        idx += off_bytes;

        let Some(next_lcn) = current_lcn.checked_add(rel_lcn) else {
            return (
                extents,
                Some(MftError::MalformedRunlist {
                    details: "LCN arithmetic overflow".to_owned(),
                }),
            );
        };
        current_lcn = next_lcn;
        if current_lcn < 0 {
            return (
                extents,
                Some(MftError::MalformedRunlist {
                    details: format!("negative absolute LCN {current_lcn}"),
                }),
            );
        }
        extents.push((current_lcn, cluster_count));
    }

    if !saw_terminator {
        return (
            extents,
            Some(MftError::MalformedRunlist {
                details: "unterminated data runlist".to_owned(),
            }),
        );
    }

    (extents, None)
}

#[inline]
fn utf16le_to_string(bytes: &[u8]) -> Option<String> {
    if bytes.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16(&units).ok()
}

#[inline]
fn dos_attrs_to_record_flags(dos_attrs: u32, is_dir: bool) -> u16 {
    let mut flags = if is_dir { RECORD_FLAG_IS_DIR } else { 0 };
    if (dos_attrs & 0x0002) != 0 {
        flags |= RECORD_FLAG_HIDDEN;
    }
    if (dos_attrs & 0x0004) != 0 {
        flags |= RECORD_FLAG_SYSTEM;
    }
    if (dos_attrs & 0x0400) != 0 {
        flags |= RECORD_FLAG_REPARSE;
    }
    flags
}

struct CandidateName {
    parent_id: u64,
    namespace: u8,
    name: String,
    fallback_mtime: u32,
    fallback_size: u64,
    fallback_flags: u32,
}

/// Strictly parses a single raw NTFS MFT `FILE` record buffer, distinguishing unused/extension
/// records from malformed records (`Err(MftError::MalformedRecord)`).
pub fn parse_mft_record_checked(
    record: &mut [u8],
    record_index: u64,
    sector_size: usize,
    out: &mut Vec<RawFileRecord>,
) -> Result<MftRecordParseOutcome, MftError> {
    if record.len() < 48 {
        return Err(MftError::MalformedRecord {
            details: "record buffer shorter than 48-byte FILE header".to_owned(),
        });
    }
    if &record[0..4] != b"FILE" {
        return Err(MftError::MalformedRecord {
            details: "missing FILE magic".to_owned(),
        });
    }

    let mft_flags = u16::from_le_bytes([record[22], record[23]]);
    if (mft_flags & 0x0001) == 0 {
        return Ok(MftRecordParseOutcome::Unused);
    }
    let is_dir = (mft_flags & 0x0002) != 0;

    let base_ref = u64::from_le_bytes([
        record[32], record[33], record[34], record[35], record[36], record[37], record[38],
        record[39],
    ]) & 0x0000_FFFF_FFFF_FFFF;
    if base_ref != 0 {
        return Ok(MftRecordParseOutcome::ExtensionRecord);
    }

    apply_usa_fixup(record, sector_size)?;

    let first_attr = u16::from_le_bytes([record[20], record[21]]) as usize;
    let bytes_in_use =
        u32::from_le_bytes([record[24], record[25], record[26], record[27]]) as usize;
    if bytes_in_use > record.len() || first_attr < 48 || first_attr >= bytes_in_use {
        return Err(MftError::MalformedRecord {
            details: format!(
                "invalid attribute bounds first_attr={first_attr}, bytes_in_use={bytes_in_use}, len={}",
                record.len()
            ),
        });
    }
    let limit = bytes_in_use;

    let mut std_mtime: Option<u32> = None;
    let mut std_dos_flags: Option<u32> = None;
    let mut data_size: Option<u64> = None;
    let mut candidates: Vec<CandidateName> = Vec::with_capacity(2);

    let mut off = first_attr;
    let mut saw_end_marker = false;
    while off + 4 <= limit {
        let attr_type = u32::from_le_bytes([
            record[off],
            record[off + 1],
            record[off + 2],
            record[off + 3],
        ]);
        if attr_type == 0xFFFF_FFFF {
            saw_end_marker = true;
            break;
        }
        if off + 16 > limit {
            return Err(MftError::MalformedRecord {
                details: "truncated attribute header".to_owned(),
            });
        }
        let attr_len = u32::from_le_bytes([
            record[off + 4],
            record[off + 5],
            record[off + 6],
            record[off + 7],
        ]) as usize;
        if attr_len < 16 || off.checked_add(attr_len).is_none_or(|end| end > limit) {
            return Err(MftError::MalformedRecord {
                details: format!("invalid attribute length {attr_len} at offset {off}"),
            });
        }

        let non_resident = record[off + 8];
        let attr_name_len = record[off + 9];

        let attr_end = off + attr_len;

        match attr_type {
            // $STANDARD_INFORMATION (always resident)
            0x10 if non_resident == 0 && attr_len >= 24 => {
                let val_len = u32::from_le_bytes([
                    record[off + 16],
                    record[off + 17],
                    record[off + 18],
                    record[off + 19],
                ]) as usize;
                let val_off = u16::from_le_bytes([record[off + 20], record[off + 21]]) as usize;
                let Some(base) = off.checked_add(val_off) else {
                    return Err(MftError::MalformedRecord {
                        details: "$STANDARD_INFORMATION value offset overflow".to_owned(),
                    });
                };
                let Some(val_end) = base.checked_add(val_len) else {
                    return Err(MftError::MalformedRecord {
                        details: "$STANDARD_INFORMATION value length overflow".to_owned(),
                    });
                };
                if val_end > attr_end || val_end > record.len() {
                    return Err(MftError::MalformedRecord {
                        details: format!(
                            "$STANDARD_INFORMATION value exceeds attribute bounds (val_off={val_off}, val_len={val_len}, attr_len={attr_len})"
                        ),
                    });
                }
                if val_len >= 36 && base + 36 <= val_end {
                    let mtime_ft = u64::from_le_bytes([
                        record[base + 8],
                        record[base + 9],
                        record[base + 10],
                        record[base + 11],
                        record[base + 12],
                        record[base + 13],
                        record[base + 14],
                        record[base + 15],
                    ]);
                    let dos = u32::from_le_bytes([
                        record[base + 32],
                        record[base + 33],
                        record[base + 34],
                        record[base + 35],
                    ]);
                    std_mtime = Some(ntfs_filetime_to_unix_secs(mtime_ft));
                    std_dos_flags = Some(dos);
                }
            }
            // $FILE_NAME (always resident)
            0x30 if non_resident == 0 && attr_len >= 24 => {
                let val_len = u32::from_le_bytes([
                    record[off + 16],
                    record[off + 17],
                    record[off + 18],
                    record[off + 19],
                ]) as usize;
                let val_off = u16::from_le_bytes([record[off + 20], record[off + 21]]) as usize;
                let Some(base) = off.checked_add(val_off) else {
                    return Err(MftError::MalformedRecord {
                        details: "$FILE_NAME value offset overflow".to_owned(),
                    });
                };
                let Some(val_end) = base.checked_add(val_len) else {
                    return Err(MftError::MalformedRecord {
                        details: "$FILE_NAME value length overflow".to_owned(),
                    });
                };
                if val_end > attr_end || val_end > record.len() {
                    return Err(MftError::MalformedRecord {
                        details: format!(
                            "$FILE_NAME value exceeds attribute bounds (val_off={val_off}, val_len={val_len}, attr_len={attr_len})"
                        ),
                    });
                }
                if val_len >= 66 {
                    let parent_ref = u64::from_le_bytes([
                        record[base],
                        record[base + 1],
                        record[base + 2],
                        record[base + 3],
                        record[base + 4],
                        record[base + 5],
                        record[base + 6],
                        record[base + 7],
                    ]) & 0x0000_FFFF_FFFF_FFFF;
                    let fn_mtime_ft = u64::from_le_bytes([
                        record[base + 16],
                        record[base + 17],
                        record[base + 18],
                        record[base + 19],
                        record[base + 20],
                        record[base + 21],
                        record[base + 22],
                        record[base + 23],
                    ]);
                    let fn_size = u64::from_le_bytes([
                        record[base + 48],
                        record[base + 49],
                        record[base + 50],
                        record[base + 51],
                        record[base + 52],
                        record[base + 53],
                        record[base + 54],
                        record[base + 55],
                    ]);
                    let fn_flags = u32::from_le_bytes([
                        record[base + 56],
                        record[base + 57],
                        record[base + 58],
                        record[base + 59],
                    ]);
                    let name_chars = record[base + 64] as usize;
                    let namespace = record[base + 65];
                    let name_byte_len = name_chars.saturating_mul(2);
                    let name_start = base + 66;
                    let Some(name_end) = name_start.checked_add(name_byte_len) else {
                        return Err(MftError::MalformedRecord {
                            details: "$FILE_NAME length overflow".to_owned(),
                        });
                    };
                    if name_end > val_end {
                        return Err(MftError::MalformedRecord {
                            details: "$FILE_NAME UTF-16 string exceeds resident value bounds"
                                .to_owned(),
                        });
                    }
                    if name_chars > 0 {
                        if let Some(name) = utf16le_to_string(&record[name_start..name_end]) {
                            candidates.push(CandidateName {
                                parent_id: parent_ref,
                                namespace,
                                name,
                                fallback_mtime: ntfs_filetime_to_unix_secs(fn_mtime_ft),
                                fallback_size: fn_size,
                                fallback_flags: fn_flags,
                            });
                        }
                    }
                }
            }
            // Default unnamed $DATA stream
            0x80 if attr_name_len == 0 => {
                if non_resident == 0 && attr_len >= 24 {
                    let val_len = u32::from_le_bytes([
                        record[off + 16],
                        record[off + 17],
                        record[off + 18],
                        record[off + 19],
                    ]) as usize;
                    let val_off = u16::from_le_bytes([record[off + 20], record[off + 21]]) as usize;
                    if val_off < 24
                        || val_off
                            .checked_add(val_len)
                            .is_none_or(|end| end > attr_len)
                    {
                        return Err(MftError::MalformedRecord {
                            details: "resident $DATA value exceeds attribute bounds".to_owned(),
                        });
                    }
                    data_size = Some(val_len as u64);
                } else if non_resident != 0 && attr_len >= 56 {
                    // Per NTFS spec, only the first non-resident $DATA extent (LowestVcn == 0)
                    // carries the logical RealSize; continuation extents store 0.
                    let lowest_vcn = i64::from_le_bytes([
                        record[off + 16],
                        record[off + 17],
                        record[off + 18],
                        record[off + 19],
                        record[off + 20],
                        record[off + 21],
                        record[off + 22],
                        record[off + 23],
                    ]);
                    if lowest_vcn == 0 {
                        let real_size = u64::from_le_bytes([
                            record[off + 48],
                            record[off + 49],
                            record[off + 50],
                            record[off + 51],
                            record[off + 52],
                            record[off + 53],
                            record[off + 54],
                            record[off + 55],
                        ]);
                        data_size = Some(real_size);
                    }
                }
            }
            _ => {}
        }

        off += attr_len;
    }

    if !saw_end_marker {
        return Err(MftError::MalformedRecord {
            details: "missing 0xFFFFFFFF attribute terminator".to_owned(),
        });
    }

    if candidates.is_empty() {
        return Ok(MftRecordParseOutcome::Parsed { emitted: 0 });
    }

    let has_non_dos = candidates.iter().any(|c| c.namespace != NAMESPACE_DOS);
    let mut emitted = 0usize;
    for cand in candidates {
        if has_non_dos && cand.namespace == NAMESPACE_DOS {
            continue;
        }
        let dos = std_dos_flags.unwrap_or(cand.fallback_flags);
        let size = if is_dir {
            0
        } else {
            data_size.unwrap_or(cand.fallback_size)
        };
        let mtime = std_mtime.unwrap_or(cand.fallback_mtime);
        out.push(RawFileRecord {
            file_id: record_index,
            parent_id: cand.parent_id,
            name: cand.name,
            size,
            mtime_unix_secs: mtime,
            flags: dos_attrs_to_record_flags(dos, is_dir),
        });
        emitted += 1;
    }

    Ok(MftRecordParseOutcome::Parsed { emitted })
}

/// Parses a single raw NTFS MFT record into zero or more [`RawFileRecord`]s (preserving hard links).
///
/// Convenience wrapper around [`parse_mft_record_checked`] for callers that do not need per-record
/// error details.
pub fn parse_mft_record(
    record: &mut [u8],
    record_index: u64,
    sector_size: usize,
    out: &mut Vec<RawFileRecord>,
) {
    let _ = parse_mft_record_checked(record, record_index, sector_size, out);
}

/// Validates and parses a sequence of raw MFT extent buffers (e.g. from fragmented extents),
/// reporting truncated reads, malformed records, and completeness explicitly.
pub fn scan_mft_extent_buffers(
    extents: &mut [&mut [u8]],
    expected_bytes_per_extent: &[usize],
    record_size: usize,
    sector_size: usize,
) -> Result<MftScanResult, MftError> {
    if record_size < 512 || !record_size.is_power_of_two() || sector_size < 64 {
        return Err(MftError::InvalidVolumeGeometry {
            drive: '?',
            details: format!("invalid record_size={record_size} or sector_size={sector_size}"),
        });
    }
    if extents.len() != expected_bytes_per_extent.len() {
        return Err(MftError::InvalidVolumeGeometry {
            drive: '?',
            details: "extent buffer count mismatch".to_owned(),
        });
    }

    let mut records = Vec::new();
    let mut records_scanned = 0u64;
    let mut malformed_records = 0u64;
    let mut skipped_records = 0u64;
    let mut bytes_processed = 0u64;
    let mut warnings = Vec::new();
    let mut record_index = 0u64;

    for (extent_idx, (buf, &expected)) in extents
        .iter_mut()
        .zip(expected_bytes_per_extent.iter())
        .enumerate()
    {
        if buf.len() < expected {
            return Err(MftError::TruncatedRead {
                expected_bytes: expected,
                actual_bytes: buf.len(),
            });
        }
        if buf.len() % record_size != 0 {
            warnings.push(format!(
                "extent {extent_idx} length {} not aligned to record size {record_size}",
                buf.len()
            ));
        }
        let usable = (buf.len() / record_size) * record_size;
        bytes_processed += usable as u64;

        for rec_buf in buf[..usable].chunks_exact_mut(record_size) {
            records_scanned += 1;
            match parse_mft_record_checked(rec_buf, record_index, sector_size, &mut records) {
                Ok(MftRecordParseOutcome::Parsed { .. }) => {}
                Ok(MftRecordParseOutcome::Unused | MftRecordParseOutcome::ExtensionRecord) => {
                    skipped_records += 1;
                }
                Err(e) => {
                    malformed_records += 1;
                    if warnings.len() < 16 {
                        warnings.push(format!("record {record_index}: {e}"));
                    }
                }
            }
            record_index += 1;
        }
    }

    let completeness = if malformed_records == 0 && warnings.is_empty() {
        ScanCompleteness::Complete
    } else {
        ScanCompleteness::Partial
    };

    Ok(MftScanResult {
        records,
        start_checkpoint: None,
        end_checkpoint: None,
        diagnostics: MftScanDiagnostics {
            backend: MftScanBackend::RawMftNtfsReader,
            completeness,
            records_scanned,
            malformed_records,
            skipped_records,
            extents_processed: extents.len() as u64,
            bytes_processed,
            fallback_reason: None,
            warnings,
        },
    })
}

/// Enumerates all mounted local Windows drives (C:\, D:\, ...) with filesystem and fixed-disk flags.
#[must_use]
pub fn enumerate_local_volumes() -> Vec<VolumeInfo> {
    #[cfg(target_os = "windows")]
    {
        win_imp::enumerate_local_volumes()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Vec::new()
    }
}

/// Queries the active USN Journal checkpoint (`journal_id`, `first_usn`, `next_usn`) for `drive_letter`
/// via `usn-journal-rs` (strictly read-only; never creates or modifies the journal).
pub fn query_usn_journal(drive_letter: char) -> Result<UsnJournalCheckpoint, UsnPollError> {
    #[cfg(target_os = "windows")]
    {
        win_imp::query_usn_journal(drive_letter)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = drive_letter;
        Err(UsnPollError::Io(
            "NTFS USN journal requires Windows".to_owned(),
        ))
    }
}

/// Scans an entire NTFS volume via streaming raw `$MFT` (`ntfs-reader::MftScan`), capturing a
/// pre-scan USN checkpoint for lossless handoff and returning structured completeness diagnostics.
///
/// If `allow_fallback` is `true` and raw `$MFT` fails with a recoverable error (e.g. non-standard
/// geometry or layout), falls back to `FSCTL_ENUM_USN_DATA` (`usn-journal-rs`) and explicitly marks
/// `diagnostics.backend = MftScanBackend::RawMftFallbackToUsnEnum` with `fallback_reason`.
pub fn scan_volume_raw_mft_with_diagnostics(
    drive_letter: char,
    allow_fallback: bool,
) -> Result<MftScanResult, MftError> {
    #[cfg(target_os = "windows")]
    {
        win_imp::scan_volume_raw_mft_with_diagnostics(drive_letter, allow_fallback)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (drive_letter, allow_fallback);
        Err(MftError::UnsupportedPlatform)
    }
}

/// Scans an entire NTFS volume via `ntfs-reader::MftScan` (with explicit fallback diagnostics).
pub fn scan_volume_raw_mft(drive_letter: char) -> Result<MftScanResult, MftError> {
    scan_volume_raw_mft_with_diagnostics(drive_letter, true)
}

/// Enumerates all live file/directory entries on `drive_letter` using `FSCTL_ENUM_USN_DATA` via
/// `usn-journal-rs` (requires Administrator privileges), with pre-scan/post-scan USN checkpoints
/// and structured completeness diagnostics.
pub fn scan_volume_usn_enum(drive_letter: char) -> Result<MftScanResult, MftError> {
    #[cfg(target_os = "windows")]
    {
        win_imp::scan_volume_usn_enum(drive_letter)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = drive_letter;
        Err(MftError::UnsupportedPlatform)
    }
}

/// Borrowed record emitted by [`scan_volume_raw_mft_streaming`] (zero per-file heap `String`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MftStreamRecord<'a> {
    pub file_id: u64,
    pub parent_id: u64,
    pub name: &'a str,
    pub size: u64,
    pub mtime_unix_secs: u32,
    pub flags: u16,
}

/// Metadata returned when [`scan_volume_raw_mft_streaming`] finishes scanning a volume.
#[derive(Clone, Debug)]
pub struct MftStreamMeta {
    pub start_checkpoint: Option<UsnJournalCheckpoint>,
    pub end_checkpoint: Option<UsnJournalCheckpoint>,
    pub diagnostics: MftScanDiagnostics,
}

impl MftStreamMeta {
    #[must_use]
    pub fn handoff_checkpoint(&self) -> Option<UsnJournalCheckpoint> {
        self.start_checkpoint.or(self.end_checkpoint)
    }

    #[must_use]
    pub fn journal_invalidated_during_scan(&self) -> bool {
        match (self.start_checkpoint, self.end_checkpoint) {
            (Some(start), Some(end)) => {
                start.journal_id != end.journal_id || start.next_usn < end.first_usn
            }
            _ => false,
        }
    }
}

/// Streams raw `$MFT` records (falling back to `FSCTL_ENUM_USN_DATA` if recoverable) into
/// `on_record` without buffering a 100+ MB `Vec<RawFileRecord>` in RAM.
pub fn scan_volume_raw_mft_streaming(
    drive_letter: char,
    on_record: &mut dyn FnMut(MftStreamRecord<'_>),
) -> Result<MftStreamMeta, MftError> {
    #[cfg(target_os = "windows")]
    {
        win_imp::scan_volume_raw_mft_streaming(drive_letter, on_record)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (drive_letter, on_record);
        Err(MftError::UnsupportedPlatform)
    }
}

/// Default maximum number of USN journal records returned by a single bounded poll.
pub const DEFAULT_MAX_USN_POLL_EVENTS: usize = 65_536;

/// Bounded batch returned by [`poll_usn_journal_bounded`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsnPollBatch {
    pub events: Vec<UsnChangeEvent>,
    pub next_usn: i64,
    pub caught_up: bool,
}

/// Validates a saved [`UsnJournalCheckpoint`] against the live volume's journal bounds.
///
/// Rejects journal ID mismatches, wrapped checkpoints (`next_usn < live.first_usn`), and
/// corrupted/future checkpoints (`next_usn > live.next_usn`).
pub fn validate_usn_checkpoint_against_live(
    checkpoint: &UsnJournalCheckpoint,
    live: &UsnJournalCheckpoint,
) -> Result<(), UsnPollError> {
    if checkpoint.journal_id != live.journal_id {
        return Err(UsnPollError::JournalIdMismatch);
    }
    if checkpoint.next_usn < live.first_usn || checkpoint.next_usn > live.next_usn {
        return Err(UsnPollError::JournalWrapped);
    }
    Ok(())
}

/// Polls up to `max_events` incremental `$UsnJrnl` change events since `checkpoint` via
/// `FSCTL_READ_USN_JOURNAL` (`usn-journal-rs`), working uniformly on both NTFS and ReFS volumes
/// without requiring NTFS boot-sector parsing.
pub fn poll_usn_journal_bounded(
    drive_letter: char,
    checkpoint: &UsnJournalCheckpoint,
    max_events: usize,
) -> Result<UsnPollBatch, UsnPollError> {
    #[cfg(target_os = "windows")]
    {
        win_imp::poll_usn_journal_bounded(drive_letter, checkpoint, max_events)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (drive_letter, checkpoint, max_events);
        Err(UsnPollError::Io(
            "NTFS/ReFS USN journal requires Windows".to_owned(),
        ))
    }
}

/// Polls incremental `$UsnJrnl` change events since `checkpoint` (bounded to
/// [`DEFAULT_MAX_USN_POLL_EVENTS`] records per call).
///
/// Validates `checkpoint.journal_id` against the live volume (`UsnPollError::JournalIdMismatch`)
/// and detects journal wraparound or future checkpoints (`UsnPollError::JournalWrapped`).
///
/// Note: Returns `(events, next_usn)` without prematurely mutating `checkpoint` — callers should
/// advance `checkpoint.next_usn = next_usn` only **after** committing the events to the index.
pub fn poll_usn_journal_lossless(
    drive_letter: char,
    checkpoint: &UsnJournalCheckpoint,
) -> Result<(Vec<UsnChangeEvent>, i64), UsnPollError> {
    let batch = poll_usn_journal_bounded(drive_letter, checkpoint, DEFAULT_MAX_USN_POLL_EVENTS)?;
    Ok((batch.events, batch.next_usn))
}

/// Convenience wrapper that polls incremental `$UsnJrnl` events and updates `checkpoint.next_usn`.
///
/// Note: `timeout_ms` is preserved for API compatibility; `ntfs-reader::Journal` reads
/// synchronously until caught up without blocking indefinitely.
pub fn poll_usn_journal(
    drive_letter: char,
    checkpoint: &mut UsnJournalCheckpoint,
    _timeout_ms: u64,
) -> Result<Vec<UsnChangeEvent>, UsnPollError> {
    let (events, next_usn) = poll_usn_journal_lossless(drive_letter, checkpoint)?;
    if next_usn > checkpoint.next_usn {
        checkpoint.next_usn = next_usn;
    }
    Ok(events)
}

#[cfg(target_os = "windows")]
mod win_imp {
    use super::*;
    use ntfs_reader::{MftScan, NtfsReaderError, Volume as NtfsVolume};
    use std::num::NonZeroUsize;
    use std::ptr;
    use usn_journal_rs::journal::JournalIterOptions;
    use usn_journal_rs::mft::MftIterOptions;
    use usn_journal_rs::volume::Volume as UsnVolume;
    use usn_journal_rs::{Usn, UsnError, UsnReason};
    use windows::Win32::Foundation::{
        ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    };
    use windows_sys::Win32::System::Ioctl::{
        USN_REASON_BASIC_INFO_CHANGE, USN_REASON_DATA_EXTEND, USN_REASON_DATA_OVERWRITE,
        USN_REASON_DATA_TRUNCATION, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
        USN_REASON_RENAME_NEW_NAME, USN_REASON_RENAME_OLD_NAME,
    };

    const DRIVE_FIXED: u32 = 3;
    const RECORD_NUMBER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

    pub fn enumerate_local_volumes() -> Vec<VolumeInfo> {
        let mut out = Vec::new();
        // SAFETY: `GetLogicalDrives` takes no pointers and returns a 26-bit drive mask.
        let mask = unsafe { GetLogicalDrives() };
        for bit in 0..26u32 {
            if (mask & (1u32 << bit)) == 0 {
                continue;
            }
            let letter = (b'A' + bit as u8) as char;
            let root = format!("{letter}:\\");
            let wide_root: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();

            // SAFETY: `wide_root` is NUL-terminated UTF-16.
            let drive_type = unsafe { GetDriveTypeW(wide_root.as_ptr()) };
            let mut fs_buf = [0u16; 64];
            let mut serial = 0u32;
            // SAFETY: Output buffers are valid writable memory with matching lengths.
            let ok = unsafe {
                GetVolumeInformationW(
                    wide_root.as_ptr(),
                    ptr::null_mut(),
                    0,
                    &raw mut serial,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    fs_buf.as_mut_ptr(),
                    fs_buf.len() as u32,
                )
            };
            if ok == 0 {
                continue;
            }
            let fs_len = fs_buf.iter().position(|&c| c == 0).unwrap_or(fs_buf.len());
            let fs_name = String::from_utf16_lossy(&fs_buf[..fs_len]);
            out.push(VolumeInfo {
                letter,
                root_path: root,
                is_ntfs: fs_name.eq_ignore_ascii_case("NTFS"),
                is_fixed: drive_type == DRIVE_FIXED,
                fs_name,
                serial,
            });
        }
        out
    }

    fn map_ntfs_reader_err(drive: char, err: NtfsReaderError) -> MftError {
        match err {
            NtfsReaderError::AccessDenied => MftError::AccessDenied { drive },
            NtfsReaderError::InvalidBootSector { field } => MftError::InvalidVolumeGeometry {
                drive,
                details: format!("invalid boot sector field '{field}'"),
            },
            NtfsReaderError::InvalidDataRun { details } => MftError::MalformedRunlist {
                details: details.to_owned(),
            },
            NtfsReaderError::InvalidMftRecord { position } => MftError::MalformedRecord {
                details: format!("invalid MFT record at byte position {position}"),
            },
            NtfsReaderError::MftRecordFixupFailed { number } => MftError::MalformedRecord {
                details: format!("MFT record {number} failed USA fixup"),
            },
            NtfsReaderError::MissingMftAttribute { attribute } => MftError::MalformedRecord {
                details: format!("missing required MFT attribute '{attribute}'"),
            },
            NtfsReaderError::AllocationTooLarge { size } => MftError::AllocationTooLarge { size },
            other => MftError::Io {
                drive,
                message: other.to_string(),
            },
        }
    }

    fn map_usn_rs_err_to_mft(drive: char, err: UsnError) -> MftError {
        if err.is_permission_denied() {
            MftError::AccessDenied { drive }
        } else if err.is_parse_error() {
            MftError::MalformedRecord {
                details: err.to_string(),
            }
        } else {
            MftError::Io {
                drive,
                message: err.to_string(),
            }
        }
    }

    fn map_usn_rs_err_to_poll(err: UsnError) -> UsnPollError {
        if err.is_permission_denied() {
            UsnPollError::AccessDenied
        } else if matches!(err, UsnError::JournalNotActive) {
            UsnPollError::JournalNotActive
        } else if let UsnError::WinApiError(ref we) = err {
            if we.code() == ERROR_JOURNAL_NOT_ACTIVE.into() {
                UsnPollError::JournalNotActive
            } else if we.code() == ERROR_JOURNAL_DELETE_IN_PROGRESS.into() {
                UsnPollError::JournalDeleteInProgress
            } else if we.code() == ERROR_JOURNAL_ENTRY_DELETED.into() {
                UsnPollError::JournalWrapped
            } else {
                UsnPollError::Io(err.to_string())
            }
        } else if err.is_parse_error() {
            UsnPollError::InvalidRecord(err.to_string())
        } else {
            UsnPollError::Io(err.to_string())
        }
    }

    pub fn query_usn_journal(drive_letter: char) -> Result<UsnJournalCheckpoint, UsnPollError> {
        let letter = drive_letter.to_ascii_uppercase();
        let vol = UsnVolume::from_drive_letter(letter).map_err(map_usn_rs_err_to_poll)?;
        let data = vol.journal().query().map_err(map_usn_rs_err_to_poll)?;
        Ok(UsnJournalCheckpoint {
            journal_id: data.journal_id,
            first_usn: data.first_usn.get(),
            next_usn: data.next_usn.get(),
        })
    }

    fn offset_dt_to_unix_u32(ts: i64) -> u32 {
        ts.clamp(0, i64::from(u32::MAX)) as u32
    }

    pub fn scan_volume_raw_mft_with_diagnostics(
        drive_letter: char,
        allow_fallback: bool,
    ) -> Result<MftScanResult, MftError> {
        let drive = drive_letter.to_ascii_uppercase();
        // Capture USN checkpoint BEFORE scanning so any concurrent change during the scan has
        // USN >= start_checkpoint.next_usn and is replayed losslessly after handoff.
        let start_checkpoint = query_usn_journal(drive).ok();

        match run_ntfs_reader_mft_scan(drive, start_checkpoint) {
            Ok(res) => Ok(res),
            Err(raw_err) if allow_fallback && raw_err.is_recoverable() => {
                // Never mask AccessDenied with another doomed Admin-only call.
                if matches!(raw_err, MftError::AccessDenied { .. }) {
                    return Err(raw_err);
                }
                let mut fallback = scan_volume_usn_enum(drive)?;
                fallback.diagnostics.backend = MftScanBackend::RawMftFallbackToUsnEnum;
                fallback.diagnostics.completeness = ScanCompleteness::Partial;
                fallback.diagnostics.fallback_reason = Some(raw_err.to_string());
                fallback.diagnostics.warnings.push(format!(
                    "raw $MFT scan fell back to FSCTL_ENUM_USN_DATA: {raw_err}"
                ));
                Ok(fallback)
            }
            Err(raw_err) => Err(raw_err),
        }
    }

    pub fn scan_volume_raw_mft_streaming(
        drive_letter: char,
        on_record: &mut dyn FnMut(MftStreamRecord<'_>),
    ) -> Result<MftStreamMeta, MftError> {
        let drive = drive_letter.to_ascii_uppercase();
        let start_checkpoint = query_usn_journal(drive).ok();

        match run_ntfs_reader_mft_scan_streaming(drive, start_checkpoint, on_record) {
            Ok(meta) => Ok(meta),
            Err(raw_err) if raw_err.is_recoverable() => {
                if matches!(raw_err, MftError::AccessDenied { .. }) {
                    return Err(raw_err);
                }
                let mut fallback = scan_volume_usn_enum(drive)?;
                for rec in &fallback.records {
                    on_record(MftStreamRecord {
                        file_id: rec.file_id,
                        parent_id: rec.parent_id,
                        name: &rec.name,
                        size: rec.size,
                        mtime_unix_secs: rec.mtime_unix_secs,
                        flags: rec.flags,
                    });
                }
                fallback.diagnostics.backend = MftScanBackend::RawMftFallbackToUsnEnum;
                fallback.diagnostics.completeness = ScanCompleteness::Partial;
                fallback.diagnostics.fallback_reason = Some(raw_err.to_string());
                fallback.diagnostics.warnings.push(format!(
                    "raw $MFT scan fell back to FSCTL_ENUM_USN_DATA: {raw_err}"
                ));
                Ok(MftStreamMeta {
                    start_checkpoint: fallback.start_checkpoint,
                    end_checkpoint: fallback.end_checkpoint,
                    diagnostics: fallback.diagnostics,
                })
            }
            Err(raw_err) => Err(raw_err),
        }
    }

    fn run_ntfs_reader_mft_scan_streaming(
        drive: char,
        start_checkpoint: Option<UsnJournalCheckpoint>,
        on_record: &mut dyn FnMut(MftStreamRecord<'_>),
    ) -> Result<MftStreamMeta, MftError> {
        let vol_path = format!(r"\\.\{drive}:");
        let volume = NtfsVolume::new(&vol_path).map_err(|e| map_ntfs_reader_err(drive, e))?;
        let record_size = volume.file_record_size();
        let mut scan = MftScan::new(volume).map_err(|e| map_ntfs_reader_err(drive, e))?;

        let record_count = scan.record_count();
        let mut chunks_processed = 0u64;
        let mut skipped_records = 0u64;
        let mut name_buf = String::with_capacity(64);

        while let Some(chunk) = scan
            .next_chunk()
            .map_err(|e| map_ntfs_reader_err(drive, e))?
        {
            chunks_processed += 1;
            for file in chunk.files() {
                let is_dir = file.is_directory();
                let file_id = file.number();
                let std_info = file.standard_information();
                let std_mtime = std_info
                    .as_ref()
                    .map(|si| offset_dt_to_unix_u32(si.modified().unix_timestamp()))
                    .unwrap_or(0);
                let std_attrs = std_info.as_ref().map_or(0, |si| si.file_attributes());
                let size = if is_dir {
                    0
                } else {
                    file.data_streams()
                        .find(|s| s.name.is_none())
                        .map_or(0, |s| s.size)
                };
                let flags = dos_attrs_to_record_flags(std_attrs, is_dir);

                let mut emitted_any = false;
                for link in file.hard_links() {
                    let os = link.to_os_string();
                    name_buf.clear();
                    name_buf.push_str(&os.to_string_lossy());
                    if name_buf.is_empty() {
                        continue;
                    }
                    on_record(MftStreamRecord {
                        file_id,
                        parent_id: link.parent_number(),
                        name: &name_buf,
                        size,
                        mtime_unix_secs: std_mtime,
                        flags,
                    });
                    emitted_any = true;
                }
                if !emitted_any {
                    skipped_records += 1;
                }
            }
        }

        let malformed_records = scan.corrupt_records();
        let end_checkpoint = query_usn_journal(drive).ok();
        let mut warnings = Vec::new();
        if malformed_records > 0 {
            warnings.push(format!(
                "ntfs-reader skipped {malformed_records} corrupt MFT record(s) during scan"
            ));
        }
        if let (Some(start), Some(end)) = (start_checkpoint, end_checkpoint)
            && (start.journal_id != end.journal_id || start.next_usn < end.first_usn)
        {
            warnings.push(
                "USN journal wrapped or was recreated while raw $MFT scan was running".to_owned(),
            );
        }

        let completeness = if malformed_records == 0 && warnings.is_empty() {
            ScanCompleteness::Complete
        } else {
            ScanCompleteness::Partial
        };

        Ok(MftStreamMeta {
            start_checkpoint,
            end_checkpoint,
            diagnostics: MftScanDiagnostics {
                backend: MftScanBackend::RawMftNtfsReader,
                completeness,
                records_scanned: record_count,
                malformed_records,
                skipped_records,
                extents_processed: chunks_processed,
                bytes_processed: record_count.saturating_mul(record_size),
                fallback_reason: None,
                warnings,
            },
        })
    }

    fn run_ntfs_reader_mft_scan(
        drive: char,
        start_checkpoint: Option<UsnJournalCheckpoint>,
    ) -> Result<MftScanResult, MftError> {
        let vol_path = format!(r"\\.\{drive}:");
        let volume = NtfsVolume::new(&vol_path).map_err(|e| map_ntfs_reader_err(drive, e))?;
        let record_size = volume.file_record_size();
        let mut scan = MftScan::new(volume).map_err(|e| map_ntfs_reader_err(drive, e))?;

        let record_count = scan.record_count();
        let mut records = Vec::with_capacity((record_count as usize / 2).min(4_000_000));
        let mut chunks_processed = 0u64;
        let mut skipped_records = 0u64;

        while let Some(chunk) = scan
            .next_chunk()
            .map_err(|e| map_ntfs_reader_err(drive, e))?
        {
            chunks_processed += 1;
            for file in chunk.files() {
                let is_dir = file.is_directory();
                let file_id = file.number();
                let std_info = file.standard_information();
                let std_mtime = std_info
                    .as_ref()
                    .map(|si| offset_dt_to_unix_u32(si.modified().unix_timestamp()))
                    .unwrap_or(0);
                let std_attrs = std_info.as_ref().map_or(0, |si| si.file_attributes());
                let size = if is_dir {
                    0
                } else {
                    file.data_streams()
                        .find(|s| s.name.is_none())
                        .map_or(0, |s| s.size)
                };
                let flags = dos_attrs_to_record_flags(std_attrs, is_dir);

                let mut emitted_any = false;
                for link in file.hard_links() {
                    let name = link.to_os_string().to_string_lossy().into_owned();
                    if name.is_empty() {
                        continue;
                    }
                    records.push(RawFileRecord {
                        file_id,
                        parent_id: link.parent_number(),
                        name,
                        size,
                        mtime_unix_secs: std_mtime,
                        flags,
                    });
                    emitted_any = true;
                }
                if !emitted_any {
                    skipped_records += 1;
                }
            }
        }

        let malformed_records = scan.corrupt_records();
        let end_checkpoint = query_usn_journal(drive).ok();
        let mut warnings = Vec::new();
        if malformed_records > 0 {
            warnings.push(format!(
                "ntfs-reader skipped {malformed_records} corrupt MFT record(s) during scan"
            ));
        }
        if let (Some(start), Some(end)) = (start_checkpoint, end_checkpoint) {
            if start.journal_id != end.journal_id || start.next_usn < end.first_usn {
                warnings.push(
                    "USN journal wrapped or was recreated while raw $MFT scan was running"
                        .to_owned(),
                );
            }
        }

        let completeness = if malformed_records == 0 && warnings.is_empty() {
            ScanCompleteness::Complete
        } else {
            ScanCompleteness::Partial
        };

        Ok(MftScanResult {
            records,
            start_checkpoint,
            end_checkpoint,
            diagnostics: MftScanDiagnostics {
                backend: MftScanBackend::RawMftNtfsReader,
                completeness,
                records_scanned: record_count,
                malformed_records,
                skipped_records,
                extents_processed: chunks_processed,
                bytes_processed: record_count.saturating_mul(record_size),
                fallback_reason: None,
                warnings,
            },
        })
    }

    pub fn scan_volume_usn_enum(drive_letter: char) -> Result<MftScanResult, MftError> {
        let drive = drive_letter.to_ascii_uppercase();
        let vol =
            UsnVolume::from_drive_letter(drive).map_err(|e| map_usn_rs_err_to_mft(drive, e))?;
        let start_checkpoint = vol.journal().query().ok().map(|d| UsnJournalCheckpoint {
            journal_id: d.journal_id,
            first_usn: d.first_usn.get(),
            next_usn: d.next_usn.get(),
        });

        let high_usn = start_checkpoint.map_or(i64::MAX, |c| c.next_usn);
        let opts = MftIterOptions::builder()
            .low_usn(Usn::ZERO)
            .high_usn(Usn::new(high_usn))
            .buffer_bytes(NonZeroUsize::new(256 * 1024).expect("non-zero buffer"))
            .build()
            .map_err(|e| map_usn_rs_err_to_mft(drive, e))?;

        let mut records = Vec::with_capacity(262_144);
        let mut records_scanned = 0u64;
        let mut malformed_records = 0u64;
        let mut warnings = Vec::new();

        for item in vol.mft().iter_with_options(opts) {
            match item {
                Ok(entry) => {
                    records_scanned += 1;
                    let is_dir = entry.is_dir();
                    let flags = dos_attrs_to_record_flags(entry.file_attributes.bits(), is_dir);
                    let file_id = (entry.fid.as_u128() as u64) & RECORD_NUMBER_MASK;
                    let parent_id = (entry.parent_fid.as_u128() as u64) & RECORD_NUMBER_MASK;
                    records.push(RawFileRecord {
                        file_id,
                        parent_id,
                        name: entry.file_name.to_string_lossy().into_owned(),
                        size: 0,
                        mtime_unix_secs: 0,
                        flags,
                    });
                }
                Err(err) if err.is_parse_error() => {
                    malformed_records += 1;
                    if warnings.len() < 16 {
                        warnings.push(format!("FSCTL_ENUM_USN_DATA parse error: {err}"));
                    }
                }
                Err(err) => return Err(map_usn_rs_err_to_mft(drive, err)),
            }
        }

        let end_checkpoint = vol.journal().query().ok().map(|d| UsnJournalCheckpoint {
            journal_id: d.journal_id,
            first_usn: d.first_usn.get(),
            next_usn: d.next_usn.get(),
        });
        if let (Some(start), Some(end)) = (start_checkpoint, end_checkpoint) {
            if start.journal_id != end.journal_id || start.next_usn < end.first_usn {
                warnings.push(
                    "USN journal wrapped or was recreated while FSCTL_ENUM_USN_DATA scan was running"
                        .to_owned(),
                );
            }
        }

        let completeness = if malformed_records == 0 && warnings.is_empty() {
            ScanCompleteness::Complete
        } else {
            ScanCompleteness::Partial
        };

        Ok(MftScanResult {
            records,
            start_checkpoint,
            end_checkpoint,
            diagnostics: MftScanDiagnostics {
                backend: MftScanBackend::UsnEnum,
                completeness,
                records_scanned,
                malformed_records,
                skipped_records: 0,
                extents_processed: 0,
                bytes_processed: 0,
                fallback_reason: None,
                warnings,
            },
        })
    }

    fn classify_reason(reason: u32) -> UsnChangeKind {
        if (reason & USN_REASON_FILE_DELETE) != 0 {
            UsnChangeKind::Delete
        } else if (reason & USN_REASON_RENAME_OLD_NAME) != 0 {
            UsnChangeKind::RenameOld
        } else if (reason & USN_REASON_RENAME_NEW_NAME) != 0 {
            UsnChangeKind::RenameNew
        } else if (reason & USN_REASON_FILE_CREATE) != 0 {
            UsnChangeKind::Create
        } else if (reason
            & (USN_REASON_DATA_OVERWRITE | USN_REASON_DATA_EXTEND | USN_REASON_DATA_TRUNCATION))
            != 0
        {
            UsnChangeKind::DataModified
        } else if (reason & USN_REASON_BASIC_INFO_CHANGE) != 0 {
            UsnChangeKind::BasicInfoChange
        } else {
            UsnChangeKind::Other
        }
    }

    pub fn poll_usn_journal_bounded(
        drive_letter: char,
        checkpoint: &UsnJournalCheckpoint,
        max_events: usize,
    ) -> Result<UsnPollBatch, UsnPollError> {
        let drive = drive_letter.to_ascii_uppercase();
        let vol = UsnVolume::from_drive_letter(drive).map_err(map_usn_rs_err_to_poll)?;
        // Query first so inactive journals fail cleanly instead of auto-creating a journal.
        let live_data = vol.journal().query().map_err(map_usn_rs_err_to_poll)?;
        let live_cp = UsnJournalCheckpoint {
            journal_id: live_data.journal_id,
            first_usn: live_data.first_usn.get(),
            next_usn: live_data.next_usn.get(),
        };
        validate_usn_checkpoint_against_live(checkpoint, &live_cp)?;

        let limit = max_events.max(1);
        let opts = JournalIterOptions::builder()
            .start_usn(Usn::new(checkpoint.next_usn))
            .reason_mask(UsnReason::ALL)
            .wait_for_more(false)
            .buffer_bytes(NonZeroUsize::new(64 * 1024).expect("non-zero buffer"))
            .build()
            .map_err(map_usn_rs_err_to_poll)?;

        let iter = vol
            .journal()
            .try_iter_with_options(opts)
            .map_err(map_usn_rs_err_to_poll)?;

        let mut events = Vec::new();
        let mut last_usn: Option<i64> = None;
        let mut caught_up = true;

        for item in iter {
            let entry = item.map_err(map_usn_rs_err_to_poll)?;
            let ev_usn = entry.usn.get();
            let reason_bits = entry.reason.bits();
            let is_dir = entry.is_dir();
            let flags = dos_attrs_to_record_flags(entry.file_attributes.bits(), is_dir);
            let file_id = (entry.fid.as_u128() as u64) & RECORD_NUMBER_MASK;
            let parent_id = (entry.parent_fid.as_u128() as u64) & RECORD_NUMBER_MASK;
            events.push(UsnChangeEvent {
                usn: ev_usn,
                file_id,
                parent_id,
                name: entry.file_name.to_string_lossy().into_owned(),
                is_dir,
                flags,
                reason: reason_bits,
                kind: classify_reason(reason_bits),
            });
            last_usn = Some(ev_usn);
            if events.len() >= limit {
                caught_up = false;
                break;
            }
        }

        let post_data = vol.journal().query().map_err(map_usn_rs_err_to_poll)?;
        if post_data.journal_id != checkpoint.journal_id {
            return Err(UsnPollError::JournalIdMismatch);
        }

        let next_usn = if caught_up {
            last_usn.map_or(live_cp.next_usn, |u| {
                u.saturating_add(1).max(live_cp.next_usn)
            })
        } else {
            last_usn.map_or(checkpoint.next_usn, |u| u.saturating_add(1))
        };

        Ok(UsnPollBatch {
            events,
            next_usn,
            caught_up,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_synthetic_mft_record(
        name: &str,
        parent_id: u64,
        file_size: u64,
        is_dir: bool,
    ) -> Vec<u8> {
        let mut rec = vec![0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        rec[4..6].copy_from_slice(&48u16.to_le_bytes());
        rec[6..8].copy_from_slice(&3u16.to_le_bytes());
        rec[20..22].copy_from_slice(&56u16.to_le_bytes());
        let flags: u16 = if is_dir { 3 } else { 1 };
        rec[22..24].copy_from_slice(&flags.to_le_bytes());

        let usn: u16 = 0x5A3C;
        rec[48..50].copy_from_slice(&usn.to_le_bytes());
        rec[50..52].copy_from_slice(&[0x11, 0x22]);
        rec[52..54].copy_from_slice(&[0x33, 0x44]);

        let mut off = 56usize;
        // $STANDARD_INFORMATION
        rec[off..off + 4].copy_from_slice(&0x10u32.to_le_bytes());
        rec[off + 4..off + 8].copy_from_slice(&72u32.to_le_bytes());
        rec[off + 8] = 0;
        rec[off + 16..off + 20].copy_from_slice(&48u32.to_le_bytes());
        rec[off + 20..off + 22].copy_from_slice(&24u16.to_le_bytes());
        let ft: u64 = 134_000_000_000_000_000;
        rec[off + 24 + 8..off + 24 + 16].copy_from_slice(&ft.to_le_bytes());
        rec[off + 24 + 32..off + 24 + 36].copy_from_slice(&0x20u32.to_le_bytes());
        off += 72;

        // $FILE_NAME
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let val_len = 66 + utf16.len() * 2;
        let attr_len = ((24 + val_len) + 7) & !7;
        rec[off..off + 4].copy_from_slice(&0x30u32.to_le_bytes());
        rec[off + 4..off + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
        rec[off + 8] = 0;
        rec[off + 16..off + 20].copy_from_slice(&(val_len as u32).to_le_bytes());
        rec[off + 20..off + 22].copy_from_slice(&24u16.to_le_bytes());
        rec[off + 24..off + 32].copy_from_slice(&parent_id.to_le_bytes());
        rec[off + 24 + 64] = utf16.len() as u8;
        rec[off + 24 + 65] = 1;
        for (i, unit) in utf16.iter().enumerate() {
            let p = off + 24 + 66 + i * 2;
            rec[p..p + 2].copy_from_slice(&unit.to_le_bytes());
        }
        off += attr_len;

        if !is_dir {
            let data_attr_len = 72u32;
            rec[off..off + 4].copy_from_slice(&0x80u32.to_le_bytes());
            rec[off + 4..off + 8].copy_from_slice(&data_attr_len.to_le_bytes());
            rec[off + 8] = 1;
            rec[off + 48..off + 56].copy_from_slice(&file_size.to_le_bytes());
            off += data_attr_len as usize;
        }

        rec[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        let bytes_in_use = (off + 8) as u32;
        rec[24..28].copy_from_slice(&bytes_in_use.to_le_bytes());

        rec[510..512].copy_from_slice(&usn.to_le_bytes());
        rec[1022..1024].copy_from_slice(&usn.to_le_bytes());
        rec
    }

    #[test]
    fn parses_synthetic_mft_record_with_usa_fixup() {
        let mut rec = make_synthetic_mft_record("Cargo.toml", 42, 123_456, false);
        let mut out = Vec::new();
        let outcome = parse_mft_record_checked(&mut rec, 100, 512, &mut out).expect("valid record");
        assert_eq!(outcome, MftRecordParseOutcome::Parsed { emitted: 1 });
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].file_id, 100);
        assert_eq!(out[0].parent_id, 42);
        assert_eq!(out[0].name, "Cargo.toml");
        assert_eq!(out[0].size, 123_456);
        assert_eq!(out[0].flags & RECORD_FLAG_IS_DIR, 0);
        assert!(out[0].mtime_unix_secs > 1_700_000_000);
    }

    #[test]
    fn rejects_malformed_file_records_and_usa_mismatch() {
        let mut bad_magic = vec![0u8; 1024];
        bad_magic[0..4].copy_from_slice(b"BAAD");
        let mut out = Vec::new();
        assert!(matches!(
            parse_mft_record_checked(&mut bad_magic, 1, 512, &mut out),
            Err(MftError::MalformedRecord { .. })
        ));

        // Corrupt sector tail so USA sequence check fails
        let mut bad_usa = make_synthetic_mft_record("corrupt.bin", 5, 10, false);
        bad_usa[510] ^= 0xFF;
        assert!(matches!(
            parse_mft_record_checked(&mut bad_usa, 2, 512, &mut out),
            Err(MftError::MalformedRecord { .. })
        ));

        // Truncated record shorter than 48-byte header
        let mut short = vec![0u8; 32];
        assert!(matches!(
            parse_mft_record_checked(&mut short, 3, 512, &mut out),
            Err(MftError::MalformedRecord { .. })
        ));
    }

    #[test]
    fn decodes_and_validates_ntfs_data_runlists() {
        let runlist = [0x21u8, 0x10, 0x00, 0x04, 0x21, 0x08, 0x00, 0xFF, 0x00];
        let extents = parse_data_runlist_checked(&runlist).expect("valid runlist");
        assert_eq!(extents, vec![(0x0400, 0x10), (0x0300, 0x08)]);

        // Truncated runlist
        assert!(matches!(
            parse_data_runlist_checked(&[0x21, 0x10, 0x00]),
            Err(MftError::MalformedRunlist { .. })
        ));
        // Unterminated runlist
        assert!(matches!(
            parse_data_runlist_checked(&[0x21, 0x10, 0x00, 0x04]),
            Err(MftError::MalformedRunlist { .. })
        ));
        // Negative absolute LCN
        assert!(matches!(
            parse_data_runlist_checked(&[0x11, 0x04, 0xFE, 0x00]),
            Err(MftError::MalformedRunlist { .. })
        ));
        // Zero-length run
        assert!(matches!(
            parse_data_runlist_checked(&[0x11, 0x00, 0x04, 0x00]),
            Err(MftError::MalformedRunlist { .. })
        ));
    }

    #[test]
    fn fragmented_extents_report_complete_partial_and_truncated_reads() {
        let mut ext0 = make_synthetic_mft_record("first.txt", 5, 100, false);
        let mut ext1 = make_synthetic_mft_record("second.txt", 5, 200, false);
        let mut slices: [&mut [u8]; 2] = [&mut ext0[..], &mut ext1[..]];
        let ok_res = scan_mft_extent_buffers(&mut slices, &[1024, 1024], 1024, 512)
            .expect("complete fragmented scan");
        assert_eq!(ok_res.diagnostics.completeness, ScanCompleteness::Complete);
        assert_eq!(ok_res.diagnostics.extents_processed, 2);
        assert_eq!(ok_res.diagnostics.bytes_processed, 2048);
        assert_eq!(ok_res.diagnostics.malformed_records, 0);
        assert_eq!(ok_res.records.len(), 2);

        // Truncated extent read must fail explicitly with TruncatedRead
        let mut short_ext = vec![0u8; 512];
        let mut trunc_slices: [&mut [u8]; 1] = [&mut short_ext[..]];
        assert!(matches!(
            scan_mft_extent_buffers(&mut trunc_slices, &[1024], 1024, 512),
            Err(MftError::TruncatedRead {
                expected_bytes: 1024,
                actual_bytes: 512
            })
        ));

        // Fragmented extent with 1 good record + 1 malformed record must be marked Partial
        let mut mixed = make_synthetic_mft_record("good.rs", 5, 50, false);
        let mut bad = vec![0u8; 1024];
        bad[0..4].copy_from_slice(b"BAAD");
        mixed.extend_from_slice(&bad);
        let mut mixed_slices: [&mut [u8]; 1] = [&mut mixed[..]];
        let partial = scan_mft_extent_buffers(&mut mixed_slices, &[2048], 1024, 512)
            .expect("partial scan returns diagnostics");
        assert_eq!(partial.diagnostics.completeness, ScanCompleteness::Partial);
        assert_eq!(partial.diagnostics.malformed_records, 1);
        assert_eq!(partial.records.len(), 1);
    }

    #[test]
    fn enumerates_local_volumes_on_windows() {
        let vols = enumerate_local_volumes();
        assert!(!vols.is_empty());
        assert!(vols.iter().any(|v| v.letter == 'C'));
    }

    #[test]
    fn rejects_malformed_file_name_val_len_exceeding_attr_len_or_u32_max() {
        // Start from a valid synthetic MFT record, locate its $FILE_NAME attribute (0x30),
        // and corrupt its resident `val_len` to both exceed `attr_len` and be `u32::MAX`.
        let valid = make_synthetic_mft_record("hello.txt", 5, 100, false);
        let first_attr = u16::from_le_bytes([valid[20], valid[21]]) as usize;
        let mut off = first_attr;
        let mut fn_off = None;
        while off + 16 <= valid.len() {
            let atype =
                u32::from_le_bytes([valid[off], valid[off + 1], valid[off + 2], valid[off + 3]]);
            if atype == 0xFFFF_FFFF {
                break;
            }
            if atype == 0x30 {
                fn_off = Some(off);
                break;
            }
            let alen = u32::from_le_bytes([
                valid[off + 4],
                valid[off + 5],
                valid[off + 6],
                valid[off + 7],
            ]) as usize;
            off += alen;
        }
        let fn_off = fn_off.expect("synthetic record must have $FILE_NAME");

        // Case 1: val_len larger than record size + large name_chars (previously OOB slice panic!).
        let mut bad1 = valid.clone();
        bad1[fn_off + 16..fn_off + 20].copy_from_slice(&4096u32.to_le_bytes());
        let val_off = u16::from_le_bytes([bad1[fn_off + 20], bad1[fn_off + 21]]) as usize;
        bad1[fn_off + val_off + 64] = 250; // 500 bytes of UTF-16 name
        let mut out = Vec::new();
        assert!(matches!(
            parse_mft_record_checked(&mut bad1, 42, 512, &mut out),
            Err(MftError::MalformedRecord { .. })
        ));

        // Case 2: val_len = u32::MAX (previously integer overflow / OOB panic!).
        let mut bad2 = valid.clone();
        bad2[fn_off + 16..fn_off + 20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            parse_mft_record_checked(&mut bad2, 43, 512, &mut out),
            Err(MftError::MalformedRecord { .. })
        ));
    }

    #[test]
    fn issue81_multi_extent_nonresident_data_preserves_lowest_vcn_zero_size_and_validates_resident()
    {
        let mut rec = vec![0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        rec[4..6].copy_from_slice(&48u16.to_le_bytes());
        rec[6..8].copy_from_slice(&3u16.to_le_bytes()); // 1024 / 512 + 1
        rec[20..22].copy_from_slice(&56u16.to_le_bytes());
        rec[22..24].copy_from_slice(&1u16.to_le_bytes()); // IN_USE file
        let usn: u16 = 0x1234;
        rec[48..50].copy_from_slice(&usn.to_le_bytes());
        rec[510..512].copy_from_slice(&usn.to_le_bytes());
        rec[1022..1024].copy_from_slice(&usn.to_le_bytes());

        let mut off = 56usize;
        // $FILE_NAME
        let name = "fragmented.bin";
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let val_len = 66 + utf16.len() * 2;
        let attr_len = ((24 + val_len) + 7) & !7;
        rec[off..off + 4].copy_from_slice(&0x30u32.to_le_bytes());
        rec[off + 4..off + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
        rec[off + 8] = 0;
        rec[off + 16..off + 20].copy_from_slice(&(val_len as u32).to_le_bytes());
        rec[off + 20..off + 22].copy_from_slice(&24u16.to_le_bytes());
        rec[off + 24..off + 32].copy_from_slice(&5u64.to_le_bytes());
        rec[off + 24 + 64] = utf16.len() as u8;
        rec[off + 24 + 65] = 1;
        for (i, u) in utf16.iter().enumerate() {
            rec[off + 24 + 66 + i * 2..off + 24 + 66 + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        off += attr_len;

        // First non-resident $DATA extent (LowestVcn == 0, RealSize == 123_456)
        rec[off..off + 4].copy_from_slice(&0x80u32.to_le_bytes());
        rec[off + 4..off + 8].copy_from_slice(&64u32.to_le_bytes());
        rec[off + 8] = 1; // non-resident
        rec[off + 16..off + 24].copy_from_slice(&0i64.to_le_bytes()); // LowestVcn = 0
        rec[off + 48..off + 56].copy_from_slice(&123_456u64.to_le_bytes());
        off += 64;

        // Continuation non-resident $DATA extent (LowestVcn == 16, RealSize == 0)
        rec[off..off + 4].copy_from_slice(&0x80u32.to_le_bytes());
        rec[off + 4..off + 8].copy_from_slice(&64u32.to_le_bytes());
        rec[off + 8] = 1; // non-resident
        rec[off + 16..off + 24].copy_from_slice(&16i64.to_le_bytes()); // LowestVcn = 16
        rec[off + 48..off + 56].copy_from_slice(&0u64.to_le_bytes());
        off += 64;

        rec[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        let bytes_in_use = (off + 8) as u32;
        rec[24..28].copy_from_slice(&bytes_in_use.to_le_bytes());

        let mut out = Vec::new();
        let outcome = parse_mft_record_checked(&mut rec, 99, 512, &mut out).expect("valid parse");
        assert_eq!(outcome, MftRecordParseOutcome::Parsed { emitted: 1 });
        assert_eq!(out[0].size, 123_456);

        // Resident $DATA with val_off + val_len > attr_len must be rejected.
        let mut bad_res = make_synthetic_mft_record("bad.bin", 5, 10, false);
        let mut scan_off = u16::from_le_bytes([bad_res[20], bad_res[21]]) as usize;
        let mut data_off = None;
        while scan_off + 16 <= bad_res.len() {
            let at = u32::from_le_bytes(bad_res[scan_off..scan_off + 4].try_into().unwrap());
            if at == 0xFFFF_FFFF {
                break;
            }
            if at == 0x80 {
                data_off = Some(scan_off);
                break;
            }
            scan_off += u32::from_le_bytes(bad_res[scan_off + 4..scan_off + 8].try_into().unwrap())
                as usize;
        }
        let d_off = data_off.expect("synthetic record has $DATA");
        bad_res[d_off + 8] = 0; // resident
        bad_res[d_off + 16..d_off + 20].copy_from_slice(&999u32.to_le_bytes());
        bad_res[d_off + 20..d_off + 22].copy_from_slice(&24u16.to_le_bytes());
        out.clear();
        assert!(matches!(
            parse_mft_record_checked(&mut bad_res, 100, 512, &mut out),
            Err(MftError::MalformedRecord { .. })
        ));
    }

    #[test]
    fn issue81_apply_usa_fixup_rejects_short_usa_and_non_multiple_record_len() {
        let mut rec = make_synthetic_mft_record("usa.txt", 5, 10, false);
        // Short USA count (2 instead of 3 for 1024 / 512 + 1)
        rec[6..8].copy_from_slice(&2u16.to_le_bytes());
        assert!(matches!(
            apply_usa_fixup(&mut rec, 512),
            Err(MftError::MalformedRecord { .. })
        ));

        // Non-multiple record length (768 bytes with 512-byte sectors)
        let mut odd = vec![0u8; 768];
        odd[0..4].copy_from_slice(b"FILE");
        assert!(matches!(
            apply_usa_fixup(&mut odd, 512),
            Err(MftError::MalformedRecord { .. })
        ));
    }

    #[test]
    fn issue81_invalid_volume_geometry_is_recoverable_and_access_denied_is_not() {
        assert!(
            MftError::InvalidVolumeGeometry {
                drive: 'D',
                details: "ReFS".to_owned(),
            }
            .is_recoverable()
        );
        assert!(!MftError::AccessDenied { drive: 'C' }.is_recoverable());
    }

    #[test]
    fn issue81_usn_checkpoint_validation_rejects_future_wrapped_and_mismatched_journal() {
        let live = UsnJournalCheckpoint {
            journal_id: 42,
            first_usn: 100,
            next_usn: 500,
        };
        assert_eq!(validate_usn_checkpoint_against_live(&live, &live), Ok(()));
        assert_eq!(
            validate_usn_checkpoint_against_live(
                &UsnJournalCheckpoint {
                    journal_id: 42,
                    first_usn: 0,
                    next_usn: 100,
                },
                &live
            ),
            Ok(())
        );
        assert_eq!(
            validate_usn_checkpoint_against_live(
                &UsnJournalCheckpoint {
                    journal_id: 42,
                    first_usn: 0,
                    next_usn: 501,
                },
                &live
            ),
            Err(UsnPollError::JournalWrapped)
        );
        assert_eq!(
            validate_usn_checkpoint_against_live(
                &UsnJournalCheckpoint {
                    journal_id: 42,
                    first_usn: 0,
                    next_usn: 99,
                },
                &live
            ),
            Err(UsnPollError::JournalWrapped)
        );
        assert_eq!(
            validate_usn_checkpoint_against_live(
                &UsnJournalCheckpoint {
                    journal_id: 99,
                    first_usn: 100,
                    next_usn: 200,
                },
                &live
            ),
            Err(UsnPollError::JournalIdMismatch)
        );
    }
}

use std::fs;
use std::path::{Path, PathBuf};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

use kanso_indexer::{
    ExtensionInterner, FileIndex, MmapSnapshotView, SearchMode, SearchSession, SortOrder,
    compute_signature, default_snapshot_path, filter_signatures_indices, index_directory,
    load_persisted_index, load_snapshot_mmap, persist_index, query_char_mask, query_substring_mask,
};
use kanso_win32::{NTFS_ROOT_RECORD_ID, RawFileRecord, UsnChangeEvent, UsnChangeKind};

#[test]
fn end_to_end_crawl_query_sort_and_mmap_roundtrip() {
    let root_guard = TempDirGuard::new("kanso_idx_tree");
    let snap_guard = TempDirGuard::new("kanso_idx_snap");
    let root = root_guard.path();
    let snap_dir = snap_guard.path();

    fs::create_dir_all(root.join("src")).expect("mkdir src");
    fs::create_dir_all(root.join("docs")).expect("mkdir docs");
    fs::create_dir_all(root.join("logs")).expect("mkdir logs");
    fs::create_dir_all(root.join("assets")).expect("mkdir assets");
    fs::create_dir_all(root.join("nested").join("deep")).expect("mkdir deep");

    fs::write(root.join("src").join("main.rs"), "fn main() {}\n").expect("write main.rs");
    fs::write(
        root.join("src").join("Config_Loader.rs"),
        "pub fn load() {}\n",
    )
    .expect("write Config_Loader.rs");
    fs::write(root.join("docs").join("guide.md"), "# Guide\n").expect("write guide.md");
    fs::write(root.join("logs").join("debug.log"), "ok\n").expect("write debug.log");
    fs::write(root.join("assets").join("big_blob.bin"), vec![0xABu8; 4096]).expect("write blob");
    fs::write(root.join("nested").join("deep").join("app.toml"), "[app]\n").expect("write toml");

    let (index, info) = index_directory(&root, Some(2)).expect("index_directory");
    assert!(info.entries >= 11);

    let mut session = SearchSession::new();

    // Multi-extension & structured filters
    let ext_rep = session.search(
        &index,
        "ext:rs,toml",
        SearchMode::Auto,
        SortOrder::NameAsc,
        20,
        None,
    );
    let ext_names: Vec<&str> = ext_rep.results.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(ext_names, vec!["app.toml", "Config_Loader.rs", "main.rs"]);

    // Directory-only and file-only filters
    let dir_rep = session.search(
        &index,
        "type:dir deep",
        SearchMode::Auto,
        SortOrder::Relevance,
        10,
        None,
    );
    assert_eq!(dir_rep.total_matches, 1);
    assert!(dir_rep.results[0].is_dir);

    let file_rep = session.search(
        &index,
        "type:file deep",
        SearchMode::Auto,
        SortOrder::Relevance,
        10,
        None,
    );
    assert_eq!(file_rep.total_matches, 0);

    // Size filter + exclusion + path filter + fuzzy
    let big_rep = session.search(
        &index,
        "size:>2kb !log",
        SearchMode::Auto,
        SortOrder::SizeDesc,
        10,
        None,
    );
    assert_eq!(big_rep.results[0].name, "big_blob.bin");
    assert_eq!(big_rep.results[0].size, 4096);

    let path_rep = session.search(
        &index,
        "path:nested ext:toml",
        SearchMode::Auto,
        SortOrder::Relevance,
        10,
        None,
    );
    assert_eq!(path_rep.total_matches, 1);
    assert!(path_rep.results[0].full_path.contains("nested"));

    let fuzzy_rep = session.search(
        &index,
        "~cfgl",
        SearchMode::Fuzzy,
        SortOrder::Relevance,
        10,
        None,
    );
    assert!(
        fuzzy_rep
            .results
            .iter()
            .any(|r| r.name == "Config_Loader.rs"),
        "expected Config_Loader.rs in fuzzy matches: {:?}",
        fuzzy_rep.results
    );

    let mtime_sort = session.search(
        &index,
        "ext:rs",
        SearchMode::Substring,
        SortOrder::ModifiedDesc,
        10,
        None,
    );
    assert_eq!(mtime_sort.total_matches, 2);

    // Persist + zero-copy open + full hydrate round-trip
    let snap_path = snap_dir.join("index.bin");
    let written = persist_index(&index, &snap_path).expect("persist_index");
    assert!(written > 64);

    let view = MmapSnapshotView::open(&snap_path).expect("MmapSnapshotView::open");
    assert_eq!(view.entry_count, index.len());

    let loaded = load_persisted_index(&snap_path).expect("load_persisted_index");
    assert_eq!(loaded.len(), index.len());

    let mut s_loaded = SearchSession::new();
    let rep_orig = session.search(
        &index,
        "config",
        SearchMode::Auto,
        SortOrder::Relevance,
        10,
        None,
    );
    let rep_load = s_loaded.search(
        &loaded,
        "config",
        SearchMode::Auto,
        SortOrder::Relevance,
        10,
        None,
    );
    assert_eq!(rep_orig.total_matches, rep_load.total_matches);
    assert_eq!(rep_orig.results, rep_load.results);
}

#[test]
fn snapshot_rejects_corrupt_magic_version_checksum_and_truncation() {
    let dir_guard = TempDirGuard::new("kanso_idx_corrupt");
    let dir = dir_guard.path();

    let valid_path = dir.join("valid.bin");
    let idx = FileIndex::generate_synthetic(256);
    persist_index(&idx, &valid_path).expect("persist");
    let raw = fs::read(&valid_path).expect("read snapshot");
    assert!(raw.len() > 128);

    // 1. Bad magic
    let mut bad_magic = raw.clone();
    bad_magic[0..4].copy_from_slice(b"NOPE");
    let p_magic = dir.join("bad_magic.bin");
    fs::write(&p_magic, &bad_magic).unwrap();
    assert!(load_snapshot_mmap(&p_magic).is_err());

    // 2. Unsupported version
    let mut bad_ver = raw.clone();
    bad_ver[4..8].copy_from_slice(&99u32.to_le_bytes());
    let p_ver = dir.join("bad_ver.bin");
    fs::write(&p_ver, &bad_ver).unwrap();
    assert!(load_snapshot_mmap(&p_ver).is_err());

    // 3a. Header digest corruption (bytes 80..112 hold the stored blake3 digest)
    let mut bad_digest = raw.clone();
    bad_digest[96] ^= 0xFF;
    let p_digest = dir.join("bad_digest.bin");
    fs::write(&p_digest, &bad_digest).unwrap();
    assert!(load_snapshot_mmap(&p_digest).is_err());

    // 3b. Payload start corruption (payload starts at byte 112 in KIDX v3)
    let mut bad_payload_head = raw.clone();
    bad_payload_head[112] ^= 0xFF;
    let p_payload_head = dir.join("bad_payload_head.bin");
    fs::write(&p_payload_head, &bad_payload_head).unwrap();
    assert!(load_snapshot_mmap(&p_payload_head).is_err());

    // 3c. Payload tail corruption
    let mut bad_payload_tail = raw.clone();
    let last = bad_payload_tail.len() - 1;
    bad_payload_tail[last] ^= 0xFF;
    let p_payload_tail = dir.join("bad_payload_tail.bin");
    fs::write(&p_payload_tail, &bad_payload_tail).unwrap();
    assert!(load_snapshot_mmap(&p_payload_tail).is_err());

    // 4. Truncated snapshot
    let p_trunc = dir.join("trunc.bin");
    fs::write(&p_trunc, &raw[..48]).unwrap();
    assert!(load_snapshot_mmap(&p_trunc).is_err());
}

#[test]
fn usn_delta_mutations_tombstones_and_prefix_cache_invalidation() {
    let records = vec![
        RawFileRecord {
            file_id: 10,
            parent_id: NTFS_ROOT_RECORD_ID,
            name: "alpha_old.rs".to_owned(),
            size: 100,
            mtime_unix_secs: 1_750_000_000,
            flags: 0,
        },
        RawFileRecord {
            file_id: 11,
            parent_id: NTFS_ROOT_RECORD_ID,
            name: "alpha_keep.rs".to_owned(),
            size: 200,
            mtime_unix_secs: 1_750_000_000,
            flags: 0,
        },
    ];
    let mut idx = FileIndex::from_mft_records('D', records, None);
    let mut session = SearchSession::new();

    // Prime prefix cache for "al" -> "alp"
    let r1 = session.search(
        &idx,
        "al",
        SearchMode::Substring,
        SortOrder::Relevance,
        10,
        None,
    );
    assert_eq!(r1.total_matches, 2);
    let r2 = session.search(
        &idx,
        "alp",
        SearchMode::Substring,
        SortOrder::Relevance,
        10,
        None,
    );
    assert!(r2.used_prefix_cache);
    assert_eq!(r2.total_matches, 2);

    // Apply Create, Rename, and Delete deltas
    idx.apply_usn_events(
        0,
        &[
            UsnChangeEvent {
                usn: 1,
                file_id: 12,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "alpha_new.rs".to_owned(),
                is_dir: false,
                flags: 0,
                reason: 0,
                kind: UsnChangeKind::Create,
            },
            UsnChangeEvent {
                usn: 2,
                file_id: 10,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "alpha_old.rs".to_owned(),
                is_dir: false,
                flags: 0,
                reason: 0,
                kind: UsnChangeKind::RenameOld,
            },
            UsnChangeEvent {
                usn: 3,
                file_id: 10,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "alpha_renamed.rs".to_owned(),
                is_dir: false,
                flags: 0,
                reason: 0,
                kind: UsnChangeKind::RenameNew,
            },
            UsnChangeEvent {
                usn: 4,
                file_id: 11,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "alpha_keep.rs".to_owned(),
                is_dir: false,
                flags: 0,
                reason: 0,
                kind: UsnChangeKind::Delete,
            },
        ],
    );

    let bd = idx.memory_breakdown();
    assert!(
        bd.live_count < bd.entry_count,
        "tombstones must reduce live_count"
    );

    // Version bump must invalidate stale prefix cache automatically
    let r3 = session.search(
        &idx,
        "alpha",
        SearchMode::Substring,
        SortOrder::NameAsc,
        10,
        None,
    );
    assert!(!r3.used_prefix_cache);
    let names: Vec<&str> = r3.results.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["alpha_new.rs", "alpha_renamed.rs"]);
}

#[test]
fn avx2_and_scalar_parity_across_boundary_lengths() {
    let queries = ["", "rs", "cfg", "test_01"];
    for len in [0usize, 1, 3, 4, 7, 8, 15, 16, 31, 32, 33, 64, 513] {
        let sigs: Vec<u64> = (0..len)
            .map(|i| {
                let sample = match i % 4 {
                    0 => "config_test_01.rs",
                    1 => "readme.md",
                    2 => "alpha_cfg.toml",
                    _ => "über_file.bin",
                };
                compute_signature(sample.as_bytes())
            })
            .collect();

        for q in queries {
            for mask in [
                query_substring_mask(q.as_bytes()),
                query_char_mask(q.as_bytes()),
            ] {
                let mut got = Vec::new();
                filter_signatures_indices(&sigs, 100, mask, &mut got);

                let expected: Vec<u32> = sigs
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| (**s & mask) == mask)
                    .map(|(i, _)| 100 + i as u32)
                    .collect();
                assert_eq!(got, expected, "mismatch for len={len}, q={q}");
            }
        }
    }
}

#[test]
fn extension_interner_and_default_snapshot_path() {
    let mut interner = ExtensionInterner::default();
    assert_eq!(interner.intern(""), 0);
    assert_eq!(interner.lookup(""), Some(0));
    assert_eq!(interner.lookup("rs"), None);

    let rs_id = interner.intern("rs");
    assert_ne!(rs_id, 0);
    assert_eq!(interner.intern("rs"), rs_id);
    assert_eq!(interner.lookup("rs"), Some(rs_id));

    let snap = default_snapshot_path();
    assert!(snap.ends_with("file_index.bin"));
    assert!(snap.parent().is_some_and(|p| p.ends_with("Kanso")));
}

#[test]
fn metadata_dependent_queries_never_serve_stale_usn_entries_as_current() {
    use kanso_indexer::{EntryMetadata, IndexerError, MetadataProvider, VolumeSyncState};
    use kanso_win32::UsnJournalCheckpoint;
    use std::collections::HashMap;

    struct StaticMeta(HashMap<String, EntryMetadata>);
    impl MetadataProvider for StaticMeta {
        fn fetch_metadata(&self, full_path: &str) -> Result<EntryMetadata, std::io::Error> {
            self.0
                .get(full_path)
                .copied()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
        }
    }

    let cp = UsnJournalCheckpoint {
        journal_id: 42,
        first_usn: 10,
        next_usn: 100,
    };
    let mut idx = FileIndex::from_mft_records(
        'C',
        vec![RawFileRecord {
            file_id: 100,
            parent_id: NTFS_ROOT_RECORD_ID,
            name: "report.bin".to_owned(),
            size: 10_000,
            mtime_unix_secs: 1_750_000_000,
            flags: 0,
        }],
        Some(cp),
    );

    // Overwrite / truncate / extend / basic-info change / create without provider -> marked stale
    let rep = idx
        .apply_usn_handoff(
            0,
            cp,
            &[
                UsnChangeEvent {
                    usn: 101,
                    file_id: 100,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "report.bin".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: 0x04, // USN_REASON_DATA_TRUNCATION
                    kind: UsnChangeKind::DataModified,
                },
                UsnChangeEvent {
                    usn: 102,
                    file_id: 101,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "fresh_new.bin".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: 0x100,
                    kind: UsnChangeKind::Create,
                },
                UsnChangeEvent {
                    usn: 103,
                    file_id: 100,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "report.bin".to_owned(),
                    is_dir: false,
                    flags: 0,
                    reason: 0x8000, // BASIC_INFO_CHANGE
                    kind: UsnChangeKind::BasicInfoChange,
                },
            ],
            105,
            None,
        )
        .expect("handoff should succeed");
    assert_eq!(rep.metadata_refresh_failures, 3);
    assert_eq!(idx.stale_metadata_count(), 2);

    // A size: query MUST NOT silently return the stale 10_000-byte value as current!
    let mut session = SearchSession::new();
    let stale_q = session.search(
        &idx,
        "size:>1kb",
        SearchMode::Substring,
        SortOrder::SizeDesc,
        10,
        None,
    );
    assert_eq!(stale_q.total_matches, 0);
    assert_eq!(stale_q.stale_metadata_encountered, 2);

    // Now supply live filesystem metadata via search_fresh: truncated file is 64B, new file is 8KB
    let mut map = HashMap::new();
    map.insert(
        "C:\\report.bin".to_owned(),
        EntryMetadata {
            size: 64,
            mtime_unix_secs: 1_760_000_000,
            flags: None,
        },
    );
    map.insert(
        "C:\\fresh_new.bin".to_owned(),
        EntryMetadata {
            size: 8_192,
            mtime_unix_secs: 1_760_000_050,
            flags: None,
        },
    );
    let provider = StaticMeta(map);
    let fresh_q = session.search_fresh(
        &mut idx,
        "size:>1kb",
        SearchMode::Substring,
        SortOrder::SizeDesc,
        10,
        None,
        &provider,
    );
    assert_eq!(fresh_q.stale_metadata_encountered, 0);
    assert_eq!(fresh_q.total_matches, 1);
    assert_eq!(fresh_q.results[0].name, "fresh_new.bin");
    assert_eq!(fresh_q.results[0].size, 8_192);
    assert!(!fresh_q.results[0].metadata_stale);

    // Journal recreation (ID mismatch) must be rejected and transition volume to NeedsRescan
    let recreated = UsnJournalCheckpoint {
        journal_id: 9999,
        first_usn: 0,
        next_usn: 50,
    };
    assert!(matches!(
        idx.apply_usn_handoff(0, recreated, &[], 50, Some(&provider)),
        Err(IndexerError::JournalIdMismatch {
            expected: 42,
            actual: 9999
        })
    ));
    assert_eq!(idx.volume_sync_state(0), Some(VolumeSyncState::NeedsRescan));
    // Subsequent incremental sync stays disabled until rescan rebuilds the volume
    assert!(matches!(
        idx.apply_usn_handoff(0, recreated, &[], 60, Some(&provider)),
        Err(IndexerError::IncrementalSyncDisabled { .. })
    ));
}

#[test]
fn date_modified_path_variants_fs_metadata_and_cross_index_session_isolation() {
    use kanso_indexer::{FsMetadataProvider, MetadataProvider};

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1_750_000_000u32, |d| {
            d.as_secs().min(u64::from(u32::MAX)) as u32
        });

    let idx_a = FileIndex::from_mft_records(
        'C',
        vec![
            RawFileRecord {
                file_id: 10,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "alpha".to_owned(),
                size: 0,
                mtime_unix_secs: now_secs,
                flags: 0x01,
            },
            RawFileRecord {
                file_id: 11,
                parent_id: 10,
                name: "beta".to_owned(),
                size: 0,
                mtime_unix_secs: now_secs,
                flags: 0x01,
            },
            RawFileRecord {
                file_id: 12,
                parent_id: 11,
                name: "recent_notes.md".to_owned(),
                size: 2048,
                mtime_unix_secs: now_secs,
                flags: 0,
            },
            RawFileRecord {
                file_id: 13,
                parent_id: 11,
                name: "archive_2019.md".to_owned(),
                size: 1024,
                mtime_unix_secs: 1_550_000_000, // 2019-02
                flags: 0,
            },
        ],
        None,
    );

    let mut session = SearchSession::new();

    // dm:/modified: relative (Nd / Nh) and calendar date filters
    let recent = session.search(
        &idx_a,
        "dm:>1d",
        SearchMode::Auto,
        SortOrder::Relevance,
        10,
        None,
    );
    assert!(recent.results.iter().any(|r| r.name == "recent_notes.md"));
    assert!(!recent.results.iter().any(|r| r.name == "archive_2019.md"));

    let recent_h = session.search(
        &idx_a,
        "modified:>2h ext:md",
        SearchMode::Auto,
        SortOrder::Relevance,
        10,
        None,
    );
    assert_eq!(recent_h.total_matches, 1);
    assert_eq!(recent_h.results[0].name, "recent_notes.md");

    let after_2022 = session.search(
        &idx_a,
        "modified:>2022-01-01 ext:md",
        SearchMode::Auto,
        SortOrder::Relevance,
        10,
        None,
    );
    assert_eq!(after_2022.total_matches, 1);
    assert_eq!(after_2022.results[0].name, "recent_notes.md");

    let before_2022 = session.search(
        &idx_a,
        "dm:<2022-01-01 ext:md",
        SearchMode::Auto,
        SortOrder::Relevance,
        10,
        None,
    );
    assert_eq!(before_2022.total_matches, 1);
    assert_eq!(before_2022.results[0].name, "archive_2019.md");

    // Forward-slash path: and trailing-backslash in: queries + multi-term
    let fwd = session.search(
        &idx_a,
        "path:alpha/beta recent",
        SearchMode::Auto,
        SortOrder::Relevance,
        10,
        None,
    );
    assert_eq!(fwd.total_matches, 1);
    assert_eq!(fwd.results[0].name, "recent_notes.md");

    let trailing = session.search(
        &idx_a,
        "in:alpha\\beta\\ archive",
        SearchMode::Auto,
        SortOrder::Relevance,
        10,
        None,
    );
    assert_eq!(trailing.total_matches, 1);
    assert_eq!(trailing.results[0].name, "archive_2019.md");

    // Reusing the SAME SearchSession across a distinct FileIndex must never return stale results!
    let idx_b = FileIndex::from_mft_records(
        'D',
        vec![RawFileRecord {
            file_id: 50,
            parent_id: NTFS_ROOT_RECORD_ID,
            name: "completely_different.txt".to_owned(),
            size: 128,
            mtime_unix_secs: now_secs,
            flags: 0,
        }],
        None,
    );
    let _ = session.search(
        &idx_a,
        "rec",
        SearchMode::Substring,
        SortOrder::Relevance,
        10,
        None,
    );
    let cross = session.search(
        &idx_b,
        "recent",
        SearchMode::Substring,
        SortOrder::Relevance,
        10,
        None,
    );
    assert_eq!(cross.total_matches, 0);
    let hit_b = session.search(
        &idx_b,
        "different",
        SearchMode::Substring,
        SortOrder::Relevance,
        10,
        None,
    );
    assert_eq!(hit_b.total_matches, 1);
    assert_eq!(hit_b.results[0].name, "completely_different.txt");

    // FsMetadataProvider reads live file size & mtime and errors cleanly on missing paths.
    let tmp_dir = TempDirGuard::new("kanso_fs_meta");
    let tmp = tmp_dir.path().join("sample.tmp");
    fs::write(&tmp, b"hello metadata").expect("write tmp");
    let provider = FsMetadataProvider;
    let meta = provider
        .fetch_metadata(tmp.to_str().expect("utf8 path"))
        .expect("fetch live metadata");
    assert_eq!(meta.size, 14);
    assert!(meta.mtime_unix_secs > 0);
    assert!(
        provider
            .fetch_metadata("C:\\kanso_nonexistent_path_xyz_999.bin")
            .is_err()
    );
}

#[test]
fn tombstone_compaction_root_protection_idempotent_usn_and_oom_snapshot_rejection() {
    let mut idx = FileIndex::from_mft_records(
        'C',
        vec![
            RawFileRecord {
                file_id: 200,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "keep.rs".to_owned(),
                size: 512,
                mtime_unix_secs: 1_750_000_000,
                flags: 0,
            },
            RawFileRecord {
                file_id: 201,
                parent_id: NTFS_ROOT_RECORD_ID,
                name: "ephemeral.log".to_owned(),
                size: 256,
                mtime_unix_secs: 1_750_000_000,
                flags: 0,
            },
        ],
        None,
    );

    // Deleting NTFS_ROOT_RECORD_ID must be ignored safely.
    idx.apply_usn_events(
        0,
        &[UsnChangeEvent {
            usn: 1,
            file_id: NTFS_ROOT_RECORD_ID,
            parent_id: NTFS_ROOT_RECORD_ID,
            name: ".".to_owned(),
            is_dir: true,
            flags: 0x01,
            reason: 0x200,
            kind: UsnChangeKind::Delete,
        }],
    );
    assert_eq!(idx.len() - idx.tombstone_count(), 3); // root + 2 files

    // Idempotent USN delete replay: replaying the same delete twice stays consistent.
    let del_ev = UsnChangeEvent {
        usn: 2,
        file_id: 201,
        parent_id: NTFS_ROOT_RECORD_ID,
        name: "ephemeral.log".to_owned(),
        is_dir: false,
        flags: 0,
        reason: 0x200,
        kind: UsnChangeKind::Delete,
    };
    idx.apply_usn_events(0, std::slice::from_ref(&del_ev));
    idx.apply_usn_events(0, std::slice::from_ref(&del_ev));
    assert_eq!(idx.len() - idx.tombstone_count(), 2);
    assert_eq!(idx.tombstone_count(), 1);

    // compact_tombstones() removes dead entries while preserving live records.
    idx.compact_tombstones();
    assert_eq!(idx.tombstone_count(), 0);
    assert_eq!(idx.len(), 2);

    // Crafted 136-byte snapshot header claiming entry_count = u32::MAX must be rejected without OOM.
    let oom_dir = TempDirGuard::new("kanso_oom_snap");
    let oom_path = oom_dir.path().join("oom.bin");
    let mut header = vec![0u8; 136];
    header[0..8].copy_from_slice(b"KANSOIDX");
    header[8..12].copy_from_slice(&3u32.to_le_bytes()); // version
    header[16..20].copy_from_slice(&u32::MAX.to_le_bytes()); // huge entry_count
    fs::write(&oom_path, &header).expect("write crafted header");
    assert!(MmapSnapshotView::open(&oom_path).is_err());
    assert!(load_snapshot_mmap(&oom_path).is_err());
}

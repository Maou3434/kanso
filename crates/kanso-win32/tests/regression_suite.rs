use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

use kanso_win32::mft::{
    apply_usa_fixup, ntfs_filetime_to_unix_secs, parse_data_runlist, parse_mft_record,
};
use kanso_win32::windows::extract_exe_stem_from_lnk_bytes;
use kanso_win32::{
    DirectoryWatcher, ResourceTimer, SystemMetricsSnapshot, SystemTelemetrySampler, WatchEventKind,
    bgra_has_non_black, compute_reserved_work_area, crawl_directory_compact_cancellable,
    crawl_directory_parallel, downsample_rgba_box, enumerate_local_volumes,
    is_shell_flyout_exe_stem, logical_cpu_count, map_vk_to_taskbar_slot, primary_monitor_geometry,
    sample_process_resources,
};

#[test]
fn parallel_crawler_consistency_and_error_handling() {
    let guard = TempDirGuard::new("kanso_crawl_reg");
    let root = guard.path();
    std::fs::create_dir_all(root.join("src").join("nested")).expect("mkdir nested");
    std::fs::create_dir_all(root.join("Docs")).expect("mkdir Docs");

    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("write toml");
    std::fs::write(root.join("src").join("Main_App.rs"), "fn main() {}\n").expect("write rs");
    std::fs::write(root.join("src").join("nested").join("empty.bin"), b"").expect("write empty");
    std::fs::write(root.join("Docs").join("README.md"), "# Demo\n").expect("write md");

    let t1 = crawl_directory_parallel(root, 1).expect("single-thread crawl");
    let t4 = crawl_directory_parallel(root, 4).expect("4-thread crawl");

    let mut names1: Vec<&str> = t1.entries.iter().map(|e| e.name.as_str()).collect();
    let mut names4: Vec<&str> = t4.entries.iter().map(|e| e.name.as_str()).collect();
    names1.sort_unstable();
    names4.sort_unstable();

    assert_eq!(names1, names4);
    assert!(names1.contains(&"Main_App.rs"));
    assert!(names1.contains(&"empty.bin"));
    assert!(names1.contains(&"README.md"));
    assert_eq!(t4.skipped_dirs, 0);

    let missing = root.join("does_not_exist_12345");
    assert!(crawl_directory_parallel(&missing, 2).is_err());
}

#[test]
fn directory_watcher_live_iocp_create_modify_rename_delete() {
    use std::io::Write;

    let guard = TempDirGuard::new("kanso_iocp_reg");
    let root = guard.path();

    let (tx, rx) = mpsc::channel();
    let mut watcher =
        DirectoryWatcher::start(root.to_path_buf(), tx).expect("start DirectoryWatcher");
    std::thread::sleep(Duration::from_millis(60));

    let f1 = root.join("alpha.txt");
    let f2 = root.join("beta.txt");
    let mut events = Vec::new();
    let wait_for =
        |events: &mut Vec<kanso_win32::DirectoryWatchEvent>, kind: WatchEventKind, needle: &str| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                while let Ok(ev) = rx.try_recv() {
                    events.push(ev);
                }
                if events
                    .iter()
                    .any(|e| e.kind == kind && e.rel_path.contains(needle))
                {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            false
        };

    std::fs::write(&f1, b"hello").expect("create file");
    assert!(
        wait_for(&mut events, WatchEventKind::Added, "alpha.txt"),
        "expected Added event for alpha.txt, got {events:?}"
    );

    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&f1)
            .expect("open alpha.txt for modify");
        f.write_all(b" world").expect("append alpha.txt");
        f.sync_all().expect("sync alpha.txt");
    }
    assert!(
        wait_for(&mut events, WatchEventKind::Modified, "alpha.txt"),
        "expected Modified event for alpha.txt, got {events:?}"
    );

    std::fs::rename(&f1, &f2).expect("rename file");
    assert!(
        wait_for(&mut events, WatchEventKind::RenamedOld, "alpha.txt"),
        "expected RenamedOld event for alpha.txt, got {events:?}"
    );
    assert!(
        wait_for(&mut events, WatchEventKind::RenamedNew, "beta.txt"),
        "expected RenamedNew event for beta.txt, got {events:?}"
    );

    std::fs::remove_file(&f2).expect("delete file");
    assert!(
        wait_for(&mut events, WatchEventKind::Removed, "beta.txt"),
        "expected Removed event for beta.txt, got {events:?}"
    );

    watcher.stop();
}

#[test]
fn mft_parsers_edge_cases_and_error_rejection() {
    assert_eq!(ntfs_filetime_to_unix_secs(0), 0);
    assert_eq!(ntfs_filetime_to_unix_secs(10_000_000), 0);
    // 2024-01-01T00:00:00Z = 1_704_067_200 unix secs
    let ft_2024 = (1_704_067_200u64 + 11_644_473_600) * 10_000_000;
    assert_eq!(ntfs_filetime_to_unix_secs(ft_2024), 1_704_067_200);
    assert_eq!(ntfs_filetime_to_unix_secs(u64::MAX), u32::MAX);

    // USA fixup error handling
    let mut small = [0u8; 16];
    assert!(apply_usa_fixup(&mut small, 512).is_err());

    let mut bad_sig = [0u8; 1024];
    assert!(apply_usa_fixup(&mut bad_sig, 512).is_err());

    let mut bad_usa = vec![0u8; 1024];
    bad_usa[0..4].copy_from_slice(b"FILE");
    bad_usa[4..6].copy_from_slice(&48u16.to_le_bytes());
    bad_usa[6..8].copy_from_slice(&3u16.to_le_bytes());
    bad_usa[48..50].copy_from_slice(&0x1234u16.to_le_bytes());
    // Sector tail intentionally does NOT match 0x1234
    assert!(apply_usa_fixup(&mut bad_usa, 512).is_err());

    // Sparse run (offset_len=0) skipped cleanly, followed by physical run, followed by truncated tail
    let runlist = [0x01u8, 0x04, 0x11, 0x05, 0x20, 0x22, 0x10];
    let extents = parse_data_runlist(&runlist);
    assert_eq!(extents, vec![(0x20, 0x05)]);

    // MFT record: IN_USE = 0 must yield no records
    let mut unused = vec![0u8; 1024];
    unused[0..4].copy_from_slice(b"FILE");
    let mut out = Vec::new();
    parse_mft_record(&mut unused, 50, 512, &mut out);
    assert!(out.is_empty());

    // MFT record with both DOS 8.3 and Win32 long name under same parent prefers Win32 long name
    let mut rec = vec![0u8; 1024];
    rec[0..4].copy_from_slice(b"FILE");
    rec[4..6].copy_from_slice(&48u16.to_le_bytes());
    rec[6..8].copy_from_slice(&3u16.to_le_bytes());
    rec[20..22].copy_from_slice(&56u16.to_le_bytes());
    rec[22..24].copy_from_slice(&1u16.to_le_bytes()); // IN_USE file
    let usn = 0x7711u16;
    rec[48..50].copy_from_slice(&usn.to_le_bytes());

    let mut off = 56usize;
    for (ns, name) in [(2u8, "LONGFI~1.TXT"), (1u8, "LongFileName.txt")] {
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let val_len = 66 + utf16.len() * 2;
        let attr_len = ((24 + val_len) + 7) & !7;
        rec[off..off + 4].copy_from_slice(&0x30u32.to_le_bytes());
        rec[off + 4..off + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
        rec[off + 16..off + 20].copy_from_slice(&(val_len as u32).to_le_bytes());
        rec[off + 20..off + 22].copy_from_slice(&24u16.to_le_bytes());
        rec[off + 24..off + 32].copy_from_slice(&5u64.to_le_bytes());
        rec[off + 24 + 64] = utf16.len() as u8;
        rec[off + 24 + 65] = ns;
        for (i, unit) in utf16.iter().enumerate() {
            let p = off + 24 + 66 + i * 2;
            rec[p..p + 2].copy_from_slice(&unit.to_le_bytes());
        }
        off += attr_len;
    }
    rec[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    let bytes_in_use = (off + 8) as u32;
    rec[24..28].copy_from_slice(&bytes_in_use.to_le_bytes());
    rec[510..512].copy_from_slice(&usn.to_le_bytes());
    rec[1022..1024].copy_from_slice(&usn.to_le_bytes());

    parse_mft_record(&mut rec, 77, 512, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].name, "LongFileName.txt");

    let vols = enumerate_local_volumes();
    assert!(!vols.is_empty());
    assert!(vols.iter().all(|v| v.letter.is_ascii_uppercase()));
}

#[test]
fn shell_work_area_and_geometry_invariants() {
    // Non-zero negative multi-monitor origin
    assert_eq!(
        compute_reserved_work_area([-1920, 0, 0, 1080], true, 64),
        [-1920, 0, 0, 1016]
    );
    assert_eq!(
        compute_reserved_work_area([-1920, 0, 0, 1080], false, 64),
        [-1920, 64, 0, 1080]
    );
    // Clamping negative and excessive heights (> height / 3)
    assert_eq!(
        compute_reserved_work_area([0, 0, 1920, 900], true, -50),
        [0, 0, 1920, 900]
    );
    assert_eq!(
        compute_reserved_work_area([0, 0, 1920, 900], true, 700),
        [0, 0, 1920, 600]
    );

    let mon = primary_monitor_geometry();
    assert!(mon.width_px > 0 && mon.height_px > 0);
    assert!(mon.scale >= 1.0);
    assert!(mon.width_pt > 0.0 && mon.height_pt > 0.0);

    assert!(is_shell_flyout_exe_stem("SearchHost"));
    assert!(is_shell_flyout_exe_stem("StartMenuExperienceHost"));
    assert!(is_shell_flyout_exe_stem("ShellExperienceHost"));
    assert!(!is_shell_flyout_exe_stem("kanso-daemon"));
    assert!(!is_shell_flyout_exe_stem("notepad"));
}

#[test]
fn telemetry_hotkeys_icons_backdrop_and_metrics() {
    let def = SystemMetricsSnapshot::deterministic_default();
    assert_eq!(def.format_cpu_ram_short(), "CPU  8% · RAM 54%");
    assert_eq!(def.format_battery(), "⚡86%");

    let discharging = SystemMetricsSnapshot {
        battery_pct: Some(150),
        battery_charging: false,
        ..def.clone()
    };
    assert_eq!(discharging.format_battery(), "100%");

    let ac = SystemMetricsSnapshot {
        battery_pct: None,
        battery_charging: false,
        ..def
    };
    assert_eq!(ac.format_battery(), "AC");

    let mut sampler = SystemTelemetrySampler::new();
    let live = sampler.sample_live();
    assert!((0.0..=100.0).contains(&live.cpu_usage_pct));
    assert!(!live.clock_hm.is_empty());

    // Exhaustive virtual-key slot mapping
    assert_eq!(map_vk_to_taskbar_slot(0x30), Some(9));
    for vk in 0x31u32..=0x39u32 {
        assert_eq!(map_vk_to_taskbar_slot(vk), Some((vk - 0x31) as usize));
    }
    assert_eq!(map_vk_to_taskbar_slot(0x2F), None);
    assert_eq!(map_vk_to_taskbar_slot(0x3A), None);
    assert_eq!(map_vk_to_taskbar_slot(0x41), None);

    // Icon downsampler edge cases & overflow safety (#37)
    assert_eq!(downsample_rgba_box(&[], 0, 0, 2, 2).len(), 16);
    assert!(downsample_rgba_box(&[], u32::MAX, 1, 2, 2).len() == 16);
    assert!(downsample_rgba_box(&[255; 16], 65_536, 65_536, 2, 2).len() == 16);
    assert!(downsample_rgba_box(&[255; 16], 2, 2, u32::MAX, u32::MAX).is_empty());
    let one = [10u8, 20, 30, 255];
    assert_eq!(downsample_rgba_box(&one, 1, 1, 1, 1), one);
    let odd_src = vec![180u8; 5 * 5 * 4];
    assert_eq!(downsample_rgba_box(&odd_src, 5, 5, 2, 2).len(), 16);

    // Work-area extreme i32 bounds safety (#37)
    let extreme = compute_reserved_work_area([0, i32::MIN, 1920, i32::MAX], true, 64);
    assert_eq!(extreme[0], 0);
    assert_eq!(extreme[1], i32::MIN);
    assert_eq!(extreme[3], i32::MAX - 64);

    // .lnk stem extraction
    assert_eq!(extract_exe_stem_from_lnk_bytes(b""), None);
    assert_eq!(extract_exe_stem_from_lnk_bytes(b"C:\\readme.txt"), None);
    assert_eq!(
        extract_exe_stem_from_lnk_bytes(b"\x00C:\\Program Files\\Zen\\zen.exe\x00"),
        Some("zen".to_owned())
    );
    let utf16: Vec<u8> = "C:\\Windows\\System32\\wt.exe"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    assert_eq!(
        extract_exe_stem_from_lnk_bytes(&utf16),
        Some("wt".to_owned())
    );

    // Backdrop non-black check
    assert!(!bgra_has_non_black(&[]));
    assert!(!bgra_has_non_black(&[0, 0, 0, 255]));
    assert!(bgra_has_non_black(&[0, 0, 1, 0]));

    // Process metrics sanity
    let timer = ResourceTimer::start();
    let res = sample_process_resources();
    assert!(res.working_set_bytes > 0);
    assert!(logical_cpu_count() >= 1);
    let m = timer.finish();
    assert!(m.elapsed_ms >= 0.0);
}

#[test]
fn mft_malformed_filename_attr_non_ascii_lnk_and_forward_slash_crawl() {
    // 1. Non-ASCII UTF-16LE .lnk path stem extraction.
    let non_ascii_utf16: Vec<u8> = "C:\\Users\\日本語\\App\\エディタ.exe"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    assert_eq!(
        extract_exe_stem_from_lnk_bytes(&non_ascii_utf16),
        Some("エディタ".to_owned())
    );

    // 2. Malformed MFT record where resident $FILE_NAME has val_len > attr_len (must not panic/OOB).
    let mut rec = vec![0u8; 1024];
    rec[0..4].copy_from_slice(b"FILE");
    rec[4..6].copy_from_slice(&48u16.to_le_bytes()); // USA offset
    rec[6..8].copy_from_slice(&3u16.to_le_bytes()); // USA count (1 header + 2 sectors)
    rec[20..22].copy_from_slice(&56u16.to_le_bytes()); // first attr offset
    rec[22..24].copy_from_slice(&0x0001u16.to_le_bytes()); // IN_USE
    rec[48..50].copy_from_slice(&0x1122u16.to_le_bytes()); // USA seq
    rec[510..512].copy_from_slice(&0x1122u16.to_le_bytes());
    rec[1022..1024].copy_from_slice(&0x1122u16.to_le_bytes());
    // Attribute at offset 56: type = 0x30 ($FILE_NAME), attr_len = 80, non_resident = 0,
    // val_len = 900 (> attr_len!), val_off = 24.
    let a = 56;
    rec[a..a + 4].copy_from_slice(&0x30u32.to_le_bytes());
    rec[a + 4..a + 8].copy_from_slice(&80u32.to_le_bytes());
    rec[a + 8] = 0; // resident
    rec[a + 16..a + 20].copy_from_slice(&900u32.to_le_bytes()); // val_len > attr_len
    rec[a + 20..a + 22].copy_from_slice(&24u16.to_le_bytes());
    rec[a + 80..a + 84].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    let mut parsed_out = Vec::new();
    parse_mft_record(&mut rec, 42, 512, &mut parsed_out);
    assert!(parsed_out.is_empty());

    // 3. Forward-slash crawl + 1-char filename + DirectoryWatcher start/stop/drop cleanly.
    let guard = TempDirGuard::new("kanso_w32_fwd");
    let dir = guard.path();
    std::fs::write(dir.join("a"), b"x").expect("write 1-char file");

    let fwd_str = dir.to_string_lossy().replace('\\', "/");
    let crawled = crawl_directory_parallel(std::path::Path::new(&fwd_str), 2)
        .expect("crawl forward-slash path");
    assert!(crawled.entries.iter().any(|r| r.name == "a"));

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut watcher = DirectoryWatcher::start(dir.to_path_buf(), tx).expect("start watcher");
    watcher.stop();
    drop(watcher);
}

#[test]
fn issue133_compact_crawler_matches_parallel_and_stays_under_80b_per_entry() {
    let guard = TempDirGuard::new("kanso_w32_compact_crawl");
    let root = guard.path();
    for d in 0..8 {
        let sub = root.join(format!("dir_{d:02}"));
        std::fs::create_dir_all(&sub).expect("mkdir sub");
        for f in 0..16 {
            std::fs::write(sub.join(format!("file_{d:02}_{f:02}.rs")), b"fn ok() {}\n")
                .expect("write file");
        }
    }

    let cancel = std::sync::atomic::AtomicBool::new(false);
    let regular = crawl_directory_parallel(root, 2).expect("regular crawl");
    let compact =
        crawl_directory_compact_cancellable(root, 2, &cancel, &[]).expect("compact crawl");

    assert_eq!(compact.entries.len(), regular.entries.len());
    assert_eq!(compact.skipped_dirs, regular.skipped_dirs);

    let mut reg_items: Vec<(String, u64, u16)> = regular
        .entries
        .iter()
        .map(|e| (e.name.clone(), e.size, e.flags))
        .collect();
    let mut cmp_items: Vec<(String, u64, u16)> = compact
        .entries
        .iter()
        .map(|e| (compact.name_at(e).to_owned(), e.size, e.flags))
        .collect();
    reg_items.sort();
    cmp_items.sort();
    assert_eq!(cmp_items, reg_items);

    let bpe = compact.heap_bytes() as f64 / compact.entries.len() as f64;
    assert!(
        bpe < 80.0,
        "compact crawler exceeded 80 B/entry intermediate heap budget: {bpe:.2}"
    );
}

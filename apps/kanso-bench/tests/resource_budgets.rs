use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use kanso_core::RgbaColor;
use kanso_indexer::{
    FileIndex, MmapSnapshotView, SearchMode, SearchSession, SortOrder, save_snapshot,
};
use kanso_taskbar::{load_custom_order_from_paths, sample_taskbar_entries};
use kanso_ui::layout::compute_layout;
use kanso_ui::{Align, TextStyle, UiNode};
use kanso_win32::{ResourceTimer, sample_process_resources};

/// Serializes budget tests so process-wide `private_delta_bytes` measurements are never
/// perturbed by concurrent allocations from sibling tests in the same test binary.
static BUDGET_TEST_LOCK: Mutex<()> = Mutex::new(());
static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII temporary directory guard that deterministically removes `%TEMP%` artifacts even on panic.
struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), seq));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test directory");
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

#[test]
fn indexer_soa_ram_and_snapshot_storage_stay_within_budget() {
    let _guard = BUDGET_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let index = FileIndex::generate_synthetic(25_000);
    let bd = index.memory_breakdown();
    assert_eq!(bd.entry_count, 25_000);
    assert!(
        bd.bytes_per_entry <= 120.0,
        "SoA RAM budget exceeded: {:.2} B/entry > 120.0",
        bd.bytes_per_entry
    );

    let dir = TempDirGuard::new("kanso_budget_snap");
    let snap = dir.path().join("budget.bin");

    let bytes = save_snapshot(&index, &snap).expect("save_snapshot");
    let disk_bpe = bytes as f64 / index.len() as f64;
    assert!(
        disk_bpe <= 110.0,
        "snapshot storage budget exceeded: {:.2} B/entry > 110.0",
        disk_bpe
    );

    let view = MmapSnapshotView::open(&snap).expect("MmapSnapshotView::open");
    assert_eq!(view.entry_count, 25_000);
}

#[test]
fn taskbar_order_storage_footprint_is_compact() {
    let _guard = BUDGET_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDirGuard::new("kanso_budget_order");

    let primary = dir.path().join("taskbar_order.txt");
    let legacy = dir.path().join("legacy.txt");
    let entries = sample_taskbar_entries();
    let payload: String = entries.iter().map(|e| format!("{}\n", e.id)).collect();
    fs::write(&primary, &payload).expect("write order");

    let disk_len = fs::metadata(&primary).expect("metadata").len();
    assert!(
        disk_len < 1024,
        "taskbar_order.txt unexpectedly large: {disk_len} B"
    );

    let loaded = load_custom_order_from_paths(&primary, &legacy);
    assert_eq!(loaded.len(), entries.len());
}

#[test]
fn repeated_layout_and_search_cycles_have_bounded_memory_growth() {
    let _guard = BUDGET_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let index = FileIndex::generate_synthetic(10_000);
    let mut session = SearchSession::new();
    let tree = UiNode::row()
        .size(1920.0, 92.0)
        .justify(Align::SpaceBetween)
        .child(UiNode::row().size(180.0, 52.0).hit_id("left"))
        .child(
            UiNode::row()
                .size(480.0, 52.0)
                .hit_id("center")
                .child(UiNode::label(
                    "Kanso",
                    TextStyle::new(12.0, 600, RgbaColor::rgb(255, 255, 255)),
                )),
        )
        .child(UiNode::row().size(220.0, 52.0).hit_id("right"));

    let timer = ResourceTimer::start();
    for _ in 0..200 {
        let res = compute_layout(&tree, 1920.0, 92.0);
        std::hint::black_box(res.commands.len());
    }
    for _ in 0..100 {
        session.invalidate_cache();
        let rep = session.search(
            &index,
            "config",
            SearchMode::Auto,
            SortOrder::Relevance,
            25,
            None,
        );
        std::hint::black_box(rep.total_matches);
    }
    let m = timer.finish();
    let snap = sample_process_resources();
    assert!(snap.working_set_bytes > 0);
    assert!(
        m.private_delta_bytes < 64 * 1024 * 1024,
        "unexpected Private Bytes growth across layout+search cycles: {} B",
        m.private_delta_bytes
    );
}

#[test]
fn temp_dir_guard_cleans_up_deterministically_on_panic() {
    let leaked_path = std::sync::Arc::new(Mutex::new(PathBuf::new()));
    let leaked_clone = leaked_path.clone();
    let res = std::panic::catch_unwind(move || {
        let dir = TempDirGuard::new("kanso_budget_panic_cleanup");
        fs::write(dir.path().join("artifact.bin"), b"test").expect("write");
        *leaked_clone.lock().unwrap() = dir.path().to_path_buf();
        panic!("simulated failure");
    });
    assert!(res.is_err());
    let p = leaked_path.lock().unwrap();
    assert!(!p.as_os_str().is_empty());
    assert!(!p.exists(), "TempDirGuard must clean up directory on panic");
}

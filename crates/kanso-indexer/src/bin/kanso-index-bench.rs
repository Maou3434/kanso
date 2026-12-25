//! CLI benchmark & CPU/RAM profiler for `kanso-indexer`.
//!
//! Usage examples:
//!   kanso-index-bench --synthetic 1000000
//!   kanso-index-bench --crawl C:\ML_Projects --compare-walk --watch-secs 2
//!   kanso-index-bench --mft C --usn-enum   (requires elevated shell)

use kanso_indexer::{
    FileIndex, IndexerMode, MmapSnapshotView, SearchMode, SearchSession, SortOrder,
    index_directory, index_volume, load_snapshot_mmap, save_snapshot,
};
use kanso_win32::{
    CpuMemMeasurement, DirectoryWatcher, ResourceTimer, is_process_elevated, logical_cpu_count,
    sample_process_resources,
};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

struct Args {
    synthetic: Option<usize>,
    crawl: Option<PathBuf>,
    mft: Option<char>,
    usn_enum: bool,
    compare_walk: bool,
    watch_secs: u64,
    snapshot_path: Option<PathBuf>,
    queries: Vec<String>,
}

fn parse_args() -> Args {
    let mut args = Args {
        synthetic: None,
        crawl: None,
        mft: None,
        usn_enum: false,
        compare_walk: false,
        watch_secs: 0,
        snapshot_path: None,
        queries: Vec::new(),
    };

    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0usize;
    while i < raw.len() {
        match raw[i].as_str() {
            "--synthetic" if i + 1 < raw.len() => {
                args.synthetic = raw[i + 1].parse().ok();
                i += 2;
            }
            "--crawl" if i + 1 < raw.len() => {
                args.crawl = Some(PathBuf::from(&raw[i + 1]));
                i += 2;
            }
            "--mft" if i + 1 < raw.len() => {
                args.mft = raw[i + 1].chars().next();
                i += 2;
            }
            "--usn-enum" => {
                args.usn_enum = true;
                i += 1;
            }
            "--compare-walk" => {
                args.compare_walk = true;
                i += 1;
            }
            "--watch-secs" if i + 1 < raw.len() => {
                args.watch_secs = raw[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--snapshot" if i + 1 < raw.len() => {
                args.snapshot_path = Some(PathBuf::from(&raw[i + 1]));
                i += 2;
            }
            "--query" if i + 1 < raw.len() => {
                args.queries.push(raw[i + 1].clone());
                i += 2;
            }
            "--help" | "-h" => {
                println!(
                    "kanso-index-bench [--synthetic N] [--crawl PATH] [--mft DRIVE] [--usn-enum] [--compare-walk] [--watch-secs S] [--snapshot PATH] [--query Q]"
                );
                std::process::exit(0);
            }
            other => {
                eprintln!("Unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }

    if args.synthetic.is_none() && args.crawl.is_none() && args.mft.is_none() {
        args.synthetic = Some(1_000_000);
    }
    args
}

#[inline]
fn mb(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

#[inline]
fn mb_i64(bytes: i64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn print_cpu_mem(label: &str, m: CpuMemMeasurement, entries: Option<usize>) {
    let throughput = entries
        .map(|n| {
            format!(
                " | {:>10.0} files/s",
                n as f64 / (m.elapsed_ms / 1000.0).max(1e-6)
            )
        })
        .unwrap_or_default();
    println!(
        "  {label:<28} wall={:>8.2} ms{throughput} | cpu={:>7.2} ms (1-core {:>5.1}%, host {:>4.1}%) | RSS={:>6.2} MB (delta {:>+6.2} MB, peak {:>6.2} MB, priv {:>6.2} MB)",
        m.elapsed_ms,
        m.cpu_time_ms,
        m.cpu_pct_single_core,
        m.cpu_pct_machine,
        mb(m.rss_after_bytes as usize),
        mb_i64(m.rss_delta_bytes),
        mb(m.peak_rss_bytes as usize),
        mb(m.private_after_bytes as usize),
    );
}

fn print_memory_breakdown(index: &FileIndex) {
    let bd = index.memory_breakdown();
    println!("\n[SoA RAM Breakdown]");
    println!(
        "  Entries: {} (dirs: {}) | Bytes/entry: {:.2} B",
        bd.entry_count, bd.dir_count, bd.bytes_per_entry
    );
    println!(
        "  Hot (lower_slab + spans + 64b_sigs): {:>7.2} MB",
        mb(bd.hot_bytes)
    );
    println!(
        "  Cold (parents + sizes + mtimes + flags): {:>7.2} MB",
        mb(bd.cold_bytes)
    );
    println!(
        "  Sparse orig-case names:              {:>7.2} MB",
        mb(bd.orig_bytes)
    );
    println!(
        "  Lookup tables (exts + mft_map):      {:>7.2} MB",
        mb(bd.lookup_bytes)
    );
    println!(
        "  TOTAL SoA footprint:                 {:>7.2} MB",
        mb(bd.total_bytes)
    );
}

fn naive_read_dir_walk(root: &Path) -> usize {
    let mut stack = vec![root.to_path_buf()];
    let mut count = 1usize;
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            count += 1;
            if let Ok(ft) = entry.file_type() {
                if ft.is_dir() && !ft.is_symlink() {
                    stack.push(entry.path());
                }
            }
        }
    }
    count
}

fn run_query_suite(index: &FileIndex, custom_queries: &[String], is_synthetic: bool) {
    let mut session = SearchSession::new();
    let default_queries: Vec<(&str, SearchMode)> = if is_synthetic {
        vec![
            ("config", SearchMode::Auto),
            ("config ext:rs", SearchMode::Auto),
            ("size:>10mb !log", SearchMode::Auto),
            ("path:ML_Projects ext:toml", SearchMode::Auto),
            ("compositor_10", SearchMode::Auto),
            ("~lpptsk", SearchMode::Auto),
        ]
    } else {
        vec![
            ("cargo", SearchMode::Auto),
            ("lib ext:rs", SearchMode::Auto),
            ("size:>1mb", SearchMode::Auto),
            ("type:dir src", SearchMode::Auto),
            ("~lpptsk", SearchMode::Auto),
        ]
    };

    let queries: Vec<(String, SearchMode)> = if custom_queries.is_empty() {
        default_queries
            .into_iter()
            .map(|(q, m)| (q.to_owned(), m))
            .collect()
    } else {
        custom_queries
            .iter()
            .map(|q| (q.clone(), SearchMode::Auto))
            .collect()
    };

    println!("\n[Query Latency, AVX2 Selectivity & CPU Burst Benchmarks]");
    for (q, mode) in &queries {
        session.invalidate_cache();
        let cold = session.search(index, q, *mode, SortOrder::Relevance, 50, None);
        let pass_pct = if cold.scanned_candidates > 0 {
            (cold.sig_passed as f64 / cold.scanned_candidates as f64) * 100.0
        } else {
            100.0
        };

        let mut samples_us = Vec::with_capacity(30);
        let burst_timer = ResourceTimer::start();
        for _ in 0..30 {
            session.invalidate_cache();
            let rep = session.search(index, q, *mode, SortOrder::Relevance, 50, None);
            samples_us.push(rep.elapsed_us);
        }
        let burst_m = burst_timer.finish();
        samples_us.sort_unstable();
        let p50_us = samples_us[samples_us.len() / 2];
        let min_us = samples_us[0];

        println!(
            "  query={:<26} hits={:>7} | sig_pass={:>5.2}% | cold={:>6.2} ms | p50={:>6.2} ms (min {:>6.2} ms) | 30x cpu={:>5.1}% host",
            format!("\"{q}\""),
            cold.total_matches,
            pass_pct,
            cold.elapsed_us as f64 / 1000.0,
            p50_us as f64 / 1000.0,
            min_us as f64 / 1000.0,
            burst_m.cpu_pct_machine,
        );
    }

    println!("\n[Incremental Keystroke Prefix-Cache Curve]");
    session.invalidate_cache();
    let curve = if is_synthetic {
        ["c", "co", "con", "conf", "confi", "config"]
    } else {
        ["c", "ca", "car", "carg", "cargo", "cargo."]
    };
    for prefix in curve {
        let rep = session.search(
            index,
            prefix,
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            None,
        );
        println!(
            "  keystroke={:<10} cached={:<5} scanned={:>7} hits={:>7} elapsed={:>7.3} ms ({:>5} us)",
            format!("\"{prefix}\""),
            rep.used_prefix_cache,
            rep.scanned_candidates,
            rep.total_matches,
            rep.elapsed_us as f64 / 1000.0,
            rep.elapsed_us,
        );
    }
}

fn run_persistence_bench(index: &FileIndex, path: &Path) {
    println!("\n[Streaming blake3 Snapshot Persistence]");
    let save_t = ResourceTimer::start();
    let bytes = save_snapshot(index, path).expect("save_snapshot failed");
    let save_m = save_t.finish();
    println!(
        "  Snapshot file: {} ({:.2} MB)",
        path.display(),
        mb(bytes as usize)
    );
    print_cpu_mem("save_snapshot", save_m, Some(index.len()));

    let view_t = ResourceTimer::start();
    let view = MmapSnapshotView::open(path).expect("MmapSnapshotView::open failed");
    let view_m = view_t.finish();
    assert_eq!(view.entry_count, index.len());
    print_cpu_mem("snapshot verified open", view_m, None);

    let load_t = ResourceTimer::start();
    let loaded = load_snapshot_mmap(path).expect("load_snapshot_mmap failed");
    let load_m = load_t.finish();
    assert_eq!(loaded.len(), index.len());
    print_cpu_mem("streaming+blake3 hydrate", load_m, Some(loaded.len()));
}

fn main() {
    let args = parse_args();
    println!(
        "=== Kanso File Indexer Benchmark (CPUs: {}, Elevated: {}) ===",
        logical_cpu_count(),
        is_process_elevated()
    );
    let base_res = sample_process_resources();
    println!(
        "Baseline Process RSS: {:.2} MB | Private: {:.2} MB",
        mb(base_res.working_set_bytes as usize),
        mb(base_res.private_bytes as usize)
    );

    let mut is_synthetic = false;
    let index = if let Some(drive) = args.mft {
        if !is_process_elevated() {
            eprintln!(
                "Note: --mft {drive} requires an Administrator shell for raw \\\\.\\{drive}: volume reads; attempting anyway..."
            );
        }
        if args.usn_enum {
            let t_usn = ResourceTimer::start();
            match index_volume(drive, IndexerMode::UsnEnum) {
                Ok((usn_idx, info)) => {
                    let m = t_usn.finish();
                    println!("\n[Ingestion: {}]", info.backend_used);
                    print_cpu_mem("FSCTL_ENUM_USN_DATA", m, Some(usn_idx.len()));
                }
                Err(e) => eprintln!("FSCTL_ENUM_USN_DATA failed: {e}"),
            }
        }
        let t_mft = ResourceTimer::start();
        let (idx, info) = index_volume(drive, IndexerMode::RawMft).unwrap_or_else(|e| {
            eprintln!("Raw MFT scan failed: {e}");
            std::process::exit(1);
        });
        let m = t_mft.finish();
        println!("\n[Ingestion: {}]", info.backend_used);
        print_cpu_mem("Raw $MFT stream + SoA", m, Some(idx.len()));
        idx
    } else if let Some(ref root) = args.crawl {
        if args.compare_walk {
            let t_naive = ResourceTimer::start();
            let naive_count = naive_read_dir_walk(root);
            let m_naive = t_naive.finish();
            println!("\n[Baseline vs Parallel Crawler: {}]", root.display());
            print_cpu_mem("Naive std::fs::read_dir", m_naive, Some(naive_count));
        } else {
            println!("\n[Parallel Directory Crawler: {}]", root.display());
        }
        let t_crawl = ResourceTimer::start();
        let (idx, info) = index_directory(root, None).unwrap_or_else(|e| {
            eprintln!("Crawl failed: {e}");
            std::process::exit(1);
        });
        let m_crawl = t_crawl.finish();
        print_cpu_mem(info.backend_used, m_crawl, Some(idx.len()));
        println!("  Skipped/inaccessible dirs: {}", info.skipped_dirs);
        idx
    } else {
        let count = args.synthetic.unwrap_or(1_000_000);
        is_synthetic = true;
        println!("\n[Synthetic Windows Tree Generation: {count} entries]");
        let t_gen = ResourceTimer::start();
        let idx = FileIndex::generate_synthetic(count);
        let m_gen = t_gen.finish();
        print_cpu_mem("generate_synthetic + SoA", m_gen, Some(idx.len()));
        idx
    };

    print_memory_breakdown(&index);
    run_query_suite(&index, &args.queries, is_synthetic);

    let snap_path = args.snapshot_path.unwrap_or_else(|| {
        std::env::temp_dir()
            .join("kanso_index_bench")
            .join("bench_snapshot.bin")
    });
    let cleanup_snap = snap_path
        .parent()
        .map(|p| p.ends_with("kanso_index_bench"))
        .unwrap_or(false);
    run_persistence_bench(&index, &snap_path);
    if cleanup_snap {
        let _ = std::fs::remove_file(&snap_path);
        if let Some(p) = snap_path.parent() {
            let _ = std::fs::remove_dir(p);
        }
    }

    if args.watch_secs > 0 {
        if let Some(ref root) = args.crawl {
            println!(
                "\n[Live IOCP Watcher Idle CPU/RAM ({} s): {}]",
                args.watch_secs,
                root.display()
            );
            let (tx, rx) = mpsc::channel();
            let mut watcher = DirectoryWatcher::start(root.clone(), tx).expect("watcher failed");
            let idle_t = ResourceTimer::start();
            let until = Instant::now() + Duration::from_secs(args.watch_secs);
            let mut events = 0usize;
            while Instant::now() < until {
                std::thread::sleep(Duration::from_millis(100));
                while rx.try_recv().is_ok() {
                    events += 1;
                }
            }
            let idle_m = idle_t.finish();
            watcher.stop();
            print_cpu_mem(&format!("IOCP watcher ({events} ev)"), idle_m, None);
        }
    }
}

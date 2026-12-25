//! Comprehensive CPU, RAM, Storage & Latency benchmark suite for **Kanso**.
//!
//! Measures:
//! - CPU & Latency: UI layout/hit-testing, damped spring physics, taskbar entry merging,
//!   icon downsampling, D3D11/Direct2D/HLSL Liquid Glass rendering, parallel FS crawling,
//!   AVX2 indexer queries, and incremental keystroke prefix caching.
//! - RAM: Process baseline RSS/Private Bytes, GPU/DirectComposition overlay & Studio
//!   allocation/reclamation, SoA index byte breakdown, and idle IOCP watcher footprint.
//! - Storage: `FILE_SHARE_READ` streaming `blake3` snapshot size & throughput, `taskbar_order.txt` disk size,
//!   and release binary sizes on disk.
//! - Resource Budgets (`--check-budgets`): deterministic pass/fail regression gates.
//! - JSON Report Schema (`--json PATH`): versioned typed structs serialized via `serde_json`
//!   (`schema_version = 3`; includes `environment` metadata, `LatencyStats` with warm-up/samples/
//!   p50/p95/p99/stddev, `process_standard_table`, and a reproducible `real_fs_workload` crawl+query
//!   benchmark. GPU metrics emit `null` when `--skip-gpu` is set, and missing release binaries emit
//!   `null` in `storage.release_binaries_bytes`).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use kanso_core::RgbaColor;
use kanso_indexer::{
    FileIndex, MmapSnapshotView, SearchMode, SearchSession, SortOrder, index_directory,
    load_snapshot_mmap, save_snapshot,
};
use kanso_taskbar::{
    BarTheme, ReplacementTaskbarConfig, TaskbarEntry, apply_custom_order,
    load_custom_order_from_paths, merge_taskbar_entries, sample_taskbar_entries,
};
use kanso_ui::layout::compute_layout;
use kanso_ui::renderer::{D2dOverlayRenderer, SharedGpuContext};
use kanso_ui::window::{AppWindow, OverlayWindow};
use kanso_ui::{Align, GlassAppearance, Insets, Spring, TextStyle, UiNode};
use kanso_win32::{
    CpuMemMeasurement, DEFAULT_WATCHER_BUFFER_BYTES, DesktopWindow, MultiDirectoryWatcher,
    PinnedShortcut, ResourceTimer, crawl_directory_compact_cancellable, downsample_rgba_box,
    is_process_elevated, logical_cpu_count, sample_process_resources, trim_process_working_set,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BenchMode {
    Quick,
    Standard,
    Full,
}

impl BenchMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Standard => "standard",
            Self::Full => "full",
        }
    }

    fn index_entries(self) -> usize {
        match self {
            Self::Quick => 50_000,
            Self::Standard => 250_000,
            Self::Full => 1_000_000,
        }
    }

    fn gpu_frames(self) -> usize {
        match self {
            Self::Quick => 20,
            Self::Standard => 60,
            Self::Full => 120,
        }
    }

    fn watch_ms(self) -> u64 {
        match self {
            Self::Quick => 500,
            Self::Standard => 1000,
            Self::Full => 2000,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CliArgs {
    mode: BenchMode,
    json_path: Option<PathBuf>,
    check_budgets: bool,
    release_dir: PathBuf,
    skip_gpu: bool,
}

fn default_release_dir_from(cargo_target_dir: Option<&std::ffi::OsStr>) -> PathBuf {
    match cargo_target_dir {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("release"),
        _ => PathBuf::from("target").join("release"),
    }
}

fn daemon_exe_size_budget(daemon_bytes: Option<u64>, check_budgets: bool) -> Option<BudgetCheck> {
    match daemon_bytes {
        Some(bytes) => {
            let daemon_mb = mb(bytes);
            Some(BudgetCheck {
                name: "kanso_daemon_release_exe_mb",
                actual: daemon_mb,
                limit: 5.0,
                unit: "MB",
                passed: daemon_mb <= 5.0,
            })
        }
        None if check_budgets => Some(BudgetCheck {
            name: "kanso_daemon_release_exe_mb",
            actual: -1.0,
            limit: 5.0,
            unit: "MB (missing)",
            passed: false,
        }),
        None => None,
    }
}

fn parse_args_from<'a>(raw_iter: impl IntoIterator<Item = &'a str>) -> Result<CliArgs, String> {
    let mut args = CliArgs {
        mode: BenchMode::Standard,
        json_path: None,
        check_budgets: false,
        release_dir: default_release_dir_from(std::env::var_os("CARGO_TARGET_DIR").as_deref()),
        skip_gpu: false,
    };

    let raw: Vec<&str> = raw_iter.into_iter().collect();
    let mut i = 0usize;
    while i < raw.len() {
        match raw[i] {
            "--quick" => {
                args.mode = BenchMode::Quick;
                i += 1;
            }
            "--standard" => {
                args.mode = BenchMode::Standard;
                i += 1;
            }
            "--full" => {
                args.mode = BenchMode::Full;
                i += 1;
            }
            "--check-budgets" => {
                args.check_budgets = true;
                i += 1;
            }
            "--skip-gpu" => {
                args.skip_gpu = true;
                i += 1;
            }
            "--json" => {
                if i + 1 >= raw.len() {
                    return Err("Missing value for --json".to_owned());
                }
                args.json_path = Some(PathBuf::from(raw[i + 1]));
                i += 2;
            }
            "--release-dir" => {
                if i + 1 >= raw.len() {
                    return Err("Missing value for --release-dir".to_owned());
                }
                args.release_dir = PathBuf::from(raw[i + 1]);
                i += 2;
            }
            other => {
                return Err(format!("Unknown argument: {other}"));
            }
        }
    }
    Ok(args)
}

fn parse_args() -> CliArgs {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "kanso-bench [--quick|--standard|--full] [--json PATH] [--check-budgets] [--release-dir PATH] [--skip-gpu]"
        );
        std::process::exit(0);
    }
    match parse_args_from(raw.iter().map(String::as_str)) {
        Ok(args) => args,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    }
}

#[inline]
fn mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

#[inline]
fn mb_i64(bytes: i64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn percentile_us(sorted_us: &[f64], pct: f64) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_us.len() - 1) as f64) * pct).round() as usize;
    sorted_us[idx.min(sorted_us.len() - 1)]
}

fn median_f64(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) * 0.5
    }
}

fn compute_latency_stats(samples_us: &[f64], warmup: usize) -> LatencyStats {
    if samples_us.is_empty() {
        return LatencyStats {
            warmup,
            samples: 0,
            p50_us: 0.0,
            p95_us: 0.0,
            p99_us: 0.0,
            stddev_us: 0.0,
        };
    }
    let mut sorted = samples_us.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len() as f64;
    let mean = sorted.iter().sum::<f64>() / n;
    let variance = sorted
        .iter()
        .map(|v| {
            let d = *v - mean;
            d * d
        })
        .sum::<f64>()
        / n;
    LatencyStats {
        warmup,
        samples: sorted.len(),
        p50_us: percentile_us(&sorted, 0.50),
        p95_us: percentile_us(&sorted, 0.95),
        p99_us: percentile_us(&sorted, 0.99),
        stddev_us: variance.sqrt(),
    }
}

fn create_real_fs_fixture(
    root: &std::path::Path,
    top_dirs: usize,
    sub_dirs: usize,
    files_per: usize,
) {
    const EXTS: [&str; 8] = ["rs", "toml", "md", "json", "png", "log", "txt", "cfg"];
    const STEMS: [&str; 6] = ["config", "module", "window", "shader", "cache", "helper"];
    for d in 0..top_dirs {
        for s in 0..sub_dirs {
            let dir = root.join(format!("pkg_{d:02}")).join(format!("sub_{s:02}"));
            fs::create_dir_all(&dir).expect("create real-fs fixture dir");
            for f in 0..files_per {
                let stem = STEMS[(d + s + f) % STEMS.len()];
                let ext = EXTS[(d * 3 + s * 5 + f) % EXTS.len()];
                let name = format!("{stem}_{d:02}_{s:02}_{f:02}.{ext}");
                fs::write(dir.join(name), b"// kanso benchmark fixture\n")
                    .expect("write real-fs fixture file");
            }
        }
    }
}

fn print_cpu_mem(label: &str, m: CpuMemMeasurement) {
    println!(
        "  {label:<32} wall={:>7.2} ms | cpu={:>7.2} ms (1-core {:>5.1}%, host {:>4.1}%) | RSS={:>6.2} MB (priv {:>6.2} MB, dPriv {:>+6.2} MB)",
        m.elapsed_ms,
        m.cpu_time_ms,
        m.cpu_pct_single_core,
        m.cpu_pct_machine,
        mb(m.rss_after_bytes),
        mb(m.private_after_bytes),
        mb_i64(m.private_delta_bytes),
    );
}

fn build_bench_taskbar_tree(entries: &[TaskbarEntry], width_pt: f32, height_pt: f32) -> UiNode {
    let pal = BarTheme::ObsidianGlass.palette();
    let glass = GlassAppearance {
        blur_sigma_pt: 5.5,
        bevel_pt: 11.0,
        refraction: 0.45,
        dispersion: 0.23,
        vibrancy: 1.45,
        is_dark: true,
        tint: pal.glass_tint.with_alpha(0.14),
        specular_rim: RgbaColor::rgb(255, 255, 255).with_alpha(0.62),
        border: pal.border,
        border_width: 0.75,
        shadow_alpha: 0.38,
    };

    let left = UiNode::row()
        .h(52.0)
        .pad(Insets::xy(10.0, 0.0))
        .gap(6.0)
        .radius(17.0)
        .glass(glass)
        .align_items(Align::Center)
        .child(
            UiNode::row()
                .size(32.0, 32.0)
                .radius(9.0)
                .hit_id("btn-win-start"),
        )
        .child(
            UiNode::row()
                .h(32.0)
                .pad(Insets::xy(10.0, 0.0))
                .radius(9.0)
                .fill(pal.chip_bg)
                .hit_id("btn-win-search")
                .child(UiNode::label(
                    "Search",
                    TextStyle::new(11.0, 500, pal.text_muted),
                )),
        );

    let mut center = UiNode::row()
        .h(52.0)
        .pad(Insets::xy(8.0, 0.0))
        .gap(6.0)
        .radius(17.0)
        .glass(glass)
        .align_items(Align::Center);
    for (idx, e) in entries.iter().take(15).enumerate() {
        center = center.child(
            UiNode::col()
                .size(42.0, 42.0)
                .radius(11.0)
                .align_items(Align::Center)
                .justify(Align::Center)
                .hit_id(format!("entry:{}", e.id))
                .child(
                    UiNode::icon(format!("bench-icon-{}", idx % 15), 28.0)
                        .radius(6.0)
                        .with_fallback_badge("A", RgbaColor::rgb(52, 92, 148)),
                ),
        );
    }

    let right = UiNode::row()
        .h(52.0)
        .pad(Insets::xy(12.0, 0.0))
        .gap(8.0)
        .radius(17.0)
        .glass(glass)
        .align_items(Align::Center)
        .child(UiNode::label(
            "CPU 12% · RAM 48%",
            TextStyle::new(10.5, 500, pal.text_muted).tabular(),
        ))
        .child(UiNode::label(
            "14:48",
            TextStyle::new(12.0, 600, pal.text).tabular(),
        ))
        .child(
            UiNode::row()
                .size(28.0, 28.0)
                .radius(8.0)
                .hit_id("btn-open-settings"),
        );

    UiNode::col()
        .size(width_pt, height_pt)
        .pad(Insets::xy(10.0, 10.0))
        .justify(Align::End)
        .child(
            UiNode::row()
                .w(width_pt - 20.0)
                .justify(Align::SpaceBetween)
                .align_items(Align::Center)
                .child(left)
                .child(center)
                .child(right),
        )
}

fn build_bench_studio_tree(tab_idx: usize, width_pt: f32, height_pt: f32) -> UiNode {
    let mut nav = UiNode::col().w(220.0).gap(6.0).pad(Insets::all(12.0));
    for i in 0..6 {
        nav = nav.child(
            UiNode::row()
                .h(34.0)
                .pad(Insets::xy(10.0, 0.0))
                .radius(8.0)
                .fill(if i == tab_idx {
                    RgbaColor::new(255, 255, 255, 28)
                } else {
                    RgbaColor::new(0, 0, 0, 0)
                })
                .hit_id(format!("nav-{i}"))
                .child(UiNode::label(
                    format!("Section {i}"),
                    TextStyle::new(12.0, 600, RgbaColor::rgb(244, 247, 255)),
                )),
        );
    }

    let mut content = UiNode::col().grow(1.0).gap(10.0).pad(Insets::all(16.0));
    for row in 0..8 {
        content = content.child(
            UiNode::row()
                .h(48.0)
                .pad(Insets::xy(12.0, 0.0))
                .justify(Align::SpaceBetween)
                .align_items(Align::Center)
                .radius(10.0)
                .fill(RgbaColor::new(255, 255, 255, 14))
                .child(UiNode::label(
                    format!("Control Row {row}"),
                    TextStyle::new(12.0, 500, RgbaColor::rgb(235, 240, 250)),
                ))
                .child(
                    UiNode::row()
                        .size(96.0, 26.0)
                        .radius(8.0)
                        .hit_id(format!("ctl-{row}")),
                ),
        );
    }

    UiNode::row()
        .size(width_pt, height_pt)
        .fill(RgbaColor::rgb(16, 18, 24))
        .child(nav)
        .child(content)
}

const REPORT_SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct ProcessStandardRow {
    subsystem: String,
    private_mb: Option<f64>,
    working_set_mb: Option<f64>,
    metric: String,
    budget: String,
    status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct EnvironmentInfo {
    os: String,
    arch: String,
    logical_cpus: usize,
    elevated: bool,
    profile: String,
    gpu_adapter: Option<String>,
    gpu_backend: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct LatencyStats {
    warmup: usize,
    samples: usize,
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    stddev_us: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct RealFsWorkloadReport {
    fixture_entries: usize,
    fixture_dirs: usize,
    fixture_crawl_ms: f64,
    fixture_query_config_rs: LatencyStats,
    workspace_crawl_entries: usize,
    workspace_crawl_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct BenchReport {
    schema_version: u32,
    mode: String,
    profile: String,
    logical_cpus: usize,
    elevated: bool,
    environment: EnvironmentInfo,
    baseline_rss_mb: f64,
    baseline_private_mb: f64,
    cpu_and_latency: CpuAndLatencyReport,
    ram: RamReport,
    real_fs_workload: RealFsWorkloadReport,
    storage: StorageReport,
    budgets_all_passed: bool,
    budgets: Vec<BudgetCheckReport>,
    process_standard_table: Vec<ProcessStandardRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct CpuAndLatencyReport {
    taskbar_layout_p50_us: f64,
    taskbar_layout_p95_us: f64,
    taskbar_layout_stats: LatencyStats,
    studio_layout_p50_us: f64,
    studio_layout_stats: LatencyStats,
    spring_10k_wall_ms: f64,
    gpu_frame_p50_ms: Option<f64>,
    gpu_frame_stats: Option<LatencyStats>,
    indexer_query_config_ext_rs_p50_ms: f64,
    indexer_query_stats: LatencyStats,
    iocp_watcher_idle_host_cpu_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct RamReport {
    gpu_has_liquid_glass: Option<bool>,
    gpu_overlay_private_delta_mb: Option<f64>,
    gpu_shared_extra_window_delta_mb: Option<f64>,
    gpu_after_trim_private_mb: Option<f64>,
    gpu_studio_private_delta_mb: Option<f64>,
    gpu_studio_reclaimed_mb: Option<f64>,
    studio_post_drop_residual_mb: Option<f64>,
    soa_entries: usize,
    soa_total_mb: f64,
    soa_bytes_per_entry: f64,
    soa_spare_capacity_ratio: f64,
    snapshot_hydrate_peak_delta_mb: f64,
    snapshot_hydrate_peak_ratio: f64,
    crawl_intermediate_bytes_per_entry: f64,
    multi_watcher_private_delta_mb: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct StorageReport {
    snapshot_bytes: u64,
    snapshot_disk_bytes_per_entry: f64,
    snapshot_save_ms: f64,
    mmap_open_ms: f64,
    mmap_hydrate_ms: f64,
    taskbar_order_bytes: u64,
    release_binaries_bytes: BTreeMap<String, Option<u64>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct BudgetCheckReport {
    name: String,
    actual: f64,
    limit: f64,
    unit: String,
    passed: bool,
}

fn serialize_report_json(report: &BenchReport) -> Result<String, serde_json::Error> {
    let mut json = serde_json::to_string_pretty(report)?;
    json.push('\n');
    Ok(json)
}

struct BudgetCheck {
    name: &'static str,
    actual: f64,
    limit: f64,
    unit: &'static str,
    passed: bool,
}

fn main() {
    let args = parse_args();
    let is_debug = cfg!(debug_assertions);
    let cpus = logical_cpu_count();
    let elevated = is_process_elevated();
    let base_res = sample_process_resources();

    println!(
        "=== Kanso Comprehensive Benchmark Suite (mode={}, profile={}, CPUs={}, elevated={}) ===",
        args.mode.as_str(),
        if is_debug { "debug" } else { "release" },
        cpus,
        elevated
    );
    println!(
        "Baseline RSS: {:.2} MB | Peak RSS: {:.2} MB | Private Bytes: {:.2} MB",
        mb(base_res.working_set_bytes),
        mb(base_res.peak_working_set_bytes),
        mb(base_res.private_bytes),
    );

    // -------------------------------------------------------------------------
    // 1. CPU & UI Engine Benchmarks
    // -------------------------------------------------------------------------
    println!("\n[1/5 CPU & UI Engine Benchmarks]");
    let entries_15: Vec<TaskbarEntry> = {
        let mut base = sample_taskbar_entries();
        while base.len() < 15 {
            let n = base.len();
            let mut extra = base[n % 4].clone();
            extra.id = format!("extra-{n}");
            extra.label = format!("App{n}");
            base.push(extra);
        }
        base
    };
    let cfg = ReplacementTaskbarConfig::default();
    let canvas_h = cfg.canvas_height_pt();
    let bar_tree = build_bench_taskbar_tree(&entries_15, 1920.0, canvas_h);

    let layout_warmup = 20usize;
    for _ in 0..layout_warmup {
        let res = compute_layout(&bar_tree, 1920.0, canvas_h);
        std::hint::black_box(&res.commands);
    }
    let layout_iters = 200usize;
    let mut layout_samples_us = Vec::with_capacity(layout_iters);
    let t_layout = ResourceTimer::start();
    for _ in 0..layout_iters {
        let t0 = Instant::now();
        let res = compute_layout(&bar_tree, 1920.0, canvas_h);
        let _ = res.hit_test(960.0, canvas_h - 24.0);
        std::hint::black_box(&res.commands);
        layout_samples_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    let m_layout = t_layout.finish();
    let taskbar_layout_stats = compute_latency_stats(&layout_samples_us, layout_warmup);
    let taskbar_layout_p50_us = taskbar_layout_stats.p50_us;
    let taskbar_layout_p95_us = taskbar_layout_stats.p95_us;
    println!(
        "  taskbar_layout (15 apps w{layout_warmup}+x{layout_iters}) p50={:.1} us | p95={:.1} us | p99={:.1} us | sd={:.1} us | cpu={:.2} ms",
        taskbar_layout_stats.p50_us,
        taskbar_layout_stats.p95_us,
        taskbar_layout_stats.p99_us,
        taskbar_layout_stats.stddev_us,
        m_layout.cpu_time_ms
    );

    let studio_warmup = 10usize;
    for i in 0..studio_warmup {
        let tree = build_bench_studio_tree(i % 6, 940.0, 640.0);
        let res = compute_layout(&tree, 940.0, 640.0);
        std::hint::black_box(&res.commands);
    }
    let studio_iters = 100usize;
    let mut studio_samples_us = Vec::with_capacity(studio_iters);
    let t_studio_lay = ResourceTimer::start();
    for i in 0..studio_iters {
        let tree = build_bench_studio_tree(i % 6, 940.0, 640.0);
        let t0 = Instant::now();
        let res = compute_layout(&tree, 940.0, 640.0);
        std::hint::black_box(&res.commands);
        studio_samples_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    let m_studio_lay = t_studio_lay.finish();
    let studio_layout_stats = compute_latency_stats(&studio_samples_us, studio_warmup);
    let studio_layout_p50_us = studio_layout_stats.p50_us;
    println!(
        "  studio_layout (940x640 w{studio_warmup}+x{studio_iters})  p50={:.1} us | p95={:.1} us | p99={:.1} us | sd={:.1} us | cpu={:.2} ms",
        studio_layout_stats.p50_us,
        studio_layout_stats.p95_us,
        studio_layout_stats.p99_us,
        studio_layout_stats.stddev_us,
        m_studio_lay.cpu_time_ms
    );

    // Spring animation 10,000 steps (1 warmup + 5 timed passes; report median)
    let mut spring_runs_ms = Vec::with_capacity(5);
    let mut last_spring_cpu_ms = 0.0;
    for pass in 0..6 {
        let t_spring = ResourceTimer::start();
        let mut spring = Spring::snappy(0.0);
        for i in 0..10_000u32 {
            if i % 100 == 0 {
                spring.set_target(if (i / 100) % 2 == 0 { 1.0 } else { 0.0 });
            }
            spring.step(1.0 / 120.0);
        }
        std::hint::black_box(spring.value);
        let m_spring = t_spring.finish();
        if pass > 0 {
            spring_runs_ms.push(m_spring.elapsed_ms);
            last_spring_cpu_ms = m_spring.cpu_time_ms;
        }
    }
    let spring_10k_wall_ms = median_f64(&spring_runs_ms);
    println!(
        "  spring_physics (10k w1+x5 med)   wall={:.3} ms ({:.1} ns/step) | cpu={:.2} ms",
        spring_10k_wall_ms,
        (spring_10k_wall_ms * 1_000_000.0) / 10_000.0,
        last_spring_cpu_ms
    );

    // Taskbar merge + custom order
    let bench_pins: Vec<PinnedShortcut> = (0..20)
        .map(|i| PinnedShortcut {
            name: format!("PinnedApp{i}"),
            lnk_path: format!("C:\\Pins\\app_{i}.lnk"),
            target_exe_stem: Some(format!("app_{i}")),
            app_id: None,
        })
        .collect();
    let bench_wins: Vec<DesktopWindow> = (0..50)
        .map(|i| DesktopWindow {
            hwnd: 100 + i as isize,
            pid: 2000 + i as u32,
            title: format!("Window {i}"),
            exe_path: format!("C:\\Apps\\app_{}.exe", i % 30),
            exe_stem: format!("app_{}", i % 30),
            app_id: None,
            is_focused: i == 0,
            is_minimized: i % 4 == 0,
        })
        .collect();
    let custom_order: Vec<String> = (0..20).rev().map(|i| format!("pin:pinnedapp{i}")).collect();
    let mut merge_samples_us = Vec::with_capacity(200);
    let t_merge = ResourceTimer::start();
    for _ in 0..200 {
        let t0 = Instant::now();
        let mut merged = merge_taskbar_entries(&bench_pins, &bench_wins, true);
        apply_custom_order(&mut merged, &custom_order);
        std::hint::black_box(merged.len());
        merge_samples_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    let m_merge = t_merge.finish();
    merge_samples_us.sort_by(|a, b| a.total_cmp(b));
    println!(
        "  merge+order (50w/20p x200)       p50={:.1} us | cpu={:.2} ms",
        percentile_us(&merge_samples_us, 0.50),
        m_merge.cpu_time_ms
    );

    // 256x256 -> 64x64 box downsample
    let src_icon = vec![180u8; 256 * 256 * 4];
    let mut ds_samples_us = Vec::with_capacity(40);
    let t_ds = ResourceTimer::start();
    for _ in 0..40 {
        let t0 = Instant::now();
        let out = downsample_rgba_box(&src_icon, 256, 256, 64, 64);
        std::hint::black_box(out.len());
        ds_samples_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    let m_ds = t_ds.finish();
    ds_samples_us.sort_by(|a, b| a.total_cmp(b));
    println!(
        "  icon_downsample (256->64 x40)    p50={:.1} us | cpu={:.2} ms",
        percentile_us(&ds_samples_us, 0.50),
        m_ds.cpu_time_ms
    );

    // -------------------------------------------------------------------------
    // 2. GPU & Window RAM Lifecycle Benchmark
    // -------------------------------------------------------------------------
    let mut gpu_overlay_priv_delta_mb = 0.0f64;
    let mut gpu_overlay_ws_mb = 0.0f64;
    let mut gpu_shared_extra_window_delta_mb = 0.0f64;
    let mut gpu_shared_extra_ws_mb = 0.0f64;
    let mut gpu_after_trim_private_mb = 0.0f64;
    let mut gpu_frame_p50_ms = 0.0f64;
    let mut gpu_frame_stats: Option<LatencyStats> = None;
    let mut gpu_studio_priv_delta_mb = 0.0f64;
    let mut gpu_studio_ws_mb = 0.0f64;
    let mut gpu_studio_reclaimed_mb = 0.0f64;
    let mut studio_post_drop_residual_mb = 0.0f64;
    let mut gpu_has_liquid_glass = false;
    let mut gpu_adapter: Option<String> = None;
    let mut gpu_backend = "skipped".to_owned();

    if !args.skip_gpu {
        println!(
            "\n[2/5 GPU & Window RAM Lifecycle (Shared D3D11 + Direct2D + DirectComposition + HLSL)]"
        );
        let shared_gpu = SharedGpuContext::new().expect("create SharedGpuContext");
        let ov_init_t = ResourceTimer::start();
        let ov_win =
            OverlayWindow::new("Kanso Bench Overlay", -32000, -32000, 1920, 104, 1.0, true)
                .expect("create offscreen OverlayWindow");
        ov_win.set_visible(false);
        let mut renderer = D2dOverlayRenderer::new_with_shared(
            shared_gpu.clone(),
            ov_win.hwnd(),
            1920,
            104,
            1.0,
            true,
        )
        .expect("create renderer");
        let ov_init_m = ov_init_t.finish();
        gpu_has_liquid_glass = renderer.has_liquid_glass();
        gpu_adapter = renderer.adapter_name();
        gpu_backend = if gpu_adapter
            .as_deref()
            .is_some_and(|n| n.to_ascii_lowercase().contains("basic render"))
        {
            "warp_or_fallback".to_owned()
        } else {
            "hardware_d3d11".to_owned()
        };
        gpu_overlay_priv_delta_mb = mb_i64(ov_init_m.private_delta_bytes);
        gpu_overlay_ws_mb = mb(ov_init_m.rss_after_bytes);
        print_cpu_mem("overlay+shared D3D11/HLSL init", ov_init_m);
        println!(
            "  GPU adapter: {} ({gpu_backend}) | HLSL LiquidGlassPass active: {gpu_has_liquid_glass}",
            gpu_adapter.as_deref().unwrap_or("unknown")
        );

        // Upload 960x52 BGRA8 backdrop and 15 64x64 RGBA icons
        let mut bgra = vec![0u8; 960 * 52 * 4];
        for (idx, px) in bgra.chunks_exact_mut(4).enumerate() {
            px[0] = (idx % 255) as u8;
            px[1] = ((idx / 2) % 255) as u8;
            px[2] = 72;
            px[3] = 255;
        }
        renderer.upload_backdrop_bgra(960, 52, &bgra);
        let icon_rgba = vec![210u8; 64 * 64 * 4];
        for i in 0..15 {
            renderer.upload_icon_rgba(format!("bench-icon-{i}"), 64, &icon_rgba);
        }

        let bar_cmds = compute_layout(&bar_tree, 1920.0, canvas_h).commands;
        let gpu_warmup = 5usize;
        for f in 0..gpu_warmup {
            renderer
                .render_with_transform(&bar_cmds, 1920.0, canvas_h, (f % 2) as f32 * 0.25, 1.0)
                .expect("warmup taskbar frame");
        }
        let frames = args.mode.gpu_frames();
        let mut frame_us = Vec::with_capacity(frames);
        let render_t = ResourceTimer::start();
        for f in 0..frames {
            let t0 = Instant::now();
            renderer
                .render_with_transform(&bar_cmds, 1920.0, canvas_h, (f % 2) as f32 * 0.25, 1.0)
                .expect("render taskbar frame");
            frame_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
        }
        let render_m = render_t.finish();
        let stats = compute_latency_stats(&frame_us, gpu_warmup);
        gpu_frame_p50_ms = stats.p50_us / 1000.0;
        let gpu_frame_p95_ms = stats.p95_us / 1000.0;
        gpu_frame_stats = Some(stats);
        println!(
            "  render w{gpu_warmup}+{frames} frames (1920x104) p50={:.3} ms | p95={:.3} ms | cpu={:.2} ms (host {:.1}%) | peakRSS={:.2} MB",
            gpu_frame_p50_ms,
            gpu_frame_p95_ms,
            render_m.cpu_time_ms,
            render_m.cpu_pct_machine,
            mb(render_m.peak_rss_bytes)
        );

        // Measure incremental cost of Notch + Quick Search + Studio sharing the SAME SharedGpuContext
        let before_extra = sample_process_resources();
        {
            let notch_win =
                OverlayWindow::new("Kanso Bench Notch", -32000, -32000, 380, 72, 1.0, true)
                    .expect("create offscreen Notch OverlayWindow");
            notch_win.set_visible(false);
            let mut notch_ren = D2dOverlayRenderer::new_with_shared(
                shared_gpu.clone(),
                notch_win.hwnd(),
                380,
                72,
                1.0,
                true,
            )
            .expect("create notch renderer");
            let notch_cmds =
                compute_layout(&build_bench_studio_tree(0, 380.0, 72.0), 380.0, 72.0).commands;
            notch_ren
                .render(&notch_cmds, 380.0, 72.0)
                .expect("render notch frame");

            let search_win =
                OverlayWindow::new("Kanso Bench Search", -32000, -32000, 680, 440, 1.0, true)
                    .expect("create offscreen Search OverlayWindow");
            search_win.set_visible(false);
            let mut search_ren = D2dOverlayRenderer::new_with_shared(
                shared_gpu.clone(),
                search_win.hwnd(),
                680,
                440,
                1.0,
                true,
            )
            .expect("create search renderer");
            let search_cmds =
                compute_layout(&build_bench_studio_tree(0, 680.0, 440.0), 680.0, 440.0).commands;
            search_ren
                .render(&search_cmds, 680.0, 440.0)
                .expect("render search frame");

            let st_win = AppWindow::new("Kanso Bench Studio Shared", 940.0, 640.0, 1.0, true)
                .expect("create Studio AppWindow host");
            let mut st_ren = D2dOverlayRenderer::new_with_shared(
                shared_gpu.clone(),
                st_win.hwnd(),
                940,
                640,
                1.0,
                false,
            )
            .expect("create studio shared renderer");
            let st_cmds =
                compute_layout(&build_bench_studio_tree(0, 940.0, 640.0), 940.0, 640.0).commands;
            st_ren
                .render(&st_cmds, 940.0, 640.0)
                .expect("render studio shared frame");

            let with_extra = sample_process_resources();
            gpu_shared_extra_window_delta_mb =
                mb_i64(with_extra.private_bytes as i64 - before_extra.private_bytes as i64);
            gpu_shared_extra_ws_mb = mb(with_extra.working_set_bytes);
            drop(st_ren);
            drop(st_win);
            drop(search_ren);
            drop(search_win);
            drop(notch_ren);
            drop(notch_win);
        }
        shared_gpu.trim();
        trim_process_working_set();
        let after_trim = sample_process_resources();
        gpu_after_trim_private_mb = mb(after_trim.private_bytes);
        println!(
            "  +3 shared windows (Notch+Search+Studio) dPriv={:+.2} MB | WS={:.2} MB | after trim priv={:.2} MB",
            gpu_shared_extra_window_delta_mb, gpu_shared_extra_ws_mb, gpu_after_trim_private_mb
        );

        // Simulate on-demand Studio GPU window open + close memory reclamation across 3 cycles
        let mut st_open_deltas = Vec::with_capacity(3);
        let mut st_ws_after = Vec::with_capacity(3);
        let mut st_post_deltas = Vec::with_capacity(3);
        let mut st_reclaimed = Vec::with_capacity(3);
        for _ in 0..3 {
            let before_studio = sample_process_resources();
            let (open_delta_mb, open_ws_mb) = {
                let st_win = AppWindow::new("Kanso Bench Studio", 940.0, 640.0, 1.0, true)
                    .expect("create Studio AppWindow host");
                let mut st_ren = D2dOverlayRenderer::new_with_shared(
                    shared_gpu.clone(),
                    st_win.hwnd(),
                    940,
                    640,
                    1.0,
                    false,
                )
                .expect("studio renderer");
                let st_cmds =
                    compute_layout(&build_bench_studio_tree(0, 940.0, 640.0), 940.0, 640.0)
                        .commands;
                st_ren
                    .render(&st_cmds, 940.0, 640.0)
                    .expect("studio render");
                let during_studio = sample_process_resources();
                (
                    mb_i64(during_studio.private_bytes as i64 - before_studio.private_bytes as i64),
                    mb(during_studio.working_set_bytes),
                )
            };
            shared_gpu.trim();
            trim_process_working_set();
            let after_studio = sample_process_resources();
            let post_delta_mb =
                mb_i64(after_studio.private_bytes as i64 - before_studio.private_bytes as i64);
            st_open_deltas.push(open_delta_mb);
            st_ws_after.push(open_ws_mb);
            st_post_deltas.push(post_delta_mb);
            st_reclaimed.push((open_delta_mb - post_delta_mb).max(0.0));
        }
        gpu_studio_priv_delta_mb = median_f64(&st_open_deltas);
        gpu_studio_ws_mb = median_f64(&st_ws_after);
        studio_post_drop_residual_mb = median_f64(&st_post_deltas);
        gpu_studio_reclaimed_mb = median_f64(&st_reclaimed);
        println!(
            "  studio_lifecycle (940x640 shared x3 med) open_dPriv={:+.2} MB | post_drop_dPriv={:+.2} MB | reclaimed={:.2} MB",
            gpu_studio_priv_delta_mb, studio_post_drop_residual_mb, gpu_studio_reclaimed_mb
        );
        drop(renderer);
        drop(ov_win);
        drop(shared_gpu);
    } else {
        println!("\n[2/5 GPU & Window RAM Lifecycle: SKIPPED via --skip-gpu]");
    }

    // -------------------------------------------------------------------------
    // 3. File Indexer CPU, RAM & Storage Benchmarks
    // -------------------------------------------------------------------------
    let entry_target = args.mode.index_entries();
    println!("\n[3/5 File Indexer CPU, RAM & Query Benchmarks ({entry_target} entries)]");
    let gen_t = ResourceTimer::start();
    let mut index = FileIndex::generate_synthetic(entry_target);
    index.shrink_to_fit();
    let gen_m = gen_t.finish();
    print_cpu_mem("generate_synthetic + SoA", gen_m);

    let bd = index.memory_breakdown();
    let soa_spare_capacity_ratio = index.spare_capacity_ratio();
    println!(
        "  SoA breakdown: entries={} dirs={} | hot={:.2} MB | cold={:.2} MB | orig={:.2} MB | total={:.2} MB ({:.2} B/entry, spare={:.3}x)",
        bd.entry_count,
        bd.dir_count,
        mb(bd.hot_bytes as u64),
        mb(bd.cold_bytes as u64),
        mb(bd.orig_bytes as u64),
        mb(bd.total_bytes as u64),
        bd.bytes_per_entry,
        soa_spare_capacity_ratio
    );

    // Real parallel crawl over workspace `crates/` (resolved to an absolute path for `\\?\` Win32 APIs)
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let crawl_root = if cwd.join("crates").exists() {
        cwd.join("crates")
    } else {
        cwd
    };
    let crawl_t = ResourceTimer::start();
    let (crawled_idx, crawl_info) =
        index_directory(&crawl_root, None).expect("index_directory on workspace");
    let crawl_m = crawl_t.finish();
    println!(
        "  crawl '{}' ({} entries): wall={:.2} ms | cpu={:.2} ms",
        crawl_root.display(),
        crawled_idx.len(),
        crawl_m.elapsed_ms,
        crawl_m.cpu_time_ms
    );
    let _ = crawl_info;

    // Query benchmark suite
    let mut session = SearchSession::new();
    let queries = [
        ("config", SearchMode::Auto),
        ("config ext:rs", SearchMode::Auto),
        ("size:>10mb !log", SearchMode::Auto),
        ("path:ML_Projects ext:toml", SearchMode::Auto),
        ("~lpptsk", SearchMode::Auto),
    ];
    let mut config_ext_rs_p50_ms = 0.0f64;
    let mut indexer_query_stats = compute_latency_stats(&[], 3);
    for (q, mode) in queries {
        let q_warmup = 3usize;
        for _ in 0..q_warmup {
            session.invalidate_cache();
            let _ = session.search(&index, q, mode, SortOrder::Relevance, 50, None);
        }
        let mut q_samples_us = Vec::with_capacity(15);
        let q_t = ResourceTimer::start();
        let mut last_hits = 0usize;
        let mut last_pass = 0usize;
        let mut last_scan = 0usize;
        for _ in 0..15 {
            session.invalidate_cache();
            let rep = session.search(&index, q, mode, SortOrder::Relevance, 50, None);
            last_hits = rep.total_matches;
            last_pass = rep.sig_passed;
            last_scan = rep.scanned_candidates;
            q_samples_us.push(rep.elapsed_us as f64);
        }
        let q_m = q_t.finish();
        let stats = compute_latency_stats(&q_samples_us, q_warmup);
        let p50_ms = stats.p50_us / 1000.0;
        if q == "config ext:rs" {
            config_ext_rs_p50_ms = p50_ms;
            indexer_query_stats = stats;
        }
        let pass_pct = if last_scan > 0 {
            (last_pass as f64 / last_scan as f64) * 100.0
        } else {
            100.0
        };
        println!(
            "  query={:<28} hits={:>6} | pass={:>5.2}% | p50={:>6.2} ms | 15x cpu={:.1}% host",
            format!("\"{q}\""),
            last_hits,
            pass_pct,
            p50_ms,
            q_m.cpu_pct_machine
        );
    }

    // Incremental prefix cache curve
    session.invalidate_cache();
    let mut prefix_us = Vec::new();
    for p in ["c", "co", "con", "conf", "confi", "config"] {
        let rep = session.search(
            &index,
            p,
            SearchMode::Substring,
            SortOrder::Relevance,
            50,
            None,
        );
        prefix_us.push((p, rep.used_prefix_cache, rep.elapsed_us));
    }
    println!(
        "  prefix_cache \"c\"->\"config\": {}",
        prefix_us
            .iter()
            .map(|(p, c, us)| format!("{p}:{us}us({})", if *c { "hit" } else { "cold" }))
            .collect::<Vec<_>>()
            .join(", ")
    );

    // -------------------------------------------------------------------------
    // 4. Storage, Persistence & IOCP Idle Watcher Benchmarks
    // -------------------------------------------------------------------------
    println!("\n[4/5 Storage, Snapshot Persistence & IOCP Watcher Footprint]");
    let bench_tmp = std::env::temp_dir().join(format!("kanso_bench_tmp_{}", std::process::id()));
    let _ = fs::remove_dir_all(&bench_tmp);
    fs::create_dir_all(&bench_tmp).expect("create bench tmp dir");

    // Reproducible real-filesystem fixture crawl + query workload
    let fixture_root = bench_tmp.join("real_fs_fixture");
    let (fx_top, fx_sub, fx_files) = match args.mode {
        BenchMode::Quick => (12, 4, 25),
        BenchMode::Standard | BenchMode::Full => (16, 10, 25),
    };
    create_real_fs_fixture(&fixture_root, fx_top, fx_sub, fx_files);
    let fx_crawl_t = ResourceTimer::start();
    let (fx_idx, _fx_info) =
        index_directory(&fixture_root, None).expect("index_directory on real-fs fixture");
    let fx_crawl_m = fx_crawl_t.finish();
    let cancel_crawl = AtomicBool::new(false);
    let compact_tree = crawl_directory_compact_cancellable(&fixture_root, 2, &cancel_crawl, &[])
        .expect("compact crawl on real-fs fixture");
    let crawl_intermediate_bytes_per_entry =
        compact_tree.heap_bytes() as f64 / compact_tree.entries.len().max(1) as f64;
    let compact_heap_mb = mb(compact_tree.heap_bytes() as u64);
    drop(compact_tree);
    let fx_bd = fx_idx.memory_breakdown();
    let fx_warmup = 3usize;
    for _ in 0..fx_warmup {
        session.invalidate_cache();
        let _ = session.search(
            &fx_idx,
            "config ext:rs",
            SearchMode::Auto,
            SortOrder::Relevance,
            50,
            None,
        );
    }
    let mut fx_q_samples = Vec::with_capacity(15);
    for _ in 0..15 {
        session.invalidate_cache();
        let rep = session.search(
            &fx_idx,
            "config ext:rs",
            SearchMode::Auto,
            SortOrder::Relevance,
            50,
            None,
        );
        fx_q_samples.push(rep.elapsed_us as f64);
    }
    let fx_q_stats = compute_latency_stats(&fx_q_samples, fx_warmup);
    println!(
        "  real_fs_fixture ({} entries, {} dirs): crawl={:.2} ms | query p50={:.1} us (p95={:.1} us)",
        fx_bd.entry_count,
        fx_bd.dir_count,
        fx_crawl_m.elapsed_ms,
        fx_q_stats.p50_us,
        fx_q_stats.p95_us
    );
    let real_fs_workload = RealFsWorkloadReport {
        fixture_entries: fx_bd.entry_count,
        fixture_dirs: fx_bd.dir_count,
        fixture_crawl_ms: fx_crawl_m.elapsed_ms,
        fixture_query_config_rs: fx_q_stats,
        workspace_crawl_entries: crawled_idx.len(),
        workspace_crawl_ms: crawl_m.elapsed_ms,
    };

    let snap_path = bench_tmp.join("file_index.bin");
    let save_t = ResourceTimer::start();
    let snap_bytes = save_snapshot(&index, &snap_path).expect("save_snapshot");
    let save_m = save_t.finish();
    let disk_bytes_per_entry = snap_bytes as f64 / index.len().max(1) as f64;
    let save_mb_s = mb(snap_bytes) / (save_m.elapsed_ms / 1000.0).max(1e-6);

    let mut mmap_open_runs_ms = Vec::with_capacity(5);
    for pass in 0..6 {
        let open_t = ResourceTimer::start();
        let view = MmapSnapshotView::open(&snap_path).expect("MmapSnapshotView::open");
        assert_eq!(view.entry_count, index.len());
        let open_m = open_t.finish();
        if pass > 0 {
            mmap_open_runs_ms.push(open_m.elapsed_ms);
        }
    }
    let mmap_open_ms = median_f64(&mmap_open_runs_ms);

    let hydrate_t = ResourceTimer::start();
    let hydrated = load_snapshot_mmap(&snap_path).expect("load_snapshot_mmap");
    assert_eq!(hydrated.len(), index.len());
    let hydrate_m = hydrate_t.finish();
    let snapshot_hydrate_peak_delta_mb = mb_i64(hydrate_m.private_delta_bytes).max(0.0);
    let snapshot_hydrate_peak_ratio = snapshot_hydrate_peak_delta_mb / mb(snap_bytes).max(0.01);

    println!(
        "  snapshot save: {:.2} MB ({:.2} B/entry) in {:.2} ms ({:.1} MB/s)",
        mb(snap_bytes),
        disk_bytes_per_entry,
        save_m.elapsed_ms,
        save_mb_s
    );
    println!(
        "  mmap open (w1+x5 med): {:.3} ms | stream+blake3 hydrate: {:.2} ms ({:.1} MB/s, dPriv={:.2} MB, {:.2}x disk)",
        mmap_open_ms,
        hydrate_m.elapsed_ms,
        mb(snap_bytes) / (hydrate_m.elapsed_ms / 1000.0).max(1e-6),
        snapshot_hydrate_peak_delta_mb,
        snapshot_hydrate_peak_ratio
    );

    // Taskbar order storage
    let order_path = bench_tmp.join("taskbar_order.txt");
    let legacy_path = bench_tmp.join("legacy_order.txt");
    let order_lines: Vec<String> = entries_15.iter().map(|e| e.id.clone()).collect();
    let order_t0 = Instant::now();
    fs::write(&order_path, order_lines.join("\n") + "\n").expect("write order");
    let loaded_order = load_custom_order_from_paths(&order_path, &legacy_path);
    assert_eq!(loaded_order.len(), entries_15.len());
    let order_rt_us = order_t0.elapsed().as_secs_f64() * 1_000_000.0;
    let order_bytes = fs::metadata(&order_path).map(|m| m.len()).unwrap_or(0);
    println!("  taskbar_order.txt: {order_bytes} B on disk | round-trip={order_rt_us:.1} us");

    // Live 4-root consolidated IOCP MultiDirectoryWatcher idle CPU/RAM
    let mut watch_roots = Vec::with_capacity(4);
    for i in 0..4 {
        let wd = bench_tmp.join(format!("watch_{i}"));
        fs::create_dir_all(&wd).expect("mkdir watch root");
        watch_roots.push(wd);
    }
    let (w_tx, w_rx) = mpsc::channel();
    let mut watcher = MultiDirectoryWatcher::start(watch_roots, w_tx, DEFAULT_WATCHER_BUFFER_BYTES)
        .expect("MultiDirectoryWatcher");
    let watch_ms = args.mode.watch_ms();
    let w_t = ResourceTimer::start();
    std::thread::sleep(Duration::from_millis(watch_ms));
    while w_rx.try_recv().is_ok() {}
    let w_m = w_t.finish();
    let multi_watcher_private_delta_mb = mb_i64(w_m.private_delta_bytes).max(0.0);
    watcher.stop();
    print_cpu_mem(&format!("4-root IOCP watcher idle ({watch_ms}ms)"), w_m);

    // Release binary sizes on disk
    let bin_names = [
        "kanso-daemon.exe",
        "kanso-index-bench.exe",
        "kanso-bench.exe",
    ];
    let mut bin_sizes_bytes: Vec<(&'static str, Option<u64>)> = Vec::new();
    for name in bin_names {
        let p = args.release_dir.join(name);
        let sz = fs::metadata(&p).ok().map(|m| m.len());
        if let Some(bytes) = sz {
            println!(
                "  release binary {name:<22} {:.2} MB ({} B)",
                mb(bytes),
                bytes
            );
        }
        bin_sizes_bytes.push((name, sz));
    }

    let _ = fs::remove_dir_all(&bench_tmp);

    // -------------------------------------------------------------------------
    // 5. Resource Budgets & JSON Export
    // -------------------------------------------------------------------------
    let layout_limit_ms = if is_debug { 25.0 } else { 5.0 };
    let spring_limit_ms = if is_debug { 25.0 } else { 5.0 };
    let query_limit_ms = if is_debug { 150.0 } else { 25.0 };
    let baseline_priv_mb = mb(base_res.private_bytes);
    let mut budgets = vec![
        BudgetCheck {
            name: "baseline_private_mb",
            actual: baseline_priv_mb,
            limit: 32.0,
            unit: "MB",
            passed: baseline_priv_mb <= 32.0,
        },
        BudgetCheck {
            name: "soa_bytes_per_entry",
            actual: bd.bytes_per_entry,
            limit: 100.0,
            unit: "B/entry",
            passed: bd.bytes_per_entry <= 100.0,
        },
        BudgetCheck {
            name: "soa_spare_capacity_ratio",
            actual: soa_spare_capacity_ratio,
            limit: 1.05,
            unit: "x",
            passed: soa_spare_capacity_ratio <= 1.05,
        },
        BudgetCheck {
            name: "snapshot_disk_bytes_per_entry",
            actual: disk_bytes_per_entry,
            limit: 95.0,
            unit: "B/entry",
            passed: disk_bytes_per_entry <= 95.0,
        },
        BudgetCheck {
            name: "crawl_intermediate_bytes_per_entry",
            actual: crawl_intermediate_bytes_per_entry,
            limit: 80.0,
            unit: "B/entry",
            passed: crawl_intermediate_bytes_per_entry <= 80.0,
        },
        BudgetCheck {
            name: "mmap_open_ms",
            actual: mmap_open_ms,
            limit: 50.0,
            unit: "ms",
            passed: mmap_open_ms <= 50.0,
        },
        BudgetCheck {
            name: "taskbar_layout_p50_ms",
            actual: taskbar_layout_p50_us / 1000.0,
            limit: layout_limit_ms,
            unit: "ms",
            passed: (taskbar_layout_p50_us / 1000.0) <= layout_limit_ms,
        },
        BudgetCheck {
            name: "studio_layout_p50_ms",
            actual: studio_layout_p50_us / 1000.0,
            limit: layout_limit_ms,
            unit: "ms",
            passed: (studio_layout_p50_us / 1000.0) <= layout_limit_ms,
        },
        BudgetCheck {
            name: "spring_10k_wall_ms",
            actual: spring_10k_wall_ms,
            limit: spring_limit_ms,
            unit: "ms",
            passed: spring_10k_wall_ms <= spring_limit_ms,
        },
        BudgetCheck {
            name: "indexer_query_config_ext_rs_p50_ms",
            actual: config_ext_rs_p50_ms,
            limit: query_limit_ms,
            unit: "ms",
            passed: config_ext_rs_p50_ms <= query_limit_ms,
        },
        BudgetCheck {
            name: "iocp_watcher_idle_host_cpu_pct",
            actual: w_m.cpu_pct_machine,
            limit: 10.0,
            unit: "%",
            passed: w_m.cpu_pct_machine <= 10.0,
        },
    ];

    if !args.skip_gpu {
        budgets.push(BudgetCheck {
            name: "gpu_overlay_private_delta_mb",
            actual: gpu_overlay_priv_delta_mb,
            limit: 128.0,
            unit: "MB",
            passed: gpu_overlay_priv_delta_mb <= 128.0,
        });
        budgets.push(BudgetCheck {
            name: "gpu_shared_extra_window_delta_mb",
            actual: gpu_shared_extra_window_delta_mb,
            limit: 32.0,
            unit: "MB",
            passed: gpu_shared_extra_window_delta_mb <= 32.0,
        });
        budgets.push(BudgetCheck {
            name: "studio_open_private_delta_mb",
            actual: gpu_studio_priv_delta_mb,
            limit: 48.0,
            unit: "MB",
            passed: gpu_studio_priv_delta_mb <= 48.0,
        });
        budgets.push(BudgetCheck {
            name: "studio_post_drop_residual_mb",
            actual: studio_post_drop_residual_mb,
            limit: 16.0,
            unit: "MB",
            passed: studio_post_drop_residual_mb <= 16.0,
        });
    }
    let daemon_bytes = bin_sizes_bytes.first().and_then(|(_, sz)| *sz);
    if daemon_bytes.is_none() && args.check_budgets {
        eprintln!(
            "  [WARN] kanso-daemon.exe not found in '{}' — failing size budget check.",
            args.release_dir.display()
        );
    }
    if let Some(check) = daemon_exe_size_budget(daemon_bytes, args.check_budgets) {
        budgets.push(check);
    }

    let process_standard_table = vec![
        ProcessStandardRow {
            subsystem: "Process baseline".to_owned(),
            private_mb: Some(baseline_priv_mb),
            working_set_mb: Some(mb(base_res.working_set_bytes)),
            metric: format!(
                "{} CPUs / {}",
                cpus,
                if is_debug { "debug" } else { "release" }
            ),
            budget: "<= 32.0 MB priv".to_owned(),
            status: if baseline_priv_mb <= 32.0 {
                "PASS"
            } else {
                "FAIL"
            }
            .to_owned(),
        },
        ProcessStandardRow {
            subsystem: "Primary Taskbar GPU (shared)".to_owned(),
            private_mb: (!args.skip_gpu).then_some(gpu_overlay_priv_delta_mb),
            working_set_mb: (!args.skip_gpu).then_some(gpu_overlay_ws_mb),
            metric: if args.skip_gpu {
                "skipped".to_owned()
            } else {
                format!("p50={gpu_frame_p50_ms:.2} ms")
            },
            budget: "<= 128.0 MB dPriv".to_owned(),
            status: if args.skip_gpu {
                "SKIP"
            } else if gpu_overlay_priv_delta_mb <= 128.0 {
                "PASS"
            } else {
                "FAIL"
            }
            .to_owned(),
        },
        ProcessStandardRow {
            subsystem: "+3 Shared Windows (Notch+Search+Studio)".to_owned(),
            private_mb: (!args.skip_gpu).then_some(gpu_shared_extra_window_delta_mb),
            working_set_mb: (!args.skip_gpu).then_some(gpu_shared_extra_ws_mb),
            metric: if args.skip_gpu {
                "skipped".to_owned()
            } else {
                format!("trim priv={gpu_after_trim_private_mb:.2} MB")
            },
            budget: "<= 32.0 MB dPriv".to_owned(),
            status: if args.skip_gpu {
                "SKIP"
            } else if gpu_shared_extra_window_delta_mb <= 32.0 {
                "PASS"
            } else {
                "FAIL"
            }
            .to_owned(),
        },
        ProcessStandardRow {
            subsystem: "Studio open/close + trim residual".to_owned(),
            private_mb: (!args.skip_gpu).then_some(studio_post_drop_residual_mb),
            working_set_mb: (!args.skip_gpu).then_some(gpu_studio_ws_mb),
            metric: if args.skip_gpu {
                "skipped".to_owned()
            } else {
                format!("open={gpu_studio_priv_delta_mb:+.2} MB")
            },
            budget: "<= 48.0 / <= 16.0 MB".to_owned(),
            status: if args.skip_gpu {
                "SKIP"
            } else if gpu_studio_priv_delta_mb <= 48.0 && studio_post_drop_residual_mb <= 16.0 {
                "PASS"
            } else {
                "FAIL"
            }
            .to_owned(),
        },
        ProcessStandardRow {
            subsystem: "FileIndex SoA (post-shrink)".to_owned(),
            private_mb: Some(mb(bd.total_bytes as u64)),
            working_set_mb: None,
            metric: format!(
                "{:.2} B/e, spare={soa_spare_capacity_ratio:.3}x",
                bd.bytes_per_entry
            ),
            budget: "<= 100 B/e, <= 1.05x".to_owned(),
            status: if bd.bytes_per_entry <= 100.0 && soa_spare_capacity_ratio <= 1.05 {
                "PASS"
            } else {
                "FAIL"
            }
            .to_owned(),
        },
        ProcessStandardRow {
            subsystem: "Compact FS Crawl intermediate".to_owned(),
            private_mb: Some(compact_heap_mb),
            working_set_mb: None,
            metric: format!("{crawl_intermediate_bytes_per_entry:.2} B/entry"),
            budget: "<= 80.0 B/entry".to_owned(),
            status: if crawl_intermediate_bytes_per_entry <= 80.0 {
                "PASS"
            } else {
                "FAIL"
            }
            .to_owned(),
        },
        ProcessStandardRow {
            subsystem: "KIDX v3 Snapshot (disk + stream hydrate)".to_owned(),
            private_mb: Some(snapshot_hydrate_peak_delta_mb),
            working_set_mb: None,
            metric: format!(
                "{disk_bytes_per_entry:.2} B/e, {snapshot_hydrate_peak_ratio:.2}x disk"
            ),
            budget: "<= 95.0 B/entry disk".to_owned(),
            status: if disk_bytes_per_entry <= 95.0 {
                "PASS"
            } else {
                "FAIL"
            }
            .to_owned(),
        },
        ProcessStandardRow {
            subsystem: "MultiDirectoryWatcher (4 roots, 1 IOCP)".to_owned(),
            private_mb: Some(multi_watcher_private_delta_mb),
            working_set_mb: Some(mb(w_m.rss_after_bytes)),
            metric: format!("idle host CPU={:.2}%", w_m.cpu_pct_machine),
            budget: "<= 10.0% host CPU".to_owned(),
            status: if w_m.cpu_pct_machine <= 10.0 {
                "PASS"
            } else {
                "FAIL"
            }
            .to_owned(),
        },
    ];

    println!("\n=== Process & Subsystem RAM Standard Table ===");
    println!(
        "  {:<42} | {:>12} | {:>14} | {:<24} | {:<20} | {}",
        "Subsystem / Scenario",
        "Private (MB)",
        "Working Set",
        "Metric / Delta",
        "Standard Budget",
        "Status"
    );
    println!("  {}", "-".repeat(126));
    for row in &process_standard_table {
        let priv_s = row
            .private_mb
            .map_or_else(|| "—".to_owned(), |v| format!("{v:.2}"));
        let ws_s = row
            .working_set_mb
            .map_or_else(|| "—".to_owned(), |v| format!("{v:.2} MB"));
        println!(
            "  {:<42} | {:>12} | {:>14} | {:<24} | {:<20} | {}",
            row.subsystem, priv_s, ws_s, row.metric, row.budget, row.status
        );
    }

    println!("\n[5/5 Resource Budget Verification]");
    let mut all_passed = true;
    for b in &budgets {
        let tag = if b.passed { "PASS" } else { "FAIL" };
        if !b.passed {
            all_passed = false;
        }
        println!(
            "  [{tag}] {:<36} actual={:>8.3} {} (limit <= {:.3} {})",
            b.name, b.actual, b.unit, b.limit, b.unit
        );
    }

    if let Some(ref json_path) = args.json_path {
        if let Some(parent) = json_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).expect("create json output directory");
        }
        let release_binaries_bytes: BTreeMap<String, Option<u64>> = bin_sizes_bytes
            .iter()
            .map(|(n, sz)| ((*n).to_owned(), *sz))
            .collect();
        let report = BenchReport {
            schema_version: REPORT_SCHEMA_VERSION,
            mode: args.mode.as_str().to_owned(),
            profile: if is_debug { "debug" } else { "release" }.to_owned(),
            logical_cpus: cpus,
            elevated,
            environment: EnvironmentInfo {
                os: std::env::consts::OS.to_owned(),
                arch: std::env::consts::ARCH.to_owned(),
                logical_cpus: cpus,
                elevated,
                profile: if is_debug { "debug" } else { "release" }.to_owned(),
                gpu_adapter,
                gpu_backend,
            },
            baseline_rss_mb: mb(base_res.working_set_bytes),
            baseline_private_mb: mb(base_res.private_bytes),
            cpu_and_latency: CpuAndLatencyReport {
                taskbar_layout_p50_us,
                taskbar_layout_p95_us,
                taskbar_layout_stats,
                studio_layout_p50_us,
                studio_layout_stats,
                spring_10k_wall_ms,
                gpu_frame_p50_ms: (!args.skip_gpu).then_some(gpu_frame_p50_ms),
                gpu_frame_stats,
                indexer_query_config_ext_rs_p50_ms: config_ext_rs_p50_ms,
                indexer_query_stats,
                iocp_watcher_idle_host_cpu_pct: w_m.cpu_pct_machine,
            },
            ram: RamReport {
                gpu_has_liquid_glass: (!args.skip_gpu).then_some(gpu_has_liquid_glass),
                gpu_overlay_private_delta_mb: (!args.skip_gpu).then_some(gpu_overlay_priv_delta_mb),
                gpu_shared_extra_window_delta_mb: (!args.skip_gpu)
                    .then_some(gpu_shared_extra_window_delta_mb),
                gpu_after_trim_private_mb: (!args.skip_gpu).then_some(gpu_after_trim_private_mb),
                gpu_studio_private_delta_mb: (!args.skip_gpu).then_some(gpu_studio_priv_delta_mb),
                gpu_studio_reclaimed_mb: (!args.skip_gpu).then_some(gpu_studio_reclaimed_mb),
                studio_post_drop_residual_mb: (!args.skip_gpu)
                    .then_some(studio_post_drop_residual_mb),
                soa_entries: bd.entry_count,
                soa_total_mb: mb(bd.total_bytes as u64),
                soa_bytes_per_entry: bd.bytes_per_entry,
                soa_spare_capacity_ratio,
                snapshot_hydrate_peak_delta_mb,
                snapshot_hydrate_peak_ratio,
                crawl_intermediate_bytes_per_entry,
                multi_watcher_private_delta_mb,
            },
            real_fs_workload,
            storage: StorageReport {
                snapshot_bytes: snap_bytes,
                snapshot_disk_bytes_per_entry: disk_bytes_per_entry,
                snapshot_save_ms: save_m.elapsed_ms,
                mmap_open_ms,
                mmap_hydrate_ms: hydrate_m.elapsed_ms,
                taskbar_order_bytes: order_bytes,
                release_binaries_bytes,
            },
            budgets_all_passed: all_passed,
            budgets: budgets
                .iter()
                .map(|b| BudgetCheckReport {
                    name: b.name.to_owned(),
                    actual: b.actual,
                    limit: b.limit,
                    unit: b.unit.to_owned(),
                    passed: b.passed,
                })
                .collect(),
            process_standard_table,
        };
        let json = serialize_report_json(&report).expect("serialize benchmark json report");
        fs::write(json_path, json).expect("write benchmark json report");
        println!("\nExported benchmark report: {}", json_path.display());
    }

    if args.check_budgets && !all_passed {
        eprintln!("\nResource budget check FAILED.");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_from_handles_all_modes_flags_and_errors() {
        let def = parse_args_from(std::iter::empty()).expect("default args");
        assert_eq!(def.mode, BenchMode::Standard);
        assert!(!def.check_budgets);
        assert!(!def.skip_gpu);
        assert_eq!(def.json_path, None);

        let full = parse_args_from([
            "--full",
            "--check-budgets",
            "--skip-gpu",
            "--json",
            "out/report.json",
            "--release-dir",
            "custom/release",
        ])
        .expect("full args");
        assert_eq!(full.mode, BenchMode::Full);
        assert!(full.check_budgets);
        assert!(full.skip_gpu);
        assert_eq!(full.json_path, Some(PathBuf::from("out/report.json")));
        assert_eq!(full.release_dir, PathBuf::from("custom/release"));

        let quick = parse_args_from(["--quick"]).expect("quick");
        assert_eq!(quick.mode, BenchMode::Quick);
        assert_eq!(quick.mode.as_str(), "quick");
        assert_eq!(quick.mode.index_entries(), 50_000);
        assert_eq!(quick.mode.gpu_frames(), 20);
        assert_eq!(quick.mode.watch_ms(), 500);
        assert_eq!(BenchMode::Standard.as_str(), "standard");
        assert_eq!(BenchMode::Full.as_str(), "full");

        assert!(parse_args_from(["--unknown-flag"]).is_err());
        assert!(parse_args_from(["--json"]).is_err());
        assert!(parse_args_from(["--release-dir"]).is_err());
    }

    #[test]
    fn percentile_and_byte_helpers_handle_empty_and_boundary_inputs() {
        assert_eq!(percentile_us(&[], 0.50), 0.0);
        assert_eq!(percentile_us(&[42.0], 0.95), 42.0);
        let samples = [10.0, 20.0, 30.0, 40.0, 50.0];
        assert_eq!(percentile_us(&samples, 0.0), 10.0);
        assert_eq!(percentile_us(&samples, 0.50), 30.0);
        assert_eq!(percentile_us(&samples, 1.0), 50.0);
        assert_eq!(percentile_us(&samples, 2.0), 50.0);

        assert!((mb(1024 * 1024) - 1.0).abs() < 1e-6);
        assert!((mb_i64(-(2 * 1024 * 1024)) + 2.0).abs() < 1e-6);
        assert_eq!(median_f64(&[]), 0.0);
        assert_eq!(median_f64(&[7.0]), 7.0);
        assert_eq!(median_f64(&[3.0, 1.0, 9.0]), 3.0);
        assert_eq!(median_f64(&[4.0, 1.0, 3.0, 2.0]), 2.5);
    }

    #[test]
    fn bench_ui_tree_builders_produce_valid_layouts() {
        let entries = sample_taskbar_entries();
        let bar = build_bench_taskbar_tree(&entries, 1920.0, 92.0);
        let bar_layout = compute_layout(&bar, 1920.0, 92.0);
        assert!(!bar_layout.commands.is_empty());

        let studio = build_bench_studio_tree(1, 940.0, 640.0);
        let studio_layout = compute_layout(&studio, 940.0, 640.0);
        assert!(!studio_layout.commands.is_empty());
    }

    #[test]
    fn issue73_default_release_dir_and_missing_daemon_budget_gate() {
        use std::ffi::OsStr;
        assert_eq!(
            default_release_dir_from(None),
            PathBuf::from("target").join("release")
        );
        assert_eq!(
            default_release_dir_from(Some(OsStr::new(""))),
            PathBuf::from("target").join("release")
        );
        assert_eq!(
            default_release_dir_from(Some(OsStr::new("D:\\cargo-out"))),
            PathBuf::from("D:\\cargo-out").join("release")
        );

        assert!(daemon_exe_size_budget(None, false).is_none());
        let missing = daemon_exe_size_budget(None, true).expect("missing daemon must fail budget");
        assert_eq!(missing.name, "kanso_daemon_release_exe_mb");
        assert!(!missing.passed);
        assert!(missing.actual.is_finite());

        let pass = daemon_exe_size_budget(Some(3 * 1024 * 1024), true).expect("3 MB check");
        assert!(pass.passed);
        let fail = daemon_exe_size_budget(Some(6 * 1024 * 1024), true).expect("6 MB check");
        assert!(!fail.passed);
    }

    #[test]
    fn report_json_round_trips_escapes_strings_and_handles_missing_fields() {
        let mut bins = BTreeMap::new();
        bins.insert("kanso-daemon.exe".to_owned(), Some(1_800_000));
        bins.insert("kanso-missing.exe".to_owned(), None);
        bins.insert("weird\"path\\bin\t\n\u{0007}".to_owned(), Some(42));

        let samples = [10.0, 20.0, 30.0, 40.0, 50.0];
        let stats = compute_latency_stats(&samples, 3);
        assert_eq!(stats.warmup, 3);
        assert_eq!(stats.samples, 5);
        assert_eq!(stats.p50_us, 30.0);
        assert_eq!(stats.p95_us, 50.0);
        assert_eq!(stats.p99_us, 50.0);
        assert!((stats.stddev_us - (200.0_f64).sqrt()).abs() < 1e-6);
        let empty = compute_latency_stats(&[], 2);
        assert_eq!(empty.samples, 0);
        assert_eq!(empty.stddev_us, 0.0);
        let stats = LatencyStats {
            stddev_us: 14.125,
            ..stats
        };

        let report = BenchReport {
            schema_version: REPORT_SCHEMA_VERSION,
            mode: "quick".to_owned(),
            profile: "release".to_owned(),
            logical_cpus: 12,
            elevated: false,
            environment: EnvironmentInfo {
                os: "windows".to_owned(),
                arch: "x86_64".to_owned(),
                logical_cpus: 12,
                elevated: false,
                profile: "release".to_owned(),
                gpu_adapter: None,
                gpu_backend: "skipped".to_owned(),
            },
            baseline_rss_mb: 14.25,
            baseline_private_mb: 9.5,
            cpu_and_latency: CpuAndLatencyReport {
                taskbar_layout_p50_us: 120.5,
                taskbar_layout_p95_us: 180.0,
                taskbar_layout_stats: stats.clone(),
                studio_layout_p50_us: 210.25,
                studio_layout_stats: stats.clone(),
                spring_10k_wall_ms: 0.45,
                gpu_frame_p50_ms: None,
                gpu_frame_stats: None,
                indexer_query_config_ext_rs_p50_ms: 2.1,
                indexer_query_stats: stats.clone(),
                iocp_watcher_idle_host_cpu_pct: 0.05,
            },
            ram: RamReport {
                gpu_has_liquid_glass: None,
                gpu_overlay_private_delta_mb: None,
                gpu_shared_extra_window_delta_mb: None,
                gpu_after_trim_private_mb: None,
                gpu_studio_private_delta_mb: None,
                gpu_studio_reclaimed_mb: None,
                studio_post_drop_residual_mb: None,
                soa_entries: 50_000,
                soa_total_mb: 4.5,
                soa_bytes_per_entry: 94.37,
                soa_spare_capacity_ratio: 1.01,
                snapshot_hydrate_peak_delta_mb: 4.2,
                snapshot_hydrate_peak_ratio: 1.05,
                crawl_intermediate_bytes_per_entry: 48.5,
                multi_watcher_private_delta_mb: 0.4,
            },
            real_fs_workload: RealFsWorkloadReport {
                fixture_entries: 1200,
                fixture_dirs: 60,
                fixture_crawl_ms: 15.0,
                fixture_query_config_rs: stats,
                workspace_crawl_entries: 64,
                workspace_crawl_ms: 2.5,
            },
            storage: StorageReport {
                snapshot_bytes: 4_000_000,
                snapshot_disk_bytes_per_entry: 80.0,
                snapshot_save_ms: 12.0,
                mmap_open_ms: 0.5,
                mmap_hydrate_ms: 4.2,
                taskbar_order_bytes: 180,
                release_binaries_bytes: bins,
            },
            budgets_all_passed: false,
            budgets: vec![BudgetCheckReport {
                name: "escape\"test\\budget\n\t\u{0007}".to_owned(),
                actual: 1.5,
                limit: 2.0,
                unit: "MB (\"quoted\" \\ raw)".to_owned(),
                passed: true,
            }],
            process_standard_table: vec![ProcessStandardRow {
                subsystem: "Process baseline".to_owned(),
                private_mb: Some(9.5),
                working_set_mb: Some(14.25),
                metric: "12 CPUs / release".to_owned(),
                budget: "<= 32.0 MB priv".to_owned(),
                status: "PASS".to_owned(),
            }],
        };

        let json = serialize_report_json(&report).expect("serialize report");
        let parsed_val: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(parsed_val["schema_version"], serde_json::json!(3));
        assert!(parsed_val["environment"]["gpu_adapter"].is_null());
        assert!(parsed_val["cpu_and_latency"]["gpu_frame_p50_ms"].is_null());
        assert!(parsed_val["cpu_and_latency"]["gpu_frame_stats"].is_null());
        assert!(parsed_val["ram"]["gpu_has_liquid_glass"].is_null());
        assert!(parsed_val["ram"]["gpu_shared_extra_window_delta_mb"].is_null());
        assert!(parsed_val["ram"]["gpu_after_trim_private_mb"].is_null());
        assert!(parsed_val["storage"]["release_binaries_bytes"]["kanso-missing.exe"].is_null());
        assert_eq!(
            parsed_val["process_standard_table"][0]["status"],
            serde_json::json!("PASS")
        );

        let round_tripped: BenchReport = serde_json::from_str(&json).expect("deserialize report");
        assert_eq!(round_tripped, report);
    }
}

//! Windows integration tests for Issue #20: native taskbar recovery lifecycle,
//! in-process exit hooks (normal exit, Ctrl+Break/Ctrl+C console control, panic),
//! out-of-process watchdog recovery after forced termination (`TerminateProcess`),
//! and single-controller race exclusion.
//!
//! Safety (`CONTRIBUTING.md` §4): Every test uses isolated per-test named kernel objects
//! (`Local\KansoRecoveryTest_*`) and file/atomic callbacks — NEVER mutating the live desktop.

#![cfg(target_os = "windows")]

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use kanso_win32::shell::{
    CleanExitSignal, ShellControllerLock, WatchdogOutcome, install_emergency_restore_hooks_with,
    mark_process_clean_exit, register_process_clean_exit_signal, run_watchdog_wait,
};
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

static TEST_MARKER_PATH: OnceLock<PathBuf> = OnceLock::new();
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

fn unique_test_names(tag: &str) -> (String, String, PathBuf, PathBuf) {
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let event_name = format!("Local\\KansoRecoveryTestEvent_{tag}_{pid}_{seq}_{nonce}");
    let mutex_name = format!("Local\\KansoRecoveryTestMutex_{tag}_{pid}_{seq}_{nonce}");
    let dir = std::env::temp_dir();
    let ready_path = dir.join(format!("kanso_rec_ready_{tag}_{pid}_{seq}_{nonce}.tmp"));
    let marker_path = dir.join(format!("kanso_rec_marker_{tag}_{pid}_{seq}_{nonce}.tmp"));
    (event_name, mutex_name, ready_path, marker_path)
}

fn child_restore_callback() {
    if let Some(path) = TEST_MARKER_PATH.get() {
        let _ = std::fs::write(path, b"in-process-restored");
    }
}

fn wait_for_file(path: &PathBuf, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn spawn_child_scenario(
    mode: &str,
    event_name: &str,
    mutex_name: &str,
    ready_path: &PathBuf,
    marker_path: &PathBuf,
    new_process_group: bool,
) -> Child {
    let exe = std::env::current_exe().expect("current test exe");
    let mut cmd = Command::new(exe);
    cmd.args([
        "--ignored",
        "--exact",
        "child_recovery_scenario_worker",
        "--nocapture",
    ])
    .env("KANSO_TEST_MODE", mode)
    .env("KANSO_TEST_EVENT", event_name)
    .env("KANSO_TEST_MUTEX", mutex_name)
    .env("KANSO_TEST_READY", ready_path)
    .env("KANSO_TEST_MARKER", marker_path)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    if new_process_group {
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    cmd.spawn().expect("spawn isolated child test process")
}

/// Self-invoked child helper process for real OS exit/signal/panic/TerminateProcess tests.
#[test]
#[ignore]
fn child_recovery_scenario_worker() {
    let mode = std::env::var("KANSO_TEST_MODE").expect("KANSO_TEST_MODE");
    let event_name = std::env::var("KANSO_TEST_EVENT").expect("KANSO_TEST_EVENT");
    let mutex_name = std::env::var("KANSO_TEST_MUTEX").expect("KANSO_TEST_MUTEX");
    let ready_path = PathBuf::from(std::env::var("KANSO_TEST_READY").expect("KANSO_TEST_READY"));
    let marker_path =
        PathBuf::from(std::env::var("KANSO_TEST_MARKER").expect("KANSO_TEST_MARKER"));
    let _ = TEST_MARKER_PATH.set(marker_path);

    let _lock = ShellControllerLock::try_acquire(&mutex_name).expect("child acquire test mutex");
    let sig = CleanExitSignal::create(&event_name).expect("child create CleanExitSignal");
    register_process_clean_exit_signal(sig);
    install_emergency_restore_hooks_with(child_restore_callback);

    // Notify parent test that mutex, CleanExitSignal, and hooks are armed.
    std::fs::write(&ready_path, b"ready").expect("write ready marker");

    match mode.as_str() {
        "normal" => {
            std::thread::sleep(Duration::from_millis(80));
            child_restore_callback();
            mark_process_clean_exit();
        }
        "panic" => {
            std::thread::sleep(Duration::from_millis(80));
            panic!("simulated daemon panic for issue #20");
        }
        "ctrl_break" | "forced_kill" => {
            // Stay alive until interrupted by CTRL_BREAK_EVENT or killed by TerminateProcess.
            std::thread::sleep(Duration::from_secs(15));
        }
        other => panic!("unexpected KANSO_TEST_MODE={other}"),
    }
}

#[test]
fn normal_exit_restores_in_process_and_watchdog_does_not_double_restore() {
    let (event_name, mutex_name, ready_path, marker_path) = unique_test_names("normal");
    let mut child = spawn_child_scenario(
        "normal",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        false,
    );
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    let watchdog_recoveries = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&watchdog_recoveries);
    let outcome = run_watchdog_wait(child.id(), &event_name, &mutex_name, move || {
        count_clone.fetch_add(1, Ordering::SeqCst);
    });
    let status = child.wait().expect("wait normal child");
    assert!(status.success());
    assert_eq!(outcome, WatchdogOutcome::ParentExitedCleanly);
    assert_eq!(watchdog_recoveries.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_to_string(&marker_path).expect("in-process restore marker"),
        "in-process-restored"
    );

    let _ = std::fs::remove_file(&ready_path);
    let _ = std::fs::remove_file(&marker_path);
}

#[test]
fn panic_hook_restores_in_process_and_signals_clean_exit() {
    let (event_name, mutex_name, ready_path, marker_path) = unique_test_names("panic");
    let mut child = spawn_child_scenario(
        "panic",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        false,
    );
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    let watchdog_recoveries = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&watchdog_recoveries);
    let outcome = run_watchdog_wait(child.id(), &event_name, &mutex_name, move || {
        count_clone.fetch_add(1, Ordering::SeqCst);
    });
    let status = child.wait().expect("wait panicking child");
    assert!(!status.success(), "panicking child must exit non-zero");
    assert_eq!(outcome, WatchdogOutcome::ParentExitedCleanly);
    assert_eq!(watchdog_recoveries.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_to_string(&marker_path).expect("panic hook must write restore marker"),
        "in-process-restored"
    );

    let _ = std::fs::remove_file(&ready_path);
    let _ = std::fs::remove_file(&marker_path);
}

#[test]
fn ctrl_break_console_handler_restores_in_process_and_signals_clean_exit() {
    let (event_name, mutex_name, ready_path, marker_path) = unique_test_names("ctrl_break");
    let mut child = spawn_child_scenario(
        "ctrl_break",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        true,
    );
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    let child_pid = child.id();
    let watchdog_recoveries = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&watchdog_recoveries);
    let ev = event_name.clone();
    let mx = mutex_name.clone();
    let wd_handle = std::thread::spawn(move || {
        run_watchdog_wait(child_pid, &ev, &mx, move || {
            count_clone.fetch_add(1, Ordering::SeqCst);
        })
    });
    std::thread::sleep(Duration::from_millis(50));

    // SAFETY: Sending `CTRL_BREAK_EVENT` strictly to the child's isolated process group (`child_pid`).
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child_pid) };
    if sent != 0 {
        let outcome = wd_handle.join().expect("join watchdog");
        let _ = child.wait();
        assert_eq!(outcome, WatchdogOutcome::ParentExitedCleanly);
        assert_eq!(watchdog_recoveries.load(Ordering::SeqCst), 0);
        assert_eq!(
            std::fs::read_to_string(&marker_path)
                .expect("SetConsoleCtrlHandler must run in-process restore"),
            "in-process-restored"
        );
    } else {
        // Headless environment with no attached console: verify forced kill still recovers cleanly.
        let _ = child.kill();
        let _ = child.wait();
        let outcome = wd_handle.join().expect("join watchdog");
        assert_eq!(outcome, WatchdogOutcome::RecoveredAfterAbnormalExit);
        assert_eq!(watchdog_recoveries.load(Ordering::SeqCst), 1);
    }

    let _ = std::fs::remove_file(&ready_path);
    let _ = std::fs::remove_file(&marker_path);
}

#[test]
fn forced_termination_via_terminate_process_triggers_watchdog_recovery() {
    let (event_name, mutex_name, ready_path, marker_path) = unique_test_names("forced_kill");
    let mut child = spawn_child_scenario(
        "forced_kill",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        false,
    );
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    let child_pid = child.id();
    let watchdog_recoveries = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&watchdog_recoveries);
    let ev = event_name.clone();
    let mx = mutex_name.clone();
    let wd_handle = std::thread::spawn(move || {
        run_watchdog_wait(child_pid, &ev, &mx, move || {
            count_clone.fetch_add(1, Ordering::SeqCst);
        })
    });
    std::thread::sleep(Duration::from_millis(50));

    // `Child::kill()` invokes Win32 `TerminateProcess` — in-process handlers CANNOT run.
    child.kill().expect("TerminateProcess on child");
    let _ = child.wait();

    let outcome = wd_handle.join().expect("join watchdog");
    assert_eq!(outcome, WatchdogOutcome::RecoveredAfterAbnormalExit);
    assert_eq!(watchdog_recoveries.load(Ordering::SeqCst), 1);
    assert!(
        !marker_path.exists(),
        "in-process handler must not have executed under TerminateProcess"
    );

    let _ = std::fs::remove_file(&ready_path);
    let _ = std::fs::remove_file(&marker_path);
}

#[test]
fn watchdog_skips_recovery_when_competing_controller_holds_instance_mutex() {
    let (event_name, mutex_name, ready_path, marker_path) = unique_test_names("competing");
    let mut child = spawn_child_scenario(
        "forced_kill",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        false,
    );
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    let child_pid = child.id();
    // Simulate a watchdog that already opened `clean_event` before the child crashed,
    // then kill the child and acquire the instance mutex to model a competing daemon.
    let _keep_event = CleanExitSignal::create(&event_name).expect("watchdog keeps event open");
    child.kill().expect("TerminateProcess on child");
    let _ = child.wait();

    let _new_daemon_lock =
        ShellControllerLock::try_acquire(&mutex_name).expect("new daemon acquires mutex");
    let recoveries = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&recoveries);
    let outcome = run_watchdog_wait(child_pid, &event_name, &mutex_name, move || {
        count_clone.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(outcome, WatchdogOutcome::SkippedCompetingController);
    assert_eq!(
        recoveries.load(Ordering::SeqCst),
        0,
        "watchdog must never mutate shell while another controller holds the instance mutex"
    );

    let _ = std::fs::remove_file(&ready_path);
    let _ = std::fs::remove_file(&marker_path);
}

#[test]
fn concurrent_watchdogs_on_forced_termination_never_double_restore_or_race() {
    let (event_name, mutex_name, ready_path, marker_path) = unique_test_names("race");
    let mut child = spawn_child_scenario(
        "forced_kill",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        false,
    );
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    let child_pid = child.id();
    let active_in_recover = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));
    let total_recoveries = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..3 {
        let ev = event_name.clone();
        let mx = mutex_name.clone();
        let active = Arc::clone(&active_in_recover);
        let max_c = Arc::clone(&max_concurrent);
        let total = Arc::clone(&total_recoveries);
        handles.push(std::thread::spawn(move || {
            run_watchdog_wait(child_pid, &ev, &mx, move || {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(now, Ordering::SeqCst);
                total.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(40));
                active.fetch_sub(1, Ordering::SeqCst);
            })
        }));
    }
    std::thread::sleep(Duration::from_millis(60));

    child.kill().expect("TerminateProcess on child");
    let _ = child.wait();

    let outcomes: Vec<WatchdogOutcome> = handles
        .into_iter()
        .map(|h| h.join().expect("join racing watchdog"))
        .collect();
    let recovered_count = outcomes
        .iter()
        .filter(|o| **o == WatchdogOutcome::RecoveredAfterAbnormalExit)
        .count();
    assert_eq!(
        recovered_count, 1,
        "exactly one watchdog must perform recovery across racing watchdogs: {outcomes:?}"
    );
    assert_eq!(total_recoveries.load(Ordering::SeqCst), 1);
    assert_eq!(
        max_concurrent.load(Ordering::SeqCst),
        1,
        "recovery callbacks must never execute concurrently"
    );

    let _ = std::fs::remove_file(&ready_path);
    let _ = std::fs::remove_file(&marker_path);
}

#[test]
fn watchdog_skips_recovery_when_clean_event_is_missing_after_fast_exit() {
    let (event_name, mutex_name, _ready_path, _marker_path) = unique_test_names("missing_ev");
    let non_self_pid = std::process::id().wrapping_add(1).max(1);
    let recoveries = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&recoveries);
    let outcome = run_watchdog_wait(non_self_pid, &event_name, &mutex_name, move || {
        count_clone.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(outcome, WatchdogOutcome::ParentExitedCleanly);
    assert_eq!(recoveries.load(Ordering::SeqCst), 0);
}

#[test]
fn watchdog_rejects_self_pid_as_invalid_configuration() {
    let (event_name, mutex_name, _ready_path, _marker_path) = unique_test_names("self_pid");
    let recoveries = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&recoveries);
    let outcome = run_watchdog_wait(std::process::id(), &event_name, &mutex_name, move || {
        count_clone.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(outcome, WatchdogOutcome::InvalidConfiguration);
    assert_eq!(recoveries.load(Ordering::SeqCst), 0);
}

#[test]
fn shell_controller_lock_reacquires_abandoned_mutex_after_forced_termination() {
    let (event_name, mutex_name, ready_path, marker_path) = unique_test_names("abandoned");
    let mut child = spawn_child_scenario(
        "forced_kill",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        false,
    );
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    // Child holds the mutex; killing it abandons the Win32 mutex cleanly.
    child.kill().expect("TerminateProcess on child");
    let _ = child.wait();

    // Real mutex ownership via `WAIT_ABANDONED` lets the next controller acquire immediately.
    let lock = ShellControllerLock::try_acquire(&mutex_name)
        .expect("must acquire abandoned mutex after forced termination");
    assert!(
        ShellControllerLock::try_acquire(&mutex_name).is_none(),
        "second in-process acquisition must fail while held"
    );
    let mx_clone = mutex_name.clone();
    let other_thread_acquired = std::thread::spawn(move || {
        ShellControllerLock::try_acquire(&mx_clone).is_some()
    })
    .join()
    .expect("join contending thread");
    assert!(
        !other_thread_acquired,
        "contending thread must not acquire held mutex"
    );
    drop(lock);

    // Dropping releases ownership so a subsequent acquire succeeds.
    assert!(ShellControllerLock::try_acquire(&mutex_name).is_some());

    let _ = std::fs::remove_file(&ready_path);
    let _ = std::fs::remove_file(&marker_path);
}

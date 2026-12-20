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
use std::sync::{Arc, Barrier, OnceLock};
use std::time::{Duration, Instant};

use kanso_win32::shell::{
    CleanExitSignal, ShellControllerLock, WatchdogOutcome, install_emergency_restore_hooks_with,
    mark_process_clean_exit, register_process_clean_exit_signal, run_watchdog_wait,
};
use windows_sys::Win32::System::Console::{
    AllocConsole, CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent, GetConsoleWindow,
};
use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};

static TEST_MARKER_PATH: OnceLock<PathBuf> = OnceLock::new();
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

struct TestProcessGuard {
    child: Option<Child>,
    files: Vec<PathBuf>,
}

impl TestProcessGuard {
    fn new(child: Child, files: Vec<PathBuf>) -> Self {
        Self {
            child: Some(child),
            files,
        }
    }

    fn id(&self) -> u32 {
        self.child.as_ref().expect("child present").id()
    }

    fn kill_and_wait(&mut self) {
        if let Some(ref mut child) = self.child {
            child.kill().expect("TerminateProcess on child");
            let _ = child.wait();
        }
    }

    fn wait(&mut self) -> std::process::ExitStatus {
        self.child
            .as_mut()
            .expect("child present")
            .wait()
            .expect("wait child process")
    }
}

impl Drop for TestProcessGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
        for f in &self.files {
            let _ = std::fs::remove_file(f);
        }
    }
}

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

    if mode == "ctrl_break_console_driver" {
        // SAFETY: Allocates a private console for this isolated helper process so
        // `GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, ...)` works on headless CI runners.
        unsafe {
            let _ = AllocConsole();
            let console_hwnd = GetConsoleWindow();
            if !console_hwnd.is_null() {
                ShowWindow(console_hwnd, SW_HIDE);
            }
        }
        let (gc_event, gc_mutex, gc_ready, gc_marker) = unique_test_names("ctrl_break_gc");
        let gc_child = spawn_child_scenario(
            "ctrl_break",
            &gc_event,
            &gc_mutex,
            &gc_ready,
            &gc_marker,
            true,
        );
        let mut gc = TestProcessGuard::new(gc_child, vec![gc_ready.clone(), gc_marker.clone()]);
        assert!(wait_for_file(&gc_ready, Duration::from_secs(5)));

        let gc_pid = gc.id();
        let _keep_event = CleanExitSignal::create(&gc_event).expect("driver keep event open");
        let barrier = Arc::new(Barrier::new(2));
        let b_wd = Arc::clone(&barrier);
        let watchdog_recoveries = Arc::new(AtomicUsize::new(0));
        let count_clone = Arc::clone(&watchdog_recoveries);
        let ev = gc_event.clone();
        let mx = gc_mutex.clone();
        let wd_handle = std::thread::spawn(move || {
            b_wd.wait();
            run_watchdog_wait(gc_pid, &ev, &mx, move || {
                count_clone.fetch_add(1, Ordering::SeqCst);
            })
        });
        barrier.wait();

        // SAFETY: Sending `CTRL_BREAK_EVENT` strictly to the grandchild's isolated process group.
        let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, gc_pid) };
        assert_ne!(
            sent, 0,
            "GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT) failed even with AllocConsole"
        );
        let outcome = wd_handle.join().expect("join driver watchdog");
        let _ = gc.wait();
        assert_eq!(outcome, WatchdogOutcome::ParentExitedCleanly);
        assert_eq!(watchdog_recoveries.load(Ordering::SeqCst), 0);
        assert_eq!(
            std::fs::read_to_string(&gc_marker)
                .expect("SetConsoleCtrlHandler must run in-process restore"),
            "in-process-restored"
        );
        std::fs::write(&marker_path, b"console-driver-ok").expect("write driver marker");
        std::fs::write(&ready_path, b"ready").expect("write driver ready");
        return;
    }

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
    let child = spawn_child_scenario(
        "normal",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        false,
    );
    let mut guard = TestProcessGuard::new(child, vec![ready_path.clone(), marker_path.clone()]);
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    let watchdog_recoveries = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&watchdog_recoveries);
    let outcome = run_watchdog_wait(guard.id(), &event_name, &mutex_name, move || {
        count_clone.fetch_add(1, Ordering::SeqCst);
    });
    let status = guard.wait();
    assert!(status.success());
    assert_eq!(outcome, WatchdogOutcome::ParentExitedCleanly);
    assert_eq!(watchdog_recoveries.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_to_string(&marker_path).expect("in-process restore marker"),
        "in-process-restored"
    );
}

#[test]
fn panic_hook_restores_in_process_and_signals_clean_exit() {
    let (event_name, mutex_name, ready_path, marker_path) = unique_test_names("panic");
    let child = spawn_child_scenario(
        "panic",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        false,
    );
    let mut guard = TestProcessGuard::new(child, vec![ready_path.clone(), marker_path.clone()]);
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    let watchdog_recoveries = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&watchdog_recoveries);
    let outcome = run_watchdog_wait(guard.id(), &event_name, &mutex_name, move || {
        count_clone.fetch_add(1, Ordering::SeqCst);
    });
    let status = guard.wait();
    assert!(!status.success(), "panicking child must exit non-zero");
    assert_eq!(outcome, WatchdogOutcome::ParentExitedCleanly);
    assert_eq!(watchdog_recoveries.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_to_string(&marker_path).expect("panic hook must write restore marker"),
        "in-process-restored"
    );
}

#[test]
fn ctrl_break_console_handler_restores_in_process_and_signals_clean_exit() {
    let (event_name, mutex_name, ready_path, marker_path) = unique_test_names("ctrl_break");
    let child = spawn_child_scenario(
        "ctrl_break",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        true,
    );
    let mut guard = TestProcessGuard::new(child, vec![ready_path.clone(), marker_path.clone()]);
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    let child_pid = guard.id();
    let keep_event = CleanExitSignal::create(&event_name).expect("keep clean event open");
    let barrier = Arc::new(Barrier::new(2));
    let b_wd = Arc::clone(&barrier);
    let watchdog_recoveries = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&watchdog_recoveries);
    let ev = event_name.clone();
    let mx = mutex_name.clone();
    let wd_handle = std::thread::spawn(move || {
        b_wd.wait();
        run_watchdog_wait(child_pid, &ev, &mx, move || {
            count_clone.fetch_add(1, Ordering::SeqCst);
        })
    });
    barrier.wait();

    // SAFETY: Sending `CTRL_BREAK_EVENT` strictly to the child's isolated process group (`child_pid`).
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child_pid) };
    if sent != 0 {
        let outcome = wd_handle.join().expect("join watchdog");
        let _ = guard.wait();
        drop(keep_event);
        assert_eq!(outcome, WatchdogOutcome::ParentExitedCleanly);
        assert_eq!(watchdog_recoveries.load(Ordering::SeqCst), 0);
        assert_eq!(
            std::fs::read_to_string(&marker_path)
                .expect("SetConsoleCtrlHandler must run in-process restore"),
            "in-process-restored"
        );
    } else {
        // Headless runner without an attached console: clean up this child and run an isolated
        // helper process that allocates a hidden console (`AllocConsole`) so `SetConsoleCtrlHandler`
        // is genuinely exercised rather than silently bypassed.
        keep_event.mark_clean_exit();
        guard.kill_and_wait();
        let _ = wd_handle.join();
        drop(guard);
        drop(keep_event);

        let (drv_ev, drv_mx, drv_ready, drv_marker) = unique_test_names("ctrl_break_drv");
        let drv_child = spawn_child_scenario(
            "ctrl_break_console_driver",
            &drv_ev,
            &drv_mx,
            &drv_ready,
            &drv_marker,
            false,
        );
        let mut drv_guard =
            TestProcessGuard::new(drv_child, vec![drv_ready.clone(), drv_marker.clone()]);
        let status = drv_guard.wait();
        assert!(
            status.success(),
            "ctrl_break_console_driver failed to exercise SetConsoleCtrlHandler"
        );
        assert_eq!(
            std::fs::read_to_string(&drv_marker).expect("driver marker"),
            "console-driver-ok"
        );
    }
}

#[test]
fn forced_termination_via_terminate_process_triggers_watchdog_recovery() {
    let (event_name, mutex_name, ready_path, marker_path) = unique_test_names("forced_kill");
    let child = spawn_child_scenario(
        "forced_kill",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        false,
    );
    let mut guard = TestProcessGuard::new(child, vec![ready_path.clone(), marker_path.clone()]);
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    let child_pid = guard.id();
    let _keep_event = CleanExitSignal::create(&event_name).expect("keep clean event open");
    let barrier = Arc::new(Barrier::new(2));
    let b_wd = Arc::clone(&barrier);
    let watchdog_recoveries = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&watchdog_recoveries);
    let ev = event_name.clone();
    let mx = mutex_name.clone();
    let wd_handle = std::thread::spawn(move || {
        b_wd.wait();
        run_watchdog_wait(child_pid, &ev, &mx, move || {
            count_clone.fetch_add(1, Ordering::SeqCst);
        })
    });
    barrier.wait();

    // `Child::kill()` invokes Win32 `TerminateProcess` — in-process handlers CANNOT run.
    guard.kill_and_wait();

    let outcome = wd_handle.join().expect("join watchdog");
    assert_eq!(outcome, WatchdogOutcome::RecoveredAfterAbnormalExit);
    assert_eq!(watchdog_recoveries.load(Ordering::SeqCst), 1);
    assert!(
        !marker_path.exists(),
        "in-process handler must not have executed under TerminateProcess"
    );
}

#[test]
fn watchdog_skips_recovery_when_competing_controller_holds_instance_mutex() {
    let (event_name, mutex_name, ready_path, marker_path) = unique_test_names("competing");
    let child = spawn_child_scenario(
        "forced_kill",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        false,
    );
    let mut guard = TestProcessGuard::new(child, vec![ready_path.clone(), marker_path.clone()]);
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    let child_pid = guard.id();
    // Simulate a watchdog that already opened `clean_event` before the child crashed,
    // then kill the child and acquire the instance mutex to model a competing daemon.
    let _keep_event = CleanExitSignal::create(&event_name).expect("watchdog keeps event open");
    guard.kill_and_wait();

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
}

#[test]
fn concurrent_watchdogs_on_forced_termination_never_double_restore_or_race() {
    let (event_name, mutex_name, ready_path, marker_path) = unique_test_names("race");
    let child = spawn_child_scenario(
        "forced_kill",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        false,
    );
    let mut guard = TestProcessGuard::new(child, vec![ready_path.clone(), marker_path.clone()]);
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    let child_pid = guard.id();
    // Keep the named event alive across all 3 watchdog threads so a late thread cannot observe
    // `OpenEventW == NULL` after the winning watchdog finishes and drops its handle.
    let _keep_event = CleanExitSignal::create(&event_name).expect("keep clean event open");
    let barrier = Arc::new(Barrier::new(4));
    let active_in_recover = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));
    let total_recoveries = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..3 {
        let ev = event_name.clone();
        let mx = mutex_name.clone();
        let b = Arc::clone(&barrier);
        let active = Arc::clone(&active_in_recover);
        let max_c = Arc::clone(&max_concurrent);
        let total = Arc::clone(&total_recoveries);
        handles.push(std::thread::spawn(move || {
            b.wait();
            run_watchdog_wait(child_pid, &ev, &mx, move || {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(now, Ordering::SeqCst);
                total.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(40));
                active.fetch_sub(1, Ordering::SeqCst);
            })
        }));
    }
    barrier.wait();

    guard.kill_and_wait();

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
    let child = spawn_child_scenario(
        "forced_kill",
        &event_name,
        &mutex_name,
        &ready_path,
        &marker_path,
        false,
    );
    let mut guard = TestProcessGuard::new(child, vec![ready_path.clone(), marker_path.clone()]);
    assert!(wait_for_file(&ready_path, Duration::from_secs(5)));

    // Child holds the mutex; killing it abandons the Win32 mutex cleanly.
    guard.kill_and_wait();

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
}

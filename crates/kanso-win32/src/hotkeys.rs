//! Zero-registry global `Win + 1`..`Win + 0` (and `Win + Shift + 1..0`) and `Win + A` keyboard hook.
//!
//! ## Lifecycle Contract
//!
//! - Uses a single process-wide in-memory `WH_KEYBOARD_LL` hook thread paired with dedicated
//!   off-thread dispatch workers so `low_level_kb_proc` never blocks on application work or locks.
//! - [`try_start_win_number_hook`] / [`start_win_number_hook`] are idempotent: calling start while
//!   already active replaces the dispatch handler cleanly (joining the old dispatch worker first)
//!   without installing a second OS hook or leaking threads.
//! - [`set_notch_toggle_handler`] replaces any prior `Win + A` dispatch worker deterministically.
//! - [`stop_win_number_hook`] is idempotent, clears all global channels/flags, posts `WM_QUIT`
//!   to the hook thread, unhooks `WH_KEYBOARD_LL`, and joins the hook and dispatch threads before
//!   returning. Never invoke it from `shell::restore_native_taskbar_now()` (Invariant #4).

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use thiserror::Error;

/// Structured error returned by [`try_start_win_number_hook`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum HotkeyError {
    #[error("global keyboard hook requires Windows")]
    UnsupportedPlatform,
    #[error("failed to spawn keyboard hook thread: {0}")]
    ThreadSpawnFailed(String),
    #[error("SetWindowsHookExW(WH_KEYBOARD_LL) failed (os_error={os_error:?})")]
    HookInstallFailed { os_error: Option<u32> },
    #[error("keyboard hook thread terminated before confirming installation")]
    StartupInterrupted,
}

impl HotkeyError {
    /// Returns `true` when callers can retry installing the hook without restarting the process.
    #[must_use]
    pub const fn is_recoverable(&self) -> bool {
        matches!(
            self,
            Self::StartupInterrupted | Self::ThreadSpawnFailed(_) | Self::HookInstallFailed { .. }
        )
    }
}

/// Trigger emitted when the user presses `Win + 1..0` (or `Win + Shift + 1..0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WinNumberHotkey {
    /// Zero-based taskbar slot index (`0` = `Win+1` ... `9` = `Win+0`).
    pub slot_index: usize,
    /// `true` when `Shift` was held (`Win + Shift + <num>` -> launch a new instance).
    pub new_instance: bool,
}

/// Virtual key code for `'A'` (`Win + A` toggles Kanso Notch and suppresses native Quick Settings).
pub const VK_NOTCH_TOGGLE: u32 = 0x41;

/// Virtual key code for `Space` (`Alt + Space` toggles Kanso Quick Search).
pub const VK_SEARCH_TOGGLE: u32 = 0x20;

/// Maps Win32 virtual key codes `'1'..='9'` and `'0'` to zero-based taskbar indices `0..=9`.
#[must_use]
pub const fn map_vk_to_taskbar_slot(vk: u32) -> Option<usize> {
    match vk {
        0x31..=0x39 => Some((vk - 0x31) as usize),
        0x30 => Some(9),
        _ => None,
    }
}

/// Returns `true` while the background `WH_KEYBOARD_LL` hook thread is installed and active.
#[must_use]
pub fn is_hook_active() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_imp::is_hook_active()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Registers or replaces an optional `Win + A` toggle handler for **Kanso Notch** on the shared
/// `WH_KEYBOARD_LL` hook, suppressing Windows' native Quick Settings flyout while enabled.
pub fn set_notch_toggle_handler<F>(enabled: Arc<AtomicBool>, on_toggle: F)
where
    F: Fn() + Send + Sync + 'static,
{
    #[cfg(target_os = "windows")]
    {
        win_imp::set_notch_toggle_handler(enabled, on_toggle);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (enabled, on_toggle);
    }
}

/// Registers or replaces an optional `Alt + Space` toggle handler for **Kanso Quick Search** on
/// the shared `WH_KEYBOARD_LL` hook.
pub fn set_search_toggle_handler<F>(enabled: Arc<AtomicBool>, on_toggle: F)
where
    F: Fn() + Send + Sync + 'static,
{
    #[cfg(target_os = "windows")]
    {
        win_imp::set_search_toggle_handler(enabled, on_toggle);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (enabled, on_toggle);
    }
}

/// Starts (or replaces the handler of) the background `WH_KEYBOARD_LL` thread, waiting until the
/// hook is installed and reporting any OS or thread startup failure explicitly.
pub fn try_start_win_number_hook<F>(
    enabled: Arc<AtomicBool>,
    on_trigger: F,
) -> Result<(), HotkeyError>
where
    F: Fn(WinNumberHotkey) + Send + Sync + 'static,
{
    #[cfg(target_os = "windows")]
    {
        win_imp::try_start_win_number_hook(enabled, on_trigger)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (enabled, on_trigger);
        Err(HotkeyError::UnsupportedPlatform)
    }
}

/// Starts the background `WH_KEYBOARD_LL` thread and invokes `on_trigger` off the hook thread.
pub fn start_win_number_hook<F>(enabled: Arc<AtomicBool>, on_trigger: F)
where
    F: Fn(WinNumberHotkey) + Send + Sync + 'static,
{
    let _ = try_start_win_number_hook(enabled, on_trigger);
}

/// Stops, unhooks, and joins the `WH_KEYBOARD_LL` hook and all dispatch threads cleanly.
///
/// Strictly idempotent and safe to invoke multiple times.
pub fn stop_win_number_hook() {
    #[cfg(target_os = "windows")]
    {
        win_imp::stop_win_number_hook();
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use super::*;
    use std::mem::size_of;
    use std::ptr::null_mut;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::thread::JoinHandle;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{GetLastError, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
        VK_CONTROL, VK_LWIN, VK_MENU, VK_NONAME, VK_RWIN, VK_SHIFT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_NOREMOVE,
        PeekMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
        WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    struct HookLifecycle {
        hook_thread: Option<JoinHandle<()>>,
        win_dispatch_thread: Option<JoinHandle<()>>,
        notch_dispatch_thread: Option<JoinHandle<()>>,
        search_dispatch_thread: Option<JoinHandle<()>>,
    }

    impl HookLifecycle {
        const fn new() -> Self {
            Self {
                hook_thread: None,
                win_dispatch_thread: None,
                notch_dispatch_thread: None,
                search_dispatch_thread: None,
            }
        }
    }

    static LIFECYCLE: Mutex<HookLifecycle> = Mutex::new(HookLifecycle::new());
    static HOOK_ENABLED: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
    static HOTKEY_TX: Mutex<Option<Sender<WinNumberHotkey>>> = Mutex::new(None);
    static NOTCH_ENABLED: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
    static NOTCH_TX: Mutex<Option<Sender<()>>> = Mutex::new(None);
    static NOTCH_KEY_HELD: AtomicBool = AtomicBool::new(false);
    static SEARCH_ENABLED: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
    static SEARCH_TX: Mutex<Option<Sender<()>>> = Mutex::new(None);
    static SEARCH_KEY_HELD: AtomicBool = AtomicBool::new(false);
    static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);

    pub fn is_hook_active() -> bool {
        HOOK_THREAD_ID.load(Ordering::Acquire) != 0
    }

    fn is_enabled() -> bool {
        // Non-blocking try_lock inside low-level keyboard hook prevents ever stalling OS input.
        HOOK_ENABLED
            .try_lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|flag| flag.load(Ordering::Relaxed)))
            .unwrap_or(false)
    }

    fn is_notch_enabled() -> bool {
        NOTCH_ENABLED
            .try_lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|flag| flag.load(Ordering::Relaxed)))
            .unwrap_or(false)
    }

    fn is_search_enabled() -> bool {
        SEARCH_ENABLED
            .try_lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|flag| flag.load(Ordering::Relaxed)))
            .unwrap_or(false)
    }

    fn key_down(vk: u16) -> bool {
        // SAFETY: Querying virtual key state has no pointer invariants.
        let state = unsafe { GetAsyncKeyState(i32::from(vk)) };
        (state as u16 & 0x8000) != 0
    }

    fn suppress_start_menu_on_win_release() {
        let mut inputs = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_NONAME,
                        wScan: 0,
                        dwFlags: 0,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_NONAME,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
        ];
        // SAFETY: Passing stack-allocated valid `INPUT` structs; `VK_NONAME` is marked `LLKHF_INJECTED` so the hook ignores it.
        unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_mut_ptr(),
                size_of::<INPUT>() as i32,
            );
        }
    }

    /// Dispatches a `WinNumberHotkey` non-blockingly from the hook callback (or tests).
    /// Returns `true` if a live receiver accepted the message, `false` if disconnected/absent.
    pub(super) fn try_dispatch_win_hotkey(hotkey: WinNumberHotkey) -> bool {
        let Ok(mut guard) = HOTKEY_TX.try_lock() else {
            return false;
        };
        let Some(tx) = guard.as_ref() else {
            return false;
        };
        if tx.send(hotkey).is_err() {
            // Receiver disconnected; clear stale Sender immediately.
            *guard = None;
            return false;
        }
        true
    }

    /// Dispatches a `Win + A` notch toggle non-blockingly from the hook callback (or tests).
    pub(super) fn try_dispatch_notch_toggle() -> bool {
        let Ok(mut guard) = NOTCH_TX.try_lock() else {
            return false;
        };
        let Some(tx) = guard.as_ref() else {
            return false;
        };
        if tx.send(()).is_err() {
            *guard = None;
            return false;
        }
        true
    }

    /// Dispatches an `Alt + Space` quick-search toggle non-blockingly from the hook callback (or tests).
    pub(super) fn try_dispatch_search_toggle() -> bool {
        let Ok(mut guard) = SEARCH_TX.try_lock() else {
            return false;
        };
        let Some(tx) = guard.as_ref() else {
            return false;
        };
        if tx.send(()).is_err() {
            *guard = None;
            return false;
        }
        true
    }

    unsafe extern "system" fn low_level_kb_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 {
            let msg = wparam as u32;
            // SAFETY: `lparam` points to a valid `KBDLLHOOKSTRUCT` when `code >= 0` in `WH_KEYBOARD_LL`.
            let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            if msg == WM_KEYUP || msg == WM_SYSKEYUP {
                if kb.vkCode == VK_NOTCH_TOGGLE {
                    NOTCH_KEY_HELD.store(false, Ordering::Release);
                } else if kb.vkCode == VK_SEARCH_TOGGLE {
                    SEARCH_KEY_HELD.store(false, Ordering::Release);
                }
            } else if (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN)
                && (kb.flags & LLKHF_INJECTED) == 0
            {
                let win_held = key_down(VK_LWIN) || key_down(VK_RWIN);
                let ctrl_held = key_down(VK_CONTROL);
                let alt_held = key_down(VK_MENU);
                let shift_held = key_down(VK_SHIFT);
                if alt_held
                    && !win_held
                    && !ctrl_held
                    && !shift_held
                    && kb.vkCode == VK_SEARCH_TOGGLE
                    && is_search_enabled()
                {
                    if !SEARCH_KEY_HELD.swap(true, Ordering::AcqRel) {
                        let _ = try_dispatch_search_toggle();
                    }
                    suppress_start_menu_on_win_release();
                    return 1;
                }
                let ctrl_or_alt = ctrl_held || alt_held;
                if win_held && !ctrl_or_alt {
                    if kb.vkCode == VK_NOTCH_TOGGLE && !shift_held && is_notch_enabled() {
                        if !NOTCH_KEY_HELD.swap(true, Ordering::AcqRel) {
                            let _ = try_dispatch_notch_toggle();
                        }
                        suppress_start_menu_on_win_release();
                        return 1;
                    }
                    if is_enabled()
                        && let Some(slot_index) = map_vk_to_taskbar_slot(kb.vkCode)
                    {
                        let new_instance = shift_held;
                        let _ = try_dispatch_win_hotkey(WinNumberHotkey {
                            slot_index,
                            new_instance,
                        });
                        suppress_start_menu_on_win_release();
                        return 1;
                    }
                }
            }
        }

        // SAFETY: Forwarding unhandled events to the next hook in the Windows hook chain.
        unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
    }

    pub fn set_notch_toggle_handler<F>(enabled: Arc<AtomicBool>, on_toggle: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        install_notch_toggle_handler_with(enabled, on_toggle, |rx, cb| {
            std::thread::Builder::new()
                .name("kanso-notch-hotkey-dispatch".to_owned())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        cb();
                    }
                })
        });
    }

    pub(super) fn install_notch_toggle_handler_with<F, S>(
        enabled: Arc<AtomicBool>,
        on_toggle: F,
        spawn_fn: S,
    ) -> bool
    where
        F: Fn() + Send + Sync + 'static,
        S: FnOnce(mpsc::Receiver<()>, F) -> std::io::Result<JoinHandle<()>>,
    {
        // Clear prior sender & enabled flag and move old JoinHandle out before dropping LIFECYCLE
        // so joining never deadlocks if a callback re-enters any hotkeys lifecycle API.
        let old = {
            let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
            *NOTCH_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *NOTCH_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = None;
            NOTCH_KEY_HELD.store(false, Ordering::Release);
            lc.notch_dispatch_thread.take()
        };
        if let Some(old_handle) = old {
            let _ = old_handle.join();
        }

        let (tx, rx) = mpsc::channel::<()>();
        match spawn_fn(rx, on_toggle) {
            Ok(handle) => {
                let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
                *NOTCH_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
                *NOTCH_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = Some(enabled);
                lc.notch_dispatch_thread = Some(handle);
                true
            }
            Err(_) => {
                // Keep `NOTCH_ENABLED == None` so Win+A is never hijacked when spawn fails.
                false
            }
        }
    }

    pub fn set_search_toggle_handler<F>(enabled: Arc<AtomicBool>, on_toggle: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        install_search_toggle_handler_with(enabled, on_toggle, |rx, cb| {
            std::thread::Builder::new()
                .name("kanso-search-hotkey-dispatch".to_owned())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        cb();
                    }
                })
        });
    }

    pub(super) fn install_search_toggle_handler_with<F, S>(
        enabled: Arc<AtomicBool>,
        on_toggle: F,
        spawn_fn: S,
    ) -> bool
    where
        F: Fn() + Send + Sync + 'static,
        S: FnOnce(mpsc::Receiver<()>, F) -> std::io::Result<JoinHandle<()>>,
    {
        let old = {
            let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
            *SEARCH_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *SEARCH_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = None;
            SEARCH_KEY_HELD.store(false, Ordering::Release);
            lc.search_dispatch_thread.take()
        };
        if let Some(old_handle) = old {
            let _ = old_handle.join();
        }

        let (tx, rx) = mpsc::channel::<()>();
        match spawn_fn(rx, on_toggle) {
            Ok(handle) => {
                let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
                *SEARCH_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
                *SEARCH_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = Some(enabled);
                lc.search_dispatch_thread = Some(handle);
                true
            }
            Err(_) => {
                // Keep `SEARCH_ENABLED == None` so Alt+Space is never hijacked when spawn fails.
                false
            }
        }
    }

    pub fn try_start_win_number_hook<F>(
        enabled: Arc<AtomicBool>,
        on_trigger: F,
    ) -> Result<(), HotkeyError>
    where
        F: Fn(WinNumberHotkey) + Send + Sync + 'static,
    {
        try_start_win_number_hook_inner(enabled, on_trigger, Duration::from_secs(2), None)
    }

    pub(super) fn try_start_win_number_hook_inner<F>(
        enabled: Arc<AtomicBool>,
        on_trigger: F,
        startup_timeout: Duration,
        pre_install_delay: Option<Duration>,
    ) -> Result<(), HotkeyError>
    where
        F: Fn(WinNumberHotkey) + Send + Sync + 'static,
    {
        // Detach any prior dispatch thread while holding LIFECYCLE, then join outside the lock.
        let old_dispatch = {
            let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
            *HOTKEY_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
            lc.win_dispatch_thread.take()
        };
        if let Some(old) = old_dispatch {
            let _ = old.join();
        }

        let (tx, rx) = mpsc::channel::<WinNumberHotkey>();
        let dispatch_handle = std::thread::Builder::new()
            .name("kanso-win-hotkey-dispatch".to_owned())
            .spawn(move || {
                while let Ok(hotkey) = rx.recv() {
                    on_trigger(hotkey);
                }
            })
            .map_err(|e| HotkeyError::ThreadSpawnFailed(e.to_string()))?;

        // Check if an active hook thread already exists; otherwise detach any stale finished handle.
        let stale_hook = {
            let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
            *HOOK_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = Some(enabled);
            *HOTKEY_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
            lc.win_dispatch_thread = Some(dispatch_handle);
            if lc.hook_thread.is_some() && HOOK_THREAD_ID.load(Ordering::Acquire) != 0 {
                return Ok(());
            }
            lc.hook_thread.take()
        };
        if let Some(stale) = stale_hook {
            let _ = stale.join();
        }

        let cancel_startup = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel_startup.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, u32>>(1);
        let hook_handle = match std::thread::Builder::new()
            .name("kanso-win-hotkey-hook".to_owned())
            .spawn(move || {
                if let Some(delay) = pre_install_delay {
                    std::thread::sleep(delay);
                }
                if cancel_bg.load(Ordering::Acquire) {
                    return;
                }
                // SAFETY: `GetCurrentThreadId` returns this thread's OS ID.
                let tid = unsafe { GetCurrentThreadId() };
                // Force creation of this thread's Win32 message queue BEFORE reporting readiness
                // so a subsequent `PostThreadMessageW(tid, WM_QUIT, ...)` never fails with ERROR_INVALID_THREAD_ID.
                // SAFETY: `MSG` is a POD struct where zero-initialization is valid.
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                // SAFETY: `PeekMessageW` with `PM_NOREMOVE` initializes the thread message queue.
                unsafe {
                    let _ = PeekMessageW(&raw mut msg, null_mut(), 0, 0, PM_NOREMOVE);
                }

                // SAFETY: Installing a process-wide low-level keyboard hook serviced by this message loop.
                let hook = unsafe {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_kb_proc), null_mut(), 0)
                };
                if hook.is_null() {
                    // SAFETY: Thread-local Win32 error code immediately after failed call.
                    let err = unsafe { GetLastError() };
                    let _ = ready_tx.send(Err(err));
                    return;
                }

                HOOK_THREAD_ID.store(tid, Ordering::Release);
                // Re-check cooperative cancellation AFTER publishing `HOOK_THREAD_ID` so a timed-out
                // starter can never deadlock waiting for a thread that entered `GetMessageW`.
                if cancel_bg.load(Ordering::Acquire) {
                    HOOK_THREAD_ID.store(0, Ordering::Release);
                    // SAFETY: `hook` is a valid `HHOOK` returned by `SetWindowsHookExW`.
                    unsafe {
                        UnhookWindowsHookEx(hook);
                    }
                    return;
                }
                let _ = ready_tx.send(Ok(tid));

                loop {
                    // SAFETY: Pumping thread messages until `WM_QUIT` or fatal error (`-1`).
                    let ret = unsafe { GetMessageW(&raw mut msg, null_mut(), 0, 0) };
                    if ret <= 0 {
                        break;
                    }
                }

                // SAFETY: `hook` is a valid `HHOOK` returned by `SetWindowsHookExW`.
                unsafe {
                    UnhookWindowsHookEx(hook);
                }
                HOOK_THREAD_ID.store(0, Ordering::Release);
            }) {
            Ok(h) => h,
            Err(e) => {
                let rollback_dispatch = {
                    let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
                    *HOTKEY_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    *HOOK_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    lc.win_dispatch_thread.take()
                };
                if let Some(d) = rollback_dispatch {
                    let _ = d.join();
                }
                return Err(HotkeyError::ThreadSpawnFailed(e.to_string()));
            }
        };

        // Wait for hook readiness WITHOUT holding `LIFECYCLE`.
        match ready_rx.recv_timeout(startup_timeout) {
            Ok(Ok(_tid)) => {
                let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
                lc.hook_thread = Some(hook_handle);
                Ok(())
            }
            Ok(Err(os_err)) => {
                let _ = hook_handle.join();
                let rollback_dispatch = {
                    let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
                    *HOTKEY_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    *HOOK_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    lc.win_dispatch_thread.take()
                };
                if let Some(d) = rollback_dispatch {
                    let _ = d.join();
                }
                Err(HotkeyError::HookInstallFailed {
                    os_error: Some(os_err),
                })
            }
            Err(_) => {
                // Signal cooperative cancellation and post `WM_QUIT` if the hook thread already
                // published `HOOK_THREAD_ID` before observing `cancel_startup`.
                cancel_startup.store(true, Ordering::Release);
                let mut tid = HOOK_THREAD_ID.swap(0, Ordering::AcqRel);
                if tid == 0
                    && let Ok(Ok(late_tid)) = ready_rx.try_recv()
                {
                    tid = late_tid;
                }
                if tid != 0 {
                    // SAFETY: Posting `WM_QUIT` to our own hook thread whose message queue was
                    // initialized prior to storing `HOOK_THREAD_ID`.
                    unsafe {
                        let _ = PostThreadMessageW(tid, WM_QUIT, 0, 0);
                    }
                }
                let _ = hook_handle.join();
                let rollback_dispatch = {
                    let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
                    *HOTKEY_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    *HOOK_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    lc.win_dispatch_thread.take()
                };
                if let Some(d) = rollback_dispatch {
                    let _ = d.join();
                }
                Err(HotkeyError::StartupInterrupted)
            }
        }
    }

    pub fn stop_win_number_hook() {
        let (hook_handle, dispatch_handle, notch_handle, search_handle) = {
            let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
            *HOOK_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *HOTKEY_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *NOTCH_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *NOTCH_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = None;
            NOTCH_KEY_HELD.store(false, Ordering::Release);
            *SEARCH_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *SEARCH_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = None;
            SEARCH_KEY_HELD.store(false, Ordering::Release);

            let tid = HOOK_THREAD_ID.swap(0, Ordering::AcqRel);
            if tid != 0 {
                // SAFETY: Posting `WM_QUIT` to our own hook thread ID whose message queue was created
                // prior to startup confirmation.
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, 0, 0);
                }
            }
            (
                lc.hook_thread.take(),
                lc.win_dispatch_thread.take(),
                lc.notch_dispatch_thread.take(),
                lc.search_dispatch_thread.take(),
            )
        };
        if let Some(h) = hook_handle {
            let _ = h.join();
        }
        if let Some(h) = dispatch_handle {
            let _ = h.join();
        }
        if let Some(h) = notch_handle {
            let _ = h.join();
        }
        if let Some(h) = search_handle {
            let _ = h.join();
        }
    }

    #[cfg(test)]
    pub(super) fn is_notch_enabled_for_test() -> bool {
        is_notch_enabled()
    }

    #[cfg(test)]
    pub(super) fn is_search_enabled_for_test() -> bool {
        is_search_enabled()
    }

    #[cfg(test)]
    pub(super) fn current_hook_tid() -> u32 {
        HOOK_THREAD_ID.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn install_disconnected_sender_for_test() {
        let (tx, rx) = mpsc::channel::<WinNumberHotkey>();
        drop(rx);
        *HOTKEY_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    }

    #[cfg(test)]
    pub(super) fn has_live_threads() -> bool {
        let lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
        lc.hook_thread.is_some()
            || lc.win_dispatch_thread.is_some()
            || lc.notch_dispatch_thread.is_some()
            || lc.search_dispatch_thread.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_digit_keys_to_taskbar_slots() {
        assert_eq!(map_vk_to_taskbar_slot(0x31), Some(0)); // '1'
        assert_eq!(map_vk_to_taskbar_slot(0x35), Some(4)); // '5'
        assert_eq!(map_vk_to_taskbar_slot(0x39), Some(8)); // '9'
        assert_eq!(map_vk_to_taskbar_slot(0x30), Some(9)); // '0'
        assert_eq!(map_vk_to_taskbar_slot(0x41), None); // 'A'
    }

    #[cfg(target_os = "windows")]
    static HOTKEY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(target_os = "windows")]
    #[test]
    fn hook_lifecycle_supports_repeated_start_replacement_disconnect_and_clean_stop() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let _guard = HOTKEY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // Idempotent stop before any start.
        stop_win_number_hook();
        stop_win_number_hook();
        assert!(!is_hook_active());
        assert!(!win_imp::has_live_threads());

        let enabled = Arc::new(AtomicBool::new(true));
        let hits_v1 = Arc::new(AtomicUsize::new(0));
        let hits_v1_bg = Arc::clone(&hits_v1);
        try_start_win_number_hook(Arc::clone(&enabled), move |_hk| {
            hits_v1_bg.fetch_add(1, Ordering::AcqRel);
        })
        .expect("initial hook start must succeed");
        assert!(is_hook_active());
        let tid1 = win_imp::current_hook_tid();
        assert_ne!(tid1, 0);

        assert!(win_imp::try_dispatch_win_hotkey(WinNumberHotkey {
            slot_index: 0,
            new_instance: false,
        }));
        for _ in 0..50 {
            if hits_v1.load(Ordering::Acquire) >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(hits_v1.load(Ordering::Acquire), 1);

        // Repeated start replaces handler cleanly WITHOUT spawning a duplicate OS hook thread.
        let hits_v2 = Arc::new(AtomicUsize::new(0));
        let hits_v2_bg = Arc::clone(&hits_v2);
        try_start_win_number_hook(Arc::clone(&enabled), move |_hk| {
            // Simulate non-trivial dispatch work so shutdown during dispatch is exercised too.
            std::thread::sleep(Duration::from_millis(15));
            hits_v2_bg.fetch_add(1, Ordering::AcqRel);
        })
        .expect("handler replacement must succeed");
        assert_eq!(
            win_imp::current_hook_tid(),
            tid1,
            "repeated start must reuse existing hook thread (no duplicate hook)"
        );

        // Notch handler registration + replacement.
        let notch_hits = Arc::new(AtomicUsize::new(0));
        let nh1 = Arc::clone(&notch_hits);
        set_notch_toggle_handler(Arc::clone(&enabled), move || {
            nh1.fetch_add(1, Ordering::AcqRel);
        });
        let nh2 = Arc::clone(&notch_hits);
        set_notch_toggle_handler(Arc::clone(&enabled), move || {
            nh2.fetch_add(10, Ordering::AcqRel);
        });
        assert!(win_imp::try_dispatch_notch_toggle());
        for _ in 0..50 {
            if notch_hits.load(Ordering::Acquire) >= 10 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(notch_hits.load(Ordering::Acquire), 10);

        // Trigger key dispatch and call stop_win_number_hook() while dispatch work is in flight.
        assert!(win_imp::try_dispatch_win_hotkey(WinNumberHotkey {
            slot_index: 2,
            new_instance: true,
        }));
        stop_win_number_hook();
        assert_eq!(hits_v2.load(Ordering::Acquire), 1);
        assert_eq!(hits_v1.load(Ordering::Acquire), 1);
        assert!(!is_hook_active());
        assert!(!win_imp::has_live_threads());

        // Receiver disconnect clears stale sender cleanly without panicking or blocking.
        win_imp::install_disconnected_sender_for_test();
        assert!(!win_imp::try_dispatch_win_hotkey(WinNumberHotkey {
            slot_index: 1,
            new_instance: false,
        }));

        // Repeated stop after shutdown remains strictly idempotent.
        stop_win_number_hook();
        assert!(!is_hook_active());
        assert!(!win_imp::has_live_threads());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn issue67_startup_timeout_cancels_cleanly_and_failed_notch_spawn_does_not_enable_hijack() {
        use std::time::Duration;

        let _guard = HOTKEY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        stop_win_number_hook();

        // 1. Hook startup timeout must cooperatively cancel and roll back without deadlocking LIFECYCLE.
        let enabled = Arc::new(AtomicBool::new(true));
        let res = win_imp::try_start_win_number_hook_inner(
            enabled.clone(),
            |_| {},
            Duration::from_millis(5),
            Some(Duration::from_millis(40)),
        );
        assert_eq!(res, Err(HotkeyError::StartupInterrupted));
        assert!(!is_hook_active());
        assert!(!win_imp::has_live_threads());

        // Subsequent normal start & stop must succeed immediately (LIFECYCLE not deadlocked).
        try_start_win_number_hook(enabled.clone(), |_| {}).expect("normal start after timeout");
        assert!(is_hook_active());
        stop_win_number_hook();
        assert!(!is_hook_active());

        // 2. Failed notch dispatch thread spawn must NOT publish NOTCH_ENABLED (prevents Win+A hijack).
        let notch_enabled = Arc::new(AtomicBool::new(true));
        let ok = win_imp::install_notch_toggle_handler_with(
            notch_enabled.clone(),
            || {},
            |_rx, _cb| Err(std::io::Error::other("simulated spawn failure")),
        );
        assert!(!ok);
        assert!(!win_imp::is_notch_enabled_for_test());
        assert!(!win_imp::has_live_threads());

        // Successful notch dispatch spawn publishes NOTCH_ENABLED cleanly and tears down on stop.
        set_notch_toggle_handler(notch_enabled, || {});
        assert!(win_imp::is_notch_enabled_for_test());
        stop_win_number_hook();
        assert!(!win_imp::is_notch_enabled_for_test());
        assert!(!win_imp::has_live_threads());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn search_hotkey_handler_registers_replaces_rolls_back_and_stops_cleanly() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let _guard = HOTKEY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        stop_win_number_hook();

        let enabled = Arc::new(AtomicBool::new(true));
        let ok = win_imp::install_search_toggle_handler_with(
            enabled.clone(),
            || {},
            |_rx, _cb| Err(std::io::Error::other("simulated search spawn failure")),
        );
        assert!(!ok);
        assert!(!win_imp::is_search_enabled_for_test());
        assert!(!win_imp::has_live_threads());

        let hits = Arc::new(AtomicUsize::new(0));
        let h1 = Arc::clone(&hits);
        set_search_toggle_handler(enabled.clone(), move || {
            h1.fetch_add(1, Ordering::AcqRel);
        });
        let h2 = Arc::clone(&hits);
        set_search_toggle_handler(enabled, move || {
            h2.fetch_add(7, Ordering::AcqRel);
        });
        assert!(win_imp::is_search_enabled_for_test());
        assert!(win_imp::try_dispatch_search_toggle());
        for _ in 0..50 {
            if hits.load(Ordering::Acquire) >= 7 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(hits.load(Ordering::Acquire), 7);

        stop_win_number_hook();
        assert!(!win_imp::is_search_enabled_for_test());
        assert!(!win_imp::has_live_threads());
    }

    #[test]
    fn hotkey_errors_expose_only_operational_diagnostics() {
        let errs = [
            HotkeyError::UnsupportedPlatform,
            HotkeyError::HookInstallFailed { os_error: Some(5) },
            HotkeyError::StartupInterrupted,
            HotkeyError::ThreadSpawnFailed("resource limit".to_owned()),
        ];
        for err in &errs {
            let msg = format!("{err}");
            assert!(!msg.is_empty());
            assert!(!msg.contains("HWND"));
            assert!(!msg.contains("C:\\"));
        }
        assert!(
            HotkeyError::HookInstallFailed { os_error: Some(5) }
                .to_string()
                .contains("os_error=Some(5)")
        );
    }
}

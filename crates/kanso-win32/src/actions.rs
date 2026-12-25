//! Live desktop window switching, application launching, and Windows 11 shell triggers.

/// Focuses `hwnd` (restoring it if minimized), without minimizing an already-focused window.
pub fn focus_window(hwnd: isize) {
    #[cfg(target_os = "windows")]
    {
        win_imp::focus_window(hwnd);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
    }
}

/// Focuses `hwnd` (restoring it if minimized), or minimizes it if it is already focused.
pub fn focus_or_toggle_window(hwnd: isize) {
    #[cfg(target_os = "windows")]
    {
        win_imp::focus_or_toggle_window(hwnd);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
    }
}

/// Minimizes the target window.
pub fn minimize_window(hwnd: isize) {
    #[cfg(target_os = "windows")]
    {
        win_imp::minimize_window(hwnd);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
    }
}

/// Sends `WM_CLOSE` to politely close the target window.
pub fn close_window(hwnd: isize) {
    #[cfg(target_os = "windows")]
    {
        win_imp::close_window(hwnd);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd;
    }
}

/// Launches a `.lnk` shortcut or executable via `ShellExecuteW`.
pub fn launch_shortcut(path: &str) {
    #[cfg(target_os = "windows")]
    {
        win_imp::launch_shortcut(path);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
    }
}

/// Opens the native Windows 11 Start Menu (`Win`).
pub fn open_start_menu() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(None);
    }
}

/// Opens Windows Search (`Win + S`).
pub fn open_search() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(Some(0x53)); // 'S'
    }
}

/// Formats the `/select,"<path>"` argument passed to `explorer.exe`.
///
/// Rejects empty paths, embedded NUL/CR/LF control characters, and double quotes so the argument
/// string can never break out of quoting.
pub(crate) fn format_explorer_select_arg(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.contains(['\0', '\r', '\n', '"']) {
        return None;
    }
    Some(format!("/select,\"{trimmed}\""))
}

/// Reveals `path` inside File Explorer (`explorer.exe /select,"<path>"`).
pub fn reveal_in_explorer(path: &str) {
    let Some(arg) = format_explorer_select_arg(path) else {
        return;
    };
    #[cfg(target_os = "windows")]
    {
        win_imp::reveal_in_explorer(&arg);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = arg;
    }
}

/// Opens Windows Task View (`Win + Tab`).
pub fn open_task_view() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(Some(0x09)); // VK_TAB
    }
}

/// Toggles system media play/pause (`VK_MEDIA_PLAY_PAUSE`).
pub fn media_play_pause() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_single_vk(0xB3);
    }
}

/// Skips to the next media track (`VK_MEDIA_NEXT_TRACK`).
pub fn media_next() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_single_vk(0xB0);
    }
}

/// Skips to the previous media track (`VK_MEDIA_PREV_TRACK`).
pub fn media_prev() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_single_vk(0xB1);
    }
}

/// Toggles master system volume mute (`VK_VOLUME_MUTE`).
pub fn toggle_volume_mute() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_single_vk(0xAD);
    }
}

/// Decreases master system volume (`VK_VOLUME_DOWN`).
pub fn volume_down() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_single_vk(0xAE);
    }
}

/// Increases master system volume (`VK_VOLUME_UP`).
pub fn volume_up() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_single_vk(0xAF);
    }
}

/// Opens a Windows Settings page (`ms-settings:...` URI) via `ShellExecuteW` without touching the registry.
pub fn open_settings_uri(uri: &str) {
    if !uri.starts_with("ms-settings:") {
        return;
    }
    launch_shortcut(uri);
}

/// Opens the native Windows Project / Display Switch flyout (`Win + P`).
pub fn open_project_flyout() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(Some(0x50)); // 'P'
    }
}

/// Opens Windows Quick Settings (`Win + A`).
pub fn open_quick_settings() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(Some(0x41)); // 'A'
    }
}

/// Opens Windows Notification Center & Calendar (`Win + N`).
pub fn open_notifications() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(Some(0x4E)); // 'N'
    }
}

/// Toggles Show Desktop (`Win + D`).
pub fn show_desktop() {
    #[cfg(target_os = "windows")]
    {
        win_imp::send_win_chord(Some(0x44)); // 'D'
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use std::mem::size_of;
    use std::ptr::null;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_LWIN,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, GetForegroundWindow, GetWindowThreadProcessId, HWND_TOP,
        IsHungAppWindow, IsIconic, IsWindow, PostMessageW, SW_MINIMIZE, SW_RESTORE, SW_SHOWNORMAL,
        SWP_ASYNCWINDOWPOS, SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow, SetWindowPos,
        ShowWindowAsync, SwitchToThisWindow, WM_CLOSE,
    };

    /// Rejects null, `HWND_BROADCAST` (`0xFFFF`), sentinel pseudo-handles, and stale/invalid HWNDs.
    pub(super) fn is_valid_target_hwnd(hwnd_val: isize) -> bool {
        if hwnd_val == 0 || hwnd_val == 0xFFFF || hwnd_val == -1 || hwnd_val == -2 {
            return false;
        }
        let hwnd = hwnd_val as HWND;
        // SAFETY: `IsWindow` safely validates whether `hwnd` refers to a live window handle.
        unsafe { IsWindow(hwnd) != 0 }
    }

    pub fn focus_window(hwnd_val: isize) {
        if !is_valid_target_hwnd(hwnd_val) {
            return;
        }
        let hwnd = hwnd_val as HWND;
        // SAFETY: Validating live HWND and performing non-blocking async restore/foreground activation.
        unsafe {
            if IsIconic(hwnd) != 0 {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }

            let fg = GetForegroundWindow();
            let cur_tid = GetCurrentThreadId();
            let fg_tid = if !fg.is_null() {
                GetWindowThreadProcessId(fg, std::ptr::null_mut())
            } else {
                0
            };
            let mut target_pid: u32 = 0;
            let target_tid = GetWindowThreadProcessId(hwnd, &raw mut target_pid);
            if target_pid != 0 {
                let _ = AllowSetForegroundWindow(target_pid);
            }

            // Never call `AttachThreadInput`, `SetWindowPos`, or `SwitchToThisWindow` synchronously
            // against a hung window, which would stall our UI thread.
            let fg_hung = !fg.is_null() && IsHungAppWindow(fg) != 0;
            let target_hung = IsHungAppWindow(hwnd) != 0;

            let attached_fg = !fg_hung
                && fg_tid != 0
                && fg_tid != cur_tid
                && AttachThreadInput(cur_tid, fg_tid, 1) != 0;
            let attached_target = !target_hung
                && target_tid != 0
                && target_tid != cur_tid
                && target_tid != fg_tid
                && AttachThreadInput(cur_tid, target_tid, 1) != 0;

            if !target_hung {
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
                );
            }
            let ok = SetForegroundWindow(hwnd) != 0;

            if attached_target {
                AttachThreadInput(cur_tid, target_tid, 0);
            }
            if attached_fg {
                AttachThreadInput(cur_tid, fg_tid, 0);
            }

            if !target_hung && (!ok || GetForegroundWindow() != hwnd) {
                SwitchToThisWindow(hwnd, 1);
            }
        }
    }

    pub fn focus_or_toggle_window(hwnd_val: isize) {
        if !is_valid_target_hwnd(hwnd_val) {
            return;
        }
        let hwnd = hwnd_val as HWND;
        // SAFETY: Valid live `HWND` verified by `is_valid_target_hwnd`.
        unsafe {
            let fg = GetForegroundWindow();
            if fg == hwnd && IsIconic(hwnd) == 0 {
                let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
                return;
            }
        }
        focus_window(hwnd_val);
    }

    pub fn minimize_window(hwnd_val: isize) {
        if !is_valid_target_hwnd(hwnd_val) {
            return;
        }
        let hwnd = hwnd_val as HWND;
        // SAFETY: Valid live window handle verified by `IsWindow`; async call avoids blocking on hung apps.
        unsafe {
            let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
        }
    }

    pub fn close_window(hwnd_val: isize) {
        if !is_valid_target_hwnd(hwnd_val) {
            return;
        }
        let hwnd = hwnd_val as HWND;
        // SAFETY: Valid live window handle verified by `IsWindow` (never `HWND_BROADCAST`).
        unsafe {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
    }

    pub fn launch_shortcut(path: &str) {
        if path.trim().is_empty() {
            return;
        }
        let open_w: Vec<u16> = "open\0".encode_utf16().collect();
        let file_w: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: Null-terminated UTF-16 verb and file path passed to `ShellExecuteW`.
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                open_w.as_ptr(),
                file_w.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            );
        }
    }

    pub fn reveal_in_explorer(select_arg: &str) {
        let open_w: Vec<u16> = "open\0".encode_utf16().collect();
        let explorer_w: Vec<u16> = "explorer.exe\0".encode_utf16().collect();
        let params_w: Vec<u16> = select_arg
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: Null-terminated UTF-16 verb, executable, and validated `/select,"..."` argument.
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                open_w.as_ptr(),
                explorer_w.as_ptr(),
                params_w.as_ptr(),
                null(),
                SW_SHOWNORMAL,
            );
        }
    }

    fn key_input(vk: u16, flags: u32) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    pub fn send_single_vk(vk: u16) {
        let inputs = [key_input(vk, 0), key_input(vk, KEYEVENTF_KEYUP)];
        // SAFETY: Contiguous array of two initialized `INPUT` structs.
        unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            );
        }
    }

    pub fn send_win_chord(key: Option<u16>) {
        let mut inputs = [
            key_input(VK_LWIN, 0),
            key_input(VK_LWIN, KEYEVENTF_KEYUP),
            key_input(0, 0),
            key_input(0, 0),
        ];
        let count = if let Some(vk) = key {
            inputs[1] = key_input(vk, 0);
            inputs[2] = key_input(vk, KEYEVENTF_KEYUP);
            inputs[3] = key_input(VK_LWIN, KEYEVENTF_KEYUP);
            4u32
        } else {
            2u32
        };
        // SAFETY: First `count` elements of stack-allocated `inputs` are initialized `INPUT` structs.
        unsafe {
            SendInput(count, inputs.as_ptr(), size_of::<INPUT>() as i32);
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn format_explorer_select_arg_validates_and_quotes_paths() {
        assert_eq!(
            format_explorer_select_arg("C:\\Users\\demo\\file.rs"),
            Some("/select,\"C:\\Users\\demo\\file.rs\"".to_owned())
        );
        assert_eq!(
            format_explorer_select_arg("  C:\\My Folder\\notes.txt  "),
            Some("/select,\"C:\\My Folder\\notes.txt\"".to_owned())
        );
        assert_eq!(format_explorer_select_arg(""), None);
        assert_eq!(format_explorer_select_arg("   \t  "), None);
        assert_eq!(format_explorer_select_arg("C:\\bad\0path.txt"), None);
        assert_eq!(format_explorer_select_arg("C:\\bad\npath.txt"), None);
        assert_eq!(format_explorer_select_arg("C:\\bad\rpath.txt"), None);
        assert_eq!(format_explorer_select_arg("C:\\bad\"quote.txt"), None);
    }

    #[test]
    fn close_and_minimize_reject_null_broadcast_and_invalid_handles() {
        assert!(!win_imp::is_valid_target_hwnd(0));
        assert!(!win_imp::is_valid_target_hwnd(0xFFFF)); // HWND_BROADCAST
        assert!(!win_imp::is_valid_target_hwnd(-1)); // HWND_TOPMOST
        assert!(!win_imp::is_valid_target_hwnd(0x7FFF_1234)); // bogus stale handle
        close_window(0);
        close_window(0xFFFF);
        minimize_window(0);
        minimize_window(0xFFFF);
    }

    #[test]
    fn issue69_async_minimize_and_focus_complete_on_live_test_window() {
        use std::ptr::null_mut;
        use std::time::{Duration, Instant};
        use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
            IsIconic, MSG, PM_REMOVE, PeekMessageW, RegisterClassExW, SW_SHOWNOACTIVATE,
            ShowWindow, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
        };

        unsafe extern "system" fn test_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            // SAFETY: Default window procedure forwarding for isolated test HWND.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        let pump_until = |hwnd: HWND, expect_iconic: bool| {
            let start = Instant::now();
            // SAFETY: Draining queued async window messages on the test thread.
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                while start.elapsed() < Duration::from_millis(250) {
                    while PeekMessageW(&raw mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                        DispatchMessageW(&raw const msg);
                    }
                    if (IsIconic(hwnd) != 0) == expect_iconic {
                        return true;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                (IsIconic(hwnd) != 0) == expect_iconic
            }
        };

        let class_name: Vec<u16> = "KansoActionsAsyncTestClass\0".encode_utf16().collect();
        let title_w: Vec<u16> = "Kanso Async Action Test\0".encode_utf16().collect();
        // SAFETY: Creating and destroying an isolated test HWND owned by this test.
        unsafe {
            let hinstance = GetModuleHandleW(null_mut());
            let mut wc: WNDCLASSEXW = std::mem::zeroed();
            wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
            wc.lpfnWndProc = Some(test_wnd_proc);
            wc.hInstance = hinstance;
            wc.lpszClassName = class_name.as_ptr();
            let _ = RegisterClassExW(&raw const wc);
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title_w.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                240,
                160,
                null_mut(),
                null_mut(),
                hinstance,
                null_mut(),
            );
            assert!(!hwnd.is_null());
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

            minimize_window(hwnd as isize);
            assert!(
                pump_until(hwnd, true),
                "ShowWindowAsync(SW_MINIMIZE) must minimize HWND"
            );

            focus_window(hwnd as isize);
            assert!(
                pump_until(hwnd, false),
                "ShowWindowAsync(SW_RESTORE) must restore HWND"
            );

            let _ = DestroyWindow(hwnd);
        }
    }
}

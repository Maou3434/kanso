//! Lightweight Win32 DirectComposition overlay window (`WS_EX_NOREDIRECTIONBITMAP`),
//! native Win32 popup menus, named-mutex single-instance guard, and system tray host.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{
    CloseHandle, GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_ABANDONED,
    WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreateBitmap, CreateRectRgn, DeleteObject, RGN_OR, ScreenToClient, SetWindowRgn,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, CreateMutexW, GetCurrentThreadId, INFINITE, ReleaseMutex,
    WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    VK_A, VK_BACK, VK_C, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT,
    VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_TAB, VK_UP, VK_V,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AdjustWindowRectEx, AllowSetForegroundWindow, AppendMenuW, BringWindowToTop,
    CW_USEDEFAULT, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GWL_EXSTYLE, GWLP_USERDATA,
    GetClientRect, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, HICON, HMENU, HTCLIENT, HTTRANSPARENT, ICON_BIG, ICON_SMALL,
    ICONINFO, IDC_ARROW, IsHungAppWindow, IsIconic, LoadCursorW, MF_CHECKED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MINMAXINFO, MSG, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage,
    QS_ALLINPUT, RegisterClassExW, RegisterWindowMessageW, SW_HIDE, SW_RESTORE, SW_SHOW,
    SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SendMessageW, SetForegroundWindow, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, SwitchToThisWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD,
    TrackPopupMenuEx, TranslateMessage, WA_INACTIVE, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_ACTIVATE,
    WM_APP, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_ENDSESSION, WM_GETMINMAXINFO, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_NULL, WM_QUIT, WM_RBUTTONUP,
    WM_SETICON, WM_SIZE, WM_USER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_OVERLAPPEDWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, Result as WinResult};

use crate::layout::Rect;

/// Custom Win32 message posted by background threads to wake the UI event loop cleanly.
pub const WM_KANSO_WAKE: u32 = WM_APP + 1;
const WM_KANSO_TRAY: u32 = WM_USER + 42;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TRAY_UID: u32 = 1;
const CF_UNICODETEXT: u32 = 13;
const MAX_PASTE_CHARS: usize = 1024;

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: Matches a successful `OpenClipboard` call on the current thread.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

struct GlobalUnlockGuard(HGLOBAL);

impl Drop for GlobalUnlockGuard {
    fn drop(&mut self) {
        // SAFETY: Matches a successful `GlobalLock` call on `self.0`.
        unsafe {
            let _ = GlobalUnlock(self.0);
        }
    }
}

/// Sanitizes pasted clipboard text for single-line search input by normalizing
/// CR/LF/TAB to spaces, stripping remaining control characters, and capping length.
#[must_use]
pub fn sanitize_paste_text(raw: &str) -> String {
    raw.chars()
        .filter_map(|c| match c {
            '\r' | '\n' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .take(MAX_PASTE_CHARS)
        .collect()
}

/// Writes UTF-16 text (`CF_UNICODETEXT`) to the Windows clipboard safely.
#[must_use]
pub fn write_clipboard_text(text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();
    // SAFETY: Standard Win32 clipboard write with RAII close and error-path `GlobalFree`.
    unsafe {
        if OpenClipboard(None).is_err() {
            return false;
        }
        let _clip = ClipboardGuard;
        if EmptyClipboard().is_err() {
            return false;
        }
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            return false;
        };
        let dst = GlobalLock(hmem);
        if dst.is_null() {
            let _ = GlobalFree(Some(hmem));
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), dst.cast::<u8>(), bytes);
        let _ = GlobalUnlock(hmem);
        if SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))).is_err() {
            let _ = GlobalFree(Some(hmem));
            return false;
        }
        true
    }
}

/// Reads UTF-16 text (`CF_UNICODETEXT`) from the Windows clipboard safely.
#[must_use]
pub fn read_clipboard_text() -> Option<String> {
    // SAFETY: Standard Win32 clipboard read with RAII close and unlock guards.
    unsafe {
        OpenClipboard(None).ok()?;
        let _clip = ClipboardGuard;
        let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
        let hmem = HGLOBAL(handle.0);
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            return None;
        }
        let _unlock = GlobalUnlockGuard(hmem);
        let max_u16 = GlobalSize(hmem) / std::mem::size_of::<u16>();
        if max_u16 == 0 {
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr.cast::<u16>(), max_u16);
        let len = slice.iter().position(|&u| u == 0).unwrap_or(max_u16);
        Some(String::from_utf16_lossy(&slice[..len]))
    }
}

fn held_instance_mutexes() -> &'static Mutex<HashSet<String>> {
    static HELD: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Kernel named-mutex guard ensuring only one instance of a Kanso process runs at a time.
pub struct SingleInstanceGuard {
    handle: HANDLE,
    name: String,
}

impl SingleInstanceGuard {
    /// Attempts to acquire a named local Win32 mutex using true ownership semantics
    /// (`WaitForSingleObject(0)` returning `WAIT_OBJECT_0` or `WAIT_ABANDONED`).
    /// Returns `None` if another process or this process already owns the mutex.
    #[must_use]
    pub fn acquire(name: &str) -> Option<Self> {
        if name.is_empty() {
            return None;
        }
        {
            let mut held = held_instance_mutexes()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !held.insert(name.to_owned()) {
                return None;
            }
        }
        let release_tracking = || {
            let mut held = held_instance_mutexes()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            held.remove(name);
        };
        let wide: Vec<u16> = format!("{name}\0").encode_utf16().collect();
        // SAFETY: Creating/opening a named local mutex and acquiring ownership via zero-timeout wait.
        unsafe {
            let Ok(handle) = CreateMutexW(None, false, PCWSTR(wide.as_ptr())) else {
                release_tracking();
                return None;
            };
            let wait_res = WaitForSingleObject(handle, 0);
            if wait_res == WAIT_OBJECT_0 || wait_res == WAIT_ABANDONED {
                Some(Self {
                    handle,
                    name: name.to_owned(),
                })
            } else {
                let _ = CloseHandle(handle);
                release_tracking();
                None
            }
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        // SAFETY: Releasing mutex ownership held by this thread before closing the handle.
        unsafe {
            let _ = ReleaseMutex(self.handle);
            let _ = CloseHandle(self.handle);
        }
        let mut held = held_instance_mutexes()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        held.remove(&self.name);
    }
}

/// Navigation and editing keys forwarded by focusable [`OverlayWindow`] popups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayKey {
    Escape,
    Enter,
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Tab,
    Backspace,
    Delete,
    Home,
    End,
    SelectAll,
    Copy,
}

/// User-facing events delivered by [`OverlayWindow::wait_for_events`] / [`OverlayWindow::poll_events`].
#[derive(Clone, Debug)]
pub enum OverlayEvent {
    MouseMove {
        x_pt: f32,
        y_pt: f32,
    },
    MouseLeave,
    LeftDown {
        x_pt: f32,
        y_pt: f32,
    },
    LeftUp {
        x_pt: f32,
        y_pt: f32,
        ctrl: bool,
    },
    MouseWheel {
        delta_y: f32,
    },
    KeyDown {
        key: OverlayKey,
        ctrl: bool,
    },
    CharInput(char),
    PasteText(String),
    FocusLost,
    /// Mouse capture was lost externally (Alt+Tab, Win key, UAC, or `WM_CANCELMODE`).
    CaptureLost,
    RightClick {
        x_pt: f32,
        y_pt: f32,
        screen_x: i32,
        screen_y: i32,
    },
    TrayRightClick {
        screen_x: i32,
        screen_y: i32,
    },
    TrayLeftClick,
    /// Monitor resolution, work area, or DPI scale changed.
    DisplayChanged,
    /// `explorer.exe` restarted and broadcast `"TaskbarCreated"`.
    TaskbarCreated,
    Wake,
    Quit,
}

/// Declarative item for a native Win32 popup menu.
#[derive(Clone, Debug)]
pub enum MenuItem {
    Action {
        id: u32,
        label: String,
        checked: bool,
    },
    Submenu {
        label: String,
        items: Vec<MenuItem>,
    },
    Separator,
}

struct WindowShared {
    scale: f32,
    taskbar_created_msg: u32,
    quit_on_destroy: bool,
    focusable: bool,
    suppress_focus_lost: bool,
    pending_high_surrogate: Option<u16>,
    interactive_rects: Vec<Rect>,
    tracking_leave: bool,
    releasing_capture: bool,
    events: Vec<OverlayEvent>,
}

/// Reliably brings a focusable popup HWND to the foreground even when Windows' foreground
/// activation lock blocks a bare `SetForegroundWindow` call (e.g. triggered via global hotkey).
///
/// Safety invariants:
/// - Caller must NOT hold any `RefCell` borrow across this call because Win32 focus/activation
///   calls can synchronously re-enter `wnd_proc`.
/// - Never attaches input queues to a hung foreground window (`IsHungAppWindow`).
/// - Always detaches `AttachThreadInput` before returning.
unsafe fn force_foreground_window(hwnd: HWND) {
    // SAFETY: Caller supplies a live popup HWND owned by the current UI thread and holds no
    // `RefCell` borrow across re-entrant activation messages.
    unsafe {
        let fg = GetForegroundWindow();
        if fg == hwnd {
            let _ = SetFocus(Some(hwnd));
            return;
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let our_tid = GetCurrentThreadId();
        let fg_tid = if !fg.0.is_null() && !IsHungAppWindow(fg).as_bool() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let attached =
            fg_tid != 0 && fg_tid != our_tid && AttachThreadInput(our_tid, fg_tid, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if GetForegroundWindow() != hwnd {
            SwitchToThisWindow(hwnd, true);
        }
        let _ = SetFocus(Some(hwnd));
        if attached {
            let _ = AttachThreadInput(our_tid, fg_tid, false);
        }
    }
}

type PxRect = (i32, i32, i32, i32);

/// Borderless, per-pixel transparent DirectComposition overlay window with cross-process region click-through.
pub struct OverlayWindow {
    hwnd: HWND,
    /// Raw pointer owned via `Box::into_raw` and shared with `GWLP_USERDATA` until `Drop`
    /// clears `GWLP_USERDATA`, destroys `hwnd`, and reclaims via `Box::from_raw`.
    shared: *mut RefCell<WindowShared>,
    tray_icon: Option<HICON>,
    tray_tooltip: String,
    visible: Cell<bool>,
    click_through: Cell<bool>,
    last_region_px: RefCell<Option<Vec<PxRect>>>,
}

impl OverlayWindow {
    /// Creates a primary overlay window returning a structured [`crate::UiError`].
    pub fn try_new_ui(
        title: &str,
        x_px: i32,
        y_px: i32,
        width_px: i32,
        height_px: i32,
        scale: f32,
        exclude_from_capture: bool,
    ) -> Result<Self, crate::UiError> {
        if width_px <= 0 || height_px <= 0 {
            return Err(crate::UiError::InvalidDimensions {
                width: width_px.max(0) as u32,
                height: height_px.max(0) as u32,
            });
        }
        Self::new(
            title,
            x_px,
            y_px,
            width_px,
            height_px,
            scale,
            exclude_from_capture,
        )
        .map_err(|err| crate::UiError::WindowCreate {
            context: "overlay_window",
            code: Some(err.code().0),
        })
    }

    /// Creates an always-on-top, non-activating click-through-outside-islands primary overlay window
    /// with a system tray icon and `PostQuitMessage` on destroy.
    pub fn new(
        title: &str,
        x_px: i32,
        y_px: i32,
        width_px: i32,
        height_px: i32,
        scale: f32,
        exclude_from_capture: bool,
    ) -> WinResult<Self> {
        Self::create(
            title,
            x_px,
            y_px,
            width_px,
            height_px,
            scale,
            exclude_from_capture,
            true,
            false,
        )
    }

    /// Creates a secondary overlay window (e.g., Kanso Notch) sharing the daemon's UI thread
    /// without installing a duplicate tray icon or posting `WM_QUIT` when destroyed.
    pub fn new_secondary(
        title: &str,
        x_px: i32,
        y_px: i32,
        width_px: i32,
        height_px: i32,
        scale: f32,
        exclude_from_capture: bool,
    ) -> WinResult<Self> {
        Self::create(
            title,
            x_px,
            y_px,
            width_px,
            height_px,
            scale,
            exclude_from_capture,
            false,
            false,
        )
    }

    /// Creates a focusable, always-on-top interactive popup overlay (e.g., Kanso Quick Search)
    /// that accepts keyboard input (`WM_KEYDOWN` / `WM_CHAR`) and emits [`OverlayEvent::FocusLost`]
    /// on deactivation without installing a tray icon or posting `WM_QUIT` when destroyed.
    pub fn new_interactive_popup(
        title: &str,
        x_px: i32,
        y_px: i32,
        width_px: i32,
        height_px: i32,
        scale: f32,
        exclude_from_capture: bool,
    ) -> WinResult<Self> {
        Self::create(
            title,
            x_px,
            y_px,
            width_px,
            height_px,
            scale,
            exclude_from_capture,
            false,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        title: &str,
        x_px: i32,
        y_px: i32,
        width_px: i32,
        height_px: i32,
        scale: f32,
        exclude_from_capture: bool,
        primary: bool,
        focusable: bool,
    ) -> WinResult<Self> {
        let class_name: Vec<u16> = "KansoOverlayWindowClass\0".encode_utf16().collect();
        let title_w: Vec<u16> = format!("{title}\0").encode_utf16().collect();
        let tb_msg_name: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();

        // SAFETY: Registering our window class and creating a DirectComposition-backed popup HWND.
        unsafe {
            let taskbar_created_msg = RegisterWindowMessageW(PCWSTR(tb_msg_name.as_ptr()));
            let hinstance = GetModuleHandleW(None)?;
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinstance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);

            let mut ex_style = WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
            if !focusable {
                ex_style |= WS_EX_NOACTIVATE;
            }

            let hwnd = CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_POPUP,
                x_px,
                y_px,
                width_px.max(1),
                height_px.max(1),
                None,
                None,
                Some(hinstance.into()),
                None,
            )?;

            let shared_ptr = Box::into_raw(Box::new(RefCell::new(WindowShared {
                scale: scale.max(1.0),
                taskbar_created_msg,
                quit_on_destroy: primary,
                focusable,
                suppress_focus_lost: false,
                pending_high_surrogate: None,
                interactive_rects: Vec::new(),
                tracking_leave: false,
                releasing_capture: false,
                events: Vec::new(),
            })));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, shared_ptr as isize);

            let affinity = if exclude_from_capture {
                WDA_EXCLUDEFROMCAPTURE
            } else {
                WDA_NONE
            };
            let _ = SetWindowDisplayAffinity(hwnd, affinity);
            if focusable {
                let _ = ShowWindow(hwnd, SW_SHOW);
                force_foreground_window(hwnd);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }

            let tooltip = "Kanso Taskbar (Right-click for options)".to_owned();
            let mut win = Self {
                hwnd,
                shared: shared_ptr,
                tray_icon: None,
                tray_tooltip: tooltip,
                visible: Cell::new(true),
                click_through: Cell::new(false),
                last_region_px: RefCell::new(None),
            };
            if primary {
                win.install_tray_icon();
            }
            Ok(win)
        }
    }

    #[inline]
    fn shared(&self) -> &RefCell<WindowShared> {
        // SAFETY: `self.shared` was allocated via `Box::into_raw` and remains valid for the
        // entire lifetime of `Self`; only `Drop` reclaims it after clearing `GWLP_USERDATA`
        // and calling `DestroyWindow`.
        unsafe { &*self.shared }
    }

    #[must_use]
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    #[must_use]
    pub fn hwnd_raw(&self) -> isize {
        self.hwnd.0 as isize
    }

    /// Returns `true` when queued [`OverlayEvent`]s are waiting to be drained (Invariant #7).
    #[must_use]
    pub fn has_events(&self) -> bool {
        !self.shared().borrow().events.is_empty()
    }

    /// Drains queued [`OverlayEvent`]s for a secondary overlay without pumping Win32 messages
    /// (since the primary overlay's `wait_for_events` / `poll_events` already pumps the thread queue).
    pub fn take_events(&self) -> Vec<OverlayEvent> {
        std::mem::take(&mut self.shared().borrow_mut().events)
    }

    /// Thread-safe wakeup signal to nudge the UI message loop from worker threads.
    pub fn post_wake(hwnd_raw: isize) {
        if hwnd_raw == 0 {
            return;
        }
        // SAFETY: `PostMessageW` is thread-safe for posting custom `WM_KANSO_WAKE` notifications.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd_raw as *mut _)),
                WM_KANSO_WAKE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }

    /// Updates clickable logical rectangles so transparent gaps between islands remain
    /// click-through across all Windows processes.
    pub fn set_interactive_rects(&self, rects: Vec<Rect>) {
        let allow_input = !rects.is_empty();
        let visual = rects.clone();
        self.set_interactive_regions(rects, &visual, allow_input);
    }

    /// Updates both exact hit-test rects (for `WM_NCHITTEST`) and the cross-process Win32
    /// window region (`SetWindowRgn`) / `WS_EX_TRANSPARENT` state.
    ///
    /// - When `allow_input` is `false` (or `region_rects` is empty, e.g. during spring slide
    ///   animation or collapse), enables `WS_EX_TRANSPARENT` and clears `SetWindowRgn` so the
    ///   overlay never blocks clicks to other apps and never visually clips slide transitions.
    /// - When `allow_input` is `true`, clears `WS_EX_TRANSPARENT` and clips the HWND region to
    ///   the union of `region_rects` (in physical pixels) so transparent headroom above the bar
    ///   and gaps between Split Islands / Floating Dock pass clicks cleanly to other processes.
    pub fn set_interactive_regions(
        &self,
        interactive_rects: Vec<Rect>,
        region_rects: &[Rect],
        allow_input: bool,
    ) {
        let scale = {
            let mut st = self.shared().borrow_mut();
            st.interactive_rects = interactive_rects;
            st.scale
        };

        if !allow_input || region_rects.is_empty() {
            self.apply_click_through_style(true);
            self.apply_window_region(None);
            return;
        }

        let px_rects = compute_px_region_rects(region_rects, scale);

        if px_rects.is_empty() {
            self.apply_click_through_style(true);
            self.apply_window_region(None);
        } else {
            self.apply_click_through_style(false);
            self.apply_window_region(Some(px_rects));
        }
    }

    fn apply_click_through_style(&self, transparent: bool) {
        if self.click_through.get() == transparent {
            return;
        }
        // SAFETY: Toggling `WS_EX_LAYERED | WS_EX_TRANSPARENT` on our own overlay HWND and
        // flushing Win32's cached extended style via `SWP_FRAMECHANGED`. On Windows 10/11,
        // `WS_EX_TRANSPARENT` alone does NOT pass clicks through across processes on a
        // `WS_EX_NOREDIRECTIONBITMAP` window unless `WS_EX_LAYERED` is also set.
        unsafe {
            let cur = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let flag = (WS_EX_LAYERED | WS_EX_TRANSPARENT).0 as isize;
            let next = if transparent { cur | flag } else { cur & !flag };
            if next != cur {
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, next);
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
        self.click_through.set(transparent);
    }

    fn apply_window_region(&self, px_rects: Option<Vec<PxRect>>) {
        if *self.last_region_px.borrow() == px_rects {
            return;
        }
        // SAFETY: Building a GDI HRGN union of physical rectangles and handing ownership to
        // `SetWindowRgn` (which owns the HRGN on non-zero return).
        unsafe {
            match px_rects {
                None => {
                    let _ = SetWindowRgn(self.hwnd, None, false);
                }
                Some(ref rects) => {
                    let Some(&(x1, y1, x2, y2)) = rects.first() else {
                        let _ = SetWindowRgn(self.hwnd, None, false);
                        *self.last_region_px.borrow_mut() = None;
                        return;
                    };
                    let combined = CreateRectRgn(x1, y1, x2, y2);
                    if combined.is_invalid() {
                        return;
                    }
                    for &(rx1, ry1, rx2, ry2) in &rects[1..] {
                        let part = CreateRectRgn(rx1, ry1, rx2, ry2);
                        if !part.is_invalid() {
                            let _ = CombineRgn(Some(combined), Some(combined), Some(part), RGN_OR);
                            let _ = DeleteObject(part.into());
                        }
                    }
                    if SetWindowRgn(self.hwnd, Some(combined), false) == 0 {
                        let _ = DeleteObject(combined.into());
                        return;
                    }
                }
            }
        }
        *self.last_region_px.borrow_mut() = px_rects;
    }

    /// Shows and focuses this popup window (used by focusable interactive overlays).
    pub fn focus(&self) {
        // SAFETY: Showing and focusing our own popup HWND with no `RefCell` borrow held.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            force_foreground_window(self.hwnd);
        }
    }

    /// Suppresses or re-enables emission of [`OverlayEvent::FocusLost`] during intentional
    /// self-initiated hide/capture/re-focus sequences (e.g. `SearchHost::reposition`).
    pub fn set_suppress_focus_lost(&self, suppress: bool) {
        self.shared().borrow_mut().suppress_focus_lost = suppress;
    }

    /// Removes any already-queued [`OverlayEvent::FocusLost`] events without dropping other input.
    pub fn clear_pending_focus_lost(&self) {
        self.shared()
            .borrow_mut()
            .events
            .retain(|e| !matches!(e, OverlayEvent::FocusLost));
    }

    /// Shows or hides the overlay window without activating it (used for auto-hide collapse
    /// and clean edge recapture).
    pub fn set_visible(&self, visible: bool) {
        if self.visible.get() == visible {
            return;
        }
        // SAFETY: Updating visibility of our own popup HWND without stealing focus.
        unsafe {
            let _ = ShowWindow(self.hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
        self.visible.set(visible);
    }

    /// Repositions and resizes the overlay window in physical screen pixels without stealing focus.
    pub fn set_bounds(&self, x_px: i32, y_px: i32, width_px: i32, height_px: i32, scale: f32) {
        self.shared().borrow_mut().scale = scale.max(1.0);
        // SAFETY: Updating our own popup HWND position with `SWP_NOACTIVATE` (preserving visibility).
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND(-1isize as *mut _)), // HWND_TOPMOST
                x_px,
                y_px,
                width_px.max(1),
                height_px.max(1),
                SWP_NOACTIVATE,
            );
        }
    }

    /// Toggles `WDA_EXCLUDEFROMCAPTURE` vs `WDA_NONE` at runtime.
    pub fn set_exclude_from_capture(&self, exclude: bool) {
        // SAFETY: Updating display affinity on our own HWND.
        unsafe {
            let _ = SetWindowDisplayAffinity(
                self.hwnd,
                if exclude {
                    WDA_EXCLUDEFROMCAPTURE
                } else {
                    WDA_NONE
                },
            );
        }
    }

    /// Re-installs the system tray icon (called after `explorer.exe` broadcasts `TaskbarCreated`).
    pub fn reinstall_tray_icon(&mut self) {
        self.remove_tray_icon();
        self.install_tray_icon();
    }

    /// Blocks efficiently via `MsgWaitForMultipleObjectsEx` until a Win32 message arrives
    /// (or `timeout_ms` elapses when `Some`), then drains all queued [`OverlayEvent`]s.
    ///
    /// Returns immediately if `PeekMessageW` dispatched any Win32 messages (including messages
    /// belonging to sibling windows on this thread such as Kanso Studio's [`AppWindow`]),
    /// preventing Studio input starvation when `OverlayWindow` itself has no pending events.
    pub fn wait_for_events(&self, timeout_ms: Option<u32>) -> Vec<OverlayEvent> {
        let (initial, dispatched) = self.poll_events_with_dispatched();
        if !initial.is_empty() || dispatched {
            return initial;
        }
        // SAFETY: Sleeping the UI thread in the OS kernel until any message arrives (0% idle CPU).
        unsafe {
            let _ = MsgWaitForMultipleObjectsEx(
                None,
                timeout_ms.unwrap_or(INFINITE),
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
        }
        self.poll_events()
    }

    /// Drains all pending Win32 messages without blocking and returns high-level [`OverlayEvent`]s.
    pub fn poll_events(&self) -> Vec<OverlayEvent> {
        self.poll_events_with_dispatched().0
    }

    fn poll_events_with_dispatched(&self) -> (Vec<OverlayEvent>, bool) {
        let mut dispatched = false;
        // SAFETY: Standard Win32 non-blocking message pump on the UI thread.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                dispatched = true;
                if msg.message == WM_QUIT {
                    self.shared().borrow_mut().events.push(OverlayEvent::Quit);
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        (
            std::mem::take(&mut self.shared().borrow_mut().events),
            dispatched,
        )
    }

    /// Displays a native Win32 popup context menu at `(screen_x, screen_y)` and returns the picked item ID.
    #[must_use]
    pub fn show_popup_menu(&self, items: &[MenuItem], screen_x: i32, screen_y: i32) -> Option<u32> {
        // SAFETY: Building and tracking a temporary Win32 popup menu, then destroying it cleanly.
        unsafe {
            let hmenu = CreatePopupMenu().ok()?;
            populate_menu(hmenu, items);
            let _ = SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenuEx(
                hmenu,
                (TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD).0,
                screen_x,
                screen_y,
                self.hwnd,
                None,
            );
            // MSDN Q135788: Post WM_NULL so menu dismissal settles cleanly for future openings.
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(hmenu);
            if cmd.0 > 0 { Some(cmd.0 as u32) } else { None }
        }
    }

    fn install_tray_icon(&mut self) {
        // SAFETY: Creating a small 16×16 cyan/white Kanso grid tray icon via `Shell_NotifyIconW`.
        unsafe {
            let Some(hicon) = create_kanso_hicon(16) else {
                return;
            };
            let mut nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: TRAY_UID,
                uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                uCallbackMessage: WM_KANSO_TRAY,
                hIcon: hicon,
                ..Default::default()
            };
            let max_chars = nid.szTip.len().saturating_sub(1);
            for (dst, src) in nid
                .szTip
                .iter_mut()
                .take(max_chars)
                .zip(self.tray_tooltip.encode_utf16())
            {
                *dst = src;
            }
            if let Some(last) = nid.szTip.last_mut() {
                *last = 0;
            }
            if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                self.tray_icon = Some(hicon);
            } else {
                let _ = DestroyIcon(hicon);
            }
        }
    }

    fn remove_tray_icon(&mut self) {
        // SAFETY: Removing our tray icon and freeing its `HICON` handle.
        unsafe {
            if let Some(hicon) = self.tray_icon.take() {
                let nid = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: self.hwnd,
                    uID: TRAY_UID,
                    ..Default::default()
                };
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                let _ = DestroyIcon(hicon);
            }
        }
    }
}

impl Drop for OverlayWindow {
    fn drop(&mut self) {
        self.remove_tray_icon();
        // SAFETY: Clear `GWLP_USERDATA` and destroy our HWND strictly BEFORE reclaiming
        // `self.shared` via `Box::from_raw`, so `wnd_proc` can never observe a dangling pointer.
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
            drop(Box::from_raw(self.shared));
        }
    }
}

/// Converts logical region rectangles into physical-pixel Win32 region rectangles, clamping
/// coordinates to `>= 0` before checking `x2 > x1 && y2 > y1` so offscreen rects are dropped.
fn compute_px_region_rects(region_rects: &[Rect], scale: f32) -> Vec<PxRect> {
    region_rects
        .iter()
        .filter_map(|r| {
            let x1 = ((r.x * scale).floor() as i32).max(0);
            let y1 = ((r.y * scale).floor() as i32).max(0);
            let x2 = (((r.x + r.w) * scale).ceil() as i32).max(0);
            let y2 = (((r.y + r.h) * scale).ceil() as i32).max(0);
            if x2 > x1 && y2 > y1 {
                Some((x1, y1, x2, y2))
            } else {
                None
            }
        })
        .collect()
}

unsafe fn populate_menu(hmenu: HMENU, items: &[MenuItem]) {
    // SAFETY: Caller supplies a valid `HMENU` handle.
    unsafe {
        for item in items {
            match item {
                MenuItem::Separator => {
                    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, None);
                }
                MenuItem::Action { id, label, checked } => {
                    let text: Vec<u16> = format!("{label}\0").encode_utf16().collect();
                    let flags = MF_STRING | if *checked { MF_CHECKED } else { MF_UNCHECKED };
                    let _ = AppendMenuW(hmenu, flags, *id as usize, PCWSTR(text.as_ptr()));
                }
                MenuItem::Submenu { label, items: sub } => {
                    if let Ok(sub_menu) = CreatePopupMenu() {
                        populate_menu(sub_menu, sub);
                        let text: Vec<u16> = format!("{label}\0").encode_utf16().collect();
                        if AppendMenuW(hmenu, MF_POPUP, sub_menu.0 as usize, PCWSTR(text.as_ptr()))
                            .is_err()
                        {
                            // Ownership did not transfer to `hmenu`; destroy to avoid leaking `HMENU`.
                            let _ = DestroyMenu(sub_menu);
                        }
                    }
                }
            }
        }
    }
}

unsafe fn create_kanso_hicon(size: i32) -> Option<HICON> {
    // SAFETY: Creates a `size × size` BGRA color bitmap + monochrome mask and converts to an `HICON`.
    unsafe {
        let s = size.max(16);
        let sf = s as f32;
        let mut bgra = Vec::with_capacity((s * s * 4) as usize);
        for y in 0..s {
            let ny = (y as f32 + 0.5) / sf;
            for x in 0..s {
                let nx = (x as f32 + 0.5) / sf;
                let in_box = (0.10..=0.90).contains(&nx) && (0.10..=0.90).contains(&ny);
                let in_grid = ((0.25..=0.47).contains(&nx) || (0.53..=0.75).contains(&nx))
                    && ((0.25..=0.47).contains(&ny) || (0.53..=0.75).contains(&ny));
                if in_grid {
                    bgra.extend_from_slice(&[255, 250, 245, 255]);
                } else if in_box {
                    bgra.extend_from_slice(&[233, 165, 14, 255]);
                } else {
                    bgra.extend_from_slice(&[0, 0, 0, 0]);
                }
            }
        }
        let color_bm = CreateBitmap(s, s, 1, 32, Some(bgra.as_ptr().cast()));
        if color_bm.is_invalid() {
            return None;
        }
        let stride_bytes = ((s + 15) / 16) * 2;
        let mask_bits = vec![0u8; (stride_bytes * s) as usize];
        let mask_bm = CreateBitmap(s, s, 1, 1, Some(mask_bits.as_ptr().cast()));
        if mask_bm.is_invalid() {
            let _ = DeleteObject(color_bm.into());
            return None;
        }
        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bm,
            hbmColor: color_bm,
        };
        let icon = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(color_bm.into());
        let _ = DeleteObject(mask_bm.into());
        icon
    }
}

#[inline]
fn lparam_xy(lp: LPARAM) -> (i32, i32) {
    let x = (lp.0 & 0xFFFF) as i16 as i32;
    let y = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
}

#[inline]
fn lparam_u16_xy(lp: LPARAM) -> (u32, u32) {
    let x = (lp.0 & 0xFFFF) as u16 as u32;
    let y = ((lp.0 >> 16) & 0xFFFF) as u16 as u32;
    (x, y)
}

/// Shared pointer/capture/leave event sink implemented by both `WindowShared` and `AppWindowShared`.
trait PointerSink {
    fn scale(&self) -> f32;
    fn tracking_leave(&self) -> bool;
    fn set_tracking_leave(&mut self, value: bool);
    fn releasing_capture(&self) -> bool;
    fn set_releasing_capture(&mut self, value: bool);
    fn push_mouse_move(&mut self, x_pt: f32, y_pt: f32);
    fn push_mouse_leave(&mut self);
    fn push_left_down(&mut self, x_pt: f32, y_pt: f32);
    fn push_left_up(&mut self, x_pt: f32, y_pt: f32, ctrl: bool);
    fn push_capture_lost(&mut self);
}

impl PointerSink for WindowShared {
    fn scale(&self) -> f32 {
        self.scale
    }
    fn tracking_leave(&self) -> bool {
        self.tracking_leave
    }
    fn set_tracking_leave(&mut self, value: bool) {
        self.tracking_leave = value;
    }
    fn releasing_capture(&self) -> bool {
        self.releasing_capture
    }
    fn set_releasing_capture(&mut self, value: bool) {
        self.releasing_capture = value;
    }
    fn push_mouse_move(&mut self, x_pt: f32, y_pt: f32) {
        self.events.push(OverlayEvent::MouseMove { x_pt, y_pt });
    }
    fn push_mouse_leave(&mut self) {
        self.events.push(OverlayEvent::MouseLeave);
    }
    fn push_left_down(&mut self, x_pt: f32, y_pt: f32) {
        self.events.push(OverlayEvent::LeftDown { x_pt, y_pt });
    }
    fn push_left_up(&mut self, x_pt: f32, y_pt: f32, ctrl: bool) {
        self.events.push(OverlayEvent::LeftUp { x_pt, y_pt, ctrl });
    }
    fn push_capture_lost(&mut self) {
        self.events.push(OverlayEvent::CaptureLost);
    }
}

impl PointerSink for AppWindowShared {
    fn scale(&self) -> f32 {
        self.scale
    }
    fn tracking_leave(&self) -> bool {
        self.tracking_leave
    }
    fn set_tracking_leave(&mut self, value: bool) {
        self.tracking_leave = value;
    }
    fn releasing_capture(&self) -> bool {
        self.releasing_capture
    }
    fn set_releasing_capture(&mut self, value: bool) {
        self.releasing_capture = value;
    }
    fn push_mouse_move(&mut self, x_pt: f32, y_pt: f32) {
        self.events.push(AppWindowEvent::MouseMove { x_pt, y_pt });
    }
    fn push_mouse_leave(&mut self) {
        self.events.push(AppWindowEvent::MouseLeave);
    }
    fn push_left_down(&mut self, x_pt: f32, y_pt: f32) {
        self.events.push(AppWindowEvent::LeftDown { x_pt, y_pt });
    }
    fn push_left_up(&mut self, x_pt: f32, y_pt: f32, _ctrl: bool) {
        self.events.push(AppWindowEvent::LeftUp { x_pt, y_pt });
    }
    fn push_capture_lost(&mut self) {
        self.events.push(AppWindowEvent::CaptureLost);
    }
}

/// Unified pointer, mouse-leave, and capture state machine shared by `wnd_proc` and `app_wnd_proc`.
///
/// Enforces Invariant #6 (`releasing_capture` guard around `ReleaseCapture()`) and drops all
/// `RefCell` borrows BEFORE invoking Win32 APIs that can synchronously re-enter the window proc.
unsafe fn handle_pointer_message<S: PointerSink>(
    hwnd: HWND,
    msg: u32,
    lparam: LPARAM,
    shared: &RefCell<S>,
) -> Option<LRESULT> {
    // SAFETY: Caller invokes this from `wnd_proc` / `app_wnd_proc` with a live `hwnd` and
    // `shared` state; no `RefCell` borrow is held across any re-entrant Win32 call.
    unsafe {
        match msg {
            WM_MOUSEMOVE => {
                let (cx, cy) = lparam_xy(lparam);
                let need_track = {
                    let mut st = shared.borrow_mut();
                    let scale = st.scale();
                    st.push_mouse_move(cx as f32 / scale, cy as f32 / scale);
                    !st.tracking_leave()
                };
                if need_track {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if TrackMouseEvent(&mut tme).is_ok() {
                        shared.borrow_mut().set_tracking_leave(true);
                    }
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                let mut st = shared.borrow_mut();
                st.set_tracking_leave(false);
                st.push_mouse_leave();
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                let (cx, cy) = lparam_xy(lparam);
                SetCapture(hwnd);
                let mut st = shared.borrow_mut();
                let scale = st.scale();
                st.push_left_down(cx as f32 / scale, cy as f32 / scale);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (cx, cy) = lparam_xy(lparam);
                let ctrl = (GetKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0;
                shared.borrow_mut().set_releasing_capture(true);
                let _ = ReleaseCapture();
                let mut st = shared.borrow_mut();
                st.set_releasing_capture(false);
                let scale = st.scale();
                st.push_left_up(cx as f32 / scale, cy as f32 / scale, ctrl);
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                let mut st = shared.borrow_mut();
                if !st.releasing_capture() {
                    st.push_capture_lost();
                }
                Some(LRESULT(0))
            }
            WM_CANCELMODE => {
                shared.borrow_mut().set_releasing_capture(true);
                // SAFETY: Releasing mouse capture on system cancel mode without holding any `RefCell`
                // borrow across the synchronous `WM_CAPTURECHANGED` callback (Invariant #6).
                let _ = ReleaseCapture();
                let mut st = shared.borrow_mut();
                st.set_releasing_capture(false);
                st.push_capture_lost();
                Some(LRESULT(0))
            }
            _ => None,
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Never hold a `RefCell` borrow across any Win32 API call that could re-enter `wnd_proc`.
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<WindowShared>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let shared = &*ptr;

        let tb_created = shared.borrow().taskbar_created_msg;
        if tb_created != 0 && msg == tb_created {
            shared
                .borrow_mut()
                .events
                .push(OverlayEvent::TaskbarCreated);
            return LRESULT(0);
        }

        if let Some(res) = handle_pointer_message(hwnd, msg, lparam, shared) {
            return res;
        }

        match msg {
            WM_NCHITTEST => {
                let (sx, sy) = lparam_xy(lparam);
                let mut pt = POINT { x: sx, y: sy };
                let _ = ScreenToClient(hwnd, &mut pt);
                let hit = {
                    let st = shared.borrow();
                    let x_pt = pt.x as f32 / st.scale;
                    let y_pt = pt.y as f32 / st.scale;
                    st.interactive_rects.iter().any(|r| r.contains(x_pt, y_pt))
                };
                if hit {
                    LRESULT(HTCLIENT as isize)
                } else {
                    LRESULT(HTTRANSPARENT as isize)
                }
            }
            WM_MOUSEWHEEL => {
                let raw_delta = ((wparam.0 >> 16) as u16) as i16;
                let delta_y = (raw_delta as f32 / 120.0) * 48.0;
                shared
                    .borrow_mut()
                    .events
                    .push(OverlayEvent::MouseWheel { delta_y });
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                let ctrl = (GetKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0;
                let focusable = shared.borrow().focusable;
                if focusable && ctrl && vk == VK_V.0 {
                    // Read clipboard outside any `RefCell` borrow.
                    if let Some(raw) = read_clipboard_text() {
                        let cleaned = sanitize_paste_text(&raw);
                        if !cleaned.is_empty() {
                            shared
                                .borrow_mut()
                                .events
                                .push(OverlayEvent::PasteText(cleaned));
                        }
                    }
                    return LRESULT(0);
                }
                let key = if vk == VK_ESCAPE.0 {
                    Some(OverlayKey::Escape)
                } else if vk == VK_RETURN.0 {
                    Some(OverlayKey::Enter)
                } else if vk == VK_UP.0 {
                    Some(OverlayKey::Up)
                } else if vk == VK_DOWN.0 {
                    Some(OverlayKey::Down)
                } else if vk == VK_LEFT.0 {
                    Some(OverlayKey::Left)
                } else if vk == VK_RIGHT.0 {
                    Some(OverlayKey::Right)
                } else if vk == VK_PRIOR.0 {
                    Some(OverlayKey::PageUp)
                } else if vk == VK_NEXT.0 {
                    Some(OverlayKey::PageDown)
                } else if vk == VK_TAB.0 {
                    Some(OverlayKey::Tab)
                } else if vk == VK_BACK.0 {
                    Some(OverlayKey::Backspace)
                } else if vk == VK_DELETE.0 {
                    Some(OverlayKey::Delete)
                } else if vk == VK_HOME.0 {
                    Some(OverlayKey::Home)
                } else if vk == VK_END.0 {
                    Some(OverlayKey::End)
                } else if focusable && ctrl && vk == VK_A.0 {
                    Some(OverlayKey::SelectAll)
                } else if focusable && ctrl && vk == VK_C.0 {
                    Some(OverlayKey::Copy)
                } else {
                    None
                };
                if let Some(key) = key {
                    shared
                        .borrow_mut()
                        .events
                        .push(OverlayEvent::KeyDown { key, ctrl });
                    LRESULT(0)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_CHAR => {
                let code = wparam.0 as u32;
                let mut st = shared.borrow_mut();
                if (0xD800..=0xDBFF).contains(&code) {
                    st.pending_high_surrogate = Some(code as u16);
                } else if (0xDC00..=0xDFFF).contains(&code) {
                    if let Some(high) = st.pending_high_surrogate.take()
                        && let Some(Ok(ch)) = char::decode_utf16([high, code as u16]).next()
                        && !ch.is_control()
                    {
                        st.events.push(OverlayEvent::CharInput(ch));
                    }
                } else {
                    st.pending_high_surrogate = None;
                    if let Some(ch) = char::from_u32(code)
                        && !ch.is_control()
                    {
                        st.events.push(OverlayEvent::CharInput(ch));
                    }
                }
                LRESULT(0)
            }
            WM_KILLFOCUS => {
                let mut st = shared.borrow_mut();
                if st.focusable && !st.suppress_focus_lost {
                    st.events.push(OverlayEvent::FocusLost);
                }
                drop(st);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_ACTIVATE => {
                let mut st = shared.borrow_mut();
                if st.focusable
                    && !st.suppress_focus_lost
                    && (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE
                {
                    st.events.push(OverlayEvent::FocusLost);
                }
                drop(st);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_RBUTTONUP => {
                let (cx, cy) = lparam_xy(lparam);
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let mut st = shared.borrow_mut();
                let x_pt = cx as f32 / st.scale;
                let y_pt = cy as f32 / st.scale;
                st.events.push(OverlayEvent::RightClick {
                    x_pt,
                    y_pt,
                    screen_x: pt.x,
                    screen_y: pt.y,
                });
                LRESULT(0)
            }
            WM_KANSO_TRAY => {
                let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                if mouse_msg == WM_RBUTTONUP {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    shared
                        .borrow_mut()
                        .events
                        .push(OverlayEvent::TrayRightClick {
                            screen_x: pt.x,
                            screen_y: pt.y,
                        });
                } else if mouse_msg == WM_LBUTTONUP {
                    shared.borrow_mut().events.push(OverlayEvent::TrayLeftClick);
                }
                LRESULT(0)
            }
            WM_DISPLAYCHANGE | WM_DPICHANGED => {
                shared
                    .borrow_mut()
                    .events
                    .push(OverlayEvent::DisplayChanged);
                LRESULT(0)
            }
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    shared.borrow_mut().events.push(OverlayEvent::Quit);
                }
                LRESULT(0)
            }
            WM_KANSO_WAKE => {
                shared.borrow_mut().events.push(OverlayEvent::Wake);
                LRESULT(0)
            }
            WM_DESTROY => {
                if shared.borrow().quit_on_destroy {
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// High-level events emitted by a standard desktop [`AppWindow`] (such as Kanso Studio).
#[derive(Clone, Debug)]
pub enum AppWindowEvent {
    MouseMove { x_pt: f32, y_pt: f32 },
    MouseLeave,
    LeftDown { x_pt: f32, y_pt: f32 },
    LeftUp { x_pt: f32, y_pt: f32 },
    MouseWheel { delta_y: f32 },
    CaptureLost,
    DpiChanged { scale: f32 },
    Resized { width_px: u32, height_px: u32 },
    CloseRequested,
}

struct AppWindowShared {
    scale: f32,
    min_client_pt: Option<(f32, f32)>,
    tracking_leave: bool,
    releasing_capture: bool,
    events: Vec<AppWindowEvent>,
}

/// Standard resizable DirectComposition desktop window used for on-demand **Kanso Studio**.
///
/// Dropping `AppWindow` destroys its HWND without quitting the host daemon, allowing Studio
/// to consume 0 MB of RAM when closed.
pub struct AppWindow {
    hwnd: HWND,
    /// Raw pointer owned via `Box::into_raw` and shared with `GWLP_USERDATA` until `Drop`
    /// clears `GWLP_USERDATA`, destroys `hwnd`, and reclaims via `Box::from_raw`.
    shared: *mut RefCell<AppWindowShared>,
    icon_big: Option<HICON>,
    icon_small: Option<HICON>,
}

impl AppWindow {
    /// Opens a centered-or-default resizable desktop window sized to `(width_pt, height_pt)`.
    pub fn new(
        title: &str,
        width_pt: f32,
        height_pt: f32,
        scale: f32,
        dark_titlebar: bool,
    ) -> WinResult<Self> {
        let class_name: Vec<u16> = "KansoStudioWindowClass\0".encode_utf16().collect();
        let title_w: Vec<u16> = format!("{title}\0").encode_utf16().collect();
        let scale = scale.max(1.0);
        let width_px = (width_pt * scale).round() as i32;
        let height_px = (height_pt * scale).round() as i32;

        // SAFETY: Registering our Studio window class and creating a DirectComposition window.
        unsafe {
            let hinstance = GetModuleHandleW(None)?;
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(app_wnd_proc),
                hInstance: hinstance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);

            let hwnd = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                width_px.max(640),
                height_px.max(480),
                None,
                None,
                Some(hinstance.into()),
                None,
            )?;

            let shared_ptr = Box::into_raw(Box::new(RefCell::new(AppWindowShared {
                scale,
                min_client_pt: None,
                tracking_leave: false,
                releasing_capture: false,
                events: Vec::new(),
            })));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, shared_ptr as isize);

            let icon_big = create_kanso_hicon(64);
            let icon_small = create_kanso_hicon(16);
            if let Some(h) = icon_big {
                let _ = SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as usize)),
                    Some(LPARAM(h.0 as isize)),
                );
            }
            if let Some(h) = icon_small {
                let _ = SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(h.0 as isize)),
                );
            }

            let win = Self {
                hwnd,
                shared: shared_ptr,
                icon_big,
                icon_small,
            };
            win.set_dark_titlebar(dark_titlebar);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            Ok(win)
        }
    }

    #[inline]
    fn shared(&self) -> &RefCell<AppWindowShared> {
        // SAFETY: `self.shared` was allocated via `Box::into_raw` and remains valid for the
        // entire lifetime of `Self`; only `Drop` reclaims it after clearing `GWLP_USERDATA`
        // and calling `DestroyWindow`.
        unsafe { &*self.shared }
    }

    #[must_use]
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    #[must_use]
    pub fn hwnd_raw(&self) -> isize {
        self.hwnd.0 as isize
    }

    #[must_use]
    pub fn has_events(&self) -> bool {
        !self.shared().borrow().events.is_empty()
    }

    #[must_use]
    pub fn scale(&self) -> f32 {
        self.shared().borrow().scale
    }

    /// Sets the minimum logical client size `(min_w_pt, min_h_pt)` enforced via `WM_GETMINMAXINFO`.
    pub fn set_min_client_size_pt(&self, min_w_pt: f32, min_h_pt: f32) {
        self.shared().borrow_mut().min_client_pt = Some((min_w_pt.max(1.0), min_h_pt.max(1.0)));
    }

    /// Brings the Studio window to the foreground, restoring it if minimized.
    pub fn focus(&self) {
        // SAFETY: Restoring if minimized, showing, and focusing our own Studio HWND.
        unsafe {
            let cmd = if IsIconic(self.hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            let _ = ShowWindow(self.hwnd, cmd);
            let _ = SetForegroundWindow(self.hwnd);
        }
    }

    /// Toggles Windows 11 dark/light immersive titlebar chrome on the Studio window.
    pub fn set_dark_titlebar(&self, dark: bool) {
        let val: i32 = i32::from(dark);
        // SAFETY: Setting `DWMWA_USE_IMMERSIVE_DARK_MODE` on our own HWND.
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&raw const val).cast(),
                std::mem::size_of::<i32>() as u32,
            );
        }
    }

    /// Returns the current client area `(width_px, height_px)` in physical pixels.
    #[must_use]
    pub fn client_size_px(&self) -> (u32, u32) {
        let mut rc = RECT::default();
        // SAFETY: Querying client rect of our own HWND.
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        (
            (rc.right - rc.left).max(1) as u32,
            (rc.bottom - rc.top).max(1) as u32,
        )
    }

    /// Drains queued [`AppWindowEvent`]s collected by the thread's Win32 message pump.
    pub fn take_events(&self) -> Vec<AppWindowEvent> {
        std::mem::take(&mut self.shared().borrow_mut().events)
    }
}

impl Drop for AppWindow {
    fn drop(&mut self) {
        // SAFETY: Clear `GWLP_USERDATA` and destroy Studio HWND strictly BEFORE reclaiming
        // `self.shared` via `Box::from_raw`, and release owned custom HICONs.
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
            drop(Box::from_raw(self.shared));
            if let Some(h) = self.icon_big.take() {
                let _ = DestroyIcon(h);
            }
            if let Some(h) = self.icon_small.take() {
                let _ = DestroyIcon(h);
            }
        }
    }
}

unsafe extern "system" fn app_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Never hold a `RefCell` borrow across Win32 calls that can synchronously re-enter.
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<AppWindowShared>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let shared = &*ptr;

        if let Some(res) = handle_pointer_message(hwnd, msg, lparam, shared) {
            return res;
        }

        match msg {
            WM_GETMINMAXINFO => {
                let (scale, min_client_pt) = {
                    let st = shared.borrow();
                    (st.scale, st.min_client_pt)
                };
                if let Some((min_w_pt, min_h_pt)) = min_client_pt
                    && lparam.0 != 0
                {
                    let min_client_w = (min_w_pt * scale).ceil() as i32;
                    let min_client_h = (min_h_pt * scale).ceil() as i32;
                    let (mut win_rc, mut cli_rc) = (RECT::default(), RECT::default());
                    let (nc_w, nc_h) = if GetWindowRect(hwnd, &mut win_rc).is_ok()
                        && GetClientRect(hwnd, &mut cli_rc).is_ok()
                        && cli_rc.right > cli_rc.left
                        && cli_rc.bottom > cli_rc.top
                    {
                        (
                            ((win_rc.right - win_rc.left) - (cli_rc.right - cli_rc.left)).max(0),
                            ((win_rc.bottom - win_rc.top) - (cli_rc.bottom - cli_rc.top)).max(0),
                        )
                    } else {
                        let mut adj = RECT {
                            left: 0,
                            top: 0,
                            right: min_client_w,
                            bottom: min_client_h,
                        };
                        if AdjustWindowRectEx(
                            &mut adj,
                            WS_OVERLAPPEDWINDOW,
                            false,
                            WS_EX_NOREDIRECTIONBITMAP,
                        )
                        .is_ok()
                        {
                            (
                                ((adj.right - adj.left) - min_client_w).max(0),
                                ((adj.bottom - adj.top) - min_client_h).max(0),
                            )
                        } else {
                            (0, 0)
                        }
                    };
                    let mmi = lparam.0 as *mut MINMAXINFO;
                    (*mmi).ptMinTrackSize.x = min_client_w + nc_w;
                    (*mmi).ptMinTrackSize.y = min_client_h + nc_h;
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_SIZE => {
                let (w, h) = lparam_u16_xy(lparam);
                if w > 0 && h > 0 {
                    shared.borrow_mut().events.push(AppWindowEvent::Resized {
                        width_px: w,
                        height_px: h,
                    });
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let new_dpi = (wparam.0 & 0xFFFF) as f32;
                let scale = (new_dpi / 96.0).max(1.0);
                {
                    let mut st = shared.borrow_mut();
                    st.scale = scale;
                    st.events.push(AppWindowEvent::DpiChanged { scale });
                }
                if lparam.0 != 0 {
                    let suggested = *(lparam.0 as *const RECT);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        (suggested.right - suggested.left).max(1),
                        (suggested.bottom - suggested.top).max(1),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let raw_delta = ((wparam.0 >> 16) as u16) as i16;
                let delta_y = (raw_delta as f32 / 120.0) * 48.0;
                shared
                    .borrow_mut()
                    .events
                    .push(AppWindowEvent::MouseWheel { delta_y });
                LRESULT(0)
            }
            WM_CLOSE => {
                shared
                    .borrow_mut()
                    .events
                    .push(AppWindowEvent::CloseRequested);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Instant;
    use windows::Win32::UI::WindowsAndMessaging::{SW_MINIMIZE, WM_GETICON, WindowFromPoint};

    static WIN32_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[inline]
    fn make_lparam(x_px: i32, y_px: i32) -> LPARAM {
        LPARAM((((y_px as u16) as isize) << 16) | ((x_px as u16) as isize))
    }

    #[test]
    fn app_window_click_emits_left_down_and_left_up_without_spurious_capture_lost() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let app =
            AppWindow::new("Kanso Studio Test", 700.0, 500.0, 1.0, true).expect("create AppWindow");
        let _ = app.take_events();

        // SAFETY: Sending synthetic pointer click messages to our own test HWND.
        unsafe {
            let lp = make_lparam(120, 80);
            let _ = SendMessageW(app.hwnd(), WM_LBUTTONDOWN, Some(WPARAM(1)), Some(lp));
            let _ = SendMessageW(app.hwnd(), WM_LBUTTONUP, Some(WPARAM(0)), Some(lp));
        }

        let events = app.take_events();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AppWindowEvent::CaptureLost)),
            "normal click must never emit CaptureLost, got {events:?}"
        );
        assert!(
            matches!(
                events.as_slice(),
                [
                    AppWindowEvent::LeftDown { .. },
                    AppWindowEvent::LeftUp { .. }
                ]
            ),
            "expected [LeftDown, LeftUp], got {events:?}"
        );
    }

    #[test]
    fn overlay_window_click_emits_left_down_and_left_up_without_spurious_capture_lost() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let overlay = OverlayWindow::new("Kanso Overlay Test", 0, 0, 400, 80, 1.0, true)
            .expect("create OverlayWindow");
        let _ = overlay.poll_events();

        // SAFETY: Sending synthetic pointer click messages to our own test overlay HWND.
        unsafe {
            let lp = make_lparam(48, 32);
            let _ = SendMessageW(overlay.hwnd(), WM_LBUTTONDOWN, Some(WPARAM(1)), Some(lp));
            let _ = SendMessageW(overlay.hwnd(), WM_LBUTTONUP, Some(WPARAM(0)), Some(lp));
        }

        let events = overlay.poll_events();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, OverlayEvent::CaptureLost)),
            "normal overlay click must never emit CaptureLost, got {events:?}"
        );
        assert!(
            matches!(
                events.as_slice(),
                [OverlayEvent::LeftDown { .. }, OverlayEvent::LeftUp { .. }]
            ),
            "expected [LeftDown, LeftUp], got {events:?}"
        );
    }

    #[test]
    fn external_capture_changed_and_cancel_mode_still_emit_capture_lost() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let app = AppWindow::new("Kanso Capture Test", 700.0, 500.0, 1.0, true)
            .expect("create AppWindow");
        let overlay = OverlayWindow::new("Kanso Overlay Capture Test", 0, 0, 300, 60, 1.0, true)
            .expect("create OverlayWindow");
        let _ = app.take_events();
        let _ = overlay.poll_events();

        // SAFETY: Testing genuine external capture loss (`WM_CAPTURECHANGED` / `WM_CANCELMODE`)
        // and confirming re-entrant `WM_CAPTURECHANGED` during `releasing_capture` is suppressed.
        unsafe {
            let _ = SendMessageW(
                app.hwnd(),
                WM_CAPTURECHANGED,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(app.hwnd(), WM_CANCELMODE, Some(WPARAM(0)), Some(LPARAM(0)));

            app.shared().borrow_mut().releasing_capture = true;
            let _ = SendMessageW(
                app.hwnd(),
                WM_CAPTURECHANGED,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
            app.shared().borrow_mut().releasing_capture = false;

            let _ = SendMessageW(
                overlay.hwnd(),
                WM_CAPTURECHANGED,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                overlay.hwnd(),
                WM_CANCELMODE,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );

            overlay.shared().borrow_mut().releasing_capture = true;
            let _ = SendMessageW(
                overlay.hwnd(),
                WM_CAPTURECHANGED,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
            overlay.shared().borrow_mut().releasing_capture = false;
        }

        let app_events = app.take_events();
        assert_eq!(
            app_events
                .iter()
                .filter(|e| matches!(e, AppWindowEvent::CaptureLost))
                .count(),
            2,
            "expected exactly 2 external CaptureLost events on AppWindow, got {app_events:?}"
        );

        let ov_events = overlay.poll_events();
        assert_eq!(
            ov_events
                .iter()
                .filter(|e| matches!(e, OverlayEvent::CaptureLost))
                .count(),
            2,
            "expected exactly 2 external CaptureLost events on OverlayWindow, got {ov_events:?}"
        );
    }

    #[test]
    fn wait_for_events_does_not_starve_app_window_events() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let overlay = OverlayWindow::new("Kanso Wait Test", 0, 0, 300, 60, 1.0, true)
            .expect("create OverlayWindow");
        let app = AppWindow::new("Kanso Studio Wait Test", 700.0, 500.0, 1.0, true)
            .expect("create AppWindow");
        let _ = overlay.poll_events();
        let _ = app.take_events();

        // SAFETY: Queueing messages directly to the sibling `AppWindow` while `OverlayWindow`
        // receives none, verifying `wait_for_events` wakes immediately instead of timing out.
        unsafe {
            let lp = make_lparam(60, 60);
            let _ = PostMessageW(Some(app.hwnd()), WM_LBUTTONDOWN, WPARAM(1), lp);
            let _ = PostMessageW(Some(app.hwnd()), WM_LBUTTONUP, WPARAM(0), lp);
            let _ = PostMessageW(Some(app.hwnd()), WM_CLOSE, WPARAM(0), LPARAM(0));
        }

        let started = Instant::now();
        let ov_events = overlay.wait_for_events(Some(500));
        let elapsed = started.elapsed();

        assert!(
            elapsed.as_millis() < 200,
            "wait_for_events blocked for {elapsed:?} despite sibling AppWindow messages"
        );
        assert!(
            ov_events.is_empty(),
            "expected no overlay events, got {ov_events:?}"
        );
        assert!(app.has_events(), "expected AppWindow to have queued events");

        // Filter out OS-synthesized cursor hover messages (`WM_MOUSEMOVE` / `WM_MOUSELEAVE`)
        // that Windows may deliver if the desktop pointer rests over the centered test window.
        let app_events: Vec<AppWindowEvent> = app
            .take_events()
            .into_iter()
            .filter(|ev| {
                !matches!(
                    ev,
                    AppWindowEvent::MouseMove { .. } | AppWindowEvent::MouseLeave
                )
            })
            .collect();
        assert!(
            matches!(
                app_events.as_slice(),
                [
                    AppWindowEvent::LeftDown { .. },
                    AppWindowEvent::LeftUp { .. },
                    AppWindowEvent::CloseRequested
                ]
            ),
            "expected [LeftDown, LeftUp, CloseRequested], got {app_events:?}"
        );
    }

    #[test]
    fn app_window_focus_restores_minimized_window() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let app = AppWindow::new("Kanso Restore Test", 700.0, 500.0, 1.0, true)
            .expect("create AppWindow");
        // SAFETY: Minimizing our own test window and verifying `AppWindow::focus` restores it.
        unsafe {
            let _ = ShowWindow(app.hwnd(), SW_MINIMIZE);
            assert!(IsIconic(app.hwnd()).as_bool());
        }
        app.focus();
        // SAFETY: Checking `IsIconic` after restore.
        unsafe {
            assert!(!IsIconic(app.hwnd()).as_bool());
        }
    }

    #[test]
    fn app_window_installs_custom_kanso_icons() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let app =
            AppWindow::new("Kanso Icon Test", 700.0, 500.0, 1.0, true).expect("create AppWindow");
        // SAFETY: Querying `WM_GETICON` on our own `AppWindow`.
        unsafe {
            let big = SendMessageW(
                app.hwnd(),
                WM_GETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(0)),
            );
            let small = SendMessageW(
                app.hwnd(),
                WM_GETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(0)),
            );
            assert_ne!(big.0, 0, "expected non-null ICON_BIG on AppWindow");
            assert_ne!(small.0, 0, "expected non-null ICON_SMALL on AppWindow");
        }
    }

    #[test]
    fn secondary_overlay_destroy_does_not_post_wm_quit_and_supports_has_events() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let primary = OverlayWindow::new("Kanso Primary Test", 0, 0, 300, 60, 1.0, true)
            .expect("create primary OverlayWindow");
        let secondary =
            OverlayWindow::new_secondary("Kanso Secondary Notch Test", 0, 0, 300, 120, 1.0, true)
                .expect("create secondary OverlayWindow");
        let _ = primary.poll_events();
        let _ = secondary.take_events();

        // SAFETY: Posting a synthetic click to the secondary overlay verifies `has_events`
        // and `wait_for_events` wakeup without starving sibling windows (Invariant #7).
        unsafe {
            let lp = make_lparam(40, 20);
            let _ = PostMessageW(Some(secondary.hwnd()), WM_LBUTTONDOWN, WPARAM(1), lp);
            let _ = PostMessageW(Some(secondary.hwnd()), WM_LBUTTONUP, WPARAM(0), lp);
        }
        let _ = primary.wait_for_events(Some(200));
        assert!(
            secondary.has_events(),
            "secondary overlay should report queued events"
        );
        let sec_events = secondary.take_events();
        assert!(
            matches!(
                sec_events.as_slice(),
                [OverlayEvent::LeftDown { .. }, OverlayEvent::LeftUp { .. }]
            ),
            "expected [LeftDown, LeftUp], got {sec_events:?}"
        );

        // Dropping the secondary overlay must NOT emit `WM_QUIT` on the thread queue.
        drop(secondary);
        let after_drop = primary.poll_events();
        assert!(
            !after_drop.iter().any(|e| matches!(e, OverlayEvent::Quit)),
            "dropping secondary overlay must not post WM_QUIT, got {after_drop:?}"
        );
    }

    #[test]
    fn apply_click_through_style_toggles_ws_ex_transparent_cleanly() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let overlay =
            OverlayWindow::new_secondary("Kanso ClickThrough Test", 40, 40, 300, 160, 1.0, true)
                .expect("create secondary OverlayWindow");
        let flag = (WS_EX_LAYERED | WS_EX_TRANSPARENT).0 as isize;

        overlay.set_interactive_regions(Vec::new(), &[], false);
        // SAFETY: Reading extended window style and querying `WindowFromPoint` on our live test HWND.
        unsafe {
            let style_transparent = GetWindowLongPtrW(overlay.hwnd(), GWL_EXSTYLE);
            assert_eq!(
                style_transparent & flag,
                flag,
                "expected WS_EX_LAYERED | WS_EX_TRANSPARENT when allow_input is false"
            );
            let hit_hidden = WindowFromPoint(POINT { x: 100, y: 100 });
            assert_ne!(
                hit_hidden,
                overlay.hwnd(),
                "click-through overlay must NOT intercept WindowFromPoint when allow_input is false"
            );
        }

        let rect = Rect::new(10.0, 10.0, 120.0, 40.0);
        overlay.set_interactive_regions(vec![rect], &[rect], true);
        // SAFETY: Verifying extended style cleared and `WindowFromPoint` hits inside region only.
        unsafe {
            let style_interactive = GetWindowLongPtrW(overlay.hwnd(), GWL_EXSTYLE);
            assert_eq!(
                style_interactive & flag,
                0,
                "expected WS_EX_LAYERED | WS_EX_TRANSPARENT cleared when allow_input is true"
            );
            let hit_inside = WindowFromPoint(POINT { x: 80, y: 65 });
            assert_eq!(
                hit_inside,
                overlay.hwnd(),
                "interactive region should receive hits via WindowFromPoint"
            );
            let hit_outside = WindowFromPoint(POINT { x: 250, y: 150 });
            assert_ne!(
                hit_outside,
                overlay.hwnd(),
                "area outside SetWindowRgn must pass clicks through"
            );
        }

        // Collapsing back to click-through must immediately stop intercepting the previously expanded area.
        overlay.set_interactive_regions(Vec::new(), &[], false);
        // SAFETY: Querying `WindowFromPoint` after collapsing back to click-through.
        unsafe {
            let hit_after_collapse = WindowFromPoint(POINT { x: 80, y: 65 });
            assert_ne!(
                hit_after_collapse,
                overlay.hwnd(),
                "expanded area must become click-through again immediately after collapse"
            );
        }
    }

    #[test]
    fn offscreen_negative_rects_do_not_produce_phantom_clickable_strip() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let offscreen = vec![
            Rect::new(-50.0, 10.0, 30.0, 40.0),
            Rect::new(10.0, -40.0, 50.0, 20.0),
        ];
        assert!(
            compute_px_region_rects(&offscreen, 1.0).is_empty(),
            "fully offscreen negative rects must be dropped instead of clamped to 1px"
        );

        let partial = vec![Rect::new(-10.0, -5.0, 30.0, 25.0)];
        assert_eq!(compute_px_region_rects(&partial, 2.0), vec![(0, 0, 40, 40)]);

        // Live OverlayWindow: passing only offscreen rects must leave WS_EX_TRANSPARENT set.
        let overlay = OverlayWindow::new_secondary(
            "Kanso Offscreen Test",
            -32000,
            -32000,
            300,
            60,
            1.0,
            true,
        )
        .expect("create secondary OverlayWindow");
        overlay.set_interactive_regions(offscreen.clone(), &offscreen, true);
        // SAFETY: Reading extended window style on our own live test HWND.
        let ex_style = unsafe { GetWindowLongPtrW(overlay.hwnd(), GWL_EXSTYLE) };
        assert_ne!(
            ex_style & (WS_EX_TRANSPARENT.0 as isize),
            0,
            "offscreen-only rects must keep overlay click-through"
        );
    }

    #[test]
    fn app_window_wm_size_unpacks_unsigned_u16_dimensions_and_tracks_mouse_leave() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let app = AppWindow::new("Kanso Size/Leave Test", 700.0, 500.0, 1.0, true)
            .expect("create AppWindow");
        let _ = app.take_events();

        // Width = 40000 (> i16::MAX = 32767) must unpack as unsigned u16, not negative i16!
        let large_lp = LPARAM(((2160u16 as isize) << 16) | (40_000u16 as isize));
        // SAFETY: Sending synthetic WM_SIZE / WM_MOUSEMOVE / WM_MOUSELEAVE to our own HWND.
        unsafe {
            let _ = SendMessageW(app.hwnd(), WM_SIZE, Some(WPARAM(0)), Some(large_lp));
            let _ = SendMessageW(
                app.hwnd(),
                WM_MOUSEMOVE,
                Some(WPARAM(0)),
                Some(make_lparam(15, 25)),
            );
            let _ = SendMessageW(app.hwnd(), WM_MOUSELEAVE, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        let events = app.take_events();
        assert!(
            events.iter().any(|e| matches!(
                e,
                AppWindowEvent::Resized {
                    width_px: 40_000,
                    height_px: 2160
                }
            )),
            "expected Resized(40000, 2160), got {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AppWindowEvent::MouseLeave)),
            "expected MouseLeave, got {events:?}"
        );
        assert!(!app.shared().borrow().tracking_leave);
    }

    #[test]
    fn populate_menu_cleans_up_submenu_and_handles_nested_items() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let items = vec![
            MenuItem::Action {
                id: 1,
                label: "Open".to_owned(),
                checked: true,
            },
            MenuItem::Separator,
            MenuItem::Submenu {
                label: "Nested".to_owned(),
                items: vec![MenuItem::Action {
                    id: 2,
                    label: "Child".to_owned(),
                    checked: false,
                }],
            },
        ];
        // SAFETY: Building a temporary popup menu and destroying it, plus exercising
        // failed AppendMenuW cleanup path on a null parent HMENU.
        unsafe {
            let hmenu = CreatePopupMenu().expect("create popup menu");
            populate_menu(hmenu, &items);
            let _ = DestroyMenu(hmenu);

            populate_menu(HMENU::default(), &items);
        }
    }

    #[test]
    fn app_window_enforces_min_client_size_via_wm_getminmaxinfo() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let app =
            AppWindow::new("Kanso MinMax Test", 940.0, 640.0, 1.0, true).expect("create AppWindow");
        app.set_min_client_size_pt(760.0, 480.0);

        let mut mmi = MINMAXINFO::default();
        // SAFETY: Sending `WM_GETMINMAXINFO` with a valid stack `MINMAXINFO` to our own test HWND.
        unsafe {
            let _ = SendMessageW(
                app.hwnd(),
                WM_GETMINMAXINFO,
                Some(WPARAM(0)),
                Some(LPARAM((&raw mut mmi) as isize)),
            );
        }
        assert!(
            mmi.ptMinTrackSize.x >= 760,
            "ptMinTrackSize.x {} < 760",
            mmi.ptMinTrackSize.x
        );
        assert!(
            mmi.ptMinTrackSize.y >= 480,
            "ptMinTrackSize.y {} < 480",
            mmi.ptMinTrackSize.y
        );
    }

    #[test]
    fn issue77_wm_cancelmode_releases_os_mouse_capture_and_emits_single_capture_lost() {
        use windows::Win32::UI::Input::KeyboardAndMouse::GetCapture;
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let lp = LPARAM(((10i32 & 0xFFFF) | ((10i32 & 0xFFFF) << 16)) as isize);

        let overlay = OverlayWindow::new("Kanso CancelMode Overlay", 0, 0, 300, 60, 1.0, true)
            .expect("create OverlayWindow");
        let _ = overlay.poll_events();
        // SAFETY: Exercising `WM_LBUTTONDOWN` -> `WM_CANCELMODE` on our owned test overlay HWND.
        unsafe {
            let _ = SendMessageW(overlay.hwnd(), WM_LBUTTONDOWN, Some(WPARAM(1)), Some(lp));
            let _ = SendMessageW(
                overlay.hwnd(),
                WM_CANCELMODE,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
            assert!(
                GetCapture().0.is_null(),
                "WM_CANCELMODE must release OS mouse capture on OverlayWindow"
            );
        }
        assert!(!overlay.shared().borrow().releasing_capture);
        let ov_events = overlay.poll_events();
        assert_eq!(
            ov_events
                .iter()
                .filter(|e| matches!(e, OverlayEvent::CaptureLost))
                .count(),
            1,
            "expected single CaptureLost on OverlayWindow, got {ov_events:?}"
        );

        let app = AppWindow::new("Kanso CancelMode App", 700.0, 500.0, 1.0, true)
            .expect("create AppWindow");
        let _ = app.take_events();
        // SAFETY: Exercising `WM_LBUTTONDOWN` -> `WM_CANCELMODE` on our owned test app HWND.
        unsafe {
            let _ = SendMessageW(app.hwnd(), WM_LBUTTONDOWN, Some(WPARAM(1)), Some(lp));
            let _ = SendMessageW(app.hwnd(), WM_CANCELMODE, Some(WPARAM(0)), Some(LPARAM(0)));
            assert!(
                GetCapture().0.is_null(),
                "WM_CANCELMODE must release OS mouse capture on AppWindow"
            );
        }
        assert!(!app.shared().borrow().releasing_capture);
        let app_events = app.take_events();
        assert_eq!(
            app_events
                .iter()
                .filter(|e| matches!(e, AppWindowEvent::CaptureLost))
                .count(),
            1,
            "expected single CaptureLost on AppWindow, got {app_events:?}"
        );
    }

    #[test]
    fn app_window_wm_mousewheel_emits_signed_scroll_deltas() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let app = AppWindow::new("Kanso Studio Wheel Test", 700.0, 500.0, 1.0, true)
            .expect("create AppWindow");
        let _ = app.take_events();
        // SAFETY: Exercising `WM_MOUSEWHEEL` on our owned test app HWND with +120 and -120 detents.
        unsafe {
            let up = WPARAM((120i16 as u16 as usize) << 16);
            let down = WPARAM((-120i16 as u16 as usize) << 16);
            let _ = SendMessageW(app.hwnd(), WM_MOUSEWHEEL, Some(up), Some(LPARAM(0)));
            let _ = SendMessageW(app.hwnd(), WM_MOUSEWHEEL, Some(down), Some(LPARAM(0)));
        }
        let deltas: Vec<f32> = app
            .take_events()
            .into_iter()
            .filter_map(|e| match e {
                AppWindowEvent::MouseWheel { delta_y } => Some(delta_y),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, vec![48.0, -48.0]);
    }

    #[test]
    fn interactive_popup_forwards_keyboard_wheel_and_focus_loss_without_posting_quit() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let popup = OverlayWindow::new_interactive_popup(
            "Kanso Quick Search Test",
            -32_000,
            -32_000,
            400,
            300,
            1.0,
            true,
        )
        .expect("create interactive popup");

        // SAFETY: Reading extended window style and sending synthetic keyboard/wheel/focus messages
        // to our own isolated test HWND.
        unsafe {
            let ex_style = GetWindowLongPtrW(popup.hwnd(), GWL_EXSTYLE);
            assert_eq!(
                ex_style & (WS_EX_NOACTIVATE.0 as isize),
                0,
                "interactive popup must NOT set WS_EX_NOACTIVATE"
            );
            let _ = popup.take_events();

            let _ = SendMessageW(
                popup.hwnd(),
                WM_KEYDOWN,
                Some(WPARAM(VK_UP.0 as usize)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                popup.hwnd(),
                WM_KEYDOWN,
                Some(WPARAM(VK_DOWN.0 as usize)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                popup.hwnd(),
                WM_KEYDOWN,
                Some(WPARAM(VK_RETURN.0 as usize)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                popup.hwnd(),
                WM_KEYDOWN,
                Some(WPARAM(VK_BACK.0 as usize)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                popup.hwnd(),
                WM_KEYDOWN,
                Some(WPARAM(VK_ESCAPE.0 as usize)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                popup.hwnd(),
                WM_CHAR,
                Some(WPARAM('r' as usize)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                popup.hwnd(),
                WM_CHAR,
                Some(WPARAM('s' as usize)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                popup.hwnd(),
                WM_CHAR,
                Some(WPARAM('\r' as usize)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                popup.hwnd(),
                WM_CHAR,
                Some(WPARAM('\x08' as usize)),
                Some(LPARAM(0)),
            );
            let up = WPARAM((120i16 as u16 as usize) << 16);
            let _ = SendMessageW(popup.hwnd(), WM_MOUSEWHEEL, Some(up), Some(LPARAM(0)));
            let _ = SendMessageW(
                popup.hwnd(),
                WM_ACTIVATE,
                Some(WPARAM(WA_INACTIVE as usize)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(popup.hwnd(), WM_KILLFOCUS, Some(WPARAM(0)), Some(LPARAM(0)));
        }

        let events = popup.take_events();
        let keys: Vec<OverlayKey> = events
            .iter()
            .filter_map(|e| match e {
                OverlayEvent::KeyDown { key, .. } => Some(*key),
                _ => None,
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                OverlayKey::Up,
                OverlayKey::Down,
                OverlayKey::Enter,
                OverlayKey::Backspace,
                OverlayKey::Escape,
            ]
        );
        let chars: Vec<char> = events
            .iter()
            .filter_map(|e| match e {
                OverlayEvent::CharInput(ch) => Some(*ch),
                _ => None,
            })
            .collect();
        assert_eq!(chars, vec!['r', 's']);
        assert!(events.iter().any(
            |e| matches!(e, OverlayEvent::MouseWheel { delta_y } if (*delta_y - 48.0).abs() < 1e-4)
        ));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, OverlayEvent::FocusLost))
                .count(),
            2,
            "expected FocusLost for both WA_INACTIVE and WM_KILLFOCUS"
        );

        // Non-focusable secondary overlay must NOT emit FocusLost on deactivation or WM_KILLFOCUS.
        let secondary = OverlayWindow::new_secondary(
            "Kanso Secondary Focus Test",
            -32_000,
            -32_000,
            200,
            40,
            1.0,
            true,
        )
        .expect("create secondary overlay");
        let _ = secondary.take_events();
        // SAFETY: Sending deactivation and kill-focus messages to our own non-focusable HWND.
        unsafe {
            let _ = SendMessageW(
                secondary.hwnd(),
                WM_ACTIVATE,
                Some(WPARAM(WA_INACTIVE as usize)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                secondary.hwnd(),
                WM_KILLFOCUS,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
        }
        assert!(
            !secondary
                .take_events()
                .iter()
                .any(|e| matches!(e, OverlayEvent::FocusLost))
        );

        // Dropping the interactive popup must NOT post WM_QUIT.
        drop(popup);
        // SAFETY: Verifying no WM_QUIT message was queued by dropping the popup HWND.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            let got_quit = PeekMessageW(&mut msg, None, WM_QUIT, WM_QUIT, PM_REMOVE).as_bool();
            assert!(
                !got_quit,
                "dropping interactive popup must not post WM_QUIT"
            );
        }
    }

    #[test]
    fn suppress_focus_lost_guards_killfocus_and_deactivate_and_restores_cleanly() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let popup = OverlayWindow::new_interactive_popup(
            "Kanso Suppress Focus Test",
            -32_000,
            -32_000,
            320,
            240,
            1.0,
            true,
        )
        .expect("create interactive popup");
        let _ = popup.take_events();

        popup.set_suppress_focus_lost(true);
        // SAFETY: Sending synthetic deactivation/focus messages to our own test popup HWND.
        unsafe {
            let _ = SendMessageW(
                popup.hwnd(),
                WM_ACTIVATE,
                Some(WPARAM(WA_INACTIVE as usize)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(popup.hwnd(), WM_KILLFOCUS, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        assert!(
            !popup
                .take_events()
                .iter()
                .any(|e| matches!(e, OverlayEvent::FocusLost)),
            "FocusLost must be suppressed while suppress_focus_lost is true"
        );

        popup.focus();
        popup.set_suppress_focus_lost(false);
        popup.clear_pending_focus_lost();
        // SAFETY: Confirming FocusLost fires again once suppression is lifted.
        unsafe {
            let _ = SendMessageW(popup.hwnd(), WM_KILLFOCUS, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        assert!(
            popup
                .take_events()
                .iter()
                .any(|e| matches!(e, OverlayEvent::FocusLost)),
            "FocusLost must resume after suppress_focus_lost(false)"
        );
    }

    #[test]
    fn wm_char_decodes_utf16_surrogate_pairs_and_forwards_extended_keys() {
        let _guard = WIN32_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let popup = OverlayWindow::new_interactive_popup(
            "Kanso Surrogate Test",
            -32_000,
            -32_000,
            320,
            240,
            1.0,
            true,
        )
        .expect("create interactive popup");
        let _ = popup.take_events();

        // SAFETY: Sending synthetic UTF-16 surrogate pair and navigation VK messages to our own HWND.
        unsafe {
            // 😀 = U+1F600 -> UTF-16 high 0xD83D, low 0xDE00
            let _ = SendMessageW(popup.hwnd(), WM_CHAR, Some(WPARAM(0xD83D)), Some(LPARAM(0)));
            let _ = SendMessageW(popup.hwnd(), WM_CHAR, Some(WPARAM(0xDE00)), Some(LPARAM(0)));
            // Orphan low surrogate is ignored; normal BMP char clears stale high surrogate.
            let _ = SendMessageW(popup.hwnd(), WM_CHAR, Some(WPARAM(0xDC00)), Some(LPARAM(0)));
            let _ = SendMessageW(popup.hwnd(), WM_CHAR, Some(WPARAM(0xD83D)), Some(LPARAM(0)));
            let _ = SendMessageW(
                popup.hwnd(),
                WM_CHAR,
                Some(WPARAM('a' as usize)),
                Some(LPARAM(0)),
            );

            for vk in [VK_LEFT, VK_RIGHT, VK_PRIOR, VK_NEXT, VK_TAB] {
                let _ = SendMessageW(
                    popup.hwnd(),
                    WM_KEYDOWN,
                    Some(WPARAM(vk.0 as usize)),
                    Some(LPARAM(0)),
                );
            }
        }

        let events = popup.take_events();
        let chars: Vec<char> = events
            .iter()
            .filter_map(|e| match e {
                OverlayEvent::CharInput(ch) => Some(*ch),
                _ => None,
            })
            .collect();
        assert_eq!(chars, vec!['\u{1F600}', 'a']);

        let keys: Vec<OverlayKey> = events
            .iter()
            .filter_map(|e| match e {
                OverlayEvent::KeyDown { key, .. } => Some(*key),
                _ => None,
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                OverlayKey::Left,
                OverlayKey::Right,
                OverlayKey::PageUp,
                OverlayKey::PageDown,
                OverlayKey::Tab,
            ]
        );
    }

    #[test]
    fn sanitize_paste_text_strips_controls_normalizes_whitespace_and_caps_length() {
        assert_eq!(sanitize_paste_text("a\r\nb\tc\x07d"), "a  b cd");
        let long = "x".repeat(2000);
        assert_eq!(sanitize_paste_text(&long).chars().count(), MAX_PASTE_CHARS);
    }
}

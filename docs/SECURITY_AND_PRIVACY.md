# Kanso Security, Threat Model & Privacy Boundaries

This document defines what data **Kanso** observes, persists, and logs, confirms its zero-network posture, documents the threat model for desktop capture, global hotkeys, and optional filesystem access, and lists user-facing consent and disable controls.

For the persisted file-index snapshot threat model (`%LOCALAPPDATA%\Kanso\file_index.bin`, `KIDX` v2), see [INDEXER_SECURITY.md](INDEXER_SECURITY.md).

---

## 1. Data Observation, Persistence, Logging & Network Matrix

| Capability | Data Observed (In-Memory Only) | Persisted on Disk? | Logged / Emitted in Diagnostics? | Leaves the Machine? |
| :--- | :--- | :--- | :--- | :---: |
| **Taskbar window list** (`EnumWindows`) | Window handles (`HWND`), PIDs, executable stems, window titles (for tooltips & icon lookup), focus/minimize state | **No** (only custom order IDs `pin:*` / `exe:*` / `hwnd:*` are saved in `taskbar_order.txt`) | **No** (never logs titles or full paths) | **No** |
| **Desktop backdrop capture** (`GetDC` / `BitBlt`) | Pixels strictly behind the taskbar strip for HLSL Liquid Glass refraction | **No** (reused GPU/DIB buffer only; never saved to disk) | **No** | **No** |
| **Now Playing media** (WinRT `GSMTC`) | Active media session title, artist, playback status, thumbnail bytes | **No** | **No** | **No** |
| **Master audio** (`WASAPI`) | Endpoint scalar volume (`0–100%`) and mute boolean | **No** | **No** | **No** |
| **Global hotkeys** (`WH_KEYBOARD_LL`) | Matches ONLY `Win+1..0`, `Win+Shift+1..0`, and `Win+A` | **No** (zero keystroke history) | **No** (errors report only OS error codes) | **No** |
| **User preferences** (`settings_store.rs`) | Layout, theme, glass, auto-hide, notch toggles | **Yes**: `%LOCALAPPDATA%\Kanso\settings.conf` (atomic temp+rename) | **No** | **No** |
| **Icon order** (`kanso-taskbar`) | Ordered list of entry IDs (`pin:*`, `exe:*`, `hwnd:*`) | **Yes**: `%LOCALAPPDATA%\Kanso\taskbar_order.txt` (bounded 256 KiB / 512 entries) | **No** | **No** |
| **Optional file indexer** (`kanso-indexer`) | File names, sizes, timestamps, parent links (opt-in; **not linked into `kanso-daemon`**) | **Yes** (only when invoked): `%LOCALAPPDATA%\Kanso\file_index.bin` | Error/completeness summaries only | **No** |
| **Windows Registry** | **Never written** | **Zero Registry writes** | N/A | **No** |
| **Network** | None | None | None | **Zero outbound traffic** |

Kanso contains **no telemetry, no analytics, no auto-updater phone-home, and no runtime network stack**.

---

## 2. Threat Model

### 2.1 Local Same-User Attacker & Malformed Local Files
- **Index snapshots (`file_index.bin`)**: Treated as untrusted input even when the 256-bit `blake3` digest matches; validated strictly before allocation via `FILE_SHARE_READ` (no writable shared-`mmap` UB or TOCTOU), exact byte accounting, UTF-8 checks, flag masks, and $O(n)$ cycle checks. See [INDEXER_SECURITY.md](INDEXER_SECURITY.md).
- **Icon order (`taskbar_order.txt`)**: Read size capped at `256 KiB`, deduplicated, capped at `512` entries, and written atomically using exclusive `create_new(true)` temporary files with a monotonic nonce.
- **Settings (`settings.conf`)**: Unknown or malformed lines are ignored; numeric fields are clamped to safe ranges (`NaN`/infinity rejected); written atomically via temp file + `sync_all()` + rename.

### 2.2 Sensitive Paths, Window Titles & Media Metadata
- Operational diagnostics (`eprintln!` / `println!` / error enums) emit only static descriptions, operational status, and numeric OS error codes — never window titles, media track titles, keystrokes, or arbitrary user file paths.
- `taskbar_order.txt` stores only entry identifiers (`pin:*`, `exe:*`, `hwnd:*`), never window titles.
- `settings.conf` stores only documented `bar.*` and `notch.*` configuration keys, never runtime titles, media metadata, or paths.

### 2.3 Screen-Capture Exclusion (`WDA_EXCLUDEFROMCAPTURE`) Failure & Feedback Loops
- By default (`hide_in_screenshots = true`), Kanso sets `WDA_EXCLUDEFROMCAPTURE` on the taskbar overlay so screen capture APIs cannot see the overlay.
- If a user disables screenshot exclusion (`--show-in-screenshots` or Studio toggle) or when `auto_hide` collapses the bar, continuous `GetDC` backdrop capture **pauses automatically** to prevent recursive feedback loops (where the overlay refracts itself) and avoid capturing hidden desktop frames unnecessarily.
- Before revealing an auto-hidden bar (`AutoHideTransition::Reveal`), Kanso captures a clean desktop strip first.

### 2.4 Global Low-Level Keyboard Hook (`WH_KEYBOARD_LL`)
- The hook runs on a dedicated background thread and checks strictly for `Win+1..9`, `Win+0` (with optional `Shift`), and `Win+A` (when enabled).
- Every other key event is immediately passed through unchanged via `CallNextHookEx` with zero buffering, zero logging, and zero inspection of key sequences or typed text.
- On Windows, the hook is unhooked strictly on process exit (`stop_win_number_hook()`), never during runtime taskbar toggles (`restore_native_taskbar_now()`).

### 2.5 Least Privilege for Raw Volume Access
- `apps/kanso-daemon` depends on `kanso-win32` with `default-features = false`, so `ntfs-reader`, `usn-journal-rs`, and `mft`/`fs_crawl` are **not compiled into or linked by** `kanso-daemon.exe`.
- Raw NTFS `$MFT` / USN journal access exists only inside the optional `mft` feature (enabled by `kanso-indexer`), requires explicit Administrator elevation, and falls back to unprivileged `FindFirstFileExW` directory crawling when not elevated.

---

## 3. User Consent & Disable Controls

| Feature / Capability | Default | Disable / Override Control |
| :--- | :--- | :--- |
| Native taskbar hiding | Enabled | Studio **Shell & Privacy** toggle (`bar.hide_native_taskbar = false`) or `--restore` |
| Screenshot exclusion (`WDA_EXCLUDEFROMCAPTURE`) | Enabled | `--show-in-screenshots` or Studio toggle (`bar.hide_in_screenshots = false`, also pauses live backdrop capture) |
| Global `Win + 1..0` shortcut hook | Enabled | Studio **Shortcuts** toggle (`bar.enable_win_number_shortcuts = false`) |
| Dynamic Notch & `Win + A` shortcut | Enabled | `--no-notch` or Studio **Dynamic Notch** toggles (`notch.enabled = false`, `notch.enable_win_a_shortcut = false`) |
| Now Playing media observer | Enabled | Studio **Dynamic Notch** toggle (`notch.show_media = false`) |
| Secondary monitor native taskbar hiding | Disabled | Studio toggle (`bar.include_secondary_monitors`) |
| Passive crash watchdog | Enabled | `--no-watchdog` |

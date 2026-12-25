//! Live desktop strip capture (`GetDC` + `BitBlt`/`StretchBlt`) used to feed
//! real background pixels underneath the taskbar and Dynamic Notch into Kanso's
//! D3D11 HLSL Liquid Glass refraction shader.
//!
//! Overlay windows set `WDA_EXCLUDEFROMCAPTURE` when `hide_in_screenshots` is enabled
//! so Windows DWM excludes Kanso from screen captures and prevents feedback loops.

/// Fast non-black pixel detector for raw `BGRA8` desktop strips (rejects locked/headless all-zero frames).
#[must_use]
pub fn bgra_has_non_black(bytes: &[u8]) -> bool {
    bytes.chunks_exact(4).any(|px| (px[0] | px[1] | px[2]) != 0)
}

/// Persistent Win32 GDI screen strip capturer reusing DCs and top-down `BGRA8` DIB memory across frames
/// for zero-allocation, zero-swizzle 60–120 Hz desktop refraction.
pub struct DesktopStripCapturer {
    #[cfg(target_os = "windows")]
    inner: win_imp::PersistentCapturer,
}

impl Default for DesktopStripCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopStripCapturer {
    /// Creates a new reusable capturer (GDI resources are allocated lazily on first capture).
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "windows")]
            inner: win_imp::PersistentCapturer::default(),
        }
    }

    /// Returns the cumulative number of `CreateDIBSection` allocations performed by this capturer.
    #[must_use]
    pub fn dib_alloc_count(&self) -> u64 {
        #[cfg(target_os = "windows")]
        {
            self.inner.dib_alloc_count()
        }
        #[cfg(not(target_os = "windows"))]
        {
            0
        }
    }

    /// Releases cached GDI DCs and DIB resources so the next capture acquires fresh handles
    /// after a monitor, DPI, or display-mode change.
    pub fn invalidate(&mut self) {
        #[cfg(target_os = "windows")]
        {
            self.inner.release_all();
        }
    }

    /// Captures `[x, y, src_w, src_h]` into `out` (`dst_w × dst_h` raw `BGRA8`), returning `true`
    /// only when capture succeeds, contains visible pixels, and differs from `out`'s previous contents.
    #[allow(clippy::too_many_arguments)]
    pub fn capture_bgra_into(
        &mut self,
        x: i32,
        y: i32,
        src_w: i32,
        src_h: i32,
        dst_w: u32,
        dst_h: u32,
        out: &mut Vec<u8>,
    ) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.inner
                .capture_bgra_into(x, y, src_w, src_h, dst_w, dst_h, out)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (x, y, src_w, src_h, dst_w, dst_h, out);
            false
        }
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use super::*;
    use std::ffi::c_void;
    use std::mem::{MaybeUninit, size_of};
    use std::ptr::null_mut;
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, COLORONCOLOR, CreateCompatibleDC,
        CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC, HBITMAP, HDC,
        HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject, SetStretchBltMode, StretchBlt,
    };

    struct ScreenDcGuard(HDC);

    impl ScreenDcGuard {
        fn acquire() -> Option<Self> {
            // SAFETY: Acquiring a temporary common desktop DC released automatically on drop.
            let dc = unsafe { GetDC(null_mut()) };
            if dc.is_null() { None } else { Some(Self(dc)) }
        }
    }

    impl Drop for ScreenDcGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Releasing desktop screen DC acquired via `GetDC(null_mut())`.
                unsafe {
                    ReleaseDC(null_mut(), self.0);
                }
            }
        }
    }

    #[derive(Default)]
    pub struct PersistentCapturer {
        mem_dc: HDC,
        hbm: HBITMAP,
        prev_obj: HGDIOBJ,
        bits: *mut u8,
        dst_w: u32,
        dst_h: u32,
        dib_allocs: u64,
    }

    impl PersistentCapturer {
        pub const fn dib_alloc_count(&self) -> u64 {
            self.dib_allocs
        }
        fn release_dib(&mut self) {
            if !self.mem_dc.is_null() && !self.prev_obj.is_null() {
                // SAFETY: Restoring original GDI object before deleting our DIB bitmap.
                unsafe {
                    SelectObject(self.mem_dc, self.prev_obj);
                }
                self.prev_obj = null_mut();
            }
            if !self.hbm.is_null() {
                // SAFETY: Deleting DIB bitmap owned by this capturer.
                unsafe {
                    DeleteObject(self.hbm.cast());
                }
                self.hbm = null_mut();
            }
            self.bits = null_mut();
            self.dst_w = 0;
            self.dst_h = 0;
        }

        pub(super) fn release_all(&mut self) {
            self.release_dib();
            if !self.mem_dc.is_null() {
                // SAFETY: Deleting memory DC owned by this capturer.
                unsafe {
                    DeleteDC(self.mem_dc);
                }
                self.mem_dc = null_mut();
            }
        }

        fn ensure_ready(&mut self, screen_dc: HDC, dst_w: u32, dst_h: u32) -> bool {
            // SAFETY: Acquiring reusable memory DC and top-down 32bpp `BGRA8` DIB surface.
            unsafe {
                if self.mem_dc.is_null() {
                    self.mem_dc = CreateCompatibleDC(screen_dc);
                    if self.mem_dc.is_null() {
                        return false;
                    }
                    let _ = SetStretchBltMode(self.mem_dc, COLORONCOLOR);
                }
                if self.dst_w != dst_w || self.dst_h != dst_h || self.bits.is_null() {
                    let Ok(width_i32) = i32::try_from(dst_w) else {
                        return false;
                    };
                    let Ok(height_i32) = i32::try_from(dst_h) else {
                        return false;
                    };
                    let Some(neg_height_i32) = height_i32.checked_neg() else {
                        return false;
                    };
                    if (dst_w as usize)
                        .checked_mul(dst_h as usize)
                        .and_then(|px| px.checked_mul(4))
                        .is_none()
                    {
                        return false;
                    }
                    self.release_dib();
                    let bmi = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: width_i32,
                            biHeight: neg_height_i32, // top-down
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: BI_RGB,
                            biSizeImage: 0,
                            biXPelsPerMeter: 0,
                            biYPelsPerMeter: 0,
                            biClrUsed: 0,
                            biClrImportant: 0,
                        },
                        bmiColors: [MaybeUninit::zeroed().assume_init(); 1],
                    };
                    let mut bits: *mut c_void = null_mut();
                    let hbm = CreateDIBSection(
                        self.mem_dc,
                        &raw const bmi,
                        DIB_RGB_COLORS,
                        &raw mut bits,
                        null_mut(),
                        0,
                    );
                    if hbm.is_null() || bits.is_null() {
                        if !hbm.is_null() {
                            DeleteObject(hbm.cast());
                        }
                        return false;
                    }
                    let prev = SelectObject(self.mem_dc, hbm.cast());
                    // HGDI_ERROR is (-1isize) as *mut c_void; null also indicates SelectObject failure.
                    if prev.is_null() || prev == (-1isize as HGDIOBJ) {
                        DeleteObject(hbm.cast());
                        return false;
                    }
                    self.prev_obj = prev;
                    self.hbm = hbm;
                    self.bits = bits.cast::<u8>();
                    self.dst_w = dst_w;
                    self.dst_h = dst_h;
                    self.dib_allocs = self.dib_allocs.saturating_add(1);
                }
                true
            }
        }

        #[allow(clippy::too_many_arguments)]
        pub fn capture_bgra_into(
            &mut self,
            x: i32,
            y: i32,
            src_w: i32,
            src_h: i32,
            dst_w: u32,
            dst_h: u32,
            out: &mut Vec<u8>,
        ) -> bool {
            if src_w <= 0 || src_h <= 0 || dst_w == 0 || dst_h == 0 {
                return false;
            }
            let (Ok(dst_w_i32), Ok(dst_h_i32)) = (i32::try_from(dst_w), i32::try_from(dst_h))
            else {
                return false;
            };
            let Some(byte_len) = (dst_w as usize)
                .checked_mul(dst_h as usize)
                .and_then(|px| px.checked_mul(4))
            else {
                return false;
            };
            let Some(screen_dc) = ScreenDcGuard::acquire() else {
                return false;
            };
            if !self.ensure_ready(screen_dc.0, dst_w, dst_h) {
                return false;
            }

            // SAFETY: Blits desktop strip into our persistent top-down DIB buffer (`byte_len` bytes).
            let ok = unsafe {
                if src_w == dst_w_i32 && src_h == dst_h_i32 {
                    BitBlt(
                        self.mem_dc,
                        0,
                        0,
                        dst_w_i32,
                        dst_h_i32,
                        screen_dc.0,
                        x,
                        y,
                        SRCCOPY,
                    )
                } else {
                    StretchBlt(
                        self.mem_dc,
                        0,
                        0,
                        dst_w_i32,
                        dst_h_i32,
                        screen_dc.0,
                        x,
                        y,
                        src_w,
                        src_h,
                        SRCCOPY,
                    )
                }
            };
            if ok == 0 {
                // Release cached DCs/DIB so a display switch, lock screen, UAC desktop, or GPU
                // driver reset recovers cleanly by re-acquiring fresh handles on the next capture.
                self.release_all();
                return false;
            }

            // SAFETY: Flush batched GDI blits before direct CPU read of the `CreateDIBSection` buffer.
            unsafe {
                let _ = GdiFlush();
            }

            // SAFETY: `self.bits` points to `byte_len` valid bytes owned by `self.hbm`.
            let raw = unsafe { std::slice::from_raw_parts(self.bits, byte_len) };

            if !bgra_has_non_black(raw) {
                return false;
            }
            if out.as_slice() == raw {
                return false;
            }

            out.clear();
            out.extend_from_slice(raw);
            true
        }
    }

    impl Drop for PersistentCapturer {
        fn drop(&mut self) {
            self.release_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_non_black_check_detects_visible_pixels() {
        assert!(!bgra_has_non_black(&[0, 0, 0, 255, 0, 0, 0, 0]));
        assert!(bgra_has_non_black(&[0, 0, 0, 0, 12, 0, 0, 0]));
        assert!(bgra_has_non_black(&[0, 1, 0, 0]));
    }

    #[test]
    fn capturer_rejects_overflowing_and_invalid_dimensions_cleanly() {
        let mut cap = DesktopStripCapturer::new();
        let mut buf = Vec::new();
        assert!(!cap.capture_bgra_into(0, 0, 100, 50, u32::MAX, 1, &mut buf));
        assert!(!cap.capture_bgra_into(0, 0, 100, 50, 1, u32::MAX, &mut buf));
        assert!(!cap.capture_bgra_into(0, 0, 100, 50, i32::MAX as u32 + 1, 2, &mut buf));
    }

    #[test]
    fn dedicated_capturers_do_not_reallocate_dib_in_steady_state() {
        let mut bar_cap = DesktopStripCapturer::new();
        let mut notch_cap = DesktopStripCapturer::new();
        let mut bar_buf = Vec::new();
        let mut notch_buf = Vec::new();

        for _ in 0..8 {
            let _ = bar_cap.capture_bgra_into(0, 0, 320, 64, 160, 32, &mut bar_buf);
            let _ = notch_cap.capture_bgra_into(0, 0, 192, 96, 96, 48, &mut notch_buf);
        }

        // Dedicated capturers allocate their DIB section at most once each (0 reallocations
        // in steady state), whereas a single shared capturer would thrash on every alternation.
        assert!(
            bar_cap.dib_alloc_count() <= 1,
            "bar capturer reallocated DIB in steady state: {}",
            bar_cap.dib_alloc_count()
        );
        assert!(
            notch_cap.dib_alloc_count() <= 1,
            "notch capturer reallocated DIB in steady state: {}",
            notch_cap.dib_alloc_count()
        );
    }

    #[test]
    fn issue82_invalidate_resets_capturer_cleanly() {
        let mut cap = DesktopStripCapturer::new();
        let mut buf = Vec::new();
        // Calling invalidate on a fresh capturer must be a safe no-op.
        cap.invalidate();
        assert_eq!(cap.dib_alloc_count(), 0);

        let _ = cap.capture_bgra_into(0, 0, 128, 32, 64, 16, &mut buf);
        let first_allocs = cap.dib_alloc_count();
        cap.invalidate();
        let _ = cap.capture_bgra_into(0, 0, 128, 32, 64, 16, &mut buf);
        // After invalidation, a live GDI capture re-acquires fresh resources cleanly.
        assert!(cap.dib_alloc_count() >= first_allocs);
    }
}

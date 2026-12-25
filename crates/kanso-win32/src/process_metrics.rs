//! Process-level CPU and memory (RSS / Working Set / Private Bytes) telemetry.
//!
//! Uses `K32GetProcessMemoryInfo` (`PROCESS_MEMORY_COUNTERS_EX`), `GetProcessTimes`,
//! and `OpenProcessToken` / `GetTokenInformation(TokenElevation)` on Windows.

use std::time::Instant;

/// Point-in-time resource counters for the current process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessResourceSnapshot {
    pub working_set_bytes: u64,
    pub peak_working_set_bytes: u64,
    pub private_bytes: u64,
    pub kernel_time_us: u64,
    pub user_time_us: u64,
}

impl ProcessResourceSnapshot {
    /// Total process CPU time (kernel + user) in microseconds.
    #[must_use]
    pub const fn total_cpu_us(&self) -> u64 {
        self.kernel_time_us.saturating_add(self.user_time_us)
    }
}

/// Measured elapsed wall time, CPU utilization, and memory deltas across an operation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CpuMemMeasurement {
    pub elapsed_ms: f64,
    pub cpu_time_ms: f64,
    pub kernel_time_ms: f64,
    pub user_time_ms: f64,
    pub cpu_pct_single_core: f64,
    pub cpu_pct_machine: f64,
    pub rss_before_bytes: u64,
    pub rss_after_bytes: u64,
    pub rss_delta_bytes: i64,
    pub peak_rss_bytes: u64,
    pub private_before_bytes: u64,
    pub private_after_bytes: u64,
    pub private_delta_bytes: i64,
}

/// Scoped timer that captures process CPU and memory before and after an operation.
#[derive(Clone, Copy, Debug)]
pub struct ResourceTimer {
    start_wall: Instant,
    start_proc: ProcessResourceSnapshot,
}

impl ResourceTimer {
    /// Begins measuring wall time, CPU time, and process memory.
    #[must_use]
    pub fn start() -> Self {
        Self {
            start_wall: Instant::now(),
            start_proc: sample_process_resources(),
        }
    }

    /// Stops the timer and computes CPU% and memory deltas.
    #[must_use]
    pub fn finish(self) -> CpuMemMeasurement {
        let wall_us = self.start_wall.elapsed().as_secs_f64() * 1_000_000.0;
        let end = sample_process_resources();
        let d_kernel_us = end
            .kernel_time_us
            .saturating_sub(self.start_proc.kernel_time_us);
        let d_user_us = end
            .user_time_us
            .saturating_sub(self.start_proc.user_time_us);
        let d_cpu_us = d_kernel_us.saturating_add(d_user_us) as f64;
        let cpus = logical_cpu_count().max(1) as f64;

        let cpu_pct_single_core = if wall_us > 1.0 {
            (d_cpu_us / wall_us) * 100.0
        } else {
            0.0
        };
        let cpu_pct_machine = cpu_pct_single_core / cpus;

        CpuMemMeasurement {
            elapsed_ms: wall_us / 1000.0,
            cpu_time_ms: d_cpu_us / 1000.0,
            kernel_time_ms: d_kernel_us as f64 / 1000.0,
            user_time_ms: d_user_us as f64 / 1000.0,
            cpu_pct_single_core,
            cpu_pct_machine,
            rss_before_bytes: self.start_proc.working_set_bytes,
            rss_after_bytes: end.working_set_bytes,
            rss_delta_bytes: end.working_set_bytes as i64
                - self.start_proc.working_set_bytes as i64,
            peak_rss_bytes: end.peak_working_set_bytes,
            private_before_bytes: self.start_proc.private_bytes,
            private_after_bytes: end.private_bytes,
            private_delta_bytes: end.private_bytes as i64 - self.start_proc.private_bytes as i64,
        }
    }
}

/// Returns the number of logical CPUs available to this process.
#[must_use]
pub fn logical_cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
}

/// Samples current process memory (Working Set / Peak / Private) and CPU times.
#[must_use]
pub fn sample_process_resources() -> ProcessResourceSnapshot {
    #[cfg(target_os = "windows")]
    {
        win_imp::sample_process_resources()
    }
    #[cfg(not(target_os = "windows"))]
    {
        ProcessResourceSnapshot::default()
    }
}

/// Compacts the process heap and asks Windows to release unused private working-set pages.
///
/// Invoke strictly on coarse phase transitions (post-hydration, post-rescan, window close) —
/// never inside frame or polling hot loops.
pub fn trim_process_working_set() {
    #[cfg(target_os = "windows")]
    {
        win_imp::trim_process_working_set();
    }
}

/// Returns `true` if the current process token has elevated (Administrator) privileges.
#[must_use]
pub fn is_process_elevated() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_imp::is_process_elevated()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use super::ProcessResourceSnapshot;
    use std::mem::{MaybeUninit, size_of};
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcessToken,
    };

    #[inline]
    fn filetime_to_us(ft: FILETIME) -> u64 {
        let ticks_100ns = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
        ticks_100ns / 10
    }

    pub fn sample_process_resources() -> ProcessResourceSnapshot {
        // SAFETY: `GetCurrentProcess()` returns a pseudo-handle valid for the calling process.
        // `PROCESS_MEMORY_COUNTERS_EX` has `cb` initialized before calling `K32GetProcessMemoryInfo`.
        unsafe {
            let proc_handle = GetCurrentProcess();
            let mut mem: PROCESS_MEMORY_COUNTERS_EX = MaybeUninit::zeroed().assume_init();
            mem.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;

            let (working_set_bytes, peak_working_set_bytes, private_bytes) =
                if K32GetProcessMemoryInfo(
                    proc_handle,
                    (&raw mut mem).cast::<PROCESS_MEMORY_COUNTERS>(),
                    mem.cb,
                ) != 0
                {
                    (
                        mem.WorkingSetSize as u64,
                        mem.PeakWorkingSetSize as u64,
                        mem.PrivateUsage as u64,
                    )
                } else {
                    (0, 0, 0)
                };

            let mut creation = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let mut exit = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let mut kernel = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let mut user = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };

            let (kernel_time_us, user_time_us) = if GetProcessTimes(
                proc_handle,
                &raw mut creation,
                &raw mut exit,
                &raw mut kernel,
                &raw mut user,
            ) != 0
            {
                (filetime_to_us(kernel), filetime_to_us(user))
            } else {
                (0, 0)
            };

            ProcessResourceSnapshot {
                working_set_bytes,
                peak_working_set_bytes,
                private_bytes,
                kernel_time_us,
                user_time_us,
            }
        }
    }

    pub fn trim_process_working_set() {
        use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapCompact};
        use windows_sys::Win32::System::Threading::SetProcessWorkingSetSize;
        // SAFETY: `GetProcessHeap()` and `GetCurrentProcess()` return valid process handles;
        // passing `(usize::MAX, usize::MAX)` to `SetProcessWorkingSetSize` is the documented
        // Win32 signal to trim excess pages from the working set without capping it.
        unsafe {
            let heap = GetProcessHeap();
            if !heap.is_null() {
                let _ = HeapCompact(heap, 0);
            }
            let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
    }

    pub fn is_process_elevated() -> bool {
        // SAFETY: Opens the current process token read-only (`TOKEN_QUERY`) and closes it cleanly.
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) == 0 {
                return false;
            }
            let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut returned_len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                (&raw mut elev).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &raw mut returned_len,
            );
            let _ = CloseHandle(token);
            ok != 0 && elev.TokenIsElevated != 0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_resource_sampler_reports_nonzero_memory() {
        let snap = sample_process_resources();
        assert!(snap.working_set_bytes > 0);
        assert!(snap.peak_working_set_bytes >= snap.working_set_bytes);
        assert!(logical_cpu_count() >= 1);
    }

    #[test]
    fn resource_timer_measures_elapsed_and_cpu() {
        let timer = ResourceTimer::start();
        let mut acc = 0u64;
        for i in 0..200_000u64 {
            acc = acc.wrapping_add(i.wrapping_mul(31));
        }
        std::hint::black_box(acc);
        let m = timer.finish();
        assert!(m.elapsed_ms >= 0.0);
        assert!(m.rss_after_bytes > 0);
    }

    #[test]
    fn issue131_trim_process_working_set_executes_safely() {
        let buf = vec![0xA5u8; 2 * 1024 * 1024];
        drop(buf);
        trim_process_working_set();
        let snap = sample_process_resources();
        assert!(snap.working_set_bytes > 0);
    }
}

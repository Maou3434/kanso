//! Live Windows hardware telemetry (CPU, RAM, Battery, Clock, Date).

/// Real-time desktop & hardware metrics displayed by Kanso's taskbar and Dynamic Notch.
#[derive(Clone, Debug, PartialEq)]
pub struct SystemMetricsSnapshot {
    pub cpu_usage_pct: f32,
    pub memory_load_pct: u32,
    pub memory_used_gb: f32,
    pub memory_total_gb: f32,
    pub clock_hm: String,
    pub date_short: String,
    pub battery_pct: Option<u8>,
    pub battery_charging: bool,
}

impl SystemMetricsSnapshot {
    /// Deterministic baseline snapshot used for initial placeholders and headless `--snap` scenes.
    #[must_use]
    pub fn deterministic_default() -> Self {
        Self {
            cpu_usage_pct: 8.0,
            memory_load_pct: 54,
            memory_used_gb: 8.6,
            memory_total_gb: 16.0,
            clock_hm: "14:48".to_owned(),
            date_short: "Wed, Dec 2".to_owned(),
            battery_pct: Some(86),
            battery_charging: true,
        }
    }

    /// Formats a compact `"CPU 8% · RAM 54%"` readout for taskbar pills.
    #[must_use]
    pub fn format_cpu_ram_short(&self) -> String {
        let cpu = if self.cpu_usage_pct.is_finite() {
            self.cpu_usage_pct.clamp(0.0, 100.0)
        } else {
            0.0
        };
        format!(
            "CPU {:>2.0}% · RAM {:>2}%",
            cpu,
            self.memory_load_pct.min(100)
        )
    }

    /// Formats a concise battery label (e.g. `"⚡86%"`, `"86%"`, or `"AC"`).
    #[must_use]
    pub fn format_battery(&self) -> String {
        match (self.battery_pct, self.battery_charging) {
            (Some(pct), true) => format!("⚡{}%", pct.min(100)),
            (Some(pct), false) => format!("{}%", pct.min(100)),
            (None, _) => "AC".to_owned(),
        }
    }
}

/// Stateful sampler reading `GetSystemTimes`, `GlobalMemoryStatusEx`, `GetLocalTime`, and `GetSystemPowerStatus`.
#[derive(Default)]
pub struct SystemTelemetrySampler {
    prev_idle: u64,
    prev_kernel: u64,
    prev_user: u64,
    initialized: bool,
}

impl SystemTelemetrySampler {
    #[must_use]
    pub fn new() -> Self {
        let mut s = Self::default();
        #[cfg(target_os = "windows")]
        {
            if let Some((idle, kernel, user)) = win_imp::read_system_times() {
                s.prev_idle = idle;
                s.prev_kernel = kernel;
                s.prev_user = user;
                s.initialized = true;
            }
        }
        s
    }

    /// Samples live Win32 system telemetry.
    pub fn sample_live(&mut self) -> SystemMetricsSnapshot {
        #[cfg(target_os = "windows")]
        {
            let cpu_usage_pct = if let Some((idle, kernel, user)) = win_imp::read_system_times() {
                if self.initialized {
                    let d_idle = idle.saturating_sub(self.prev_idle);
                    let d_kernel = kernel.saturating_sub(self.prev_kernel);
                    let d_user = user.saturating_sub(self.prev_user);
                    let total = d_kernel.saturating_add(d_user);
                    self.prev_idle = idle;
                    self.prev_kernel = kernel;
                    self.prev_user = user;
                    if total > 0 {
                        ((total.saturating_sub(d_idle)) as f32 / total as f32 * 100.0)
                            .clamp(0.0, 100.0)
                    } else {
                        0.0
                    }
                } else {
                    self.prev_idle = idle;
                    self.prev_kernel = kernel;
                    self.prev_user = user;
                    self.initialized = true;
                    0.0
                }
            } else {
                0.0
            };

            let (memory_load_pct, memory_used_gb, memory_total_gb) = win_imp::read_memory_status();
            let (clock_hm, date_short) = win_imp::read_local_clock_and_date();
            let (battery_pct, battery_charging) = win_imp::read_power_status();

            SystemMetricsSnapshot {
                cpu_usage_pct,
                memory_load_pct,
                memory_used_gb,
                memory_total_gb,
                clock_hm,
                date_short,
                battery_pct,
                battery_charging,
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
            SystemMetricsSnapshot::deterministic_default()
        }
    }
}

#[cfg(target_os = "windows")]
mod win_imp {
    use std::mem::{MaybeUninit, size_of};
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows_sys::Win32::System::SystemInformation::{
        GetLocalTime, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    };
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    fn filetime_to_u64(ft: FILETIME) -> u64 {
        ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
    }

    pub fn read_system_times() -> Option<(u64, u64, u64)> {
        let mut idle = FILETIME {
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
        // SAFETY: Valid stack `FILETIME` pointers.
        let ok = unsafe { GetSystemTimes(&raw mut idle, &raw mut kernel, &raw mut user) };
        if ok != 0 {
            Some((
                filetime_to_u64(idle),
                filetime_to_u64(kernel),
                filetime_to_u64(user),
            ))
        } else {
            None
        }
    }

    pub fn read_memory_status() -> (u32, f32, f32) {
        // SAFETY: `dwLength` initialized before `GlobalMemoryStatusEx`.
        unsafe {
            let mut mem: MEMORYSTATUSEX = MaybeUninit::zeroed().assume_init();
            mem.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&raw mut mem) != 0 {
                let total_gb = (mem.ullTotalPhys as f64 / (1024.0 * 1024.0 * 1024.0)) as f32;
                let avail_gb = (mem.ullAvailPhys as f64 / (1024.0 * 1024.0 * 1024.0)) as f32;
                let used_gb = (total_gb - avail_gb).max(0.0);
                (mem.dwMemoryLoad, used_gb, total_gb.max(1.0))
            } else {
                (0, 0.0, 16.0)
            }
        }
    }

    pub fn read_local_clock_and_date() -> (String, String) {
        const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        // SAFETY: `SYSTEMTIME` populated by `GetLocalTime`.
        unsafe {
            let mut st: SYSTEMTIME = MaybeUninit::zeroed().assume_init();
            GetLocalTime(&raw mut st);
            let hm = format!("{:02}:{:02}", st.wHour, st.wMinute);
            let dow = DAYS.get(st.wDayOfWeek as usize).copied().unwrap_or("");
            let mon = MONTHS
                .get(st.wMonth.saturating_sub(1) as usize)
                .copied()
                .unwrap_or("");
            let date_short = format!("{dow}, {mon} {}", st.wDay);
            (hm, date_short)
        }
    }

    pub fn read_power_status() -> (Option<u8>, bool) {
        // SAFETY: Valid stack `SYSTEM_POWER_STATUS` struct.
        unsafe {
            let mut sps: SYSTEM_POWER_STATUS = MaybeUninit::zeroed().assume_init();
            if GetSystemPowerStatus(&raw mut sps) != 0 {
                let charging = sps.ACLineStatus == 1;
                let pct = if (sps.BatteryFlag & 128) != 0 || sps.BatteryLifePercent == 255 {
                    None
                } else {
                    Some(sps.BatteryLifePercent.min(100))
                };
                (pct, charging)
            } else {
                (None, true)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_telemetry_sampler_reads_valid_clock_and_memory() {
        let mut sampler = SystemTelemetrySampler::new();
        let snap = sampler.sample_live();
        assert_eq!(snap.clock_hm.len(), 5);
        assert!(!snap.date_short.is_empty());
        assert!(snap.memory_total_gb > 0.0);
        assert!(snap.memory_load_pct <= 100);

        let full = SystemMetricsSnapshot {
            cpu_usage_pct: 100.0,
            memory_load_pct: 100,
            ..snap.clone()
        };
        assert_eq!(full.format_cpu_ram_short(), "CPU 100% · RAM 100%");

        let nan_snap = SystemMetricsSnapshot {
            cpu_usage_pct: f32::NAN,
            memory_load_pct: 50,
            ..snap
        };
        assert_eq!(nan_snap.format_cpu_ram_short(), "CPU  0% · RAM 50%");

        let mut uninit = SystemTelemetrySampler::default();
        let first = uninit.sample_live();
        assert_eq!(first.cpu_usage_pct, 0.0);
    }
}

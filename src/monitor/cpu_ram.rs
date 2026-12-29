//! Pure user-space CPU and RAM/Commit sampling via `GetSystemTimes` and `GlobalMemoryStatusEx`.
//!
//! Zero heap allocations on the sampling path.

use std::mem::size_of;

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::GetSystemTimes;

/// Raw 100-nanosecond counters returned by Win32 `GetSystemTimes`.
/// Note: on Windows, `kernel` **includes** `idle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CpuTimesRaw {
    pub idle: u64,
    pub kernel: u64,
    pub user: u64,
}

#[inline]
pub fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

/// Computes CPU utilization percentage in `0.0..=100.0` from two `GetSystemTimes` snapshots.
///
/// Returns `None` when total elapsed ticks are zero (preventing NaN/division-by-zero).
/// Uses saturating subtraction so counter anomalies can never underflow or panic.
pub fn compute_cpu_load_percent(prev: CpuTimesRaw, curr: CpuTimesRaw) -> Option<f32> {
    let idle_delta = curr.idle.saturating_sub(prev.idle);
    let kernel_delta = curr.kernel.saturating_sub(prev.kernel);
    let user_delta = curr.user.saturating_sub(prev.user);

    let total = kernel_delta.saturating_add(user_delta);
    if total == 0 {
        return None;
    }

    let busy = total.saturating_sub(idle_delta);
    let pct = (busy as f64 / total as f64) * 100.0;
    if !pct.is_finite() {
        return None;
    }
    Some(pct.clamp(0.0, 100.0) as f32)
}

pub fn read_cpu_times_raw() -> Option<CpuTimesRaw> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: All three pointers reference valid writable stack FILETIME structs.
    unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()? };
    Some(CpuTimesRaw {
        idle: filetime_to_u64(idle),
        kernel: filetime_to_u64(kernel),
        user: filetime_to_u64(user),
    })
}

/// Stateful CPU sampler computing utilization deltas without heap allocations.
#[derive(Debug, Default)]
pub struct CpuSampler {
    prev: Option<CpuTimesRaw>,
}

impl CpuSampler {
    pub const fn new() -> Self {
        Self { prev: None }
    }

    /// Captures a fresh baseline without returning a percentage (used after resuming from pause).
    pub fn reset_baseline(&mut self) {
        self.prev = read_cpu_times_raw();
    }

    /// Samples CPU utilization percent. Returns `None` on the very first call (baseline only)
    /// to avoid an artificial `100%` spike.
    pub fn sample(&mut self) -> Option<f32> {
        let curr = read_cpu_times_raw()?;
        let pct = self
            .prev
            .and_then(|prev| compute_cpu_load_percent(prev, curr));
        self.prev = Some(curr);
        pct
    }
}

/// Snapshot of physical RAM and Commit (pagefile-backed) memory usage.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RamSample {
    pub load_percent: f32,
    pub used_bytes: u64,
    pub total_bytes: u64,
    pub commit_used_bytes: u64,
    pub commit_total_bytes: u64,
}

/// Reads current physical RAM and Commit usage via Win32 `GlobalMemoryStatusEx`.
pub fn read_ram_sample() -> Option<RamSample> {
    let mut ms = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `dwLength` is initialized to `size_of::<MEMORYSTATUSEX>()` as required by Win32.
    unsafe { GlobalMemoryStatusEx(&mut ms).ok()? };

    let total_bytes = ms.ullTotalPhys;
    let used_bytes = total_bytes.saturating_sub(ms.ullAvailPhys);
    let commit_total_bytes = ms.ullTotalPageFile;
    let commit_used_bytes = commit_total_bytes.saturating_sub(ms.ullAvailPageFile);

    let load_percent = if total_bytes > 0 {
        ((used_bytes as f64 / total_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32
    } else {
        (ms.dwMemoryLoad as f32).clamp(0.0, 100.0)
    };

    Some(RamSample {
        load_percent,
        used_bytes,
        total_bytes,
        commit_used_bytes,
        commit_total_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_combines_high_and_low_words() {
        let ft = FILETIME {
            dwLowDateTime: 0x89AB_CDEF,
            dwHighDateTime: 0x0123_4567,
        };
        assert_eq!(filetime_to_u64(ft), 0x0123_4567_89AB_CDEF);
    }

    #[test]
    fn cpu_load_calculation_handles_0_50_100_zero_delta_and_regression() {
        let base = CpuTimesRaw {
            idle: 1000,
            kernel: 2000,
            user: 500,
        };

        // 0% busy: all new kernel ticks are idle, user unchanged.
        let idle_all = CpuTimesRaw {
            idle: 1500,
            kernel: 2500,
            user: 500,
        };
        assert_eq!(compute_cpu_load_percent(base, idle_all), Some(0.0));

        // 50% busy: total = 1000 (kernel +600, user +400), idle +500 -> busy = 500.
        let half = CpuTimesRaw {
            idle: 1500,
            kernel: 2600,
            user: 900,
        };
        let half_pct = compute_cpu_load_percent(base, half).expect("50%");
        assert!((half_pct - 50.0).abs() < 1e-4, "expected 50%, got {half_pct}");

        // 100% busy: idle unchanged while kernel + user advance.
        let full = CpuTimesRaw {
            idle: 1000,
            kernel: 2300,
            user: 1200,
        };
        assert_eq!(compute_cpu_load_percent(base, full), Some(100.0));

        // Zero delta -> None (no NaN, no panic).
        assert_eq!(compute_cpu_load_percent(base, base), None);

        // Counter regression -> saturates cleanly to None / 0..=100 without underflow panic.
        let regressed = CpuTimesRaw {
            idle: 500,
            kernel: 1000,
            user: 100,
        };
        assert_eq!(compute_cpu_load_percent(base, regressed), None);

        // Idle advancing faster than total clamps to 0%.
        let idle_spike = CpuTimesRaw {
            idle: 5000,
            kernel: 2100,
            user: 500,
        };
        assert_eq!(compute_cpu_load_percent(base, idle_spike), Some(0.0));
    }
}

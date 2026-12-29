//! Detailed telemetry collected **strictly** while `AuraBarMonitorFlyout` is open
//! (`detailed_mode == true`).
//!
//! Pure user-space Win32/NT APIs (zero drivers, zero WMI, zero admin rights):
//! - Per-logical-core CPU load via dynamically loaded `ntdll.dll!NtQuerySystemInformation`
//!   (`SystemProcessorPerformanceInformation = 8`).
//! - Top-5 processes by CPU and RAM via `CreateToolhelp32Snapshot` + `GetProcessTimes` +
//!   `K32GetProcessMemoryInfo`, aggregated case-insensitively by executable name.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::OnceLock;
use std::time::Instant;

use windows::core::{s, w};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::monitor::cpu_ram::filetime_to_u64;
use crate::win32::wide_slice_to_string;

const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: u32 = 8;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
pub const TOP_PROCESS_LIMIT: usize = 5;

type NtQuerySystemInformationFn = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;

/// Win32/NT `SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION` (48 bytes on x64 and x86).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemProcessorPerformanceInformation {
    pub idle_time: i64,
    pub kernel_time: i64,
    pub user_time: i64,
    pub dpc_time: i64,
    pub interrupt_time: i64,
    pub interrupt_count: u32,
}

/// Raw per-core counters (`kernel` includes `idle` on Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CoreTimesRaw {
    pub idle: u64,
    pub kernel: u64,
    pub user: u64,
}

impl From<SystemProcessorPerformanceInformation> for CoreTimesRaw {
    fn from(info: SystemProcessorPerformanceInformation) -> Self {
        Self {
            idle: info.idle_time.max(0) as u64,
            kernel: info.kernel_time.max(0) as u64,
            user: info.user_time.max(0) as u64,
        }
    }
}

/// Computes per-logical-core CPU utilization percentages (`0.0..=100.0`).
///
/// Pure and panic-free: uses saturating subtraction, skips zero deltas as `0.0`,
/// and handles topology changes safely by pairing up to `prev.len().min(curr.len())`.
pub fn compute_per_core_loads(prev: &[CoreTimesRaw], curr: &[CoreTimesRaw]) -> Vec<f32> {
    let mut out = Vec::with_capacity(curr.len());
    for (i, &c) in curr.iter().enumerate() {
        let Some(&p) = prev.get(i) else {
            out.push(0.0);
            continue;
        };
        let idle_delta = c.idle.saturating_sub(p.idle);
        let kernel_delta = c.kernel.saturating_sub(p.kernel);
        let user_delta = c.user.saturating_sub(p.user);
        let total = kernel_delta.saturating_add(user_delta);
        if total == 0 {
            out.push(0.0);
            continue;
        }
        let busy = total.saturating_sub(idle_delta);
        let pct = (busy as f64 / total as f64) * 100.0;
        out.push(if pct.is_finite() {
            pct.clamp(0.0, 100.0) as f32
        } else {
            0.0
        });
    }
    out
}

fn load_nt_query_system_information() -> Option<NtQuerySystemInformationFn> {
    static FN_PTR: OnceLock<Option<usize>> = OnceLock::new();
    let addr = *FN_PTR.get_or_init(|| unsafe {
        let hmod = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let proc = GetProcAddress(hmod, s!("NtQuerySystemInformation"))?;
        Some(proc as usize)
    });
    // SAFETY: Exported signature of ntdll.dll!NtQuerySystemInformation matches
    // `NtQuerySystemInformationFn`.
    addr.map(|p| unsafe { std::mem::transmute_copy::<usize, NtQuerySystemInformationFn>(&p) })
}

/// Stateful per-logical-core CPU sampler with reusable buffers.
#[derive(Debug, Default)]
pub struct PerCoreCpuSampler {
    raw_buf: Vec<SystemProcessorPerformanceInformation>,
    prev: Vec<CoreTimesRaw>,
    curr_scratch: Vec<CoreTimesRaw>,
    last_loads: Vec<f32>,
}

impl PerCoreCpuSampler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.raw_buf.clear();
        self.raw_buf.shrink_to_fit();
        self.prev.clear();
        self.prev.shrink_to_fit();
        self.curr_scratch.clear();
        self.curr_scratch.shrink_to_fit();
        self.last_loads.clear();
        self.last_loads.shrink_to_fit();
    }

    fn query_raw(&mut self) -> Option<usize> {
        let func = load_nt_query_system_information()?;
        if self.raw_buf.is_empty() {
            let guess = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(8)
                .clamp(1, 256);
            self.raw_buf
                .resize(guess, SystemProcessorPerformanceInformation::default());
        }

        let elem_size = size_of::<SystemProcessorPerformanceInformation>();
        for _ in 0..4 {
            let buf_bytes = (self.raw_buf.len() * elem_size) as u32;
            let mut return_len = 0u32;
            let status = unsafe {
                func(
                    SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
                    self.raw_buf.as_mut_ptr().cast::<c_void>(),
                    buf_bytes,
                    &mut return_len,
                )
            };
            if status >= 0 {
                let count = (return_len as usize / elem_size).min(self.raw_buf.len());
                return Some(count);
            }
            if status == STATUS_INFO_LENGTH_MISMATCH {
                let needed = (return_len as usize).div_ceil(elem_size).max(self.raw_buf.len() * 2);
                self.raw_buf
                    .resize(needed.min(512), SystemProcessorPerformanceInformation::default());
                continue;
            }
            return None;
        }
        None
    }

    /// Samples per-core utilization percentages. Returns empty slice on the very first call
    /// while capturing the baseline.
    pub fn sample(&mut self) -> Vec<f32> {
        let Some(count) = self.query_raw() else {
            return Vec::new();
        };
        if count == 0 {
            return Vec::new();
        }
        self.curr_scratch.clear();
        self.curr_scratch.reserve(count);
        for item in &self.raw_buf[..count] {
            self.curr_scratch.push(CoreTimesRaw::from(*item));
        }

        if self.prev.len() != count {
            self.prev.clear();
            self.prev.extend_from_slice(&self.curr_scratch);
            self.last_loads.clear();
            self.last_loads.resize(count, 0.0);
            return self.last_loads.clone();
        }

        let computed = compute_per_core_loads(&self.prev, &self.curr_scratch);
        self.prev.clear();
        self.prev.extend_from_slice(&self.curr_scratch);
        self.last_loads = computed;
        self.last_loads.clone()
    }
}

/// Aggregated process row shown in the `AuraBarMonitorFlyout` Top-5 list.
#[derive(Debug, Clone, PartialEq)]
pub struct TopProcessEntry {
    pub name: String,
    pub instance_count: u32,
    pub cpu_percent: f32,
    pub ram_bytes: u64,
}

impl TopProcessEntry {
    pub fn display_name(&self) -> String {
        if self.instance_count > 1 {
            format!("{} ({})", self.name, self.instance_count)
        } else {
            self.name.clone()
        }
    }
}

/// Unaggregated per-PID reading passed into [`aggregate_top_processes`].
#[derive(Debug, Clone, PartialEq)]
pub struct RawProcessSample {
    pub name: String,
    pub cpu_percent: f32,
    pub ram_bytes: u64,
}

/// Aggregates processes with the same executable name (case-insensitive) and returns
/// `(top_by_cpu, top_by_ram)`, each sorted descending and truncated to `limit`.
pub fn aggregate_top_processes(
    samples: &[RawProcessSample],
    limit: usize,
) -> (Vec<TopProcessEntry>, Vec<TopProcessEntry>) {
    if limit == 0 || samples.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut grouped: HashMap<String, TopProcessEntry> = HashMap::new();
    for s in samples {
        let trimmed = s.name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_ascii_lowercase();
        let cpu = if s.cpu_percent.is_finite() {
            s.cpu_percent.max(0.0)
        } else {
            0.0
        };
        match grouped.get_mut(&key) {
            Some(entry) => {
                entry.instance_count = entry.instance_count.saturating_add(1);
                entry.cpu_percent = (entry.cpu_percent + cpu).clamp(0.0, 100.0);
                entry.ram_bytes = entry.ram_bytes.saturating_add(s.ram_bytes);
            }
            None => {
                grouped.insert(
                    key,
                    TopProcessEntry {
                        name: trimmed.to_string(),
                        instance_count: 1,
                        cpu_percent: cpu.clamp(0.0, 100.0),
                        ram_bytes: s.ram_bytes,
                    },
                );
            }
        }
    }

    let mut all_cpu: Vec<TopProcessEntry> = grouped.into_values().collect();
    let mut all_ram = all_cpu.clone();

    all_cpu.sort_by(|a, b| {
        b.cpu_percent
            .total_cmp(&a.cpu_percent)
            .then_with(|| b.ram_bytes.cmp(&a.ram_bytes))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    all_cpu.truncate(limit);

    all_ram.sort_by(|a, b| {
        b.ram_bytes
            .cmp(&a.ram_bytes)
            .then_with(|| b.cpu_percent.total_cmp(&a.cpu_percent))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    all_ram.truncate(limit);

    (all_cpu, all_ram)
}

/// Complete detailed telemetry block attached to [`crate::monitor::MonitorSnapshot`]
/// strictly while `AuraBarMonitorFlyout` is open.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DetailedTelemetry {
    pub per_core_cpu: Vec<f32>,
    pub top_by_cpu: Vec<TopProcessEntry>,
    pub top_by_ram: Vec<TopProcessEntry>,
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ProcessTimeEntry {
    creation_time: u64,
    total_time_100ns: u64,
}

/// Stateful Toolhelp + `GetProcessTimes` + `K32GetProcessMemoryInfo` sampler.
#[derive(Debug, Default)]
pub struct ProcessSampler {
    prev_times: HashMap<u32, ProcessTimeEntry>,
    prev_at: Option<Instant>,
    seen_pids: HashSet<u32>,
    raw_samples: Vec<RawProcessSample>,
}

impl ProcessSampler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.prev_times.clear();
        self.prev_times.shrink_to_fit();
        self.prev_at = None;
        self.seen_pids.clear();
        self.seen_pids.shrink_to_fit();
        self.raw_samples.clear();
        self.raw_samples.shrink_to_fit();
    }

    /// Samples top-`TOP_PROCESS_LIMIT` processes by CPU and RAM.
    /// On the first call after entering detailed mode, `top_by_ram` is already populated
    /// immediately while `cpu_percent` captures a baseline.
    pub fn sample(&mut self, logical_cpu_count: usize) -> (Vec<TopProcessEntry>, Vec<TopProcessEntry>) {
        let now = Instant::now();
        let elapsed_100ns = self.prev_at.map(|t| {
            let secs = now.saturating_duration_since(t).as_secs_f64();
            secs * 10_000_000.0
        });
        let cpus = logical_cpu_count.max(1) as f64;

        let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
            return (Vec::new(), Vec::new());
        };
        if snapshot.is_invalid() {
            return (Vec::new(), Vec::new());
        }
        let _snap_guard = OwnedHandle(snapshot);

        let mut pe = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if unsafe { Process32FirstW(snapshot, &mut pe) }.is_err() {
            return (Vec::new(), Vec::new());
        }

        self.seen_pids.clear();
        self.raw_samples.clear();

        loop {
            let pid = pe.th32ProcessID;
            if pid != 0 {
                self.seen_pids.insert(pid);
                let name = wide_slice_to_string(&pe.szExeFile);
                let mut cpu_pct = 0.0_f32;
                let mut ram_bytes = 0u64;

                if let Ok(proc_handle) =
                    unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
                {
                    if !proc_handle.is_invalid() {
                        let _proc_guard = OwnedHandle(proc_handle);

                        let mut creation = FILETIME::default();
                        let mut exit = FILETIME::default();
                        let mut kernel = FILETIME::default();
                        let mut user = FILETIME::default();
                        if unsafe {
                            GetProcessTimes(
                                proc_handle,
                                &mut creation,
                                &mut exit,
                                &mut kernel,
                                &mut user,
                            )
                        }
                        .is_ok()
                        {
                            let creation_u64 = filetime_to_u64(creation);
                            let total_u64 =
                                filetime_to_u64(kernel).saturating_add(filetime_to_u64(user));

                            if let (Some(prev), Some(elapsed)) =
                                (self.prev_times.get(&pid), elapsed_100ns)
                            {
                                if prev.creation_time == creation_u64 && elapsed > 10_000.0 {
                                    let delta = total_u64.saturating_sub(prev.total_time_100ns);
                                    let pct = (delta as f64 / (elapsed * cpus)) * 100.0;
                                    if pct.is_finite() {
                                        cpu_pct = pct.clamp(0.0, 100.0) as f32;
                                    }
                                }
                            }

                            self.prev_times.insert(
                                pid,
                                ProcessTimeEntry {
                                    creation_time: creation_u64,
                                    total_time_100ns: total_u64,
                                },
                            );
                        }

                        let mut pmc = PROCESS_MEMORY_COUNTERS {
                            cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
                            ..Default::default()
                        };
                        if unsafe {
                            K32GetProcessMemoryInfo(
                                proc_handle,
                                &mut pmc,
                                size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
                            )
                        }
                        .as_bool()
                        {
                            ram_bytes = pmc.WorkingSetSize as u64;
                        }
                    }
                }

                if !name.is_empty() && (ram_bytes > 0 || cpu_pct > 0.0) {
                    self.raw_samples.push(RawProcessSample {
                        name,
                        cpu_percent: cpu_pct,
                        ram_bytes,
                    });
                }
            }

            if unsafe { Process32NextW(snapshot, &mut pe) }.is_err() {
                break;
            }
        }

        let seen = &self.seen_pids;
        self.prev_times.retain(|pid, _| seen.contains(pid));
        self.prev_at = Some(now);

        aggregate_top_processes(&self.raw_samples, TOP_PROCESS_LIMIT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sppi_struct_size_matches_windows_abi() {
        assert_eq!(size_of::<SystemProcessorPerformanceInformation>(), 48);
    }

    #[test]
    fn compute_per_core_loads_handles_normal_zero_and_regression() {
        let prev = [
            CoreTimesRaw {
                idle: 1000,
                kernel: 2000,
                user: 0,
            },
            CoreTimesRaw {
                idle: 1000,
                kernel: 2000,
                user: 0,
            },
            CoreTimesRaw {
                idle: 1000,
                kernel: 2000,
                user: 0,
            },
            CoreTimesRaw {
                idle: 1000,
                kernel: 2000,
                user: 0,
            },
        ];
        let curr = [
            // Core 0: 0% (all delta is idle)
            CoreTimesRaw {
                idle: 1500,
                kernel: 2500,
                user: 0,
            },
            // Core 1: 50% (total +1000, idle +500)
            CoreTimesRaw {
                idle: 1500,
                kernel: 2600,
                user: 400,
            },
            // Core 2: 100% (idle unchanged)
            CoreTimesRaw {
                idle: 1000,
                kernel: 2300,
                user: 700,
            },
            // Core 3: regression -> saturates cleanly to 0.0
            CoreTimesRaw {
                idle: 500,
                kernel: 1000,
                user: 0,
            },
        ];

        let loads = compute_per_core_loads(&prev, &curr);
        assert_eq!(loads.len(), 4);
        assert_eq!(loads[0], 0.0);
        assert!((loads[1] - 50.0).abs() < 1e-4);
        assert_eq!(loads[2], 100.0);
        assert_eq!(loads[3], 0.0);

        // Zero delta -> 0.0 without NaN.
        assert_eq!(compute_per_core_loads(&prev, &prev), vec![0.0; 4]);
    }

    #[test]
    fn aggregate_top_processes_groups_same_name_and_sorts_cpu_and_ram() {
        let samples = vec![
            RawProcessSample {
                name: "chrome.exe".to_string(),
                cpu_percent: 4.5,
                ram_bytes: 300_000_000,
            },
            RawProcessSample {
                name: "Chrome.exe".to_string(),
                cpu_percent: 8.2,
                ram_bytes: 600_000_000,
            },
            RawProcessSample {
                name: "chrome.exe".to_string(),
                cpu_percent: 1.5,
                ram_bytes: 200_000_000,
            },
            RawProcessSample {
                name: "Code.exe".to_string(),
                cpu_percent: 12.0,
                ram_bytes: 900_000_000,
            },
            RawProcessSample {
                name: "rust-analyzer.exe".to_string(),
                cpu_percent: 25.0,
                ram_bytes: 1_500_000_000,
            },
            RawProcessSample {
                name: "explorer.exe".to_string(),
                cpu_percent: 0.8,
                ram_bytes: 150_000_000,
            },
            RawProcessSample {
                name: "steam.exe".to_string(),
                cpu_percent: 2.0,
                ram_bytes: 500_000_000,
            },
            RawProcessSample {
                name: "discord.exe".to_string(),
                cpu_percent: 0.4,
                ram_bytes: 400_000_000,
            },
            // Extreme overflow / NaN clamped safely.
            RawProcessSample {
                name: "weird.exe".to_string(),
                cpu_percent: f32::NAN,
                ram_bytes: 100,
            },
        ];

        let (by_cpu, by_ram) = aggregate_top_processes(&samples, 5);
        assert_eq!(by_cpu.len(), 5);
        assert_eq!(by_ram.len(), 5);

        assert_eq!(by_cpu[0].name, "rust-analyzer.exe");
        assert_eq!(by_cpu[1].name, "chrome.exe");
        assert_eq!(by_cpu[1].instance_count, 3);
        assert_eq!(by_cpu[1].display_name(), "chrome.exe (3)");
        assert!((by_cpu[1].cpu_percent - 14.2).abs() < 1e-4);
        assert_eq!(by_cpu[2].name, "Code.exe");
        assert_eq!(by_cpu[3].name, "steam.exe");
        assert_eq!(by_cpu[4].name, "explorer.exe");

        assert_eq!(by_ram[0].name, "rust-analyzer.exe");
        assert_eq!(by_ram[1].name, "chrome.exe");
        assert_eq!(by_ram[1].ram_bytes, 1_100_000_000);
        assert_eq!(by_ram[2].name, "Code.exe");
        assert_eq!(by_ram[3].name, "steam.exe");
        assert_eq!(by_ram[4].name, "discord.exe");
    }
}

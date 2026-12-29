//! System monitoring core for AuraBar's left segment.
//!
//! Pure user-space telemetry (no kernel drivers, no WMI, no admin privileges):
//! - `cpu_ram`: `GetSystemTimes` + `GlobalMemoryStatusEx`
//! - `gpu`: dynamic `nvml.dll` (primary) with `DXGI` `IDXGIAdapter3` fallback
//! - `net`: `GetIfTable2` throughput over active physical interfaces
//! - `temp_bridge`: read-only Shared Memory CPU temperature bridges (HWiNFO64 / Afterburner / RTSS)
//! - `details`: detailed-mode per-core CPU load & top-5 processes (active only when flyout is open)
//! - `sampler`: pauseable Win32 event-driven background worker (`WaitForMultipleObjects`)
//! - `items`: formatting, warning thresholds, anti-jitter fixed-width layout, tooltips

pub mod cpu_ram;
pub mod details;
pub mod flyout;
pub mod gpu;
pub mod items;
pub mod net;
pub mod sampler;
pub mod temp_bridge;

use crate::config::MonitorTempSource;
use crate::monitor::details::DetailedTelemetry;
use crate::monitor::gpu::GpuBackendKind;
use crate::monitor::temp_bridge::{probe_all_bridges_for_diagnostics, TempBridgeStatus};

/// Fixed number of historical samples stored per metric (zero heap allocations).
pub const HISTORY_CAPACITY: usize = 60;

/// Fixed-capacity ring buffer (`[f32; 60]`) reserved for Step 2 flyout sparklines.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryRing {
    buf: [f32; HISTORY_CAPACITY],
    head: usize,
    len: usize,
}

impl Default for HistoryRing {
    fn default() -> Self {
        Self::new()
    }
}

impl HistoryRing {
    pub const fn new() -> Self {
        Self {
            buf: [0.0; HISTORY_CAPACITY],
            head: 0,
            len: 0,
        }
    }

    pub fn push(&mut self, value: f32) {
        if !value.is_finite() {
            return;
        }
        self.buf[self.head] = value;
        self.head = (self.head + 1) % HISTORY_CAPACITY;
        if self.len < HISTORY_CAPACITY {
            self.len += 1;
        }
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn latest(&self) -> Option<f32> {
        if self.len == 0 {
            return None;
        }
        let idx = (self.head + HISTORY_CAPACITY - 1) % HISTORY_CAPACITY;
        Some(self.buf[idx])
    }

    /// Returns the `index`-th sample in chronological order (`0` = oldest, `len - 1` = newest).
    pub fn get_chronological(&self, index: usize) -> Option<f32> {
        if index >= self.len {
            return None;
        }
        let start = (self.head + HISTORY_CAPACITY - self.len) % HISTORY_CAPACITY;
        Some(self.buf[(start + index) % HISTORY_CAPACITY])
    }

    /// Copies all stored samples in chronological order into `out` and returns the count copied.
    pub fn copy_chronological(&self, out: &mut [f32; HISTORY_CAPACITY]) -> usize {
        for i in 0..self.len {
            if let Some(v) = self.get_chronological(i) {
                out[i] = v;
            }
        }
        self.len
    }
}

/// Zero-allocation historical series stored alongside each [`MonitorSnapshot`] for Step 2 charts.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MonitorHistory {
    pub cpu_load: HistoryRing,
    pub gpu_load: HistoryRing,
    pub ram_load: HistoryRing,
    pub gpu_temp: HistoryRing,
}

/// Tracks which optional sensors are physically present so left-segment width only recalculates
/// when sensor availability actually changes (never on numeric ticks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorAvailability {
    pub cpu_temp: bool,
    pub gpu_load: bool,
    pub gpu_temp: bool,
    pub gpu_vram: bool,
}

impl Default for SensorAvailability {
    fn default() -> Self {
        Self {
            cpu_temp: false,
            gpu_load: true,
            gpu_temp: true,
            gpu_vram: true,
        }
    }
}

impl SensorAvailability {
    pub fn from_snapshot(snap: &MonitorSnapshot) -> Self {
        Self {
            cpu_temp: snap.cpu_temp_c.is_some(),
            gpu_load: snap.gpu_load_percent.is_some() || snap.gpu_backend == GpuBackendKind::Nvml,
            gpu_temp: snap.gpu_temp_celsius.is_some() || snap.gpu_backend == GpuBackendKind::Nvml,
            gpu_vram: (snap.vram_used_bytes.is_some() && snap.vram_total_bytes.is_some())
                || matches!(snap.gpu_backend, GpuBackendKind::Nvml | GpuBackendKind::Dxgi),
        }
    }
}

/// Complete telemetry snapshot produced by [`sampler::MonitorSampler`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MonitorSnapshot {
    pub cpu_load_percent: Option<f32>,
    /// CPU temperature (°C) read from Shared Memory bridges (HWiNFO64 / Afterburner / RTSS).
    pub cpu_temp_c: Option<f32>,
    pub temp_bridge: TempBridgeStatus,

    pub gpu_available: bool,
    pub gpu_backend: GpuBackendKind,
    pub gpu_name: Option<String>,
    pub gpu_load_percent: Option<f32>,
    pub gpu_temp_celsius: Option<f32>,
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
    pub gpu_power_watts: Option<f32>,
    pub gpu_fan_percent: Option<u32>,

    pub ram_load_percent: Option<f32>,
    pub ram_used_bytes: Option<u64>,
    pub ram_total_bytes: Option<u64>,
    pub commit_used_bytes: Option<u64>,
    pub commit_total_bytes: Option<u64>,

    pub net_rx_bytes_per_sec: Option<u64>,
    pub net_tx_bytes_per_sec: Option<u64>,

    pub has_initial_sample: bool,
    pub history: MonitorHistory,
    /// Populated strictly while `AuraBarMonitorFlyout` is open (`detailed_mode == true`).
    pub detailed: Option<DetailedTelemetry>,
}

/// Compact structured sensor status snapshot used by `--check-env` and on-demand Settings UI
/// diagnostics (never polled continuously).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MonitorDiagnosticsSnapshot {
    pub probed: bool,
    pub gpu_backend: GpuBackendKind,
    pub gpu_name: Option<String>,
    pub temp_bridge_status: TempBridgeStatus,
    pub cpu_temp_c: Option<f32>,
    pub hwinfo_alive: bool,
    pub afterburner_alive: bool,
    pub rtss_alive: bool,
}

/// Runs a single read-only on-demand probe of GPU backend (`nvml.dll` / DXGI fallback) and
/// user-space Shared Memory CPU temperature bridges (`HWiNFO64` / `Afterburner` / `RTSS`).
///
/// Always call strictly outside any `RefCell::borrow_mut()` and only on explicit user actions
/// (tab open, `temp_source` change, or manual refresh button).
pub fn probe_monitor_diagnostics(temp_source: MonitorTempSource) -> MonitorDiagnosticsSnapshot {
    let gpu = gpu::GpuMonitor::init();
    let gpu_sample = gpu.sample();
    let bridges = probe_all_bridges_for_diagnostics(temp_source);

    MonitorDiagnosticsSnapshot {
        probed: true,
        gpu_backend: gpu_sample.backend,
        gpu_name: gpu_sample.name,
        temp_bridge_status: bridges.effective.status,
        cpu_temp_c: bridges.effective.cpu_temp_c,
        hwinfo_alive: bridges.hwinfo.alive,
        afterburner_alive: bridges.afterburner.alive,
        rtss_alive: bridges.rtss.alive,
    }
}

/// Read-only hardware sensor probe used ONLY by `--check-env` CLI diagnostics.
/// Never call on the GUI UI thread.
pub fn probe_sensors_report(temp_source: MonitorTempSource) -> (SensorAvailability, String) {
    let mut cpu = cpu_ram::CpuSampler::new();
    let _ = cpu.sample();
    let ram = cpu_ram::read_ram_sample();
    let gpu = gpu::GpuMonitor::init();
    let gpu_sample = gpu.sample();
    let net_info = net::read_total_octets();
    let bridges = probe_all_bridges_for_diagnostics(temp_source);

    let mut snap = MonitorSnapshot::default();
    snap.cpu_temp_c = bridges.effective.cpu_temp_c;
    snap.temp_bridge = bridges.effective.status;
    snap.gpu_backend = gpu_sample.backend;
    snap.gpu_available = gpu_sample.backend != GpuBackendKind::None;
    snap.gpu_name = gpu_sample.name.clone();
    snap.gpu_load_percent = gpu_sample.load_percent;
    snap.gpu_temp_celsius = gpu_sample.temp_celsius;
    snap.vram_used_bytes = gpu_sample.vram_used_bytes;
    snap.vram_total_bytes = gpu_sample.vram_total_bytes;
    snap.gpu_power_watts = gpu_sample.power_watts;
    snap.gpu_fan_percent = gpu_sample.fan_percent;
    if let Some(r) = ram {
        snap.ram_load_percent = Some(r.load_percent);
        snap.ram_used_bytes = Some(r.used_bytes);
        snap.ram_total_bytes = Some(r.total_bytes);
        snap.commit_used_bytes = Some(r.commit_used_bytes);
        snap.commit_total_bytes = Some(r.commit_total_bytes);
    }

    let avail = SensorAvailability::from_snapshot(&snap);

    let mut out = String::new();
    out.push_str("  Monitor       :\n");
    if let Some(r) = ram {
        out.push_str(&format!(
            "    RAM         : OK ({:.1}%, {} / {})\n",
            r.load_percent,
            items::format_bytes_gb(r.used_bytes),
            items::format_bytes_gb(r.total_bytes)
        ));
    } else {
        out.push_str("    RAM         : unavailable\n");
    }

    match gpu_sample.backend {
        GpuBackendKind::Nvml => {
            out.push_str(&format!(
                "    GPU (NVML)  : OK — {} | load={} temp={} vram={}/{} power={} fan={}\n",
                gpu_sample.name.as_deref().unwrap_or("NVIDIA GPU"),
                gpu_sample
                    .load_percent
                    .map(|v| format!("{v:.0}%"))
                    .unwrap_or_else(|| "n/a".into()),
                gpu_sample
                    .temp_celsius
                    .map(|v| format!("{v:.0}°C"))
                    .unwrap_or_else(|| "n/a".into()),
                gpu_sample
                    .vram_used_bytes
                    .map(items::format_bytes_gb)
                    .unwrap_or_else(|| "n/a".into()),
                gpu_sample
                    .vram_total_bytes
                    .map(items::format_bytes_gb)
                    .unwrap_or_else(|| "n/a".into()),
                gpu_sample
                    .power_watts
                    .map(|v| format!("{v:.1}W"))
                    .unwrap_or_else(|| "n/a".into()),
                gpu_sample
                    .fan_percent
                    .map(|v| format!("{v}%"))
                    .unwrap_or_else(|| "n/a".into()),
            ));
        }
        GpuBackendKind::Dxgi => {
            out.push_str(&format!(
                "    GPU (DXGI)  : OK — {} (VRAM fallback: {}/{})\n",
                gpu_sample.name.as_deref().unwrap_or("GPU"),
                gpu_sample
                    .vram_used_bytes
                    .map(items::format_bytes_gb)
                    .unwrap_or_else(|| "n/a".into()),
                gpu_sample
                    .vram_total_bytes
                    .map(items::format_bytes_gb)
                    .unwrap_or_else(|| "n/a".into()),
            ));
        }
        GpuBackendKind::None => {
            out.push_str("    GPU         : unavailable\n");
        }
    }

    match net_info {
        Some((rx, tx, count)) => {
            out.push_str(&format!(
                "    Net         : OK ({count} active interface(s), rx={rx}B, tx={tx}B)\n"
            ));
        }
        None => {
            out.push_str("    Net         : unavailable\n");
        }
    }

    let fmt_bridge = |b: temp_bridge::SingleBridgeProbe| -> String {
        if !b.alive {
            "not running".to_string()
        } else if let Some(t) = b.cpu_temp_c {
            format!("OK ({t:.1}°C)")
        } else {
            "active (no CPU temp reading)".to_string()
        }
    };
    out.push_str(&format!(
        "    CPU Temp    : source={:?}, effective={:?} ({})\n",
        bridges.configured,
        bridges.effective.status,
        bridges
            .effective
            .cpu_temp_c
            .map(|t| format!("{t:.1}°C"))
            .unwrap_or_else(|| "none".into())
    ));
    out.push_str(&format!(
        "      HWiNFO64  : {}\n      Afterburner: {}\n      RTSS      : {}\n",
        fmt_bridge(bridges.hwinfo),
        fmt_bridge(bridges.afterburner),
        fmt_bridge(bridges.rtss),
    ));

    (avail, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_ring_handles_empty_partial_full_and_wraparound() {
        let mut ring = HistoryRing::new();
        assert!(ring.is_empty());
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.latest(), None);
        assert_eq!(ring.get_chronological(0), None);

        // Partial fill.
        ring.push(10.0);
        ring.push(20.0);
        ring.push(f32::NAN); // ignored
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.latest(), Some(20.0));
        assert_eq!(ring.get_chronological(0), Some(10.0));
        assert_eq!(ring.get_chronological(1), Some(20.0));
        assert_eq!(ring.get_chronological(2), None);

        // Exact capacity fill (0..60).
        let mut full = HistoryRing::new();
        for i in 0..HISTORY_CAPACITY {
            full.push(i as f32);
        }
        assert_eq!(full.len(), HISTORY_CAPACITY);
        assert_eq!(full.get_chronological(0), Some(0.0));
        assert_eq!(full.latest(), Some((HISTORY_CAPACITY - 1) as f32));

        // Wraparound (push up to 85 -> retains 25..85).
        for i in HISTORY_CAPACITY..85 {
            full.push(i as f32);
        }
        assert_eq!(full.len(), HISTORY_CAPACITY);
        assert_eq!(full.get_chronological(0), Some(25.0));
        assert_eq!(full.get_chronological(HISTORY_CAPACITY - 1), Some(84.0));
        assert_eq!(full.latest(), Some(84.0));

        let mut out = [0.0f32; HISTORY_CAPACITY];
        let copied = full.copy_chronological(&mut out);
        assert_eq!(copied, HISTORY_CAPACITY);
        assert_eq!(out[0], 25.0);
        assert_eq!(out[HISTORY_CAPACITY - 1], 84.0);
    }
}

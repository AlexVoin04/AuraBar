//! Pauseable Win32 event-driven background sampler for AuraBar's left monitoring segment.
//!
//! Guarantees:
//! - Zero `nvml.dll` / `DXGI` / `GetIfTable2` calls on the main UI thread.
//! - Blocks inside `WaitForMultipleObjects(..., INFINITE)` (~0% CPU) when paused.
//! - Wakes immediately via `SetEvent(wake_event)` on unpause or config updates.
//! - Posts `WM_APP_MONITOR_UPDATED` ONLY when visible formatted output or sensor availability changed.

use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use tracing::debug;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::config::MonitorConfig;
use crate::monitor::cpu_ram::{read_ram_sample, CpuSampler};
use crate::monitor::details::{DetailedTelemetry, PerCoreCpuSampler, ProcessSampler};
use crate::monitor::gpu::{GpuBackendKind, GpuMonitor};
use crate::monitor::items::MonitorVisualSnapshot;
use crate::monitor::net::NetSampler;
use crate::monitor::temp_bridge::{CpuTempBridge, TempBridgeStatus};
use crate::monitor::MonitorSnapshot;
use crate::win32::WM_APP_MONITOR_UPDATED;

const WARMUP_DELTA_WAIT_MS: u32 = 200;
const DETAILED_MAX_INTERVAL_MS: u32 = 1000;

#[derive(Clone, Copy)]
struct SendHandle(isize);
// SAFETY: Win32 kernel event HANDLEs are thread-safe to wait/signal across threads.
unsafe impl Send for SendHandle {}

#[derive(Clone, Copy)]
struct SendHwnd(isize);
// SAFETY: `PostMessageW` is explicitly thread-safe for valid HWNDs.
unsafe impl Send for SendHwnd {}

struct SamplerControl {
    config: MonitorConfig,
    paused: bool,
    detailed_mode: bool,
    config_generation: u64,
}

/// Owns the background `aurabar-monitor` worker thread and RAII kernel events.
pub struct MonitorSampler {
    stop_event: HANDLE,
    wake_event: HANDLE,
    control: Arc<Mutex<SamplerControl>>,
    snapshot: Arc<Mutex<MonitorSnapshot>>,
    thread: Option<JoinHandle<()>>,
}

impl MonitorSampler {
    pub fn start(
        coordinator_hwnd: HWND,
        config: MonitorConfig,
        initially_paused: bool,
    ) -> Option<Self> {
        let stop_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.ok()?;
        let wake_event = match unsafe { CreateEventW(None, false, false, PCWSTR::null()) } {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    let _ = CloseHandle(stop_event);
                }
                return None;
            }
        };

        let control = Arc::new(Mutex::new(SamplerControl {
            config,
            paused: initially_paused,
            detailed_mode: false,
            config_generation: 1,
        }));
        let snapshot = Arc::new(Mutex::new(MonitorSnapshot::default()));

        let send_stop = SendHandle(stop_event.0 as isize);
        let send_wake = SendHandle(wake_event.0 as isize);
        let send_hwnd = SendHwnd(coordinator_hwnd.0 as isize);
        let ctrl_clone = Arc::clone(&control);
        let snap_clone = Arc::clone(&snapshot);

        let thread = thread::Builder::new()
            .name("aurabar-monitor".to_string())
            .spawn(move || {
                run_sampler_loop(send_stop, send_wake, send_hwnd, ctrl_clone, snap_clone);
            });

        match thread {
            Ok(handle) => {
                debug!(initially_paused, "Started background MonitorSampler thread");
                Some(Self {
                    stop_event,
                    wake_event,
                    control,
                    snapshot,
                    thread: Some(handle),
                })
            }
            Err(_) => {
                unsafe {
                    let _ = CloseHandle(wake_event);
                    let _ = CloseHandle(stop_event);
                }
                None
            }
        }
    }

    /// Pauses or resumes sampling. Blocks indefinitely on `WaitForMultipleObjects` while paused
    /// (unless `detailed_mode` is currently active).
    pub fn set_paused(&self, paused: bool) {
        let changed = {
            let Ok(mut ctrl) = self.control.lock() else {
                return;
            };
            if ctrl.paused == paused {
                false
            } else {
                ctrl.paused = paused;
                true
            }
        };
        if changed {
            unsafe {
                let _ = SetEvent(self.wake_event);
            }
        }
    }

    /// Enables or disables detailed telemetry (per-core CPU load, top-5 processes, live network,
    /// and capped `<= 1000 ms` refresh cadence). Strictly active only while `AuraBarMonitorFlyout`
    /// is open.
    pub fn set_detailed_mode(&self, detailed: bool) {
        let changed = {
            let Ok(mut ctrl) = self.control.lock() else {
                return;
            };
            if ctrl.detailed_mode == detailed {
                false
            } else {
                ctrl.detailed_mode = detailed;
                true
            }
        };
        if changed {
            unsafe {
                let _ = SetEvent(self.wake_event);
            }
        }
    }

    pub fn update_config(&self, config: MonitorConfig) {
        let changed = {
            let Ok(mut ctrl) = self.control.lock() else {
                return;
            };
            if ctrl.config == config {
                false
            } else {
                ctrl.config = config;
                ctrl.config_generation = ctrl.config_generation.wrapping_add(1);
                true
            }
        };
        if changed {
            unsafe {
                let _ = SetEvent(self.wake_event);
            }
        }
    }

    pub fn latest_snapshot(&self) -> MonitorSnapshot {
        self.snapshot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl Drop for MonitorSampler {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop_event);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        unsafe {
            let _ = CloseHandle(self.wake_event);
            let _ = CloseHandle(self.stop_event);
        }
        debug!("Stopped background MonitorSampler thread");
    }
}

fn run_sampler_loop(
    send_stop: SendHandle,
    send_wake: SendHandle,
    send_hwnd: SendHwnd,
    control: Arc<Mutex<SamplerControl>>,
    shared_snapshot: Arc<Mutex<MonitorSnapshot>>,
) {
    let stop_event = HANDLE(send_stop.0 as *mut _);
    let wake_event = HANDLE(send_wake.0 as *mut _);
    let target_hwnd = HWND(send_hwnd.0 as *mut _);
    let handles = [stop_event, wake_event];

    let mut cpu_sampler = CpuSampler::new();
    let mut gpu_monitor: Option<GpuMonitor> = None;
    let mut net_sampler = NetSampler::new();
    let mut temp_bridge = CpuTempBridge::new();
    let mut per_core = PerCoreCpuSampler::new();
    let mut proc_sampler = ProcessSampler::new();
    let mut local_snap = MonitorSnapshot::default();
    let mut last_visual: Option<MonitorVisualSnapshot> = None;
    let mut last_notified_gen: u64 = 0;
    let mut was_paused = false;
    let mut was_detailed = false;
    let mut warmup_pending = true;

    loop {
        let (cfg, paused, detailed_mode, cfg_gen) = {
            let Ok(ctrl) = control.lock() else {
                break;
            };
            (
                ctrl.config.clone(),
                ctrl.paused,
                ctrl.detailed_mode,
                ctrl.config_generation,
            )
        };

        if paused && !detailed_mode {
            if was_detailed {
                was_detailed = false;
                per_core.clear();
                proc_sampler.clear();
                local_snap.detailed = None;
                if !cfg.show_network_speed {
                    net_sampler.clear();
                }
            }
            was_paused = true;
            // Fully park on INFINITE wait (~0% CPU while hidden or in fullscreen game).
            let wait_res = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            if wait_res == WAIT_OBJECT_0 || wait_res == WAIT_FAILED {
                break;
            }
            continue;
        }

        let want_cpu = cfg.show_cpu_load || detailed_mode;
        let want_cpu_temp = cfg.show_cpu_temp || detailed_mode;
        let want_ram = cfg.show_ram || detailed_mode;
        let want_gpu = cfg.any_gpu_metric_enabled() || detailed_mode;
        let want_net = cfg.show_network_speed || detailed_mode;

        if was_paused {
            was_paused = false;
            cpu_sampler.reset_baseline();
            if want_net {
                net_sampler.reset_baseline();
            } else {
                net_sampler.clear();
            }
            warmup_pending = want_cpu || want_net;
        }

        let mut entered_detailed = false;
        if detailed_mode && !was_detailed {
            was_detailed = true;
            entered_detailed = true;
            temp_bridge.reset_cache();
            warmup_pending = true;
        } else if !detailed_mode && was_detailed {
            was_detailed = false;
            per_core.clear();
            proc_sampler.clear();
            local_snap.detailed = None;
            if !cfg.show_network_speed {
                net_sampler.clear();
                local_snap.net_rx_bytes_per_sec = None;
                local_snap.net_tx_bytes_per_sec = None;
            }
        }

        let mut sampled_cpu_baseline_only = false;
        if want_cpu {
            match cpu_sampler.sample() {
                Some(pct) => {
                    local_snap.cpu_load_percent = Some(pct);
                    local_snap.history.cpu_load.push(pct);
                }
                None => {
                    sampled_cpu_baseline_only = true;
                }
            }
        } else {
            local_snap.cpu_load_percent = None;
        }

        if want_cpu_temp {
            let t = temp_bridge.sample(cfg.temp_source);
            local_snap.cpu_temp_c = t.cpu_temp_c;
            local_snap.temp_bridge = t.status;
        } else {
            local_snap.cpu_temp_c = None;
            local_snap.temp_bridge = TempBridgeStatus::None;
        }

        if want_ram {
            if let Some(ram) = read_ram_sample() {
                local_snap.ram_load_percent = Some(ram.load_percent);
                local_snap.ram_used_bytes = Some(ram.used_bytes);
                local_snap.ram_total_bytes = Some(ram.total_bytes);
                local_snap.commit_used_bytes = Some(ram.commit_used_bytes);
                local_snap.commit_total_bytes = Some(ram.commit_total_bytes);
                local_snap.history.ram_load.push(ram.load_percent);
            }
        } else {
            local_snap.ram_load_percent = None;
            local_snap.ram_used_bytes = None;
            local_snap.ram_total_bytes = None;
            local_snap.commit_used_bytes = None;
            local_snap.commit_total_bytes = None;
        }

        if want_gpu {
            let monitor = gpu_monitor.get_or_insert_with(GpuMonitor::init);
            let gs = monitor.sample();
            local_snap.gpu_backend = gs.backend;
            local_snap.gpu_available = gs.backend != GpuBackendKind::None;
            local_snap.gpu_name = gs.name;
            local_snap.gpu_load_percent = gs.load_percent;
            local_snap.gpu_temp_celsius = gs.temp_celsius;
            local_snap.vram_used_bytes = gs.vram_used_bytes;
            local_snap.vram_total_bytes = gs.vram_total_bytes;
            local_snap.gpu_power_watts = gs.power_watts;
            local_snap.gpu_fan_percent = gs.fan_percent;
            if let Some(load) = gs.load_percent {
                local_snap.history.gpu_load.push(load);
            }
            if let Some(temp) = gs.temp_celsius {
                local_snap.history.gpu_temp.push(temp);
            }
        } else {
            local_snap.gpu_load_percent = None;
            local_snap.gpu_temp_celsius = None;
            local_snap.vram_used_bytes = None;
            local_snap.vram_total_bytes = None;
            local_snap.gpu_power_watts = None;
            local_snap.gpu_fan_percent = None;
        }

        let mut sampled_net_baseline_only = false;
        if want_net {
            match net_sampler.sample() {
                Some((rx, tx)) => {
                    local_snap.net_rx_bytes_per_sec = Some(rx);
                    local_snap.net_tx_bytes_per_sec = Some(tx);
                }
                None => {
                    sampled_net_baseline_only = true;
                }
            }
        } else {
            net_sampler.clear();
            local_snap.net_rx_bytes_per_sec = None;
            local_snap.net_tx_bytes_per_sec = None;
        }

        if detailed_mode {
            let per_core_cpu = per_core.sample();
            let logical_cpus = per_core_cpu.len().max(
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1),
            );
            let (top_by_cpu, top_by_ram) = proc_sampler.sample(logical_cpus);
            local_snap.detailed = Some(DetailedTelemetry {
                per_core_cpu,
                top_by_cpu,
                top_by_ram,
            });
        }

        local_snap.has_initial_sample = true;

        if let Ok(mut guard) = shared_snapshot.lock() {
            *guard = local_snap.clone();
        }

        let visual = MonitorVisualSnapshot::from_snapshot(&local_snap, &cfg);
        let visual_changed = last_visual.as_ref() != Some(&visual);
        let gen_changed = last_notified_gen != cfg_gen;

        if detailed_mode || visual_changed || gen_changed {
            last_visual = Some(visual);
            last_notified_gen = cfg_gen;
            if !target_hwnd.is_invalid() {
                let _ = unsafe {
                    PostMessageW(
                        Some(target_hwnd),
                        WM_APP_MONITOR_UPDATED,
                        WPARAM(0),
                        LPARAM(0),
                    )
                };
            }
        }

        let timeout_ms = if warmup_pending
            && (entered_detailed || sampled_cpu_baseline_only || sampled_net_baseline_only)
        {
            warmup_pending = false;
            WARMUP_DELTA_WAIT_MS
        } else {
            warmup_pending = false;
            let base = cfg.refresh_interval_ms.clamp(500, 10_000);
            if detailed_mode {
                base.min(DETAILED_MAX_INTERVAL_MS)
            } else {
                base
            }
        };

        let wait_res = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
        if wait_res == WAIT_OBJECT_0 || wait_res == WAIT_FAILED {
            break;
        }
        // WAIT_OBJECT_0 + 1 (wake_event) or WAIT_TIMEOUT both loop immediately to re-check state.
        let _ = WAIT_TIMEOUT;
    }
}

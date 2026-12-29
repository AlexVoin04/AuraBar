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
use crate::monitor::gpu::{GpuBackendKind, GpuMonitor};
use crate::monitor::items::MonitorVisualSnapshot;
use crate::monitor::net::NetSampler;
use crate::monitor::MonitorSnapshot;
use crate::win32::WM_APP_MONITOR_UPDATED;

const WARMUP_DELTA_WAIT_MS: u32 = 200;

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

    /// Pauses or resumes sampling. Blocks indefinitely on `WaitForMultipleObjects` while paused.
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
    let mut local_snap = MonitorSnapshot::default();
    let mut last_visual: Option<MonitorVisualSnapshot> = None;
    let mut last_notified_gen: u64 = 0;
    let mut was_paused = false;
    let mut warmup_pending = true;

    loop {
        let (cfg, paused, cfg_gen) = {
            let Ok(ctrl) = control.lock() else {
                break;
            };
            (ctrl.config.clone(), ctrl.paused, ctrl.config_generation)
        };

        if paused {
            was_paused = true;
            // Fully park on INFINITE wait (~0% CPU while hidden or in fullscreen game).
            let wait_res = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            if wait_res == WAIT_OBJECT_0 || wait_res == WAIT_FAILED {
                break;
            }
            continue;
        }

        if was_paused {
            was_paused = false;
            cpu_sampler.reset_baseline();
            if cfg.show_network_speed {
                net_sampler.reset_baseline();
            } else {
                net_sampler.clear();
            }
            warmup_pending = cfg.show_cpu_load || cfg.show_network_speed;
        }

        let mut sampled_cpu_baseline_only = false;
        if cfg.show_cpu_load {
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

        if cfg.show_ram {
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

        if cfg.any_gpu_metric_enabled() {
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
        if cfg.show_network_speed {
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

        local_snap.has_initial_sample = true;

        if let Ok(mut guard) = shared_snapshot.lock() {
            *guard = local_snap.clone();
        }

        let visual = MonitorVisualSnapshot::from_snapshot(&local_snap, &cfg);
        let visual_changed = last_visual.as_ref() != Some(&visual);
        let gen_changed = last_notified_gen != cfg_gen;

        if visual_changed || gen_changed {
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

        let timeout_ms = if warmup_pending && (sampled_cpu_baseline_only || sampled_net_baseline_only) {
            warmup_pending = false;
            WARMUP_DELTA_WAIT_MS
        } else {
            warmup_pending = false;
            cfg.refresh_interval_ms.clamp(500, 10_000)
        };

        let wait_res = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
        if wait_res == WAIT_OBJECT_0 || wait_res == WAIT_FAILED {
            break;
        }
        // WAIT_OBJECT_0 + 1 (wake_event) or WAIT_TIMEOUT both loop immediately to re-check state.
        let _ = WAIT_TIMEOUT;
    }
}

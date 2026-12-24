//! Event-driven CoreAudio master volume controller (`IMMDeviceEnumerator`,
//! `IAudioEndpointVolume`, `IAudioEndpointVolumeCallback`, `IMMNotificationClient`).
//!
//! All COM callbacks run on CoreAudio worker threads and strictly avoid calling back
//! into `IMMDeviceEnumerator` — they store atomics and post `WM_APP_TRAY_EVENT` to the
//! coordinator UI thread. Both COM subscriptions are guaranteed to unregister in `Drop`.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::Arc;

use tracing::{debug, warn};
use windows::core::{implement, Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, PROPERTYKEY, WPARAM};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::Media::Audio::{
    eConsole, eRender, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::win32::{
    TRAY_EVENT_AUDIO_DEVICE_CHANGED, TRAY_EVENT_VOLUME_CHANGED, WM_APP_TRAY_EVENT,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeIconState {
    NoAudioDevice,
    Muted,
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VolumeState {
    pub available: bool,
    pub level: f32,
    pub muted: bool,
}

impl Default for VolumeState {
    fn default() -> Self {
        Self {
            available: false,
            level: 0.0,
            muted: false,
        }
    }
}

impl VolumeState {
    pub fn percent(&self) -> u8 {
        volume_percent(self.level)
    }

    pub fn icon_state(&self) -> VolumeIconState {
        classify_volume_icon(self.available, self.level, self.muted)
    }

    pub fn tooltip_text(&self) -> String {
        format_volume_tooltip(self)
    }
}

/// Converts a normalized scalar `[0.0, 1.0]` volume level into an integer percentage `0..=100`.
pub fn volume_percent(level: f32) -> u8 {
    if !level.is_finite() {
        return 0;
    }
    (level.clamp(0.0, 1.0) * 100.0).round() as u8
}

/// Maps availability, level, and mute flags into one of the 5 visual speaker states.
pub fn classify_volume_icon(available: bool, level: f32, muted: bool) -> VolumeIconState {
    if !available {
        return VolumeIconState::NoAudioDevice;
    }
    let pct = volume_percent(level);
    if muted || pct == 0 {
        VolumeIconState::Muted
    } else if pct <= 33 {
        VolumeIconState::Low
    } else if pct <= 66 {
        VolumeIconState::Medium
    } else {
        VolumeIconState::High
    }
}

/// Pure mouse-wheel calculation with step clamping (`0.01..=0.20`), level clamping
/// (`0.0..=1.0`), and automatic unmute when scrolling up from a muted state.
pub fn compute_wheel_volume_change(
    current_level: f32,
    current_muted: bool,
    wheel_delta: i16,
    step: f32,
) -> (f32, bool) {
    let safe_level = if current_level.is_finite() {
        current_level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let safe_step = if step.is_finite() {
        step.clamp(0.01, 0.20)
    } else {
        0.02
    };
    let notches = wheel_delta as f32 / 120.0;
    let new_level = (safe_level + notches * safe_step).clamp(0.0, 1.0);
    let new_muted = if wheel_delta > 0 && current_muted {
        false
    } else {
        current_muted
    };
    (new_level, new_muted)
}

/// Formats the localized tooltip line for the volume tray icon.
pub fn format_volume_tooltip(state: &VolumeState) -> String {
    if !state.available {
        "Аудиоустройство не найдено".to_string()
    } else if state.muted {
        "Без звука".to_string()
    } else {
        format!("Громкость: {}%", state.percent())
    }
}

struct SharedVolumeNotification {
    level_bits: AtomicU32,
    muted: AtomicBool,
    has_update: AtomicBool,
}

impl SharedVolumeNotification {
    fn new() -> Self {
        Self {
            level_bits: AtomicU32::new(0.0_f32.to_bits()),
            muted: AtomicBool::new(false),
            has_update: AtomicBool::new(false),
        }
    }

    fn store(&self, level: f32, muted: bool) {
        self.level_bits.store(level.to_bits(), Ordering::Release);
        self.muted.store(muted, Ordering::Release);
        self.has_update.store(true, Ordering::Release);
    }

    fn take(&self) -> Option<(f32, bool)> {
        if self.has_update.swap(false, Ordering::AcqRel) {
            let level = f32::from_bits(self.level_bits.load(Ordering::Acquire)).clamp(0.0, 1.0);
            let muted = self.muted.load(Ordering::Acquire);
            Some((level, muted))
        } else {
            None
        }
    }
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolumeCallbackSink {
    coordinator_hwnd: Arc<AtomicIsize>,
    shared: Arc<SharedVolumeNotification>,
}

impl IAudioEndpointVolumeCallback_Impl for VolumeCallbackSink_Impl {
    fn OnNotify(&self, pnotify: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> Result<()> {
        if let Some(data) = unsafe { pnotify.as_ref() } {
            let level = if data.fMasterVolume.is_finite() {
                data.fMasterVolume.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let muted = data.bMuted.as_bool();
            self.shared.store(level, muted);

            let target_raw = self.coordinator_hwnd.load(Ordering::Acquire);
            if target_raw != 0 {
                let target = HWND(target_raw as *mut _);
                unsafe {
                    let _ = PostMessageW(
                        Some(target),
                        WM_APP_TRAY_EVENT,
                        WPARAM(TRAY_EVENT_VOLUME_CHANGED),
                        LPARAM(0),
                    );
                }
            }
        }
        Ok(())
    }
}

#[implement(IMMNotificationClient)]
struct DeviceNotificationSink {
    coordinator_hwnd: Arc<AtomicIsize>,
}

impl DeviceNotificationSink {
    fn post_device_change(&self) {
        let target_raw = self.coordinator_hwnd.load(Ordering::Acquire);
        if target_raw != 0 {
            let target = HWND(target_raw as *mut _);
            unsafe {
                let _ = PostMessageW(
                    Some(target),
                    WM_APP_TRAY_EVENT,
                    WPARAM(TRAY_EVENT_AUDIO_DEVICE_CHANGED),
                    LPARAM(0),
                );
            }
        }
    }
}

impl IMMNotificationClient_Impl for DeviceNotificationSink_Impl {
    fn OnDeviceStateChanged(&self, _pwstrdeviceid: &PCWSTR, _dwnewstate: DEVICE_STATE) -> Result<()> {
        self.post_device_change();
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> Result<()> {
        self.post_device_change();
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> Result<()> {
        self.post_device_change();
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> Result<()> {
        if flow == eRender && role == eConsole {
            self.post_device_change();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _pwstrdeviceid: &PCWSTR, _key: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

/// RAII wrapper managing CoreAudio endpoint binding and event subscriptions.
pub struct VolumeController {
    coordinator_hwnd: Arc<AtomicIsize>,
    shared_notif: Arc<SharedVolumeNotification>,
    enumerator: Option<IMMDeviceEnumerator>,
    device_sink: Option<IMMNotificationClient>,
    endpoint: Option<IAudioEndpointVolume>,
    volume_sink: Option<IAudioEndpointVolumeCallback>,
    state: VolumeState,
}

impl VolumeController {
    pub fn new(coordinator_hwnd: HWND) -> Self {
        let shared_hwnd = Arc::new(AtomicIsize::new(coordinator_hwnd.0 as isize));
        let shared_notif = Arc::new(SharedVolumeNotification::new());

        let (enumerator, device_sink) = match unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        } {
            Ok(enumerator) => {
                let sink: IMMNotificationClient = DeviceNotificationSink {
                    coordinator_hwnd: Arc::clone(&shared_hwnd),
                }
                .into();
                if let Err(err) = unsafe { enumerator.RegisterEndpointNotificationCallback(&sink) } {
                    warn!(error = %err, "Failed to register IMMNotificationClient");
                    (Some(enumerator), None)
                } else {
                    (Some(enumerator), Some(sink))
                }
            }
            Err(err) => {
                warn!(error = %err, "CoreAudio IMMDeviceEnumerator unavailable");
                (None, None)
            }
        };

        let mut controller = Self {
            coordinator_hwnd: shared_hwnd,
            shared_notif,
            enumerator,
            device_sink,
            endpoint: None,
            volume_sink: None,
            state: VolumeState::default(),
        };
        let _ = controller.rebind_default_endpoint();
        controller
    }

    pub fn state(&self) -> VolumeState {
        self.state
    }

    fn detach_endpoint(&mut self) {
        if let (Some(ep), Some(sink)) = (self.endpoint.take(), self.volume_sink.take()) {
            let _ = unsafe { ep.UnregisterControlChangeNotify(&sink) };
        } else {
            self.endpoint = None;
            self.volume_sink = None;
        }
        let _ = self.shared_notif.take();
    }

    /// Detaches any previous endpoint callback and attaches to the current default
    /// console render endpoint. Returns `true` if `self.state` changed.
    pub fn rebind_default_endpoint(&mut self) -> bool {
        let prev = self.state;
        self.detach_endpoint();

        let Some(enumerator) = &self.enumerator else {
            self.state = VolumeState::default();
            return self.state != prev;
        };

        let device = match unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) } {
            Ok(dev) => dev,
            Err(err) => {
                debug!(error = %err, "No default CoreAudio render endpoint available");
                self.state = VolumeState::default();
                return self.state != prev;
            }
        };

        let ep: IAudioEndpointVolume = match unsafe { device.Activate(CLSCTX_ALL, None) } {
            Ok(ep) => ep,
            Err(err) => {
                warn!(error = %err, "Failed to activate IAudioEndpointVolume");
                self.state = VolumeState::default();
                return self.state != prev;
            }
        };

        let level = unsafe { ep.GetMasterVolumeLevelScalar() }
            .ok()
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 1.0))
            .unwrap_or(0.0);
        let muted = unsafe { ep.GetMute() }.map(|b| b.as_bool()).unwrap_or(false);

        let sink: IAudioEndpointVolumeCallback = VolumeCallbackSink {
            coordinator_hwnd: Arc::clone(&self.coordinator_hwnd),
            shared: Arc::clone(&self.shared_notif),
        }
        .into();

        if let Err(err) = unsafe { ep.RegisterControlChangeNotify(&sink) } {
            warn!(error = %err, "Failed to register IAudioEndpointVolumeCallback");
            self.state = VolumeState {
                available: true,
                level,
                muted,
            };
            self.endpoint = Some(ep);
        } else {
            self.state = VolumeState {
                available: true,
                level,
                muted,
            };
            self.endpoint = Some(ep);
            self.volume_sink = Some(sink);
        }

        debug!(
            available = self.state.available,
            percent = self.state.percent(),
            muted = self.state.muted,
            "Bound CoreAudio default render endpoint"
        );
        self.state != prev
    }

    /// Consumes atomic updates posted by `IAudioEndpointVolumeCallback`.
    /// Returns `true` if `self.state` changed visually.
    pub fn sync_from_notification(&mut self) -> bool {
        let prev = self.state;
        if let Some((level, muted)) = self.shared_notif.take() {
            if self.endpoint.is_some() {
                self.state = VolumeState {
                    available: true,
                    level,
                    muted,
                };
            }
        } else if let Some(ep) = &self.endpoint {
            if let (Ok(level), Ok(muted)) = unsafe { (ep.GetMasterVolumeLevelScalar(), ep.GetMute()) }
            {
                self.state = VolumeState {
                    available: true,
                    level: if level.is_finite() {
                        level.clamp(0.0, 1.0)
                    } else {
                        0.0
                    },
                    muted: muted.as_bool(),
                };
            }
        }
        self.state != prev
    }

    /// Adjusts master volume by mouse-wheel delta (`±120` per notch) with step clamping
    /// and automatic unmute when scrolling upward. Returns `true` if state changed.
    pub fn adjust_volume_by_wheel(&mut self, wheel_delta: i16, step: f32) -> bool {
        let Some(ep) = &self.endpoint else {
            return false;
        };
        if !self.state.available || wheel_delta == 0 {
            return false;
        }
        let prev = self.state;
        let (new_level, new_muted) =
            compute_wheel_volume_change(self.state.level, self.state.muted, wheel_delta, step);

        let mut ok = true;
        if (new_level - self.state.level).abs() > 1e-4 {
            if let Err(err) = unsafe { ep.SetMasterVolumeLevelScalar(new_level, std::ptr::null()) } {
                debug!(error = %err, "SetMasterVolumeLevelScalar failed");
                ok = false;
            }
        }
        if new_muted != self.state.muted {
            if let Err(err) = unsafe { ep.SetMute(new_muted, std::ptr::null()) } {
                debug!(error = %err, "SetMute failed");
                ok = false;
            }
        }
        if ok {
            self.state.level = new_level;
            self.state.muted = new_muted;
        }
        self.state != prev
    }

    /// Toggles the mute flag on the default render endpoint. Returns `true` if state changed.
    pub fn toggle_mute(&mut self) -> bool {
        let Some(ep) = &self.endpoint else {
            return false;
        };
        if !self.state.available {
            return false;
        }
        let prev = self.state;
        let target_muted = !self.state.muted;
        match unsafe { ep.SetMute(target_muted, std::ptr::null()) } {
            Ok(()) => {
                self.state.muted = target_muted;
            }
            Err(err) => {
                debug!(error = %err, "SetMute toggle failed");
            }
        }
        self.state != prev
    }
}

impl Drop for VolumeController {
    fn drop(&mut self) {
        // Clear target HWND before unregistering so in-flight callbacks never post to a closed window.
        self.coordinator_hwnd.store(0, Ordering::Release);
        self.detach_endpoint();
        if let (Some(enumerator), Some(sink)) = (self.enumerator.take(), self.device_sink.take()) {
            let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&sink) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_icon_thresholds() {
        assert_eq!(
            classify_volume_icon(false, 0.8, false),
            VolumeIconState::NoAudioDevice
        );
        assert_eq!(classify_volume_icon(true, 0.5, true), VolumeIconState::Muted);
        assert_eq!(classify_volume_icon(true, 0.0, false), VolumeIconState::Muted);
        assert_eq!(classify_volume_icon(true, 0.01, false), VolumeIconState::Low);
        assert_eq!(classify_volume_icon(true, 0.33, false), VolumeIconState::Low);
        assert_eq!(
            classify_volume_icon(true, 0.34, false),
            VolumeIconState::Medium
        );
        assert_eq!(
            classify_volume_icon(true, 0.66, false),
            VolumeIconState::Medium
        );
        assert_eq!(classify_volume_icon(true, 0.67, false), VolumeIconState::High);
        assert_eq!(classify_volume_icon(true, 1.0, false), VolumeIconState::High);
    }

    #[test]
    fn wheel_step_clamping_and_auto_unmute() {
        // Scroll up unmutes and advances by step.
        let (lvl, muted) = compute_wheel_volume_change(0.50, true, 120, 0.02);
        assert!((lvl - 0.52).abs() < 1e-5);
        assert!(!muted);

        // Scroll down preserves mute flag.
        let (lvl, muted) = compute_wheel_volume_change(0.50, true, -120, 0.05);
        assert!((lvl - 0.45).abs() < 1e-5);
        assert!(muted);

        // Bounds clamping at 0.0 and 1.0.
        let (lvl, _) = compute_wheel_volume_change(0.99, false, 120, 0.10);
        assert_eq!(lvl, 1.0);
        let (lvl, _) = compute_wheel_volume_change(0.01, false, -120, 0.10);
        assert_eq!(lvl, 0.0);

        // Step clamping 0.01..=0.20 and NaN fallback to 0.02.
        let (lvl, _) = compute_wheel_volume_change(0.50, false, 120, 0.99);
        assert!((lvl - 0.70).abs() < 1e-5);
        let (lvl, _) = compute_wheel_volume_change(0.50, false, 120, 0.0001);
        assert!((lvl - 0.51).abs() < 1e-5);
        let (lvl, _) = compute_wheel_volume_change(0.50, false, 120, f32::NAN);
        assert!((lvl - 0.52).abs() < 1e-5);
    }

    #[test]
    fn volume_tooltip_strings() {
        assert_eq!(
            format_volume_tooltip(&VolumeState {
                available: false,
                level: 0.5,
                muted: false,
            }),
            "Аудиоустройство не найдено"
        );
        assert_eq!(
            format_volume_tooltip(&VolumeState {
                available: true,
                level: 0.42,
                muted: true,
            }),
            "Без звука"
        );
        assert_eq!(
            format_volume_tooltip(&VolumeState {
                available: true,
                level: 0.64,
                muted: false,
            }),
            "Громкость: 64%"
        );
    }
}

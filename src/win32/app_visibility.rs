//! Official Shell COM `IAppVisibility` subscription for instant, polling-free
//! detection of Windows 11 Start menu ("Launcher") visibility changes.

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;

use tracing::{debug, info, warn};
use windows::core::{implement, Result, BOOL};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::UI::Shell::{
    AppVisibility, IAppVisibility, IAppVisibilityEvents, IAppVisibilityEvents_Impl,
    MONITOR_APP_VISIBILITY,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::win32::WM_APP_LAUNCHER_VISIBILITY;

#[implement(IAppVisibilityEvents)]
struct AppVisibilitySink {
    coordinator_hwnd: Arc<AtomicIsize>,
}

impl IAppVisibilityEvents_Impl for AppVisibilitySink_Impl {
    fn AppVisibilityOnMonitorChanged(
        &self,
        hmonitor: HMONITOR,
        previous_mode: MONITOR_APP_VISIBILITY,
        current_mode: MONITOR_APP_VISIBILITY,
    ) -> Result<()> {
        debug!(
            hmonitor = hmonitor.0 as isize,
            previous_mode = previous_mode.0,
            current_mode = current_mode.0,
            "IAppVisibility::AppVisibilityOnMonitorChanged"
        );
        Ok(())
    }

    fn LauncherVisibilityChange(&self, current_visible_state: BOOL) -> Result<()> {
        let visible = current_visible_state.as_bool();
        let target_raw = self.coordinator_hwnd.load(Ordering::Acquire);
        debug!(
            visible,
            coordinator_hwnd = format_args!("0x{target_raw:X}"),
            "IAppVisibility::LauncherVisibilityChange"
        );
        if target_raw != 0 {
            let target = HWND(target_raw as *mut _);
            unsafe {
                let _ = PostMessageW(
                    Some(target),
                    WM_APP_LAUNCHER_VISIBILITY,
                    WPARAM(usize::from(visible)),
                    LPARAM(0),
                );
            }
        }
        Ok(())
    }
}

/// RAII wrapper around `CLSID_AppVisibility` (`IAppVisibility`) event subscription.
///
/// Always clears the target HWND and calls `Unadvise` in `Drop`.
pub struct AppVisibilityMonitor {
    app_visibility: IAppVisibility,
    cookie: u32,
    coordinator_hwnd: Arc<AtomicIsize>,
}

impl AppVisibilityMonitor {
    /// Subscribes to `IAppVisibilityEvents` and posts `WM_APP_LAUNCHER_VISIBILITY`
    /// (`wparam = 1` visible, `0` hidden) to `coordinator_hwnd`.
    pub fn subscribe(coordinator_hwnd: HWND) -> Result<Self> {
        let app_visibility: IAppVisibility =
            unsafe { CoCreateInstance(&AppVisibility, None, CLSCTX_ALL)? };
        let shared_hwnd = Arc::new(AtomicIsize::new(coordinator_hwnd.0 as isize));
        let sink: IAppVisibilityEvents = AppVisibilitySink {
            coordinator_hwnd: Arc::clone(&shared_hwnd),
        }
        .into();

        let cookie = unsafe { app_visibility.Advise(&sink)? };
        info!(cookie, "Subscribed to IAppVisibility launcher events");
        Ok(Self {
            app_visibility,
            cookie,
            coordinator_hwnd: shared_hwnd,
        })
    }

    /// Queries the current Start menu / launcher visibility synchronously via COM.
    pub fn is_launcher_visible(&self) -> Option<bool> {
        match unsafe { self.app_visibility.IsLauncherVisible() } {
            Ok(b) => {
                let visible = b.as_bool();
                debug!(visible, "IAppVisibility::IsLauncherVisible");
                Some(visible)
            }
            Err(err) => {
                debug!(error = %err, "IAppVisibility::IsLauncherVisible failed");
                None
            }
        }
    }
}

impl Drop for AppVisibilityMonitor {
    fn drop(&mut self) {
        // Clear target HWND before Unadvise so any in-flight RPC callback never posts to a closing window.
        self.coordinator_hwnd.store(0, Ordering::Release);
        if self.cookie != 0 {
            let cookie = self.cookie;
            self.cookie = 0;
            match unsafe { self.app_visibility.Unadvise(cookie) } {
                Ok(()) => debug!(cookie, "Unsubscribed from IAppVisibility launcher events"),
                Err(err) => warn!(
                    cookie,
                    error = %err,
                    "IAppVisibility::Unadvise failed during drop"
                ),
            }
        }
    }
}

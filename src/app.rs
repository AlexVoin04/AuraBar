use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Once;

use tracing::{error, info, warn};
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, IsWindow, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
    SetWindowLongPtrW, TranslateMessage, GWLP_USERDATA, MSG, PBT_APMRESUMEAUTOMATIC,
    PBT_APMRESUMESUSPEND, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_ENDSESSION, WM_HOTKEY,
    WM_POWERBROADCAST, WM_QUERYENDSESSION, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_OVERLAPPED,
};

use crate::config::watcher::ConfigWatcher;
use crate::config::AuraConfig;
use crate::render::RenderContext;
use crate::taskbar::TaskbarManager;
use crate::win32::failsafe::{
    clear_coordinator_hwnd, register_emergency_hotkey, rehide_native_taskbar_if_active,
    restore_native_taskbar_emergency, set_coordinator_hwnd, unregister_emergency_hotkey,
    EMERGENCY_HOTKEY_ID,
};
use crate::win32::{WM_APP_CONFIG_RELOADED, WM_APP_EMERGENCY_EXIT};

const COORDINATOR_CLASS_NAME: PCWSTR = w!("AuraBarCoordinatorWindow");

static REGISTER_COORDINATOR_CLASS: Once = Once::new();

fn ensure_coordinator_class_registered() {
    REGISTER_COORDINATOR_CLASS.call_once(|| unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(coordinator_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: COORDINATOR_CLASS_NAME,
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            warn!("RegisterClassExW(AuraBarCoordinatorWindow) returned 0");
        }
    });
}

struct CoordinatorState {
    config_path: PathBuf,
    taskbar_created_msg: u32,
    taskbar_manager: TaskbarManager,
}

/// Hidden top-level coordinator window (NOT `HWND_MESSAGE` so it receives system broadcasts:
/// `WM_DISPLAYCHANGE`, `WM_POWERBROADCAST`, `WM_QUERYENDSESSION`, `WM_ENDSESSION`, `TaskbarCreated`).
pub struct AppCoordinator {
    hwnd: HWND,
    watcher: Option<ConfigWatcher>,
}

impl AppCoordinator {
    pub fn new(config_path: PathBuf, config: AuraConfig) -> Result<Self> {
        ensure_coordinator_class_registered();

        let render_ctx = Rc::new(RenderContext::new()?);
        let taskbar_manager = TaskbarManager::new(render_ctx, config)?;
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };

        let hinstance = unsafe { GetModuleHandleW(None)? };
        // NOTE: Do NOT use HWND_MESSAGE; message-only windows miss top-level broadcasts.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                COORDINATOR_CLASS_NAME,
                w!("AuraBarCoordinator"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            )?
        };

        let state = Box::new(CoordinatorState {
            config_path: config_path.clone(),
            taskbar_created_msg,
            taskbar_manager,
        });
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        }

        set_coordinator_hwnd(hwnd);
        if let Err(err) = register_emergency_hotkey(hwnd) {
            warn!(error = %err, "Proceeding without global emergency hotkey");
        }

        let watcher = ConfigWatcher::start(&config_path, hwnd);

        Ok(Self { hwnd, watcher })
    }

    pub fn run_message_loop(&self) {
        let mut msg = MSG::default();
        // Strictly event-driven Win32 loop (~0% CPU when idle).
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for AppCoordinator {
    fn drop(&mut self) {
        // Stop watcher thread first so it never posts to a destroyed HWND.
        self.watcher.take();

        unregister_emergency_hotkey(self.hwnd);
        clear_coordinator_hwnd();

        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let raw = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0) as *mut CoordinatorState;
                let _ = DestroyWindow(self.hwnd);
                if !raw.is_null() {
                    drop(Box::from_raw(raw));
                }
            }
        }
    }
}

unsafe extern "system" fn coordinator_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut CoordinatorState;

    if let Some(state) = ptr.as_mut() {
        if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
            info!("Explorer restarted (TaskbarCreated) — re-hiding native taskbar");
            rehide_native_taskbar_if_active();
            state.taskbar_manager.assert_topmost();
            return LRESULT(0);
        }
    }

    match msg {
        WM_HOTKEY if wparam.0 as i32 == EMERGENCY_HOTKEY_ID => {
            warn!("Emergency hotkey Ctrl+Alt+Shift+Backspace pressed — restoring native taskbar and exiting");
            restore_native_taskbar_emergency();
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_APP_EMERGENCY_EXIT => {
            warn!("Emergency exit requested — restoring native taskbar and exiting");
            restore_native_taskbar_emergency();
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_QUERYENDSESSION => {
            info!("WM_QUERYENDSESSION received — restoring native taskbar");
            restore_native_taskbar_emergency();
            LRESULT(1)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                info!("WM_ENDSESSION received — restoring native taskbar and exiting");
                restore_native_taskbar_emergency();
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            info!("WM_DISPLAYCHANGE received — rebuilding per-monitor segments");
            rehide_native_taskbar_if_active();
            if let Some(state) = ptr.as_mut() {
                if let Err(err) = state.taskbar_manager.rebuild_for_monitors() {
                    error!(error = %err, "Failed to rebuild segments after display change");
                }
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            let event = wparam.0 as u32;
            if event == PBT_APMRESUMEAUTOMATIC || event == PBT_APMRESUMESUSPEND {
                info!("System resumed from sleep — refreshing monitors and taskbars");
                rehide_native_taskbar_if_active();
                if let Some(state) = ptr.as_mut() {
                    if let Err(err) = state.taskbar_manager.rebuild_for_monitors() {
                        error!(error = %err, "Failed to rebuild segments after resume");
                    }
                }
            }
            LRESULT(1)
        }
        WM_APP_CONFIG_RELOADED => {
            if let Some(state) = ptr.as_mut() {
                match AuraConfig::load_or_create(&state.config_path) {
                    Ok(new_cfg) => {
                        info!(path = %state.config_path.display(), "Hot-reloaded AuraBar config");
                        state.taskbar_manager.apply_config(new_cfg);
                    }
                    Err(err) => {
                        warn!(
                            path = %state.config_path.display(),
                            error = %err,
                            "Ignoring invalid config reload; keeping previous valid settings"
                        );
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unregister_emergency_hotkey(hwnd);
            clear_coordinator_hwnd();
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_DESTROY => {
            unregister_emergency_hotkey(hwnd);
            clear_coordinator_hwnd();
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

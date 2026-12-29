#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;

use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};

use aurabar::app::AppCoordinator;
use aurabar::config::{
    default_config_path, log_file_path, rotate_log_if_needed, AuraConfig, LOG_MAX_BYTES,
};
use aurabar::monitor::items::build_left_items;
use aurabar::monitor::probe_sensors_report;
use aurabar::render::RenderContext;
use aurabar::taskbar::layout::compute_monitor_layout;
use aurabar::taskbar::{precompute_target_work_areas_for_monitors, stage1_desired_widths};
use aurabar::tray::host::dump_tray_host_report;
use aurabar::win32::autostart::{
    disable_autostart, enable_autostart_preferred, get_autostart_status,
    is_trusted_program_files_path, INSTALLED_EXE_PATH,
};
use aurabar::win32::dpi::init_dpi_awareness;
use aurabar::win32::failsafe::{
    install_console_ctrl_handler, install_panic_hook, restore_native_taskbar_force,
    NativeTaskbarGuard,
};
use aurabar::win32::monitor::enumerate_monitors;
use aurabar::win32::single_instance::SingleInstanceGuard;
use aurabar::win32::{is_uiaccess_enabled, uiaccess_status_text};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutostartAction {
    Status,
    On,
    Off,
}

#[derive(Debug, PartialEq, Eq)]
struct CliArgs {
    help: bool,
    restore: bool,
    check_env: bool,
    dump_tray_host: bool,
    no_hide_native: bool,
    autostart: Option<AutostartAction>,
    config_path: Option<PathBuf>,
}

fn has_console_cli_flag<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    args.into_iter().any(|arg| {
        matches!(
            arg.as_ref().to_string_lossy().as_ref(),
            "--check-env" | "--dump-tray-host" | "--restore" | "--autostart" | "--help" | "-h"
        )
    })
}

fn parse_args_from<I>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut parsed = CliArgs {
        help: false,
        restore: false,
        check_env: false,
        dump_tray_host: false,
        no_hide_native: false,
        autostart: None,
        config_path: None,
    };

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.to_string_lossy().as_ref() {
            "--help" | "-h" => parsed.help = true,
            "--restore" => parsed.restore = true,
            "--check-env" => parsed.check_env = true,
            "--dump-tray-host" => parsed.dump_tray_host = true,
            "--no-hide-native" => parsed.no_hide_native = true,
            "--autostart" => {
                let Some(action) = iter.next() else {
                    return Err("Missing action after --autostart (expected: status, on, or off)".to_string());
                };
                parsed.autostart = match action.to_string_lossy().as_ref() {
                    "status" => Some(AutostartAction::Status),
                    "on" => Some(AutostartAction::On),
                    "off" => Some(AutostartAction::Off),
                    other => {
                        return Err(format!(
                            "Invalid --autostart action '{other}' (expected: status, on, or off)"
                        ));
                    }
                };
            }
            "--config" => {
                let Some(path) = iter.next() else {
                    return Err("Missing file path after --config".to_string());
                };
                parsed.config_path = Some(PathBuf::from(path));
            }
            other => return Err(format!("Unknown argument: {other}")),
        }
    }

    Ok(parsed)
}

fn print_usage() {
    println!(
        "\
AuraBar {} — Native Windows 11 floating taskbar replacement

USAGE:
  aurabar.exe [OPTIONS]

OPTIONS:
  --check-env                  Run read-only environment check (DPI, monitors, config, autostart, log, D2D/DWrite)
  --dump-tray-host             Spawn temporary TrayIconHost, broadcast TaskbarCreated once, dump icons, restore Explorer
  --restore                    Force-restore the native Windows taskbar (Shell_TrayWnd / Secondary) and exit
  --autostart <status|on|off>  Query, enable, or disable Windows logon autostart (HKCU\\...\\Run)
  --no-hide-native             Run AuraBar without hiding the native Windows taskbar (dev mode)
  --config <PATH>              Use a custom config.toml path instead of %APPDATA%\\AuraBar\\config.toml
  -h, --help                   Show this help message

EMERGENCY HOTKEY:
  Ctrl + Alt + Shift + Backspace  Restore native Windows taskbar and exit immediately",
        env!("CARGO_PKG_VERSION")
    );
}

/// In release GUI builds (`windows_subsystem = "windows"`), attaches to the parent
/// console when invoked with a CLI flag so stdout/stderr remain visible in PowerShell/CMD.
///
/// Returns `true` if a console or redirected stdout handle is active.
#[cfg(not(debug_assertions))]
fn attach_parent_console_if_needed() -> bool {
    use windows::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
    };
    unsafe {
        let has_valid_stdout = match GetStdHandle(STD_OUTPUT_HANDLE) {
            Ok(h) => !h.is_invalid() && !h.0.is_null(),
            Err(_) => false,
        };
        if has_valid_stdout {
            return true;
        }
        AttachConsole(ATTACH_PARENT_PROCESS).is_ok()
    }
}

#[cfg(debug_assertions)]
fn attach_parent_console_if_needed() -> bool {
    true
}

fn run_dump_tray_host() -> Result<(), Box<dyn std::error::Error>> {
    init_dpi_awareness();
    let _com = ComGuard::init_sta()?;
    let report = dump_tray_host_report();
    print!("{report}");
    Ok(())
}

fn run_autostart_command(action: AutostartAction) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        AutostartAction::Status => {
            let status = get_autostart_status();
            println!("AuraBar autostart:");
            println!("  enabled            : {}", status.enabled);
            println!(
                "  command            : {}",
                status.command.as_deref().unwrap_or("(not set)")
            );
            println!(
                "  installed_uiaccess : {}",
                status.points_to_installed_uiaccess
            );
        }
        AutostartAction::On => {
            let path = enable_autostart_preferred()?;
            let trusted = is_trusted_program_files_path(&path);
            println!("AuraBar autostart enabled.");
            println!("  path               : {}", path.display());
            println!("  installed_uiaccess : {trusted}");
            if !trusted {
                println!(
                    "  note               : Install to {INSTALLED_EXE_PATH} via scripts/install-uiaccess.ps1 for UIAccess (ZBID_UIACCESS)."
                );
            }
        }
        AutostartAction::Off => {
            disable_autostart()?;
            println!("AuraBar autostart disabled.");
        }
    }
    Ok(())
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_sta() -> Result<Self, windows::core::Error> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else {
            Err(windows::core::Error::from_hresult(hr))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn run_check_env(custom_config: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    init_dpi_awareness();
    let _com = ComGuard::init_sta()?;

    let cfg_path = match custom_config {
        Some(p) => p,
        None => default_config_path()?,
    };
    let config = AuraConfig::load_or_create(&cfg_path)?;

    let _render_ctx = RenderContext::new()?;
    let monitors = enumerate_monitors();
    let uiaccess = is_uiaccess_enabled();
    let autostart = get_autostart_status();
    let log_path = log_file_path();

    println!("AuraBar {} environment check: OK", env!("CARGO_PKG_VERSION"));
    println!("  DPI awareness : Per-Monitor DPI v2 requested");
    println!("  UIAccess: {}", uiaccess_status_text(uiaccess));
    println!("  Config path   : {}", cfg_path.display());
    println!("  Log path      : {}", log_path.display());
    println!(
        "  Autostart     : {} (installed_uiaccess={}, command={})",
        if autostart.enabled {
            "enabled"
        } else {
            "disabled"
        },
        autostart.points_to_installed_uiaccess,
        autostart.command.as_deref().unwrap_or("none")
    );
    println!(
        "  Backdrop      : {:?} (preset {:?}, left_segment={}, tray_backend=Host, tray_secondary={})",
        config.appearance.backdrop,
        config.taskbar.size_preset,
        config.taskbar.enable_left_segment,
        config.tray.show_on_secondary_monitors
    );
    println!("  Direct2D      : ID2D1Factory OK");
    println!("  DirectWrite   : IDWriteFactory OK");
    println!("  WIC           : IWICImagingFactory OK");
    let (sensor_avail, monitor_report) = probe_sensors_report(config.monitor.temp_source);
    print!("{monitor_report}");
    println!("  Monitors      : {}", monitors.len());

    for (idx, mon) in monitors.iter().enumerate() {
        let (_, cw, rw) = stage1_desired_widths(mon.is_primary);
        let eff_lw = build_left_items(&config.monitor, &config.taskbar, mon.is_primary, sensor_avail)
            .map_or(0.0, |p| p.desired_left_dip);
        let eff_rw = if !mon.is_primary && !config.tray.show_on_secondary_monitors {
            0.0
        } else {
            rw
        };
        let layout = compute_monitor_layout(mon, &config.taskbar, eff_lw, cw, eff_rw);
        println!(
            "    [{}] {} {} ({}x{} @ ({},{}) | {}x{} DPI {:.0}% | {} Hz)",
            idx,
            mon.device_name,
            if mon.is_primary { "[PRIMARY]" } else { "[SECONDARY]" },
            mon.bounds.width(),
            mon.bounds.height(),
            mon.bounds.left,
            mon.bounds.top,
            mon.dpi_x,
            mon.dpi_y,
            mon.scale * 100.0,
            mon.refresh_hz
        );
        println!(
            "        rcMonitor: ({}, {}) -> ({}, {}) [{}x{}]",
            mon.bounds.left,
            mon.bounds.top,
            mon.bounds.right,
            mon.bounds.bottom,
            mon.bounds.width(),
            mon.bounds.height()
        );
        println!(
            "        rcWork   : ({}, {}) -> ({}, {}) [{}x{}]{}",
            mon.work_area.left,
            mon.work_area.top,
            mon.work_area.right,
            mon.work_area.bottom,
            mon.work_area.width(),
            mon.work_area.height(),
            if mon.work_area == mon.bounds {
                " (full monitor)"
            } else {
                ""
            }
        );
        if let Some(left) = layout.left {
            println!(
                "        left   : ({}, {}) -> ({}, {}) [{}x{}]",
                left.left,
                left.top,
                left.right,
                left.bottom,
                left.width(),
                left.height()
            );
        }
        println!(
            "        center : ({}, {}) -> ({}, {}) [{}x{}]",
            layout.center.left,
            layout.center.top,
            layout.center.right,
            layout.center.bottom,
            layout.center.width(),
            layout.center.height()
        );
        if let Some(right) = layout.right {
            println!(
                "        right  : ({}, {}) -> ({}, {}) [{}x{}]",
                right.left,
                right.top,
                right.right,
                right.bottom,
                right.width(),
                right.height()
            );
        } else {
            println!("        right  : (hidden)");
        }
    }

    Ok(())
}

fn open_rotated_log_file() -> std::io::Result<std::fs::File> {
    let path = log_file_path();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let _ = rotate_log_if_needed(&path, LOG_MAX_BYTES);
    OpenOptions::new().create(true).append(true).open(&path)
}

fn init_tracing(use_file_log: bool) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("aurabar=info"));
    if use_file_log {
        if let Ok(file) = open_rotated_log_file() {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .with_ansi(false)
                .with_writer(Mutex::new(file))
                .try_init();
            return;
        }
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

fn run(raw_args: Vec<OsString>, console_attached: bool) -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args_from(raw_args).map_err(|msg| {
        if !console_attached {
            let _ = attach_parent_console_if_needed();
        }
        format!("{msg}\nRun with --help for usage.")
    })?;

    if args.help {
        print_usage();
        return Ok(());
    }

    if args.dump_tray_host {
        return run_dump_tray_host();
    }

    let use_file_log = !cfg!(debug_assertions) && !console_attached;
    init_tracing(use_file_log);

    if let Some(action) = args.autostart {
        return run_autostart_command(action);
    }

    if args.restore {
        init_dpi_awareness();
        restore_native_taskbar_force();
        info!("Force-restored native Windows taskbars and work areas");
        return Ok(());
    }

    if args.check_env {
        return run_check_env(args.config_path);
    }

    // Step 1: DPI awareness before creating any window.
    init_dpi_awareness();

    // Step 2: Failsafe panic hook and console Ctrl+C / shutdown handler.
    install_panic_hook();
    install_console_ctrl_handler()?;

    // Step 3: Single-instance guard.
    let _single_instance = SingleInstanceGuard::acquire()?;

    // Step 4: Initialize STA COM for Shell / Direct2D / WIC / UIA.
    let _com = ComGuard::init_sta()?;

    // Step 5: Load or initialize %APPDATA%\AuraBar\config.toml.
    let config_path = match args.config_path {
        Some(p) => p,
        None => default_config_path()?,
    };
    let config = AuraConfig::load_or_create(&config_path)?;
    info!(path = %config_path.display(), "Loaded AuraBar configuration");
    info!("UIAccess: {}", uiaccess_status_text(is_uiaccess_enabled()));

    // Step 6: Safely hide native Windows taskbars with RAII restoration guarantee.
    let hide_native = config.general.hide_native_taskbar && !args.no_hide_native;
    if hide_native && config.general.release_work_area {
        let initial_monitors = enumerate_monitors();
        let initial_targets =
            precompute_target_work_areas_for_monitors(&initial_monitors, &config);
        NativeTaskbarGuard::set_target_work_areas(initial_targets);
    }
    let _taskbar_guard = NativeTaskbarGuard::acquire(hide_native, config.general.release_work_area);

    // Step 7: Create floating segment windows, coordinator HWND, config watcher, and run loop.
    let coordinator = AppCoordinator::new(config_path, config)?;
    info!("AuraBar running (press Ctrl+Alt+Shift+Backspace for emergency exit)");
    coordinator.run_message_loop();

    // Explicit drop order: coordinator -> taskbar_guard -> com -> single_instance.
    drop(coordinator);
    Ok(())
}

fn main() -> ExitCode {
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let console_attached = if has_console_cli_flag(&raw_args) {
        attach_parent_console_if_needed()
    } else {
        cfg!(debug_assertions)
    };

    match run(raw_args, console_attached) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!(error = %err, "AuraBar exited with error");
            eprintln!("AuraBar error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn detects_console_cli_flags() {
        assert!(!has_console_cli_flag(os_args(&[])));
        assert!(!has_console_cli_flag(os_args(&["--no-hide-native"])));
        assert!(!has_console_cli_flag(os_args(&["--config", "foo.toml"])));

        for flag in [
            "--check-env",
            "--dump-tray-host",
            "--restore",
            "--autostart",
            "--help",
            "-h",
        ] {
            assert!(
                has_console_cli_flag(os_args(&[flag])),
                "expected console flag detection for {flag}"
            );
        }
    }

    #[test]
    fn parses_autostart_cli_variants() {
        let status = parse_args_from(os_args(&["--autostart", "status"])).expect("status");
        assert_eq!(status.autostart, Some(AutostartAction::Status));

        let on = parse_args_from(os_args(&["--autostart", "on"])).expect("on");
        assert_eq!(on.autostart, Some(AutostartAction::On));

        let off = parse_args_from(os_args(&["--autostart", "off"])).expect("off");
        assert_eq!(off.autostart, Some(AutostartAction::Off));

        assert!(parse_args_from(os_args(&["--autostart"])).is_err());
        assert!(parse_args_from(os_args(&["--autostart", "invalid"])).is_err());
    }
}

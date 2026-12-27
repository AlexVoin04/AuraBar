#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};

use aurabar::app::AppCoordinator;
use aurabar::config::{default_config_path, AuraConfig};
use aurabar::render::RenderContext;
use aurabar::taskbar::layout::compute_monitor_layout;
use aurabar::taskbar::stage1_desired_widths;
use aurabar::tray::host::dump_tray_host_report;
use aurabar::tray::overflow::{dump_tray_uia_report, dump_tray_uia_report_open};
use aurabar::win32::dpi::init_dpi_awareness;
use aurabar::win32::failsafe::{
    install_console_ctrl_handler, install_panic_hook, restore_native_taskbar_force,
    NativeTaskbarGuard,
};
use aurabar::win32::monitor::enumerate_monitors;
use aurabar::win32::single_instance::SingleInstanceGuard;
use aurabar::win32::{is_uiaccess_enabled, uiaccess_status_text};

struct CliArgs {
    help: bool,
    restore: bool,
    check_env: bool,
    dump_tray_host: bool,
    dump_tray_uia: bool,
    dump_tray_uia_open: bool,
    no_hide_native: bool,
    config_path: Option<PathBuf>,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut parsed = CliArgs {
        help: false,
        restore: false,
        check_env: false,
        dump_tray_host: false,
        dump_tray_uia: false,
        dump_tray_uia_open: false,
        no_hide_native: false,
        config_path: None,
    };

    let mut iter = std::env::args_os().skip(1);
    while let Some(arg) = iter.next() {
        match arg.to_string_lossy().as_ref() {
            "--help" | "-h" => parsed.help = true,
            "--restore" => parsed.restore = true,
            "--check-env" => parsed.check_env = true,
            "--dump-tray-host" => parsed.dump_tray_host = true,
            "--dump-tray-uia" => parsed.dump_tray_uia = true,
            "--dump-tray-uia-open" => parsed.dump_tray_uia_open = true,
            "--no-hide-native" => parsed.no_hide_native = true,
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
  --check-env           Run read-only environment check (DPI, monitors, config, Direct2D/DirectWrite)
  --dump-tray-host      Spawn temporary TrayIconHost, broadcast TaskbarCreated once, dump icons, restore Explorer
  --dump-tray-uia       Read-only diagnostic dump of Shell_TrayWnd, overflow windows, and UIA tray tree
  --dump-tray-uia-open  Invoke chevron for 150ms, dump open overflow UIA tree, and close it back
  --restore             Force-restore the native Windows taskbar (Shell_TrayWnd / Secondary) and exit
  --no-hide-native      Run AuraBar without hiding the native Windows taskbar (dev mode)
  --config <PATH>       Use a custom config.toml path instead of %APPDATA%\\AuraBar\\config.toml
  -h, --help            Show this help message

EMERGENCY HOTKEY:
  Ctrl + Alt + Shift + Backspace  Restore native Windows taskbar and exit immediately",
        env!("CARGO_PKG_VERSION")
    );
}

#[cfg(not(debug_assertions))]
fn attach_parent_console_if_needed() {
    use windows::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
    };
    unsafe {
        let needs_attach = match GetStdHandle(STD_OUTPUT_HANDLE) {
            Ok(h) => h.is_invalid() || h.0.is_null(),
            Err(_) => true,
        };
        if needs_attach {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(debug_assertions)]
fn attach_parent_console_if_needed() {}

fn run_dump_tray_host() -> Result<(), Box<dyn std::error::Error>> {
    init_dpi_awareness();
    let _com = ComGuard::init_sta()?;
    let report = dump_tray_host_report();
    print!("{report}");
    Ok(())
}

fn run_dump_tray_uia(open_overflow: bool) -> Result<(), Box<dyn std::error::Error>> {
    init_dpi_awareness();
    let _com = ComGuard::init_sta()?;
    let report = if open_overflow {
        dump_tray_uia_report_open()
    } else {
        dump_tray_uia_report()
    };
    print!("{report}");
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

    println!("AuraBar Stage 3 environment check: OK");
    println!("  DPI awareness : Per-Monitor DPI v2 requested");
    println!("  UIAccess: {}", uiaccess_status_text(uiaccess));
    println!("  Config path   : {}", cfg_path.display());
    println!(
        "  Backdrop      : {:?} (preset {:?}, left_segment={}, tray_backend={:?}, tray_secondary={})",
        config.appearance.backdrop,
        config.taskbar.size_preset,
        config.taskbar.enable_left_segment,
        config.tray.backend,
        config.tray.show_on_secondary_monitors
    );
    println!("  Direct2D      : ID2D1Factory OK");
    println!("  DirectWrite   : IDWriteFactory OK");
    println!("  WIC           : IWICImagingFactory OK");
    println!("  Monitors      : {}", monitors.len());

    for (idx, mon) in monitors.iter().enumerate() {
        let (lw, cw, rw) = stage1_desired_widths(mon.is_primary);
        let eff_rw = if !mon.is_primary && !config.tray.show_on_secondary_monitors {
            0.0
        } else {
            rw
        };
        let layout = compute_monitor_layout(mon, &config.taskbar, lw, cw, eff_rw);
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

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("aurabar=info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args().map_err(|msg| format!("{msg}\nRun with --help for usage."))?;
    if args.help
        || args.check_env
        || args.dump_tray_host
        || args.dump_tray_uia
        || args.dump_tray_uia_open
    {
        attach_parent_console_if_needed();
    }
    if args.help {
        print_usage();
        return Ok(());
    }

    if args.dump_tray_host {
        return run_dump_tray_host();
    }

    if args.dump_tray_uia || args.dump_tray_uia_open {
        return run_dump_tray_uia(args.dump_tray_uia_open);
    }

    init_tracing();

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

    // Step 4: Initialize STA COM for Shell / Direct2D / future WIC & UIA.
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
    let _taskbar_guard = NativeTaskbarGuard::acquire(hide_native, config.general.release_work_area);

    // Step 7: Create floating segment windows, coordinator HWND, config watcher, and run loop.
    let coordinator = AppCoordinator::new(config_path, config)?;
    info!("AuraBar Stage 3 running (press Ctrl+Alt+Shift+Backspace for emergency exit)");
    coordinator.run_message_loop();

    // Explicit drop order: coordinator -> taskbar_guard -> com -> single_instance.
    drop(coordinator);
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!(error = %err, "AuraBar exited with error");
            eprintln!("AuraBar error: {err}");
            ExitCode::FAILURE
        }
    }
}

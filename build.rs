use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=resources/aurabar.rc");
    println!("cargo:rerun-if-changed=resources/aurabar.uiaccess.manifest");
    println!("cargo:rerun-if-changed=assets/aurabar.ico");

    let uiaccess_enabled = env::var_os("CARGO_FEATURE_UIACCESS").is_some();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_env == "msvc" {
        let manifest_dir =
            PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));

        embed_app_icon_resource(&manifest_dir);

        if uiaccess_enabled {
            let manifest_path = manifest_dir
                .join("resources")
                .join("aurabar.uiaccess.manifest");
            assert!(
                manifest_path.is_file(),
                "Missing UIAccess manifest file: {}",
                manifest_path.display()
            );

            // Apply only to the `aurabar` binary target so `cargo test --lib --features uiaccess`
            // can execute unsigned library unit tests normally.
            println!("cargo:rustc-link-arg-bin=aurabar=/MANIFEST:EMBED");
            println!("cargo:rustc-link-arg-bin=aurabar=/MANIFESTUAC:NO");
            println!(
                "cargo:rustc-link-arg-bin=aurabar=/MANIFESTINPUT:{}",
                manifest_path.display()
            );
        }
    }
}

fn embed_app_icon_resource(manifest_dir: &Path) {
    let icon_path = manifest_dir.join("assets").join("aurabar.ico");
    assert!(
        icon_path.is_file(),
        "Missing application icon file: {}",
        icon_path.display()
    );

    let rc_path = manifest_dir.join("resources").join("aurabar.rc");
    assert!(
        rc_path.is_file(),
        "Missing Win32 resource script: {}",
        rc_path.display()
    );

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let res_path = out_dir.join("aurabar.res");

    let rc_exe = find_rc_exe().expect(
        "Unable to locate Windows SDK rc.exe. Install the Windows 10/11 SDK or add rc.exe to PATH.",
    );

    let status = Command::new(&rc_exe)
        .current_dir(manifest_dir)
        .arg("/nologo")
        .arg("/I")
        .arg(manifest_dir)
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .status()
        .unwrap_or_else(|err| {
            panic!("Failed to execute rc.exe ({}): {err}", rc_exe.display());
        });

    assert!(
        status.success(),
        "rc.exe ({}) failed with status {status} while compiling {}",
        rc_exe.display(),
        rc_path.display()
    );

    assert!(
        res_path.is_file(),
        "Expected compiled Win32 resource file was not produced: {}",
        res_path.display()
    );

    // Link the compiled .res strictly into the `aurabar` binary. Because `aurabar.rc` contains
    // only icon resources (no RT_MANIFEST), MSVC `link.exe` merges it cleanly with
    // `/MANIFEST:EMBED` / `/MANIFESTINPUT:...` when `--features uiaccess` is enabled.
    println!("cargo:rustc-link-arg-bin=aurabar={}", res_path.display());
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Some(explicit) = env::var_os("RC") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }

    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let arch_order = ["x64", "arm64", "x86"];

    if let Some(sdk_dir) = env::var_os("WindowsSdkDir") {
        let sdk_bin = PathBuf::from(sdk_dir).join("bin");
        if let Some(sdk_ver) = env::var_os("WindowsSDKVersion") {
            let ver_trimmed = sdk_ver
                .to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_string();
            if !ver_trimmed.is_empty() {
                for arch in arch_order {
                    let candidate = sdk_bin.join(&ver_trimmed).join(arch).join("rc.exe");
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
        if let Some(found) = find_rc_in_kits_bin(&sdk_bin, &arch_order) {
            return Some(found);
        }
    }

    let mut kit_roots: Vec<PathBuf> = Vec::new();
    for env_key in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(base) = env::var_os(env_key) {
            kit_roots.push(PathBuf::from(base).join("Windows Kits").join("10").join("bin"));
        }
    }
    kit_roots.push(PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin"));

    for bin_dir in kit_roots {
        if let Some(found) = find_rc_in_kits_bin(&bin_dir, &arch_order) {
            return Some(found);
        }
    }

    None
}

fn find_rc_in_kits_bin(bin_dir: &Path, arch_order: &[&str]) -> Option<PathBuf> {
    let entries = fs::read_dir(bin_dir).ok()?;
    let mut version_dirs: Vec<(Vec<u64>, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let parts: Option<Vec<u64>> = name.split('.').map(|s| s.parse::<u64>().ok()).collect();
        if let Some(version) = parts {
            version_dirs.push((version, path));
        }
    }

    version_dirs.sort_by(|a, b| b.0.cmp(&a.0));

    for (_, dir) in version_dirs {
        for arch in arch_order {
            let candidate = dir.join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    for arch in arch_order {
        let candidate = bin_dir.join(arch).join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

//! Windows user-level autostart management via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
//!
//! Using `HKCU\...\Run` lets `explorer.exe` launch the signed `C:\Program Files\AuraBar\aurabar.exe`
//! binary via `ShellExecute` at logon, granting `TokenUIAccess` (`ZBID_UIACCESS`) automatically
//! without a UAC prompt while allowing the user to toggle autostart without administrator rights.

use std::path::{Path, PathBuf};

use tracing::{info, warn};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE,
    REG_SZ, REG_VALUE_TYPE,
};

use crate::win32::{to_wide_null, wide_slice_to_string};

/// Default installation path for the signed `uiAccess="true"` release binary.
pub const INSTALLED_EXE_PATH: &str = r"C:\Program Files\AuraBar\aurabar.exe";

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "AuraBar";

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// Snapshot of the current Windows autostart registration for AuraBar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartStatus {
    pub enabled: bool,
    pub command: Option<String>,
    pub points_to_installed_uiaccess: bool,
}

/// Formats an executable path as a quoted `REG_SZ` command string for `HKCU\...\Run`.
pub fn format_run_value(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim().trim_matches('"');
    format!("\"{trimmed}\"")
}

/// Extracts the executable path from a `HKCU\...\Run` command line string.
///
/// Supports quoted paths (with or without arguments), unquoted paths without spaces,
/// and unquoted Windows `.exe` paths that contain spaces (with or without arguments).
pub fn parse_run_exe_path(value: &str) -> Option<PathBuf> {
    let trimmed = value.trim().trim_end_matches('\0').trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let inner = rest[..end].trim();
        if inner.is_empty() {
            return None;
        }
        return Some(PathBuf::from(inner));
    }

    // For unquoted values, look for an `.exe` boundary followed by EOF or whitespace
    // so paths like `C:\Program Files\AuraBar\aurabar.exe --flag` parse cleanly.
    let lower = trimmed.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(".exe") {
        let end = search_from + rel + 4;
        let boundary_ok = match trimmed[end..].chars().next() {
            None => true,
            Some(ch) => ch.is_whitespace(),
        };
        if boundary_ok {
            let candidate = trimmed[..end].trim();
            if !candidate.is_empty() {
                return Some(PathBuf::from(candidate));
            }
        }
        search_from = end;
    }

    let first = trimmed.split_whitespace().next()?;
    if first.is_empty() {
        None
    } else {
        Some(PathBuf::from(first))
    }
}

/// Returns `true` if `path` resides inside a trusted Windows `Program Files` directory
/// (`<Drive>:\Program Files\...` or `<Drive>:\Program Files (x86)\...`), case-insensitively
/// and without `..` traversal components.
pub fn is_trusted_program_files_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim().trim_matches('"');
    let without_verbatim = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix("//?/"))
        .unwrap_or(trimmed);
    let normalized = without_verbatim.replace('/', "\\");

    let bytes = normalized.as_bytes();
    if bytes.len() < 4 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return false;
    }

    // Reject path traversal segments such as `C:\Program Files\..\Temp\aurabar.exe`.
    if normalized.split('\\').any(|seg| seg == "..") {
        return false;
    }

    let rest_lower = normalized[3..].to_ascii_lowercase();
    for prefix in ["program files\\", "program files (x86)\\"] {
        if let Some(tail) = rest_lower.strip_prefix(prefix) {
            return !tail.trim_matches('\\').is_empty();
        }
    }
    false
}

/// Pure helper computing [`AutostartStatus`] from an optional raw `Run` registry string.
pub fn status_from_command(command: Option<String>) -> AutostartStatus {
    let normalized = command
        .map(|s| s.trim().trim_end_matches('\0').trim().to_string())
        .filter(|s| !s.is_empty());

    let points_to_installed_uiaccess = normalized
        .as_deref()
        .and_then(parse_run_exe_path)
        .is_some_and(|p| is_trusted_program_files_path(&p));

    AutostartStatus {
        enabled: normalized.is_some(),
        command: normalized,
        points_to_installed_uiaccess,
    }
}

/// Reads the current AuraBar autostart entry from `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub fn get_autostart_status() -> AutostartStatus {
    let subkey_w = to_wide_null(RUN_SUBKEY);
    let mut hkey = HKEY::default();
    let err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if err != ERROR_SUCCESS {
        return status_from_command(None);
    }
    let key = OwnedRegKey(hkey);

    let value_name_w = to_wide_null(RUN_VALUE_NAME);
    let mut val_type = REG_VALUE_TYPE(0);
    let mut byte_len = 0u32;
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(value_name_w.as_ptr()),
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        )
    };
    if err != ERROR_SUCCESS || byte_len == 0 || !matches!(val_type, REG_SZ | REG_EXPAND_SZ) {
        return status_from_command(None);
    }

    let mut raw_bytes = vec![0u8; byte_len as usize];
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(value_name_w.as_ptr()),
            None,
            Some(&mut val_type),
            Some(raw_bytes.as_mut_ptr()),
            Some(&mut byte_len),
        )
    };
    if err != ERROR_SUCCESS {
        return status_from_command(None);
    }

    let valid_len = (byte_len as usize).min(raw_bytes.len());
    let wide: Vec<u16> = raw_bytes[..valid_len]
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect();
    let command = wide_slice_to_string(&wide);
    status_from_command(Some(command))
}

/// Enables Windows autostart using `C:\Program Files\AuraBar\aurabar.exe` if present,
/// or falls back to the current executable path (logging a warning if outside `Program Files`).
pub fn enable_autostart_preferred() -> Result<PathBuf, String> {
    let installed = PathBuf::from(INSTALLED_EXE_PATH);
    let chosen = if installed.is_file() {
        installed
    } else {
        let current = std::env::current_exe()
            .map_err(|err| format!("failed to resolve current executable path: {err}"))?;
        if !is_trusted_program_files_path(&current) {
            warn!(
                path = %current.display(),
                installed = INSTALLED_EXE_PATH,
                "Enabling autostart for non-Program Files executable; UIAccess (ZBID_UIACCESS) requires the signed Program Files installation"
            );
        }
        current
    };

    enable_autostart_for_path(&chosen)?;
    Ok(chosen)
}

/// Writes `"<exe_path>"` to `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AuraBar`.
pub fn enable_autostart_for_path(exe_path: &Path) -> Result<(), String> {
    if exe_path.as_os_str().is_empty() {
        return Err("autostart executable path must not be empty".to_string());
    }

    let subkey_w = to_wide_null(RUN_SUBKEY);
    let mut hkey = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(format!(
            "RegCreateKeyExW failed for HKCU\\{RUN_SUBKEY}: Win32 error {}",
            err.0
        ));
    }
    let key = OwnedRegKey(hkey);

    let formatted = format_run_value(exe_path);
    let name_w = to_wide_null(RUN_VALUE_NAME);
    let value_w = to_wide_null(&formatted);
    let byte_slice = unsafe {
        std::slice::from_raw_parts(value_w.as_ptr().cast::<u8>(), value_w.len() * 2)
    };

    let err = unsafe {
        RegSetValueExW(
            key.0,
            PCWSTR(name_w.as_ptr()),
            Some(0),
            REG_SZ,
            Some(byte_slice),
        )
    };
    if err != ERROR_SUCCESS {
        return Err(format!(
            "RegSetValueExW failed for {RUN_VALUE_NAME}: Win32 error {}",
            err.0
        ));
    }

    info!(command = %formatted, "Enabled AuraBar autostart in HKCU\\...\\Run");
    Ok(())
}

/// Removes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AuraBar` if present.
///
/// Idempotent: returns `Ok(())` when the value or key does not exist.
pub fn disable_autostart() -> Result<(), String> {
    let subkey_w = to_wide_null(RUN_SUBKEY);
    let mut hkey = HKEY::default();
    let err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if err == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if err != ERROR_SUCCESS {
        return Err(format!(
            "RegOpenKeyExW failed for HKCU\\{RUN_SUBKEY}: Win32 error {}",
            err.0
        ));
    }
    let key = OwnedRegKey(hkey);

    let name_w = to_wide_null(RUN_VALUE_NAME);
    let err = unsafe { RegDeleteValueW(key.0, PCWSTR(name_w.as_ptr())) };
    if err == ERROR_SUCCESS || err == ERROR_FILE_NOT_FOUND {
        info!("Disabled AuraBar autostart in HKCU\\...\\Run");
        Ok(())
    } else {
        Err(format!(
            "RegDeleteValueW failed for {RUN_VALUE_NAME}: Win32 error {}",
            err.0
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_run_value_quotes_path() {
        assert_eq!(
            format_run_value(Path::new(INSTALLED_EXE_PATH)),
            "\"C:\\Program Files\\AuraBar\\aurabar.exe\""
        );
        assert_eq!(
            format_run_value(Path::new(r#""C:\Program Files\AuraBar\aurabar.exe""#)),
            "\"C:\\Program Files\\AuraBar\\aurabar.exe\""
        );
    }

    #[test]
    fn parse_run_exe_path_handles_quoted_unquoted_and_args() {
        assert_eq!(
            parse_run_exe_path(r#""C:\Program Files\AuraBar\aurabar.exe""#),
            Some(PathBuf::from(r"C:\Program Files\AuraBar\aurabar.exe"))
        );
        assert_eq!(
            parse_run_exe_path(r#""C:\Program Files\AuraBar\aurabar.exe" --no-hide-native --config C:\a.toml"#),
            Some(PathBuf::from(r"C:\Program Files\AuraBar\aurabar.exe"))
        );
        assert_eq!(
            parse_run_exe_path(r"C:\Tools\aurabar.exe"),
            Some(PathBuf::from(r"C:\Tools\aurabar.exe"))
        );
        assert_eq!(
            parse_run_exe_path(r"C:\Tools\aurabar.exe --no-hide-native"),
            Some(PathBuf::from(r"C:\Tools\aurabar.exe"))
        );
        assert_eq!(
            parse_run_exe_path(r"C:\Program Files\AuraBar\aurabar.exe --no-hide-native"),
            Some(PathBuf::from(r"C:\Program Files\AuraBar\aurabar.exe"))
        );
        assert_eq!(
            parse_run_exe_path(r"C:\Program Files\AuraBar\AURABAR.EXE"),
            Some(PathBuf::from(r"C:\Program Files\AuraBar\AURABAR.EXE"))
        );
        assert_eq!(parse_run_exe_path(""), None);
        assert_eq!(parse_run_exe_path("   "), None);
        assert_eq!(parse_run_exe_path("\"\""), None);
    }

    #[test]
    fn is_trusted_program_files_path_checks_case_and_rejects_dev_and_traversal() {
        assert!(is_trusted_program_files_path(Path::new(INSTALLED_EXE_PATH)));
        assert!(is_trusted_program_files_path(Path::new(
            r"c:\program files\aurabar\aurabar.exe"
        )));
        assert!(is_trusted_program_files_path(Path::new(
            r"D:\Program Files (x86)\AuraBar\aurabar.exe"
        )));
        assert!(is_trusted_program_files_path(Path::new(
            r"\\?\C:\Program Files\AuraBar\aurabar.exe"
        )));
        assert!(is_trusted_program_files_path(Path::new(
            "C:/Program Files/AuraBar/aurabar.exe"
        )));

        assert!(!is_trusted_program_files_path(Path::new(
            r"Z:\Projects\vibeCoding\AuraBar\target\debug\aurabar.exe"
        )));
        assert!(!is_trusted_program_files_path(Path::new(
            r"C:\Users\alex\Desktop\aurabar.exe"
        )));
        assert!(!is_trusted_program_files_path(Path::new(
            r"C:\Program Files_Fake\AuraBar\aurabar.exe"
        )));
        assert!(!is_trusted_program_files_path(Path::new(
            r"C:\Program Files\..\Temp\aurabar.exe"
        )));
        assert!(!is_trusted_program_files_path(Path::new(
            r"C:\Program Files\"
        )));
    }

    #[test]
    fn status_from_command_computes_enabled_and_uiaccess_flag() {
        let off = status_from_command(None);
        assert!(!off.enabled);
        assert_eq!(off.command, None);
        assert!(!off.points_to_installed_uiaccess);

        let installed = status_from_command(Some(format_run_value(Path::new(INSTALLED_EXE_PATH))));
        assert!(installed.enabled);
        assert!(installed.points_to_installed_uiaccess);

        let dev = status_from_command(Some(
            r#""Z:\Projects\vibeCoding\AuraBar\target\debug\aurabar.exe""#.to_string(),
        ));
        assert!(dev.enabled);
        assert!(!dev.points_to_installed_uiaccess);
    }
}

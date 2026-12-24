//! Safe, user-space Windows Jump Lists reader (no DLL injection or `explorer.exe` hooks).
//!
//! Supports:
//! - App Display Name resolution (`PKEY_AppUserModel_RelaunchDisplayNameResource` ->
//!   `SHLoadIndirectString`, UWP `IShellItem` display name, executable `FileDescription` /
//!   `ProductName`, fallback stem).
//! - Windows Shell Jump List CRC-64 hashing (`0x92C6_4265_D321_39A4`, reflected LSB-first,
//!   init `0xFFFF_FFFF_FFFF_FFFF`, no final XOR, over uppercased UTF-16LE bytes) with both
//!   unpadded (`%I64x`) and zero-padded 16-char hex lookup.
//! - `CustomDestinations` (`.customDestinations-ms`) binary parser for custom categories
//!   (e.g. `Recent Folders`), known-category requests, and `Tasks` (`Задачи`).
//! - `AutomaticDestinations` (`.automaticDestinations-ms`) via `IApplicationDocumentLists`
//!   COM API with `StgOpenStorageEx` compound-file (`DestList`) fallback.

use std::collections::HashSet;
use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;

use tracing::debug;
use windows::core::{w, GUID, Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Imaging::IWICImagingFactory;
use windows::Win32::Storage::EnhancedStorage::{
    PKEY_AppUserModel_IsDestListSeparator, PKEY_Title,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, GetFileVersionInfoSizeW,
    GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Com::StructuredStorage::{
    IStorage, PROPVARIANT, PropVariantClear, PropVariantToBoolean, STGFMT_STORAGE,
    StgOpenStorageEx,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistStream, IStream,
    STGM_READ, STGM_SHARE_DENY_WRITE, STGM_SHARE_EXCLUSIVE, STREAM_SEEK_SET,
};
use windows::Win32::UI::Shell::Common::{IObjectArray, ITEMIDLIST};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{
    ADLT_FREQUENT, ADLT_RECENT, APPDOCLISTTYPE, ApplicationDocumentLists, ExtractIconExW,
    FOLDERID_LocalAppData, FOLDERID_Profile, FOLDERID_ProgramData, FOLDERID_ProgramFiles,
    FOLDERID_ProgramFilesX86, FOLDERID_RoamingAppData, FOLDERID_System, FOLDERID_SystemX86,
    FOLDERID_UserProgramFiles, FOLDERID_Windows, IApplicationDocumentLists, ILFree, ILGetSize,
    IShellItem, IShellLinkW, KF_FLAG_DEFAULT, SEE_MASK_IDLIST, SHCreateItemFromIDList,
    SHCreateItemFromParsingName, SHCreateMemStream, SHFILEINFOW, SHGFI_ICON, SHGFI_PIDL,
    SHGFI_SMALLICON, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SHGetIDListFromObject,
    SHGetKnownFolderPath, SHELLEXECUTEINFOW, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_FILESYSPATH,
    SIGDN_NORMALDISPLAY, SLGP_RAWPATH, ShellExecuteExW, ShellExecuteW, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{HICON, SHOW_WINDOW_CMD, SW_SHOWNORMAL};

use crate::render::icons::{IconImage, OwnedIcon, hicon_to_bgra_premultiplied};
use crate::win32::window_util::{
    display_name_from_launch_target, read_property_store_string, read_window_app_properties,
    resolve_indirect_string, resolve_mintty_git_bash, split_command_line,
};
use crate::win32::{to_wide_null, wide_slice_to_string};

/// Reflected LSB-first polynomial used by Windows Shell for Jump List AppID CRC-64 hashes.
pub const JUMP_LIST_CRC64_POLY: u64 = 0x92C6_4265_D321_39A4;

const CUSTOM_DEST_FOOTER: u32 = 0xBABF_FBAB;
const MAX_CUSTOM_DEST_FILE_BYTES: usize = 8 * 1024 * 1024;
const MAX_CATEGORIES: u32 = 64;
const MAX_ITEMS_PER_CATEGORY: u32 = 256;
const MAX_TITLE_CHARS: u16 = 260;
const MAX_VERSION_INFO_BYTES: u32 = 4 * 1024 * 1024;
const MAX_DEST_LIST_ENTRIES: u32 = 1024;
const MAX_DEST_LIST_BYTES: usize = 4 * 1024 * 1024;

const KNOWN_CATEGORY_FREQUENT: u32 = 1;
const KNOWN_CATEGORY_RECENT: u32 = 2;

const GUID_PROGRAM_FILES_X64: &str = "{6D809377-6AF0-444B-8957-A3773F02200E}";
const GUID_PROGRAM_FILES: &str = "{905E63B6-C1BF-494E-B29C-65B732D3D21A}";
const GUID_PROGRAM_FILES_X86: &str = "{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}";
const GUID_USER_PROGRAM_FILES: &str = "{5CD7AEE2-2219-4A67-B85D-6C9CE15660CB}";
const GUID_LOCAL_APP_DATA: &str = "{F1B32785-6FBA-4FCF-9D55-7B8E7F157091}";
const GUID_ROAMING_APP_DATA: &str = "{3EB685DB-65F9-4CF6-A03A-E3EF65729F3D}";
const GUID_SYSTEM: &str = "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}";
const GUID_SYSTEM_X86: &str = "{D65231B0-B2F1-4857-A4CE-A8E7C6EA7D27}";
const GUID_WINDOWS: &str = "{F38BF404-1D43-42F2-9305-67DE0B28FC23}";
const GUID_PROGRAM_DATA: &str = "{62AB5D82-FDC1-4DC3-A9DD-070D1D495D97}";
const GUID_PROFILE: &str = "{5E6C858F-0E22-4760-9AFE-EA3317B67173}";

const CRC64_TABLE: [u64; 256] = {
    let mut table = [0u64; 256];
    let mut i = 0u64;
    while i < 256 {
        let mut c = i;
        let mut j = 0;
        while j < 8 {
            if (c & 1) != 0 {
                c = (c >> 1) ^ JUMP_LIST_CRC64_POLY;
            } else {
                c >>= 1;
            }
            j += 1;
        }
        table[i as usize] = c;
        i += 1;
    }
    table
};

/// Computes the Windows Shell Jump List CRC-64 hash for an AppID or normalized exe path.
pub fn compute_app_id_crc64(app_id: &str) -> u64 {
    let upper = app_id.to_uppercase();
    let mut crc = u64::MAX;
    for unit in upper.encode_utf16() {
        let bytes = unit.to_le_bytes();
        crc = CRC64_TABLE[((crc ^ bytes[0] as u64) & 0xFF) as usize] ^ (crc >> 8);
        crc = CRC64_TABLE[((crc ^ bytes[1] as u64) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

/// Formats a Jump List CRC-64 hash as 16 lowercase hex digits.
pub fn format_app_id_hash(hash: u64) -> String {
    format!("{hash:016x}")
}

struct OwnedPidl(*mut ITEMIDLIST);

impl Drop for OwnedPidl {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                ILFree(Some(self.0.cast_const()));
            }
        }
    }
}

struct OwnedCoTaskMemWstr(PWSTR);

impl OwnedCoTaskMemWstr {
    fn to_string_lossy(&self) -> Option<String> {
        if self.0.is_null() {
            return None;
        }
        unsafe { self.0.to_string().ok() }
    }
}

impl Drop for OwnedCoTaskMemWstr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0.0.cast::<c_void>()));
            }
        }
    }
}

struct OwnedPropVariant(PROPVARIANT);

impl Drop for OwnedPropVariant {
    fn drop(&mut self) {
        unsafe {
            let _ = PropVariantClear(&mut self.0);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JumpListLaunchTarget {
    Path {
        target_path: String,
        arguments: Option<String>,
        working_dir: Option<String>,
        show_cmd: i32,
    },
    Pidl {
        pidl_bytes: Vec<u8>,
        show_cmd: i32,
    },
}

#[derive(Clone)]
pub struct JumpListEntry {
    pub title: String,
    pub launch: JumpListLaunchTarget,
    pub icon: Option<Rc<IconImage>>,
}

#[derive(Clone)]
pub struct JumpListCategory {
    pub title: String,
    pub items: Vec<JumpListEntry>,
}

#[derive(Default, Clone)]
pub struct AppJumpList {
    pub categories: Vec<JumpListCategory>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomDestFileHeader {
    pub version: u32,
    pub category_count: u32,
    pub reserved: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomDestCategoryHeader {
    Custom { title: String, item_count: u32 },
    Known { known_id: u32 },
    Tasks { item_count: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DestListHeader {
    pub version: u32,
    pub entry_count: u32,
    pub pinned_count: u32,
}

/// Validates and parses the 12-byte header of a `.customDestinations-ms` file.
pub fn parse_custom_destinations_header(bytes: &[u8]) -> Option<CustomDestFileHeader> {
    if bytes.len() < 12 {
        return None;
    }
    let version = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let category_count = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let reserved = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    if !(1..=2).contains(&version) || category_count > MAX_CATEGORIES {
        return None;
    }
    Some(CustomDestFileHeader {
        version,
        category_count,
        reserved,
    })
}

/// Validates and parses one category header from a `.customDestinations-ms` byte slice.
/// Returns the parsed header and the exact number of bytes consumed.
pub fn parse_custom_category_header(bytes: &[u8]) -> Option<(CustomDestCategoryHeader, usize)> {
    if bytes.len() < 4 {
        return None;
    }
    let category_type = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    match category_type {
        0 => {
            if bytes.len() < 6 {
                return None;
            }
            let title_chars = u16::from_le_bytes(bytes[4..6].try_into().ok()?);
            if title_chars > MAX_TITLE_CHARS {
                return None;
            }
            let title_bytes = (title_chars as usize).checked_mul(2)?;
            let count_offset = 6usize.checked_add(title_bytes)?;
            let end_offset = count_offset.checked_add(4)?;
            if bytes.len() < end_offset {
                return None;
            }
            let mut utf16 = Vec::with_capacity(title_chars as usize);
            for chunk in bytes[6..count_offset].chunks_exact(2) {
                utf16.push(u16::from_le_bytes([chunk[0], chunk[1]]));
            }
            let title = String::from_utf16_lossy(&utf16);
            let item_count = u32::from_le_bytes(bytes[count_offset..end_offset].try_into().ok()?);
            if item_count > MAX_ITEMS_PER_CATEGORY {
                return None;
            }
            Some((CustomDestCategoryHeader::Custom { title, item_count }, end_offset))
        }
        1 => {
            if bytes.len() < 8 {
                return None;
            }
            let known_id = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
            if !matches!(known_id, KNOWN_CATEGORY_FREQUENT | KNOWN_CATEGORY_RECENT) {
                return None;
            }
            Some((CustomDestCategoryHeader::Known { known_id }, 8))
        }
        2 => {
            if bytes.len() < 8 {
                return None;
            }
            let item_count = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
            if item_count > MAX_ITEMS_PER_CATEGORY {
                return None;
            }
            Some((CustomDestCategoryHeader::Tasks { item_count }, 8))
        }
        _ => None,
    }
}

/// Checks whether a 4-byte slice starts with the `0xBABF_FBAB` category footer sentinel.
pub fn is_valid_custom_dest_footer(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == CUSTOM_DEST_FOOTER
}

/// Validates and parses the 32-byte header of an `AutomaticDestinations` `DestList` stream.
pub fn parse_dest_list_header(bytes: &[u8]) -> Option<DestListHeader> {
    if bytes.len() < 32 {
        return None;
    }
    let version = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let entry_count = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let pinned_count = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    if !(1..=10).contains(&version)
        || entry_count > MAX_DEST_LIST_ENTRIES
        || pinned_count > entry_count
    {
        return None;
    }
    Some(DestListHeader {
        version,
        entry_count,
        pinned_count,
    })
}

/// Replaces Windows KnownFolder prefixes with `{GUID}` placeholders on path boundaries.
pub fn substitute_known_folder_paths(
    exe_path: &str,
    known_folders: &[(String, &str)],
) -> Vec<String> {
    let normalized = exe_path.trim().replace('/', "\\");
    if normalized.is_empty() {
        return Vec::new();
    }
    let lower_exe = normalized.to_lowercase();

    let mut matches: Vec<(usize, String)> = Vec::new();
    for (folder, guid) in known_folders {
        let trimmed = folder.trim().trim_end_matches('\\').replace('/', "\\");
        if trimmed.is_empty() {
            continue;
        }
        let lower_folder = trimmed.to_lowercase();
        if lower_exe.starts_with(&lower_folder) {
            let rest = &normalized[trimmed.len()..];
            if rest.is_empty() || rest.starts_with('\\') {
                matches.push((trimmed.len(), format!("{guid}{rest}")));
            }
        }
    }

    matches.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (_, candidate) in matches {
        if seen.insert(candidate.to_lowercase()) {
            out.push(candidate);
        }
    }
    out
}

/// Expands `%VAR%` environment variable references in a Windows path or string.
pub fn expand_env_vars(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '%' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '%') {
                let end = i + 1 + rel_end;
                if rel_end == 0 {
                    result.push('%');
                    i = end + 1;
                    continue;
                }
                let var_name: String = chars[i + 1..end].iter().collect();
                match std::env::var(&var_name) {
                    Ok(val) => {
                        result.push_str(&val);
                        i = end + 1;
                        continue;
                    }
                    Err(_) => {
                        result.push('%');
                        result.push_str(&var_name);
                        result.push('%');
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        result.push(chars[i]);
        i += 1;
    }
    result
}

/// Resolves a human-readable application display name using:
/// 1. Window `PKEY_AppUserModel_RelaunchDisplayNameResource` (via `SHLoadIndirectString`).
/// 2. UWP `shell:AppsFolder\<AUMID>` display name or exe version `FileDescription` / `ProductName`
///    (applying `mintty.exe -> git-bash.exe` resolution).
/// 3. Fallback stem from launch command / executable path.
pub fn resolve_app_display_name(
    hwnd_raw: Option<isize>,
    launch_command: Option<&str>,
    exe_path: Option<&str>,
) -> String {
    if let Some(raw) = hwnd_raw.filter(|&h| h != 0) {
        let props = read_window_app_properties(HWND(raw as *mut _));
        if let Some(res) = props.relaunch_display_name_resource {
            let resolved = resolve_indirect_string(&res);
            let trimmed = resolved.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }

    if let Some(cmd) = launch_command.map(str::trim).filter(|s| !s.is_empty()) {
        if cmd.to_ascii_lowercase().starts_with("shell:appsfolder\\") {
            if let Some(name) = query_shell_item_display_name(cmd) {
                return name;
            }
        }
    }

    let candidate_exe = launch_command
        .and_then(split_command_line)
        .map(|(prog, _)| prog)
        .filter(|p| !p.eq_ignore_ascii_case("explorer.exe"))
        .or_else(|| exe_path.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));

    if let Some(raw_exe) = candidate_exe {
        let resolved_exe = resolve_mintty_git_bash(&raw_exe, |p| p.is_file()).unwrap_or(raw_exe);
        if let Some(name) = read_exe_version_display_name(&resolved_exe) {
            return name;
        }
    }

    launch_command
        .or(exe_path)
        .map(display_name_from_launch_target)
        .unwrap_or_else(|| "App".to_string())
}

fn query_shell_item_display_name(parsing_name: &str) -> Option<String> {
    let wide = to_wide_null(parsing_name);
    let item: IShellItem =
        unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok()? };
    let raw = unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()? };
    let owned = OwnedCoTaskMemWstr(raw);
    let text = owned.to_string_lossy()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn read_exe_version_display_name(exe_path: &str) -> Option<String> {
    let (desc, prod) = read_exe_version_strings(exe_path);
    desc.or(prod)
}

/// Reads `(FileDescription, ProductName)` from a PE executable's version info block.
pub fn read_exe_version_strings(exe_path: &str) -> (Option<String>, Option<String>) {
    let wide = to_wide_null(exe_path.trim().trim_matches('"'));
    let mut handle = 0u32;
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()), Some(&mut handle)) };
    if size == 0 || size > MAX_VERSION_INFO_BYTES {
        return (None, None);
    }

    let mut buffer = vec![0u8; size as usize];
    if unsafe {
        GetFileVersionInfoW(
            PCWSTR(wide.as_ptr()),
            None,
            size,
            buffer.as_mut_ptr().cast::<c_void>(),
        )
    }
    .is_err()
    {
        return (None, None);
    }

    let mut translations: Vec<(u16, u16)> = Vec::new();
    let mut trans_ptr: *mut c_void = ptr::null_mut();
    let mut trans_len = 0u32;
    let trans_block = to_wide_null("\\VarFileInfo\\Translation");
    let has_trans = unsafe {
        VerQueryValueW(
            buffer.as_ptr().cast::<c_void>(),
            PCWSTR(trans_block.as_ptr()),
            &mut trans_ptr,
            &mut trans_len,
        )
        .as_bool()
    };
    if has_trans && !trans_ptr.is_null() && trans_len >= 4 {
        let count = (trans_len as usize) / 4;
        let bytes = unsafe { std::slice::from_raw_parts(trans_ptr.cast::<u8>(), count * 4) };
        for chunk in bytes.chunks_exact(4) {
            let lang = u16::from_le_bytes([chunk[0], chunk[1]]);
            let cp = u16::from_le_bytes([chunk[2], chunk[3]]);
            translations.push((lang, cp));
        }
    }
    for fallback in [(0x0409u16, 0x04B0u16), (0x0409, 0x04E4), (0x0000, 0x04B0)] {
        if !translations.contains(&fallback) {
            translations.push(fallback);
        }
    }

    let query_key = |key: &str| -> Option<String> {
        for &(lang, cp) in &translations {
            let sub_block = to_wide_null(&format!("\\StringFileInfo\\{lang:04X}{cp:04X}\\{key}"));
            let mut val_ptr: *mut c_void = ptr::null_mut();
            let mut val_len = 0u32;
            let ok = unsafe {
                VerQueryValueW(
                    buffer.as_ptr().cast::<c_void>(),
                    PCWSTR(sub_block.as_ptr()),
                    &mut val_ptr,
                    &mut val_len,
                )
                .as_bool()
            };
            if ok && !val_ptr.is_null() && val_len > 0 {
                let slice =
                    unsafe { std::slice::from_raw_parts(val_ptr.cast::<u16>(), val_len as usize) };
                let s = wide_slice_to_string(slice);
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
        None
    };

    (query_key("FileDescription"), query_key("ProductName"))
}

fn known_folder_path(folder_id: &GUID) -> Option<String> {
    let raw = unsafe { SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None).ok()? };
    let owned = OwnedCoTaskMemWstr(raw);
    owned.to_string_lossy()
}

fn collect_known_folders() -> Vec<(String, &'static str)> {
    let mut out = Vec::with_capacity(11);
    let mappings: &[(&GUID, &str)] = &[
        (&FOLDERID_System, GUID_SYSTEM),
        (&FOLDERID_SystemX86, GUID_SYSTEM_X86),
        (&FOLDERID_Windows, GUID_WINDOWS),
        (&FOLDERID_ProgramFiles, GUID_PROGRAM_FILES_X64),
        (&FOLDERID_ProgramFiles, GUID_PROGRAM_FILES),
        (&FOLDERID_ProgramFilesX86, GUID_PROGRAM_FILES_X86),
        (&FOLDERID_UserProgramFiles, GUID_USER_PROGRAM_FILES),
        (&FOLDERID_LocalAppData, GUID_LOCAL_APP_DATA),
        (&FOLDERID_RoamingAppData, GUID_ROAMING_APP_DATA),
        (&FOLDERID_ProgramData, GUID_PROGRAM_DATA),
        (&FOLDERID_Profile, GUID_PROFILE),
    ];
    for &(id, guid_str) in mappings {
        if let Some(path) = known_folder_path(id) {
            out.push((path, guid_str));
        }
    }
    out
}

fn well_known_app_id_for_exe(exe_path: &str) -> Option<&'static str> {
    let file_name = Path::new(exe_path.trim().trim_matches('"'))
        .file_name()?
        .to_str()?
        .to_ascii_lowercase();
    match file_name.as_str() {
        "explorer.exe" => Some("Microsoft.Windows.Explorer"),
        "code.exe" => Some("Microsoft.VisualStudioCode"),
        "code - insiders.exe" => Some("Microsoft.VisualStudioCodeInsiders"),
        "chrome.exe" => Some("Chrome"),
        "msedge.exe" => Some("MSEdge"),
        _ => None,
    }
}

fn build_app_id_candidates(
    hwnd_raw: Option<isize>,
    exe_path: Option<&str>,
    launch_command: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push_unique = |s: String| {
        let trimmed = s.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed.to_string());
        }
    };

    if let Some(raw) = hwnd_raw.filter(|&h| h != 0) {
        let props = read_window_app_properties(HWND(raw as *mut _));
        if let Some(aumid) = props.app_user_model_id {
            push_unique(aumid);
        }
    }

    if let Some(cmd) = launch_command.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(rest) = cmd
            .strip_prefix("shell:AppsFolder\\")
            .or_else(|| cmd.strip_prefix("shell:appsfolder\\"))
        {
            push_unique(rest.to_string());
        }
    }

    let known_folders = collect_known_folders();
    let mut exe_sources = Vec::new();
    if let Some(cmd) = launch_command.and_then(split_command_line).map(|(p, _)| p) {
        if !cmd.eq_ignore_ascii_case("explorer.exe") {
            exe_sources.push(cmd);
        }
    }
    if let Some(exe) = exe_path.map(str::trim).filter(|s| !s.is_empty()) {
        exe_sources.push(exe.to_string());
    }

    let mut expanded_exes = Vec::new();
    for src in exe_sources {
        if let Some(git_bash) = resolve_mintty_git_bash(&src, |p| p.is_file()) {
            expanded_exes.push(git_bash);
        }
        expanded_exes.push(src);
    }

    for exe in &expanded_exes {
        for substituted in substitute_known_folder_paths(exe, &known_folders) {
            push_unique(substituted);
        }
    }
    for exe in &expanded_exes {
        push_unique(exe.replace('/', "\\"));
    }
    for exe in &expanded_exes {
        if let Some(fallback) = well_known_app_id_for_exe(exe) {
            push_unique(fallback.to_string());
        }
    }

    out
}

fn find_destination_file(dir: &Path, hash: u64, ext: &str) -> Option<PathBuf> {
    let padded = dir.join(format!("{hash:016x}.{ext}"));
    if padded.is_file() {
        return Some(padded);
    }
    let unpadded = dir.join(format!("{hash:x}.{ext}"));
    if unpadded.is_file() {
        return Some(unpadded);
    }
    None
}

fn stream_read_exact(stream: &IStream, buf: &mut [u8]) -> bool {
    let mut offset = 0usize;
    while offset < buf.len() {
        let mut read = 0u32;
        let remaining = (buf.len() - offset).min(u32::MAX as usize) as u32;
        let hr = unsafe {
            stream.Read(
                buf[offset..].as_mut_ptr().cast::<c_void>(),
                remaining,
                Some(&mut read),
            )
        };
        if hr.is_err() || read == 0 {
            return false;
        }
        offset += read as usize;
    }
    true
}

fn stream_read_u32(stream: &IStream) -> Option<u32> {
    let mut buf = [0u8; 4];
    stream_read_exact(stream, &mut buf).then_some(u32::from_le_bytes(buf))
}

fn stream_read_u16(stream: &IStream) -> Option<u16> {
    let mut buf = [0u8; 2];
    stream_read_exact(stream, &mut buf).then_some(u16::from_le_bytes(buf))
}

fn stream_read_guid(stream: &IStream) -> Option<GUID> {
    let mut buf = [0u8; 16];
    if !stream_read_exact(stream, &mut buf) {
        return None;
    }
    Some(GUID::from_values(
        u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
        u16::from_le_bytes([buf[4], buf[5]]),
        u16::from_le_bytes([buf[6], buf[7]]),
        [
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ],
    ))
}

fn stream_read_all(stream: &IStream, max_bytes: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let mut read = 0u32;
        let hr = unsafe {
            stream.Read(
                chunk.as_mut_ptr().cast::<c_void>(),
                chunk.len() as u32,
                Some(&mut read),
            )
        };
        if hr.is_err() {
            return None;
        }
        if read == 0 {
            break;
        }
        let n = read as usize;
        if out.len().saturating_add(n) > max_bytes {
            return None;
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Some(out)
}

fn is_shell_link_separator(link: &IShellLinkW) -> bool {
    let Ok(store) = link.cast::<IPropertyStore>() else {
        return false;
    };
    let Ok(raw) = (unsafe { store.GetValue(&PKEY_AppUserModel_IsDestListSeparator) }) else {
        return false;
    };
    let owned = OwnedPropVariant(raw);
    unsafe { PropVariantToBoolean(&owned.0).is_ok_and(|b| b.as_bool()) }
}

fn extract_small_icon_from_location(
    wic: &IWICImagingFactory,
    icon_path: &str,
    icon_index: i32,
) -> Option<Rc<IconImage>> {
    let expanded = expand_env_vars(icon_path.trim().trim_matches('"'));
    if expanded.is_empty() {
        return None;
    }
    let wide = to_wide_null(&expanded);
    let mut hicon_small = HICON::default();
    let mut hicon_large = HICON::default();
    let count = unsafe {
        ExtractIconExW(
            PCWSTR(wide.as_ptr()),
            icon_index,
            Some(&mut hicon_large),
            Some(&mut hicon_small),
            1,
        )
    };
    let owned_small = OwnedIcon::from_raw(hicon_small);
    let owned_large = OwnedIcon::from_raw(hicon_large);
    if count == 0 {
        return None;
    }
    let chosen = owned_small.as_ref().or(owned_large.as_ref())?;
    hicon_to_bgra_premultiplied(wic, chosen.raw()).map(Rc::new)
}

fn extract_small_icon_for_path(wic: &IWICImagingFactory, path: &str) -> Option<Rc<IconImage>> {
    let expanded = expand_env_vars(path.trim().trim_matches('"'));
    if expanded.is_empty() {
        return None;
    }
    let wide = to_wide_null(&expanded);

    // 1. Live filesystem lookup.
    let mut sfi = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_SMALLICON,
        )
    };
    if ok != 0 {
        if let Some(owned) = OwnedIcon::from_raw(sfi.hIcon) {
            if let Some(img) = hicon_to_bgra_premultiplied(wic, owned.raw()) {
                return Some(Rc::new(img));
            }
        }
    }

    // 2. Attribute-based fallback (e.g. disconnected folder or virtual path).
    let attrs = if Path::new(&expanded).extension().is_none() {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    let mut sfi_attr = SHFILEINFOW::default();
    let ok_attr = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            attrs,
            Some(&mut sfi_attr),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
        )
    };
    if ok_attr != 0 {
        if let Some(owned) = OwnedIcon::from_raw(sfi_attr.hIcon) {
            return hicon_to_bgra_premultiplied(wic, owned.raw()).map(Rc::new);
        }
    }
    None
}

fn extract_small_icon_for_pidl(
    wic: &IWICImagingFactory,
    pidl: *const ITEMIDLIST,
) -> Option<Rc<IconImage>> {
    if pidl.is_null() {
        return None;
    }
    let mut sfi = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(pidl.cast::<u16>()),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_PIDL | SHGFI_ICON | SHGFI_SMALLICON,
        )
    };
    if ok == 0 {
        return None;
    }
    let owned = OwnedIcon::from_raw(sfi.hIcon)?;
    hicon_to_bgra_premultiplied(wic, owned.raw()).map(Rc::new)
}

fn copy_pidl_bytes(pidl: *const ITEMIDLIST) -> Option<Vec<u8>> {
    if pidl.is_null() {
        return None;
    }
    let size = unsafe { ILGetSize(Some(pidl)) } as usize;
    if size < 2 || size > 64 * 1024 {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(pidl.cast::<u8>(), size) };
    Some(slice.to_vec())
}

fn shell_item_name_from_pidl(pidl: *const ITEMIDLIST) -> Option<String> {
    if pidl.is_null() {
        return None;
    }
    let item: IShellItem = unsafe { SHCreateItemFromIDList(pidl).ok()? };
    let raw = unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()? };
    let owned = OwnedCoTaskMemWstr(raw);
    let text = owned.to_string_lossy()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn extract_shell_link_entry(
    link: &IShellLinkW,
    wic: &IWICImagingFactory,
) -> Option<JumpListEntry> {
    let mut path_buf = [0u16; 1024];
    let has_path = unsafe { link.GetPath(&mut path_buf, ptr::null_mut(), 0).is_ok() };
    let mut target_path = if has_path {
        wide_slice_to_string(&path_buf).trim().to_string()
    } else {
        String::new()
    };
    if target_path.is_empty() {
        path_buf.fill(0);
        if unsafe {
            link.GetPath(&mut path_buf, ptr::null_mut(), SLGP_RAWPATH.0 as u32)
                .is_ok()
        } {
            target_path = wide_slice_to_string(&path_buf).trim().to_string();
        }
    }

    let mut args_buf = [0u16; 2048];
    let arguments = if unsafe { link.GetArguments(&mut args_buf).is_ok() } {
        let s = wide_slice_to_string(&args_buf);
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    } else {
        None
    };

    let mut work_buf = [0u16; 1024];
    let working_dir = if unsafe { link.GetWorkingDirectory(&mut work_buf).is_ok() } {
        let s = wide_slice_to_string(&work_buf);
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    } else {
        None
    };

    let show_cmd = unsafe { link.GetShowCmd() }
        .map(|cmd| cmd.0)
        .unwrap_or(SW_SHOWNORMAL.0);

    let pidl_guard = unsafe { link.GetIDList().ok() }.map(OwnedPidl);
    let pidl_ptr = pidl_guard
        .as_ref()
        .map_or(ptr::null(), |p| p.0.cast_const());

    // Title priority: PKEY_Title -> GetDescription -> target filename -> PIDL display name.
    let prop_title = link
        .cast::<IPropertyStore>()
        .ok()
        .and_then(|store| read_property_store_string(&store, &PKEY_Title))
        .map(|t| resolve_indirect_string(&t))
        .filter(|t| !t.trim().is_empty());

    let desc_title = if prop_title.is_none() {
        let mut desc_buf = [0u16; 1024];
        if unsafe { link.GetDescription(&mut desc_buf).is_ok() } {
            let s = wide_slice_to_string(&desc_buf);
            let resolved = resolve_indirect_string(&s);
            let t = resolved.trim();
            (!t.is_empty()).then(|| t.to_string())
        } else {
            None
        }
    } else {
        None
    };

    let title = prop_title
        .or(desc_title)
        .or_else(|| {
            if !target_path.is_empty() {
                Path::new(&target_path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| Some(target_path.clone()))
            } else {
                None
            }
        })
        .or_else(|| shell_item_name_from_pidl(pidl_ptr))?;

    let launch = if !target_path.is_empty() {
        JumpListLaunchTarget::Path {
            target_path: target_path.clone(),
            arguments,
            working_dir,
            show_cmd,
        }
    } else if let Some(pidl_bytes) = copy_pidl_bytes(pidl_ptr) {
        JumpListLaunchTarget::Pidl {
            pidl_bytes,
            show_cmd,
        }
    } else {
        return None;
    };

    // Icon priority: explicit icon location -> target path icon -> PIDL icon.
    let mut icon_buf = [0u16; 1024];
    let mut icon_idx = 0i32;
    let icon = if unsafe { link.GetIconLocation(&mut icon_buf, &mut icon_idx).is_ok() } {
        let loc = wide_slice_to_string(&icon_buf);
        let loc = loc.trim();
        if !loc.is_empty() {
            extract_small_icon_from_location(wic, loc, icon_idx)
        } else {
            None
        }
    } else {
        None
    }
    .or_else(|| {
        if !target_path.is_empty() {
            extract_small_icon_for_path(wic, &target_path)
        } else {
            None
        }
    })
    .or_else(|| extract_small_icon_for_pidl(wic, pidl_ptr));

    Some(JumpListEntry {
        title,
        launch,
        icon,
    })
}

fn read_shell_link_from_stream(
    stream: &IStream,
    wic: &IWICImagingFactory,
) -> Option<Option<JumpListEntry>> {
    let clsid = stream_read_guid(stream)?;
    if clsid != ShellLink {
        debug!(?clsid, "Unexpected CLSID in CustomDestinations stream");
        return None;
    }
    let link: IShellLinkW =
        unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()? };
    let persist: IPersistStream = link.cast().ok()?;
    if unsafe { persist.Load(stream) }.is_err() {
        debug!("IPersistStream::Load failed for Jump List shell link");
        return None;
    }
    if is_shell_link_separator(&link) {
        return Some(None);
    }
    Some(extract_shell_link_entry(&link, wic))
}

#[derive(Default)]
struct ParsedCustomDestinations {
    custom_categories: Vec<JumpListCategory>,
    known_categories: Vec<u32>,
    tasks: Vec<JumpListEntry>,
}

fn parse_custom_destinations_file(
    path: &Path,
    wic: &IWICImagingFactory,
) -> Option<ParsedCustomDestinations> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() as usize > MAX_CUSTOM_DEST_FILE_BYTES {
        debug!(path = %path.display(), size = meta.len(), "Skipping oversized CustomDestinations file");
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let header = parse_custom_destinations_header(&bytes)?;
    let stream = unsafe { SHCreateMemStream(Some(&bytes))? };
    if unsafe { stream.Seek(12, STREAM_SEEK_SET, None) }.is_err() {
        return None;
    }

    let mut parsed = ParsedCustomDestinations::default();
    for cat_idx in 0..header.category_count {
        let Some(cat_type) = stream_read_u32(&stream) else {
            debug!(path = %path.display(), cat_idx, "Truncated CustomDestinations category type");
            break;
        };

        match cat_type {
            0 => {
                let Some(title_chars) = stream_read_u16(&stream) else {
                    debug!(path = %path.display(), cat_idx, "Truncated custom category title len");
                    break;
                };
                if title_chars > MAX_TITLE_CHARS {
                    debug!(path = %path.display(), cat_idx, title_chars, "Invalid custom category title len");
                    break;
                }
                let title_byte_len = (title_chars as usize) * 2;
                let mut title_buf = vec![0u8; title_byte_len];
                if !stream_read_exact(&stream, &mut title_buf) {
                    debug!(path = %path.display(), cat_idx, "Truncated custom category title");
                    break;
                }
                let mut utf16 = Vec::with_capacity(title_chars as usize);
                for chunk in title_buf.chunks_exact(2) {
                    utf16.push(u16::from_le_bytes([chunk[0], chunk[1]]));
                }
                let title = resolve_indirect_string(&String::from_utf16_lossy(&utf16));
                let Some(item_count) = stream_read_u32(&stream) else {
                    break;
                };
                if item_count > MAX_ITEMS_PER_CATEGORY {
                    debug!(path = %path.display(), cat_idx, item_count, "Invalid custom category item count");
                    break;
                }
                let mut items = Vec::new();
                let mut stream_ok = true;
                for _ in 0..item_count {
                    match read_shell_link_from_stream(&stream, wic) {
                        Some(Some(entry)) => items.push(entry),
                        Some(None) => {}
                        None => {
                            stream_ok = false;
                            break;
                        }
                    }
                }
                if !stream_ok {
                    if !items.is_empty() {
                        parsed.custom_categories.push(JumpListCategory { title, items });
                    }
                    break;
                }
                let Some(footer) = stream_read_u32(&stream) else {
                    if !items.is_empty() {
                        parsed.custom_categories.push(JumpListCategory { title, items });
                    }
                    break;
                };
                if footer != CUSTOM_DEST_FOOTER {
                    debug!(path = %path.display(), cat_idx, footer = format_args!("0x{footer:08X}"), "Invalid custom category footer");
                    if !items.is_empty() {
                        parsed.custom_categories.push(JumpListCategory { title, items });
                    }
                    break;
                }
                if !items.is_empty() {
                    parsed.custom_categories.push(JumpListCategory { title, items });
                }
            }
            1 => {
                let Some(known_id) = stream_read_u32(&stream) else {
                    break;
                };
                let Some(footer) = stream_read_u32(&stream) else {
                    break;
                };
                if footer != CUSTOM_DEST_FOOTER {
                    debug!(path = %path.display(), cat_idx, footer = format_args!("0x{footer:08X}"), "Invalid known category footer");
                    break;
                }
                if matches!(known_id, KNOWN_CATEGORY_FREQUENT | KNOWN_CATEGORY_RECENT)
                    && !parsed.known_categories.contains(&known_id)
                {
                    parsed.known_categories.push(known_id);
                }
            }
            2 => {
                let Some(item_count) = stream_read_u32(&stream) else {
                    break;
                };
                if item_count > MAX_ITEMS_PER_CATEGORY {
                    debug!(path = %path.display(), cat_idx, item_count, "Invalid Tasks item count");
                    break;
                }
                let mut tasks = Vec::new();
                let mut stream_ok = true;
                for _ in 0..item_count {
                    match read_shell_link_from_stream(&stream, wic) {
                        Some(Some(entry)) => tasks.push(entry),
                        Some(None) => {}
                        None => {
                            stream_ok = false;
                            break;
                        }
                    }
                }
                if !stream_ok {
                    parsed.tasks.extend(tasks);
                    break;
                }
                let Some(footer) = stream_read_u32(&stream) else {
                    parsed.tasks.extend(tasks);
                    break;
                };
                if footer != CUSTOM_DEST_FOOTER {
                    debug!(path = %path.display(), cat_idx, footer = format_args!("0x{footer:08X}"), "Invalid Tasks footer");
                    parsed.tasks.extend(tasks);
                    break;
                }
                parsed.tasks.extend(tasks);
            }
            other => {
                debug!(path = %path.display(), cat_idx, cat_type = other, "Unknown CustomDestinations category type");
                break;
            }
        }
    }

    Some(parsed)
}

fn is_document_launch_with_app(app_exe: &str, item_path: &str) -> bool {
    let exe_name = Path::new(app_exe)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if exe_name == "explorer.exe" || exe_name == "applicationframehost.exe" {
        return false;
    }
    let p = Path::new(item_path);
    if p.is_dir() {
        return false;
    }
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    !matches!(ext.as_str(), "exe" | "lnk" | "bat" | "cmd" | "com" | "msc")
}

fn read_automatic_via_com(
    app_id: &str,
    list_type: APPDOCLISTTYPE,
    max_items: usize,
    app_exe: Option<&str>,
    wic: &IWICImagingFactory,
) -> Vec<JumpListEntry> {
    if max_items == 0 {
        return Vec::new();
    }
    let Ok(doc_lists) = (unsafe {
        CoCreateInstance::<_, IApplicationDocumentLists>(
            &ApplicationDocumentLists,
            None,
            CLSCTX_INPROC_SERVER,
        )
    }) else {
        return Vec::new();
    };
    let wide_id = to_wide_null(app_id);
    if unsafe { doc_lists.SetAppID(PCWSTR(wide_id.as_ptr())) }.is_err() {
        return Vec::new();
    }
    let Ok(array) = (unsafe { doc_lists.GetList::<IObjectArray>(list_type, max_items as u32) })
    else {
        return Vec::new();
    };
    let Ok(count) = (unsafe { array.GetCount() }) else {
        return Vec::new();
    };

    let mut entries = Vec::new();
    let limit = (count as usize).min(max_items);
    for i in 0..limit {
        if let Ok(link) = unsafe { array.GetAt::<IShellLinkW>(i as u32) } {
            if let Some(entry) = extract_shell_link_entry(&link, wic) {
                entries.push(entry);
            }
            continue;
        }
        let Ok(item) = (unsafe { array.GetAt::<IShellItem>(i as u32) }) else {
            continue;
        };
        let display_name = unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY).ok() }
            .map(OwnedCoTaskMemWstr)
            .and_then(|s| s.to_string_lossy())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let fs_path = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH).ok() }
            .map(OwnedCoTaskMemWstr)
            .and_then(|s| s.to_string_lossy())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let parsing_path = fs_path.clone().or_else(|| {
            unsafe { item.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING).ok() }
                .map(OwnedCoTaskMemWstr)
                .and_then(|s| s.to_string_lossy())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

        let pidl_guard = unsafe { SHGetIDListFromObject(&item).ok() }.map(OwnedPidl);
        let pidl_ptr = pidl_guard
            .as_ref()
            .map_or(ptr::null(), |p| p.0.cast_const());

        let Some(title) = display_name.or_else(|| {
            parsing_path.as_deref().and_then(|p| {
                Path::new(p)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
        }) else {
            continue;
        };

        let launch = if let Some(ref path) = parsing_path {
            if let Some(exe) = app_exe.filter(|e| is_document_launch_with_app(e, path)) {
                JumpListLaunchTarget::Path {
                    target_path: exe.to_string(),
                    arguments: Some(format!("\"{path}\"")),
                    working_dir: None,
                    show_cmd: SW_SHOWNORMAL.0,
                }
            } else {
                JumpListLaunchTarget::Path {
                    target_path: path.clone(),
                    arguments: None,
                    working_dir: None,
                    show_cmd: SW_SHOWNORMAL.0,
                }
            }
        } else if let Some(pidl_bytes) = copy_pidl_bytes(pidl_ptr) {
            JumpListLaunchTarget::Pidl {
                pidl_bytes,
                show_cmd: SW_SHOWNORMAL.0,
            }
        } else {
            continue;
        };

        let icon = parsing_path
            .as_deref()
            .and_then(|p| extract_small_icon_for_path(wic, p))
            .or_else(|| extract_small_icon_for_pidl(wic, pidl_ptr));

        entries.push(JumpListEntry {
            title,
            launch,
            icon,
        });
    }

    entries
}

struct DestListEntryMeta {
    entry_id: u64,
    last_access_ft: u64,
    pin_status: i32,
}

fn read_automatic_via_storage(
    path: &Path,
    max_items: usize,
    wic: &IWICImagingFactory,
) -> Vec<JumpListEntry> {
    if max_items == 0 {
        return Vec::new();
    }
    let wide_path = to_wide_null(&path.to_string_lossy());
    let mut raw_stg: *mut c_void = ptr::null_mut();
    let res = unsafe {
        StgOpenStorageEx(
            PCWSTR(wide_path.as_ptr()),
            STGM_READ | STGM_SHARE_DENY_WRITE,
            STGFMT_STORAGE,
            0,
            None,
            None,
            &IStorage::IID,
            &mut raw_stg,
        )
    };
    if res.is_err() || raw_stg.is_null() {
        debug!(path = %path.display(), "StgOpenStorageEx failed for AutomaticDestinations");
        return Vec::new();
    }
    let storage: IStorage = unsafe { IStorage::from_raw(raw_stg) };

    let dest_name = to_wide_null("DestList");
    // Child streams inside OLE compound files require STGM_SHARE_EXCLUSIVE.
    let Ok(dest_stream) = (unsafe {
        storage.OpenStream(
            PCWSTR(dest_name.as_ptr()),
            None,
            STGM_READ | STGM_SHARE_EXCLUSIVE,
            0,
        )
    }) else {
        return Vec::new();
    };
    let Some(bytes) = stream_read_all(&dest_stream, MAX_DEST_LIST_BYTES) else {
        return Vec::new();
    };
    let Some(header) = parse_dest_list_header(&bytes) else {
        debug!(path = %path.display(), "Invalid DestList header");
        return Vec::new();
    };

    let (entry_header_size, trailing_bytes) = if header.version == 1 {
        (114usize, 0usize)
    } else if header.version >= 3 {
        (130usize, 4usize)
    } else {
        return Vec::new();
    };

    let mut metas = Vec::new();
    let mut off = 32usize;
    for _ in 0..header.entry_count {
        let Some(entry_end_hdr) = off.checked_add(entry_header_size) else {
            break;
        };
        if bytes.len() < entry_end_hdr {
            break;
        }
        let entry_id = u64::from_le_bytes(bytes[off + 88..off + 96].try_into().unwrap_or([0; 8]));
        let last_access_ft =
            u64::from_le_bytes(bytes[off + 100..off + 108].try_into().unwrap_or([0; 8]));
        let pin_status =
            i32::from_le_bytes(bytes[off + 108..off + 112].try_into().unwrap_or([-1; 4].map(|b| b as u8)));
        let len_off = entry_header_size - 2;
        let path_chars =
            u16::from_le_bytes([bytes[off + len_off], bytes[off + len_off + 1]]) as usize;
        let Some(path_bytes) = path_chars.checked_mul(2) else {
            break;
        };
        let Some(next_off) = entry_end_hdr
            .checked_add(path_bytes)
            .and_then(|v| v.checked_add(trailing_bytes))
        else {
            break;
        };
        if next_off > bytes.len() {
            break;
        }
        metas.push(DestListEntryMeta {
            entry_id,
            last_access_ft,
            pin_status,
        });
        off = next_off;
    }

    metas.sort_by(|a, b| {
        let a_pinned = a.pin_status >= 0;
        let b_pinned = b.pin_status >= 0;
        b_pinned
            .cmp(&a_pinned)
            .then_with(|| {
                if a_pinned && b_pinned {
                    a.pin_status.cmp(&b.pin_status)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| b.last_access_ft.cmp(&a.last_access_ft))
    });

    let mut entries = Vec::new();
    for meta in metas {
        if entries.len() >= max_items {
            break;
        }
        let stream_name = to_wide_null(&format!("{:x}", meta.entry_id));
        let Ok(item_stream) = (unsafe {
            storage.OpenStream(
                PCWSTR(stream_name.as_ptr()),
                None,
                STGM_READ | STGM_SHARE_EXCLUSIVE,
                0,
            )
        }) else {
            continue;
        };
        let Ok(link) = (unsafe {
            CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER)
        }) else {
            continue;
        };
        let Ok(persist) = link.cast::<IPersistStream>() else {
            continue;
        };
        if unsafe { persist.Load(&item_stream) }.is_err() {
            continue;
        }
        if is_shell_link_separator(&link) {
            continue;
        }
        if let Some(entry) = extract_shell_link_entry(&link, wic) {
            entries.push(entry);
        }
    }

    entries
}

fn entry_dedup_key(entry: &JumpListEntry) -> String {
    match &entry.launch {
        JumpListLaunchTarget::Path {
            target_path,
            arguments,
            ..
        } => format!(
            "p:{}|{}",
            target_path.trim().to_lowercase(),
            arguments.as_deref().unwrap_or("").trim().to_lowercase()
        ),
        JumpListLaunchTarget::Pidl { pidl_bytes, .. } => {
            format!("id:{}:{:?}", entry.title.to_lowercase(), &pidl_bytes[..pidl_bytes.len().min(32)])
        }
    }
}

fn push_capped_unique(
    out: &mut Vec<JumpListEntry>,
    seen: &mut HashSet<String>,
    items: Vec<JumpListEntry>,
    remaining: &mut usize,
) {
    for item in items {
        if *remaining == 0 {
            break;
        }
        let key = entry_dedup_key(&item);
        if seen.insert(key) {
            out.push(item);
            *remaining -= 1;
        }
    }
}

fn recent_destinations_dirs() -> Option<(PathBuf, PathBuf)> {
    let appdata = known_folder_path(&FOLDERID_RoamingAppData)
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))?;
    let recent = appdata.join("Microsoft").join("Windows").join("Recent");
    Some((
        recent.join("CustomDestinations"),
        recent.join("AutomaticDestinations"),
    ))
}

/// Loads Windows Jump List categories for the given window / executable in Win11 order:
/// 1. Custom categories from `CustomDestinations` (e.g. `Recent Folders`).
/// 2. Known category (`Часто используемые` / `Недавние`) from `AutomaticDestinations`.
/// 3. `Задачи` (`Tasks`) from `CustomDestinations`.
///
/// Gracefully returns an empty `AppJumpList` when the application has no Jump List.
pub fn load_app_jump_list(
    wic: &IWICImagingFactory,
    hwnd_raw: Option<isize>,
    exe_path: Option<&str>,
    launch_command: Option<&str>,
    max_items: usize,
) -> AppJumpList {
    if max_items == 0 {
        return AppJumpList::default();
    }

    let candidates = build_app_id_candidates(hwnd_raw, exe_path, launch_command);
    if candidates.is_empty() {
        return AppJumpList::default();
    }

    let app_exe = launch_command
        .and_then(split_command_line)
        .map(|(p, _)| p)
        .filter(|p| !p.eq_ignore_ascii_case("explorer.exe"))
        .or_else(|| exe_path.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));

    let dirs = recent_destinations_dirs();
    let mut custom_parsed: Option<(String, ParsedCustomDestinations)> = None;
    let mut auto_file: Option<(String, PathBuf)> = None;
    let mut com_matched_app_id: Option<String> = None;

    for cand in &candidates {
        let hash = compute_app_id_crc64(cand);
        if let Some((ref custom_dir, ref auto_dir)) = dirs {
            if custom_parsed.is_none() {
                if let Some(cd_path) =
                    find_destination_file(custom_dir, hash, "customDestinations-ms")
                {
                    if let Some(parsed) = parse_custom_destinations_file(&cd_path, wic) {
                        debug!(app_id = %cand, hash = %format_app_id_hash(hash), path = %cd_path.display(), "Loaded CustomDestinations");
                        custom_parsed = Some((cand.clone(), parsed));
                    }
                }
            }
            if auto_file.is_none() {
                if let Some(ad_path) =
                    find_destination_file(auto_dir, hash, "automaticDestinations-ms")
                {
                    debug!(app_id = %cand, hash = %format_app_id_hash(hash), path = %ad_path.display(), "Found AutomaticDestinations");
                    auto_file = Some((cand.clone(), ad_path));
                }
            }
        }
        if com_matched_app_id.is_none() {
            let probe = read_automatic_via_com(cand, ADLT_FREQUENT, 1, app_exe.as_deref(), wic);
            if !probe.is_empty() {
                com_matched_app_id = Some(cand.clone());
            }
        }
        if custom_parsed.is_some() && (auto_file.is_some() || com_matched_app_id.is_some()) {
            break;
        }
    }

    let mut categories = Vec::new();
    let mut seen = HashSet::new();

    let (custom_categories, known_requests, tasks) = match custom_parsed {
        Some((_, parsed)) => (
            parsed.custom_categories,
            parsed.known_categories,
            parsed.tasks,
        ),
        None => (Vec::new(), Vec::new(), Vec::new()),
    };

    // Reserve budget for Tasks so entries like "New Window" / "Incognito" are never starved.
    let tasks_reserve = tasks.len().min(max_items);
    let mut doc_remaining = max_items.saturating_sub(tasks_reserve);

    let has_custom_cats = !custom_categories.is_empty();
    for cat in custom_categories {
        if doc_remaining == 0 {
            break;
        }
        let mut items = Vec::new();
        push_capped_unique(&mut items, &mut seen, cat.items, &mut doc_remaining);
        if !items.is_empty() {
            categories.push(JumpListCategory {
                title: cat.title,
                items,
            });
        }
    }

    let auto_app_id = com_matched_app_id
        .as_deref()
        .or_else(|| auto_file.as_ref().map(|(id, _)| id.as_str()));
    let auto_path = auto_file.as_ref().map(|(_, p)| p.as_path());

    let fetch_known = |list_type: APPDOCLISTTYPE, limit: usize| -> Vec<JumpListEntry> {
        if limit == 0 {
            return Vec::new();
        }
        if let Some(app_id) = auto_app_id {
            let com_items =
                read_automatic_via_com(app_id, list_type, limit, app_exe.as_deref(), wic);
            if !com_items.is_empty() {
                return com_items;
            }
        }
        if let Some(path) = auto_path {
            return read_automatic_via_storage(path, limit, wic);
        }
        Vec::new()
    };

    if doc_remaining > 0 {
        if !known_requests.is_empty() {
            for known_id in known_requests {
                if doc_remaining == 0 {
                    break;
                }
                let (list_type, title) = if known_id == KNOWN_CATEGORY_RECENT {
                    (ADLT_RECENT, "Недавние")
                } else {
                    (ADLT_FREQUENT, "Часто используемые")
                };
                let fetched = fetch_known(list_type, doc_remaining);
                let mut items = Vec::new();
                push_capped_unique(&mut items, &mut seen, fetched, &mut doc_remaining);
                if !items.is_empty() {
                    categories.push(JumpListCategory {
                        title: title.to_string(),
                        items,
                    });
                }
            }
        } else if !has_custom_cats {
            let freq = fetch_known(ADLT_FREQUENT, doc_remaining);
            let (title, fetched) = if !freq.is_empty() {
                ("Часто используемые", freq)
            } else {
                ("Недавние", fetch_known(ADLT_RECENT, doc_remaining))
            };
            let mut items = Vec::new();
            push_capped_unique(&mut items, &mut seen, fetched, &mut doc_remaining);
            if !items.is_empty() {
                categories.push(JumpListCategory {
                    title: title.to_string(),
                    items,
                });
            }
        }
    }

    if !tasks.is_empty() {
        let mut task_remaining = tasks_reserve.saturating_add(doc_remaining);
        let mut task_items = Vec::new();
        push_capped_unique(&mut task_items, &mut seen, tasks, &mut task_remaining);
        if !task_items.is_empty() {
            categories.push(JumpListCategory {
                title: "Задачи".to_string(),
                items: task_items,
            });
        }
    }

    AppJumpList { categories }
}

/// Launches a selected Jump List target via `ShellExecuteW` (path) or `ShellExecuteExW` (PIDL).
pub fn launch_jump_list_target(target: &JumpListLaunchTarget) {
    match target {
        JumpListLaunchTarget::Path {
            target_path,
            arguments,
            working_dir,
            show_cmd,
        } => {
            let expanded_target = expand_env_vars(target_path);
            let prog_wide = to_wide_null(&expanded_target);
            let args_wide = arguments.as_deref().map(to_wide_null);
            let work_wide = working_dir
                .as_deref()
                .map(expand_env_vars)
                .map(|w| to_wide_null(&w));
            let args_ptr = args_wide
                .as_ref()
                .map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));
            let work_ptr = work_wide
                .as_ref()
                .map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));
            let show = SHOW_WINDOW_CMD(*show_cmd);
            debug!(target = %expanded_target, ?arguments, "Launching Jump List path item");
            unsafe {
                let _ = ShellExecuteW(
                    None,
                    w!("open"),
                    PCWSTR(prog_wide.as_ptr()),
                    args_ptr,
                    work_ptr,
                    show,
                );
            }
        }
        JumpListLaunchTarget::Pidl {
            pidl_bytes,
            show_cmd,
        } => {
            if pidl_bytes.len() < 2 {
                return;
            }
            let mut info = SHELLEXECUTEINFOW {
                cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_IDLIST,
                lpVerb: w!("open"),
                lpIDList: pidl_bytes.as_ptr() as *mut c_void,
                nShow: *show_cmd,
                ..Default::default()
            };
            debug!(pidl_len = pidl_bytes.len(), "Launching Jump List PIDL item");
            unsafe {
                let _ = ShellExecuteExW(&mut info);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc64_known_windows_appid_vectors() {
        let cases = [
            ("Microsoft.Windows.Explorer", "f01b4d95cf55d32a"),
            ("Chrome", "5d696d521de238c3"),
            ("MSEdge", "ccba5a5986c77e43"),
            ("Microsoft.VisualStudioCode", "1ced32d74a95c7bc"),
            (
                "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\notepad.exe",
                "9b9cdc69c1c24e2b",
            ),
            (
                "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App",
                "0a61657a5e5dfbdc",
            ),
            (
                "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App",
                "16f2f0042ddbe0e8",
            ),
        ];
        for (app_id, expected_hex) in cases {
            let hash = compute_app_id_crc64(app_id);
            assert_eq!(
                format_app_id_hash(hash),
                expected_hex,
                "CRC-64 mismatch for {app_id}"
            );
            // Case-insensitivity check.
            assert_eq!(compute_app_id_crc64(&app_id.to_lowercase()), hash);
            assert_eq!(compute_app_id_crc64(&app_id.to_uppercase()), hash);
        }
    }

    #[test]
    fn known_folder_appid_substitution() {
        let folders = vec![
            ("C:\\Program Files".to_string(), GUID_PROGRAM_FILES_X64),
            ("C:\\Program Files".to_string(), GUID_PROGRAM_FILES),
            ("C:\\Program Files (x86)".to_string(), GUID_PROGRAM_FILES_X86),
            ("C:\\Windows\\System32".to_string(), GUID_SYSTEM),
            ("C:\\Windows".to_string(), GUID_WINDOWS),
        ];

        let chrome = substitute_known_folder_paths(
            "C:/Program Files/Google/Chrome/Application/chrome.exe",
            &folders,
        );
        assert_eq!(
            chrome,
            vec![
                "{6D809377-6AF0-444B-8957-A3773F02200E}\\Google\\Chrome\\Application\\chrome.exe",
                "{905E63B6-C1BF-494E-B29C-65B732D3D21A}\\Google\\Chrome\\Application\\chrome.exe",
            ]
        );

        // Must NOT confuse "C:\Program Files (x86)" with "C:\Program Files".
        let x86 = substitute_known_folder_paths("C:\\Program Files (x86)\\App\\app.exe", &folders);
        assert_eq!(
            x86,
            vec!["{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}\\App\\app.exe"]
        );

        // Longest prefix (System32) comes before Windows.
        let notepad = substitute_known_folder_paths("C:\\Windows\\System32\\notepad.exe", &folders);
        assert_eq!(
            notepad,
            vec![
                "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\notepad.exe",
                "{F38BF404-1D43-42F2-9305-67DE0B28FC23}\\System32\\notepad.exe",
            ]
        );

        // Unmatched prefix stays empty.
        assert!(substitute_known_folder_paths("D:\\Portable\\app.exe", &folders).is_empty());
    }

    #[test]
    fn custom_destinations_header_and_category_parsing() {
        // Valid v2 header with 3 categories.
        let mut hdr = Vec::new();
        hdr.extend_from_slice(&2u32.to_le_bytes());
        hdr.extend_from_slice(&3u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            parse_custom_destinations_header(&hdr),
            Some(CustomDestFileHeader {
                version: 2,
                category_count: 3,
                reserved: 0,
            })
        );

        // Truncated and invalid headers must return None safely.
        assert!(parse_custom_destinations_header(&hdr[..11]).is_none());
        let mut bad_ver = hdr.clone();
        bad_ver[0..4].copy_from_slice(&99u32.to_le_bytes());
        assert!(parse_custom_destinations_header(&bad_ver).is_none());
        let mut bad_cnt = hdr;
        bad_cnt[4..8].copy_from_slice(&1000u32.to_le_bytes());
        assert!(parse_custom_destinations_header(&bad_cnt).is_none());

        // Custom category header ("Recent Folders", 10 items).
        let title = "Recent Folders";
        let utf16: Vec<u16> = title.encode_utf16().collect();
        let mut cat = Vec::new();
        cat.extend_from_slice(&0u32.to_le_bytes());
        cat.extend_from_slice(&(utf16.len() as u16).to_le_bytes());
        for u in utf16 {
            cat.extend_from_slice(&u.to_le_bytes());
        }
        cat.extend_from_slice(&10u32.to_le_bytes());
        let (parsed, consumed) =
            parse_custom_category_header(&cat).expect("valid custom category header");
        assert_eq!(consumed, cat.len());
        assert_eq!(
            parsed,
            CustomDestCategoryHeader::Custom {
                title: "Recent Folders".to_string(),
                item_count: 10,
            }
        );
        // Truncated custom category.
        assert!(parse_custom_category_header(&cat[..cat.len() - 1]).is_none());
        assert!(parse_custom_category_header(&cat[..5]).is_none());

        // Oversized title length guard.
        let mut huge_title = Vec::new();
        huge_title.extend_from_slice(&0u32.to_le_bytes());
        huge_title.extend_from_slice(&500u16.to_le_bytes());
        assert!(parse_custom_category_header(&huge_title).is_none());

        // Known category header (KDC_RECENT = 2).
        let mut known = Vec::new();
        known.extend_from_slice(&1u32.to_le_bytes());
        known.extend_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            parse_custom_category_header(&known),
            Some((CustomDestCategoryHeader::Known { known_id: 2 }, 8))
        );
        // Unknown known_id.
        known[4..8].copy_from_slice(&9u32.to_le_bytes());
        assert!(parse_custom_category_header(&known).is_none());

        // Tasks category header.
        let mut tasks = Vec::new();
        tasks.extend_from_slice(&2u32.to_le_bytes());
        tasks.extend_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            parse_custom_category_header(&tasks),
            Some((CustomDestCategoryHeader::Tasks { item_count: 2 }, 8))
        );

        // Footer validation.
        assert!(is_valid_custom_dest_footer(&[0xAB, 0xFB, 0xBF, 0xBA]));
        assert!(!is_valid_custom_dest_footer(&[0xAB, 0xFB, 0xBF]));
        assert!(!is_valid_custom_dest_footer(&[0x00, 0x00, 0x00, 0x00]));
    }

    #[test]
    fn dest_list_header_parsing_and_corruption_safety() {
        let mut v6 = [0u8; 32];
        v6[0..4].copy_from_slice(&6u32.to_le_bytes());
        v6[4..8].copy_from_slice(&12u32.to_le_bytes());
        v6[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            parse_dest_list_header(&v6),
            Some(DestListHeader {
                version: 6,
                entry_count: 12,
                pinned_count: 2,
            })
        );

        let mut v1 = [0u8; 32];
        v1[0..4].copy_from_slice(&1u32.to_le_bytes());
        v1[4..8].copy_from_slice(&5u32.to_le_bytes());
        assert_eq!(
            parse_dest_list_header(&v1),
            Some(DestListHeader {
                version: 1,
                entry_count: 5,
                pinned_count: 0,
            })
        );

        assert!(parse_dest_list_header(&v6[..31]).is_none());

        let mut bad_pin = v6;
        bad_pin[8..12].copy_from_slice(&20u32.to_le_bytes());
        assert!(parse_dest_list_header(&bad_pin).is_none());

        let mut bad_count = v6;
        bad_count[4..8].copy_from_slice(&99999u32.to_le_bytes());
        assert!(parse_dest_list_header(&bad_count).is_none());
    }

    #[test]
    fn expand_env_vars_handles_known_and_unknown() {
        let var_name = "AURABAR_TEST_ENV_VAR_XYZZY";
        let old = std::env::var_os(var_name);
        std::env::set_var(var_name, "C:\\TestDir");
        assert_eq!(
            expand_env_vars("%AURABAR_TEST_ENV_VAR_XYZZY%\\app.exe"),
            "C:\\TestDir\\app.exe"
        );
        assert_eq!(
            expand_env_vars("%DEFINITELY_MISSING_AURABAR_VAR%\\x"),
            "%DEFINITELY_MISSING_AURABAR_VAR%\\x"
        );
        assert_eq!(expand_env_vars("no_vars_here"), "no_vars_here");
        match old {
            Some(v) => std::env::set_var(var_name, v),
            None => std::env::remove_var(var_name),
        }
    }
}

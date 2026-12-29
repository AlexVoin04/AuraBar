//! Pure user-space Shared Memory bridges for reading CPU temperature from HWiNFO64,
//! MSI Afterburner (`MAHMSharedMemory`), and RivaTuner Statistics Server (`RTSSSharedMemoryV2`).
//!
//! Safety guarantees:
//! - Strictly read-only (`FILE_MAP_READ`), no drivers, no WMI, no admin privileges.
//! - Bounds-checked via `VirtualQuery` and capped at `MAX_SHM_BYTES`.
//! - Copies mapped bytes into a reusable `Vec<u8>` snapshot and parses solely with checked
//!   little-endian byte-slice decoding (zero alignment UB, immune to torn cross-process writes).
//! - RAII `Drop` unmaps (`UnmapViewOfFile`) strictly before closing (`CloseHandle`).

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, VirtualQuery, FILE_MAP_READ,
    MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS,
};

use crate::config::MonitorTempSource;
use crate::win32::to_wide_null;

const MAX_SHM_BYTES: usize = 16 * 1024 * 1024;
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(5);

const MIN_VALID_TEMP_C: f32 = 0.0;
const MAX_VALID_TEMP_C: f32 = 125.0;

// HWiNFO64 Shared Memory (`HWiNFO_SENSORS_SHARED_MEM2`).
const HWINFO_SM2_NAMES: [&str; 2] = ["Global\\HWiNFO_SENS_SM2", "Local\\HWiNFO_SENS_SM2"];
const HWINFO_SIGNATURE: u32 = 0x5369_5748; // "HWiS" little-endian
const HWINFO_HEADER_SIZE: usize = 44;
const HWINFO_SENSOR_NAME_ORIG_OFFSET: usize = 8;
const HWINFO_SENSOR_NAME_LEN: usize = 128;
const HWINFO_MIN_SENSOR_ELEM_SIZE: usize = HWINFO_SENSOR_NAME_ORIG_OFFSET + HWINFO_SENSOR_NAME_LEN;
const HWINFO_SENSOR_TYPE_TEMP: u32 = 1;
const HWINFO_MAX_SENSORS: usize = 1024;
const HWINFO_MAX_READINGS: usize = 8192;
const HWINFO_READING_TYPE_OFFSET: usize = 0;
const HWINFO_READING_SENSOR_IDX_OFFSET: usize = 4;
const HWINFO_READING_LABEL_ORIG_OFFSET: usize = 12;
const HWINFO_READING_LABEL_USER_OFFSET: usize = 140;
const HWINFO_READING_LABEL_LEN: usize = 128;
const HWINFO_READING_UNIT_OFFSET: usize = 268;
const HWINFO_READING_UNIT_LEN: usize = 16;
const HWINFO_READING_VALUE_OFFSET: usize = 284;
const HWINFO_MIN_READING_ELEM_SIZE: usize = HWINFO_READING_VALUE_OFFSET + 8; // 292

// MSI Afterburner Shared Memory (`MAHMSharedMemory`).
const MAHM_SM_NAME: &str = "MAHMSharedMemory";
const MAHM_SIGNATURE: u32 = 0x4D41_484D; // 'MAHM' little-endian
const MAHM_MIN_HEADER_SIZE: usize = 24;
const MAHM_MAX_ENTRIES: usize = 4096;
const MAHM_SRC_NAME_OFFSET: usize = 0;
const MAHM_SRC_NAME_LEN: usize = 260;
const MAHM_SRC_UNITS_OFFSET: usize = 260;
const MAHM_SRC_UNITS_LEN: usize = 260;
const MAHM_LOCALIZED_NAME_OFFSET: usize = 520;
const MAHM_LOCALIZED_NAME_LEN: usize = 260;
const MAHM_DATA_OFFSET: usize = 1300;
const MAHM_MIN_ENTRY_SIZE: usize = MAHM_DATA_OFFSET + 4; // 1304
const MAHM_SRC_ID_OFFSET: usize = 1320;
const MAHM_SRC_ID_CPU_TEMP: u32 = 0x80;

// RivaTuner Statistics Server Shared Memory (`RTSSSharedMemoryV2`).
const RTSS_SM_NAME: &str = "RTSSSharedMemoryV2";
const RTSS_SIGNATURE: u32 = 0x5254_5353; // 'RTSS' little-endian
const RTSS_MIN_HEADER_SIZE: usize = 36;
const RTSS_MAX_OSD_SLOTS: usize = 64;
const RTSS_OSD_TEXT_OFFSET: usize = 0;
const RTSS_OSD_TEXT_LEN: usize = 256;
const RTSS_OSDEX_TEXT_OFFSET: usize = 512;
const RTSS_OSDEX_TEXT_LEN: usize = 4096;
const RTSS_MIN_OSD_ENTRY_SIZE: usize = RTSS_OSD_TEXT_LEN;
const RTSS_OSDEX_MIN_ENTRY_SIZE: usize = RTSS_OSDEX_TEXT_OFFSET + RTSS_OSDEX_TEXT_LEN; // 4608

/// Live source status reported for the CPU temperature Shared Memory bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TempBridgeStatus {
    #[default]
    None,
    Hwinfo,
    Afterburner,
    Rtss,
    Disabled,
}

impl TempBridgeStatus {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::None => "нет моста",
            Self::Hwinfo => "HWiNFO64",
            Self::Afterburner => "MSI Afterburner",
            Self::Rtss => "RTSS",
            Self::Disabled => "отключено",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TempBridgeSample {
    pub cpu_temp_c: Option<f32>,
    pub status: TempBridgeStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SingleBridgeProbe {
    pub alive: bool,
    pub cpu_temp_c: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TempBridgeDiagnostics {
    pub configured: MonitorTempSource,
    pub hwinfo: SingleBridgeProbe,
    pub afterburner: SingleBridgeProbe,
    pub rtss: SingleBridgeProbe,
    pub effective: TempBridgeSample,
}

/// RAII wrapper around a read-only `OpenFileMappingW` + `MapViewOfFile` mapping.
///
/// `Drop` always calls `UnmapViewOfFile` strictly before `CloseHandle`.
struct MappedSharedMemory {
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    size: usize,
}

impl MappedSharedMemory {
    fn open_read(name: &str) -> Option<Self> {
        let wide = to_wide_null(name);
        let mapping =
            unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(wide.as_ptr())).ok()? };
        if mapping.is_invalid() {
            return None;
        }
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
        if view.Value.is_null() {
            unsafe {
                let _ = CloseHandle(mapping);
            }
            return None;
        }

        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        let queried = unsafe {
            VirtualQuery(
                Some(view.Value as *const c_void),
                &mut mbi,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if queried < size_of::<MEMORY_BASIC_INFORMATION>() || mbi.RegionSize == 0 {
            unsafe {
                let _ = UnmapViewOfFile(view);
                let _ = CloseHandle(mapping);
            }
            return None;
        }

        let size = mbi.RegionSize.min(MAX_SHM_BYTES);
        Some(Self {
            mapping,
            view,
            size,
        })
    }

    fn copy_into<'a>(&self, max_bytes: usize, out: &'a mut Vec<u8>) -> &'a [u8] {
        let len = self.size.min(max_bytes).min(MAX_SHM_BYTES);
        out.clear();
        if len == 0 {
            return out.as_slice();
        }
        out.resize(len, 0);
        // SAFETY: `self.view.Value` was mapped read-only and verified via `VirtualQuery`
        // to span at least `self.size >= len` bytes. `out` is a distinct heap allocation.
        unsafe {
            ptr::copy_nonoverlapping(self.view.Value.cast::<u8>(), out.as_mut_ptr(), len);
        }
        out.as_slice()
    }
}

impl Drop for MappedSharedMemory {
    fn drop(&mut self) {
        unsafe {
            if !self.view.Value.is_null() {
                let _ = UnmapViewOfFile(self.view);
            }
            if !self.mapping.is_invalid() {
                let _ = CloseHandle(self.mapping);
            }
        }
    }
}

#[inline]
fn read_u32_le(buf: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice = buf.get(offset..end)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_f32_le(buf: &[u8], offset: usize) -> Option<f32> {
    let end = offset.checked_add(4)?;
    let slice = buf.get(offset..end)?;
    Some(f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_f64_le(buf: &[u8], offset: usize) -> Option<f64> {
    let end = offset.checked_add(8)?;
    let slice = buf.get(offset..end)?;
    Some(f64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_c_str(buf: &[u8], offset: usize, max_len: usize) -> Option<String> {
    let end = offset.checked_add(max_len)?;
    let slice = buf.get(offset..end)?;
    let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    Some(String::from_utf8_lossy(&slice[..nul]).trim().to_string())
}

fn normalize_temp_celsius(raw: f64, unit: &str) -> Option<f32> {
    if !raw.is_finite() {
        return None;
    }
    let unit_lower = unit.to_ascii_lowercase();
    let celsius = if unit_lower.contains('f') && !unit_lower.contains('c') {
        (raw - 32.0) * (5.0 / 9.0)
    } else {
        raw
    };
    let val = celsius as f32;
    if !val.is_finite() || !(MIN_VALID_TEMP_C..=MAX_VALID_TEMP_C).contains(&val) {
        return None;
    }
    Some(val)
}

fn contains_any(haystack_lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack_lower.contains(n))
}

fn hwinfo_sensor_is_non_cpu(sensor_name_lower: &str) -> bool {
    contains_any(
        sensor_name_lower,
        &[
            "gpu",
            "nvidia",
            "geforce",
            "radeon",
            "nvme",
            "s.m.a.r.t.",
            "smart",
            "ssd",
            "hdd",
            "drive",
            "dimm",
            "memory",
            "motherboard",
            "chipset",
            "psu",
            "battery",
        ],
    )
}

fn hwinfo_label_rank(label_lower: &str) -> Option<u8> {
    const EXCLUDED: &[&str] = &[
        "gpu",
        "vrm",
        "mos",
        "pch",
        "aux",
        "fan",
        "pump",
        "water",
        "coolant",
        "dimm",
        "ram",
        "ssd",
        "nvme",
        "board",
        "system",
        "ambient",
        "opt",
        "soc",
        "distance to tjmax",
        "tjmax",
        "throttl",
        "limit",
    ];

    if label_lower.is_empty() {
        return None;
    }
    if label_lower == "cpu (tctl/tdie)" || label_lower.contains("tctl/tdie") {
        return Some(0);
    }
    if label_lower == "cpu package" || label_lower.contains("cpu package") {
        return Some(1);
    }
    if label_lower == "core max" || label_lower.contains("core max") {
        return Some(2);
    }
    if contains_any(
        label_lower,
        &["cpu die", "cpu (tdie)", "cpu (tctl)", "cpu ccd"],
    ) {
        return Some(3);
    }
    if contains_any(label_lower, EXCLUDED) {
        return None;
    }
    if matches!(label_lower, "cpu" | "cpu temperature" | "cpu temp") {
        return Some(4);
    }
    if label_lower.starts_with("cpu") {
        return Some(5);
    }
    None
}

/// Returns `true` if `buf` begins with a valid HWiNFO64 Shared Memory signature (`"HWiS"`).
pub fn has_hwinfo_signature(buf: &[u8]) -> bool {
    buf.len() >= HWINFO_HEADER_SIZE && read_u32_le(buf, 0) == Some(HWINFO_SIGNATURE)
}

/// Safely parses the preferred CPU temperature (°C) from a raw `HWiNFO_SENS_SM2` buffer.
pub fn parse_hwinfo_cpu_temp(buf: &[u8]) -> Option<f32> {
    if !has_hwinfo_signature(buf) {
        return None;
    }

    let sensor_offset = read_u32_le(buf, 20)? as usize;
    let sensor_elem_size = read_u32_le(buf, 24)? as usize;
    let sensor_count = (read_u32_le(buf, 28)? as usize).min(HWINFO_MAX_SENSORS);

    let reading_offset = read_u32_le(buf, 32)? as usize;
    let reading_elem_size = read_u32_le(buf, 36)? as usize;
    let reading_count = (read_u32_le(buf, 40)? as usize).min(HWINFO_MAX_READINGS);

    if reading_elem_size < HWINFO_MIN_READING_ELEM_SIZE || reading_count == 0 {
        return None;
    }

    let sensor_name_lower = |idx: u32| -> Option<String> {
        let i = idx as usize;
        if i >= sensor_count || sensor_elem_size < HWINFO_MIN_SENSOR_ELEM_SIZE {
            return None;
        }
        let base = sensor_offset.checked_add(i.checked_mul(sensor_elem_size)?)?;
        let end = base.checked_add(sensor_elem_size)?;
        if end > buf.len() {
            return None;
        }
        read_c_str(buf, base.checked_add(HWINFO_SENSOR_NAME_ORIG_OFFSET)?, HWINFO_SENSOR_NAME_LEN)
            .map(|s| s.to_ascii_lowercase())
    };

    let mut best: Option<(u8, f32)> = None;
    for i in 0..reading_count {
        let Some(base) = i
            .checked_mul(reading_elem_size)
            .and_then(|off| reading_offset.checked_add(off))
        else {
            break;
        };
        let Some(end) = base.checked_add(reading_elem_size) else {
            break;
        };
        if end > buf.len() {
            break;
        }

        let Some(reading_type) = read_u32_le(buf, base + HWINFO_READING_TYPE_OFFSET) else {
            continue;
        };
        if reading_type != HWINFO_SENSOR_TYPE_TEMP {
            continue;
        }

        if let Some(sensor_idx) = read_u32_le(buf, base + HWINFO_READING_SENSOR_IDX_OFFSET) {
            if let Some(sname) = sensor_name_lower(sensor_idx) {
                if hwinfo_sensor_is_non_cpu(&sname) {
                    continue;
                }
            }
        }

        let orig = read_c_str(
            buf,
            base + HWINFO_READING_LABEL_ORIG_OFFSET,
            HWINFO_READING_LABEL_LEN,
        )
        .unwrap_or_default()
        .to_ascii_lowercase();
        let user = read_c_str(
            buf,
            base + HWINFO_READING_LABEL_USER_OFFSET,
            HWINFO_READING_LABEL_LEN,
        )
        .unwrap_or_default()
        .to_ascii_lowercase();

        let rank = hwinfo_label_rank(&orig).or_else(|| hwinfo_label_rank(&user));
        let Some(rank) = rank else {
            continue;
        };

        let unit = read_c_str(buf, base + HWINFO_READING_UNIT_OFFSET, HWINFO_READING_UNIT_LEN)
            .unwrap_or_default();
        let Some(raw_val) = read_f64_le(buf, base + HWINFO_READING_VALUE_OFFSET) else {
            continue;
        };
        let Some(temp_c) = normalize_temp_celsius(raw_val, &unit) else {
            continue;
        };

        if best.is_none_or(|(best_rank, _)| rank < best_rank) {
            best = Some((rank, temp_c));
            if rank == 0 {
                break;
            }
        }
    }

    best.map(|(_, t)| t)
}

/// Returns `true` if `buf` begins with a valid MSI Afterburner signature (`"MAHM"`).
pub fn has_afterburner_signature(buf: &[u8]) -> bool {
    buf.len() >= MAHM_MIN_HEADER_SIZE && read_u32_le(buf, 0) == Some(MAHM_SIGNATURE)
}

fn afterburner_entry_rank(name_lower: &str, localized_lower: &str, src_id: Option<u32>) -> Option<u8> {
    if name_lower == "cpu temperature" || localized_lower == "cpu temperature" {
        return Some(0);
    }
    if name_lower == "cpu1 temperature" || localized_lower == "cpu1 temperature" {
        return Some(1);
    }
    if src_id == Some(MAHM_SRC_ID_CPU_TEMP) {
        return Some(1);
    }
    for candidate in [name_lower, localized_lower] {
        if candidate.contains("cpu")
            && (candidate.contains("temp") || candidate.contains("температур"))
            && !candidate.contains("gpu")
            && !candidate.contains("vrm")
            && !candidate.contains("motherboard")
        {
            return Some(2);
        }
    }
    None
}

/// Safely parses the preferred CPU temperature (°C) from a raw `MAHMSharedMemory` buffer.
pub fn parse_afterburner_cpu_temp(buf: &[u8]) -> Option<f32> {
    if !has_afterburner_signature(buf) {
        return None;
    }

    let header_size = read_u32_le(buf, 8)? as usize;
    let num_entries = (read_u32_le(buf, 12)? as usize).min(MAHM_MAX_ENTRIES);
    let entry_size = read_u32_le(buf, 16)? as usize;

    if header_size < MAHM_MIN_HEADER_SIZE || entry_size < MAHM_MIN_ENTRY_SIZE || num_entries == 0 {
        return None;
    }

    let mut best: Option<(u8, f32)> = None;
    for i in 0..num_entries {
        let Some(base) = i
            .checked_mul(entry_size)
            .and_then(|off| header_size.checked_add(off))
        else {
            break;
        };
        let Some(end) = base.checked_add(entry_size) else {
            break;
        };
        if end > buf.len() {
            break;
        }

        let Some(raw) = read_f32_le(buf, base + MAHM_DATA_OFFSET) else {
            continue;
        };
        if !raw.is_finite() || raw == f32::MAX || raw >= 1e30 {
            continue;
        }

        let name = read_c_str(buf, base + MAHM_SRC_NAME_OFFSET, MAHM_SRC_NAME_LEN)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let localized = read_c_str(
            buf,
            base + MAHM_LOCALIZED_NAME_OFFSET,
            MAHM_LOCALIZED_NAME_LEN,
        )
        .unwrap_or_default()
        .to_ascii_lowercase();
        let src_id = if entry_size >= MAHM_SRC_ID_OFFSET + 4 {
            read_u32_le(buf, base + MAHM_SRC_ID_OFFSET)
        } else {
            None
        };

        let Some(rank) = afterburner_entry_rank(&name, &localized, src_id) else {
            continue;
        };

        let units = read_c_str(buf, base + MAHM_SRC_UNITS_OFFSET, MAHM_SRC_UNITS_LEN)
            .unwrap_or_default();
        let Some(temp_c) = normalize_temp_celsius(raw as f64, &units) else {
            continue;
        };

        if best.is_none_or(|(best_rank, _)| rank < best_rank) {
            best = Some((rank, temp_c));
            if rank == 0 {
                break;
            }
        }
    }

    best.map(|(_, t)| t)
}

fn strip_rtss_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn parse_first_temp_token_c(text: &str) -> Option<f32> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i < bytes.len() && (bytes[i] == b'.' || bytes[i] == b',') {
            let dot = i;
            i += 1;
            if i < bytes.len() && bytes[i].is_ascii_digit() {
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            } else {
                i = dot;
            }
        }
        let num_raw = &text[start..i];
        let rest = text[i..].trim_start();
        let rest_lower = rest.to_ascii_lowercase();

        // Reject explicit non-temperature suffixes immediately.
        let is_temp_suffix = rest.starts_with("°C")
            || rest.starts_with("°c")
            || rest.starts_with("°F")
            || rest.starts_with("°f")
            || rest.starts_with('°')
            || (rest_lower.starts_with('c')
                && rest_lower[1..]
                    .chars()
                    .next()
                    .is_none_or(|ch| !ch.is_ascii_alphabetic()));
        if !is_temp_suffix {
            continue;
        }

        let is_fahrenheit = rest.starts_with("°F") || rest.starts_with("°f");
        let parsed = num_raw.replace(',', ".").parse::<f64>().ok()?;
        let unit = if is_fahrenheit { "F" } else { "C" };
        if let Some(temp_c) = normalize_temp_celsius(parsed, unit) {
            return Some(temp_c);
        }
    }
    None
}

fn parse_rtss_osd_cpu_temp(osd_text: &str) -> Option<f32> {
    let stripped = strip_rtss_tags(osd_text);
    for line in stripped.lines() {
        let lower = line.to_ascii_lowercase();
        if !lower.contains("cpu") || lower.contains("gpu") {
            continue;
        }
        if let Some(pos) = lower.find("cpu") {
            let slice = &line[pos..];
            if let Some(temp) = parse_first_temp_token_c(slice) {
                return Some(temp);
            }
        }
    }
    None
}

/// Safely detects whether `RTSSSharedMemoryV2` is alive and optionally parses a CPU temperature
/// (°C) from active OSD text slots.
pub fn parse_rtss_bridge(buf: &[u8]) -> (bool, Option<f32>) {
    if buf.len() < RTSS_MIN_HEADER_SIZE || read_u32_le(buf, 0) != Some(RTSS_SIGNATURE) {
        return (false, None);
    }

    let Some(osd_entry_size) = read_u32_le(buf, 20).map(|v| v as usize) else {
        return (true, None);
    };
    let Some(osd_arr_offset) = read_u32_le(buf, 24).map(|v| v as usize) else {
        return (true, None);
    };
    let Some(osd_arr_size) = read_u32_le(buf, 28).map(|v| (v as usize).min(RTSS_MAX_OSD_SLOTS))
    else {
        return (true, None);
    };

    if osd_entry_size < RTSS_MIN_OSD_ENTRY_SIZE || osd_arr_size == 0 {
        return (true, None);
    }

    for i in 0..osd_arr_size {
        let Some(base) = i
            .checked_mul(osd_entry_size)
            .and_then(|off| osd_arr_offset.checked_add(off))
        else {
            break;
        };
        let Some(end) = base.checked_add(osd_entry_size) else {
            break;
        };
        if end > buf.len() {
            break;
        }

        let text = if osd_entry_size >= RTSS_OSDEX_MIN_ENTRY_SIZE {
            let ex = read_c_str(buf, base + RTSS_OSDEX_TEXT_OFFSET, RTSS_OSDEX_TEXT_LEN)
                .unwrap_or_default();
            if !ex.is_empty() {
                ex
            } else {
                read_c_str(buf, base + RTSS_OSD_TEXT_OFFSET, RTSS_OSD_TEXT_LEN).unwrap_or_default()
            }
        } else {
            read_c_str(buf, base + RTSS_OSD_TEXT_OFFSET, RTSS_OSD_TEXT_LEN).unwrap_or_default()
        };

        if text.is_empty() {
            continue;
        }
        if let Some(temp) = parse_rtss_osd_cpu_temp(&text) {
            return (true, Some(temp));
        }
    }

    (true, None)
}

fn probe_hwinfo_live(scratch: &mut Vec<u8>) -> SingleBridgeProbe {
    for name in HWINFO_SM2_NAMES {
        if let Some(shm) = MappedSharedMemory::open_read(name) {
            let bytes = shm.copy_into(MAX_SHM_BYTES, scratch);
            if has_hwinfo_signature(bytes) {
                return SingleBridgeProbe {
                    alive: true,
                    cpu_temp_c: parse_hwinfo_cpu_temp(bytes),
                };
            }
        }
    }
    SingleBridgeProbe::default()
}

fn probe_afterburner_live(scratch: &mut Vec<u8>) -> SingleBridgeProbe {
    if let Some(shm) = MappedSharedMemory::open_read(MAHM_SM_NAME) {
        let bytes = shm.copy_into(MAX_SHM_BYTES, scratch);
        if has_afterburner_signature(bytes) {
            return SingleBridgeProbe {
                alive: true,
                cpu_temp_c: parse_afterburner_cpu_temp(bytes),
            };
        }
    }
    SingleBridgeProbe::default()
}

fn probe_rtss_live(scratch: &mut Vec<u8>) -> SingleBridgeProbe {
    if let Some(shm) = MappedSharedMemory::open_read(RTSS_SM_NAME) {
        let bytes = shm.copy_into(MAX_SHM_BYTES, scratch);
        let (alive, cpu_temp_c) = parse_rtss_bridge(bytes);
        return SingleBridgeProbe { alive, cpu_temp_c };
    }
    SingleBridgeProbe::default()
}

#[derive(Default)]
struct NegativeCacheEntry {
    miss_until: Option<Instant>,
}

impl NegativeCacheEntry {
    fn is_suppressed(&self, now: Instant) -> bool {
        self.miss_until.is_some_and(|until| now < until)
    }

    fn record_miss(&mut self, now: Instant) {
        self.miss_until = Some(now + NEGATIVE_CACHE_TTL);
    }

    fn clear(&mut self) {
        self.miss_until = None;
    }
}

/// Stateful Shared Memory CPU temperature bridge reader with reusable snapshot buffer and
/// 5-second negative caching for absent bridges.
#[derive(Default)]
pub struct CpuTempBridge {
    scratch: Vec<u8>,
    hwinfo_cache: NegativeCacheEntry,
    afterburner_cache: NegativeCacheEntry,
    rtss_cache: NegativeCacheEntry,
    last_source: Option<MonitorTempSource>,
}

impl CpuTempBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset_cache(&mut self) {
        self.hwinfo_cache.clear();
        self.afterburner_cache.clear();
        self.rtss_cache.clear();
    }

    fn probe_hwinfo_cached(&mut self, now: Instant) -> SingleBridgeProbe {
        if self.hwinfo_cache.is_suppressed(now) {
            return SingleBridgeProbe::default();
        }
        let probe = probe_hwinfo_live(&mut self.scratch);
        if probe.alive {
            self.hwinfo_cache.clear();
        } else {
            self.hwinfo_cache.record_miss(now);
        }
        probe
    }

    fn probe_afterburner_cached(&mut self, now: Instant) -> SingleBridgeProbe {
        if self.afterburner_cache.is_suppressed(now) {
            return SingleBridgeProbe::default();
        }
        let probe = probe_afterburner_live(&mut self.scratch);
        if probe.alive {
            self.afterburner_cache.clear();
        } else {
            self.afterburner_cache.record_miss(now);
        }
        probe
    }

    fn probe_rtss_cached(&mut self, now: Instant) -> SingleBridgeProbe {
        if self.rtss_cache.is_suppressed(now) {
            return SingleBridgeProbe::default();
        }
        let probe = probe_rtss_live(&mut self.scratch);
        if probe.alive {
            self.rtss_cache.clear();
        } else {
            self.rtss_cache.record_miss(now);
        }
        probe
    }

    pub fn sample(&mut self, source: MonitorTempSource) -> TempBridgeSample {
        if self.last_source != Some(source) {
            self.last_source = Some(source);
            self.reset_cache();
        }

        if source == MonitorTempSource::BuiltinOnly {
            return TempBridgeSample {
                cpu_temp_c: None,
                status: TempBridgeStatus::Disabled,
            };
        }

        let now = Instant::now();
        match source {
            MonitorTempSource::BuiltinOnly => unreachable!(),
            MonitorTempSource::Hwinfo => {
                let p = self.probe_hwinfo_cached(now);
                TempBridgeSample {
                    cpu_temp_c: p.cpu_temp_c,
                    status: if p.alive {
                        TempBridgeStatus::Hwinfo
                    } else {
                        TempBridgeStatus::None
                    },
                }
            }
            MonitorTempSource::Afterburner => {
                let p = self.probe_afterburner_cached(now);
                TempBridgeSample {
                    cpu_temp_c: p.cpu_temp_c,
                    status: if p.alive {
                        TempBridgeStatus::Afterburner
                    } else {
                        TempBridgeStatus::None
                    },
                }
            }
            MonitorTempSource::Rtss => {
                let p = self.probe_rtss_cached(now);
                TempBridgeSample {
                    cpu_temp_c: p.cpu_temp_c,
                    status: if p.alive {
                        TempBridgeStatus::Rtss
                    } else {
                        TempBridgeStatus::None
                    },
                }
            }
            MonitorTempSource::Auto => {
                let hw = self.probe_hwinfo_cached(now);
                if hw.cpu_temp_c.is_some() {
                    return TempBridgeSample {
                        cpu_temp_c: hw.cpu_temp_c,
                        status: TempBridgeStatus::Hwinfo,
                    };
                }
                let ab = self.probe_afterburner_cached(now);
                if ab.cpu_temp_c.is_some() {
                    return TempBridgeSample {
                        cpu_temp_c: ab.cpu_temp_c,
                        status: TempBridgeStatus::Afterburner,
                    };
                }
                let rt = self.probe_rtss_cached(now);
                if rt.cpu_temp_c.is_some() {
                    return TempBridgeSample {
                        cpu_temp_c: rt.cpu_temp_c,
                        status: TempBridgeStatus::Rtss,
                    };
                }

                let status = if hw.alive {
                    TempBridgeStatus::Hwinfo
                } else if ab.alive {
                    TempBridgeStatus::Afterburner
                } else if rt.alive {
                    TempBridgeStatus::Rtss
                } else {
                    TempBridgeStatus::None
                };
                TempBridgeSample {
                    cpu_temp_c: None,
                    status,
                }
            }
        }
    }
}

/// Probes all three Shared Memory CPU temperature bridges once without negative caching.
/// Used strictly by `--check-env` CLI diagnostics.
pub fn probe_all_bridges_for_diagnostics(configured: MonitorTempSource) -> TempBridgeDiagnostics {
    let mut scratch = Vec::new();
    let hwinfo = probe_hwinfo_live(&mut scratch);
    let afterburner = probe_afterburner_live(&mut scratch);
    let rtss = probe_rtss_live(&mut scratch);

    let effective = match configured {
        MonitorTempSource::BuiltinOnly => TempBridgeSample {
            cpu_temp_c: None,
            status: TempBridgeStatus::Disabled,
        },
        MonitorTempSource::Hwinfo => TempBridgeSample {
            cpu_temp_c: hwinfo.cpu_temp_c,
            status: if hwinfo.alive {
                TempBridgeStatus::Hwinfo
            } else {
                TempBridgeStatus::None
            },
        },
        MonitorTempSource::Afterburner => TempBridgeSample {
            cpu_temp_c: afterburner.cpu_temp_c,
            status: if afterburner.alive {
                TempBridgeStatus::Afterburner
            } else {
                TempBridgeStatus::None
            },
        },
        MonitorTempSource::Rtss => TempBridgeSample {
            cpu_temp_c: rtss.cpu_temp_c,
            status: if rtss.alive {
                TempBridgeStatus::Rtss
            } else {
                TempBridgeStatus::None
            },
        },
        MonitorTempSource::Auto => {
            if hwinfo.cpu_temp_c.is_some() {
                TempBridgeSample {
                    cpu_temp_c: hwinfo.cpu_temp_c,
                    status: TempBridgeStatus::Hwinfo,
                }
            } else if afterburner.cpu_temp_c.is_some() {
                TempBridgeSample {
                    cpu_temp_c: afterburner.cpu_temp_c,
                    status: TempBridgeStatus::Afterburner,
                }
            } else if rtss.cpu_temp_c.is_some() {
                TempBridgeSample {
                    cpu_temp_c: rtss.cpu_temp_c,
                    status: TempBridgeStatus::Rtss,
                }
            } else if hwinfo.alive {
                TempBridgeSample {
                    cpu_temp_c: None,
                    status: TempBridgeStatus::Hwinfo,
                }
            } else if afterburner.alive {
                TempBridgeSample {
                    cpu_temp_c: None,
                    status: TempBridgeStatus::Afterburner,
                }
            } else if rtss.alive {
                TempBridgeSample {
                    cpu_temp_c: None,
                    status: TempBridgeStatus::Rtss,
                }
            } else {
                TempBridgeSample {
                    cpu_temp_c: None,
                    status: TempBridgeStatus::None,
                }
            }
        }
    };

    TempBridgeDiagnostics {
        configured,
        hwinfo,
        afterburner,
        rtss,
        effective,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_c_str(buf: &mut [u8], offset: usize, text: &str) {
        let bytes = text.as_bytes();
        let n = bytes.len();
        buf[offset..offset + n].copy_from_slice(bytes);
        buf[offset + n] = 0;
    }

    fn build_hwinfo_buf(sensors: &[&str], readings: &[(u32, u32, &str, &str, &str, f64)]) -> Vec<u8> {
        let sensor_elem_size = 136usize;
        let reading_elem_size = 296usize;
        let sensor_offset = HWINFO_HEADER_SIZE;
        let reading_offset = sensor_offset + sensors.len() * sensor_elem_size;
        let total = reading_offset + readings.len() * reading_elem_size;
        let mut buf = vec![0u8; total];

        buf[0..4].copy_from_slice(&HWINFO_SIGNATURE.to_le_bytes());
        buf[4..8].copy_from_slice(&1u32.to_le_bytes());
        buf[20..24].copy_from_slice(&(sensor_offset as u32).to_le_bytes());
        buf[24..28].copy_from_slice(&(sensor_elem_size as u32).to_le_bytes());
        buf[28..32].copy_from_slice(&(sensors.len() as u32).to_le_bytes());
        buf[32..36].copy_from_slice(&(reading_offset as u32).to_le_bytes());
        buf[36..40].copy_from_slice(&(reading_elem_size as u32).to_le_bytes());
        buf[40..44].copy_from_slice(&(readings.len() as u32).to_le_bytes());

        for (i, sname) in sensors.iter().enumerate() {
            let base = sensor_offset + i * sensor_elem_size;
            write_c_str(&mut buf, base + HWINFO_SENSOR_NAME_ORIG_OFFSET, sname);
        }

        for (i, (rtype, sidx, orig, user, unit, val)) in readings.iter().enumerate() {
            let base = reading_offset + i * reading_elem_size;
            buf[base..base + 4].copy_from_slice(&rtype.to_le_bytes());
            buf[base + 4..base + 8].copy_from_slice(&sidx.to_le_bytes());
            write_c_str(&mut buf, base + HWINFO_READING_LABEL_ORIG_OFFSET, orig);
            write_c_str(&mut buf, base + HWINFO_READING_LABEL_USER_OFFSET, user);
            write_c_str(&mut buf, base + HWINFO_READING_UNIT_OFFSET, unit);
            buf[base + HWINFO_READING_VALUE_OFFSET..base + HWINFO_READING_VALUE_OFFSET + 8]
                .copy_from_slice(&val.to_le_bytes());
        }

        buf
    }

    fn build_mahm_buf(entries: &[(&str, &str, &str, f32, u32)]) -> Vec<u8> {
        let header_size = 32usize;
        let entry_size = 1328usize;
        let mut buf = vec![0u8; header_size + entries.len() * entry_size];

        buf[0..4].copy_from_slice(&MAHM_SIGNATURE.to_le_bytes());
        buf[4..8].copy_from_slice(&0x0002_0000u32.to_le_bytes());
        buf[8..12].copy_from_slice(&(header_size as u32).to_le_bytes());
        buf[12..16].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        buf[16..20].copy_from_slice(&(entry_size as u32).to_le_bytes());

        for (i, (name, units, localized, val, src_id)) in entries.iter().enumerate() {
            let base = header_size + i * entry_size;
            write_c_str(&mut buf, base + MAHM_SRC_NAME_OFFSET, name);
            write_c_str(&mut buf, base + MAHM_SRC_UNITS_OFFSET, units);
            write_c_str(&mut buf, base + MAHM_LOCALIZED_NAME_OFFSET, localized);
            buf[base + MAHM_DATA_OFFSET..base + MAHM_DATA_OFFSET + 4]
                .copy_from_slice(&val.to_le_bytes());
            buf[base + MAHM_SRC_ID_OFFSET..base + MAHM_SRC_ID_OFFSET + 4]
                .copy_from_slice(&src_id.to_le_bytes());
        }

        buf
    }

    fn build_rtss_buf(osd_slots: &[&str]) -> Vec<u8> {
        let osd_offset = 64usize;
        let osd_entry_size = RTSS_OSDEX_MIN_ENTRY_SIZE;
        let mut buf = vec![0u8; osd_offset + osd_slots.len() * osd_entry_size];

        buf[0..4].copy_from_slice(&RTSS_SIGNATURE.to_le_bytes());
        buf[4..8].copy_from_slice(&0x0002_0015u32.to_le_bytes());
        buf[20..24].copy_from_slice(&(osd_entry_size as u32).to_le_bytes());
        buf[24..28].copy_from_slice(&(osd_offset as u32).to_le_bytes());
        buf[28..32].copy_from_slice(&(osd_slots.len() as u32).to_le_bytes());

        for (i, text) in osd_slots.iter().enumerate() {
            let base = osd_offset + i * osd_entry_size;
            write_c_str(&mut buf, base + RTSS_OSDEX_TEXT_OFFSET, text);
        }

        buf
    }

    #[test]
    fn hwinfo_parser_selects_best_cpu_temp_filters_gpu_and_handles_corrupt_buffers() {
        let sensors = [
            "NVIDIA GeForce RTX 4060 Ti",
            "AMD Ryzen 7 7800X3D",
        ];
        let readings = [
            // GPU temp must be ignored even though type == TEMP.
            (HWINFO_SENSOR_TYPE_TEMP, 0, "GPU Temperature", "", "°C", 61.0),
            // Non-temp reading with matching label must be ignored.
            (2, 1, "CPU (Tctl/Tdie)", "", "W", 65.0),
            // Lower priority CPU temp readings.
            (HWINFO_SENSOR_TYPE_TEMP, 1, "Core Max", "", "°C", 70.0),
            (HWINFO_SENSOR_TYPE_TEMP, 1, "CPU Package", "", "°C", 66.5),
            // Highest priority wins over Core Max and CPU Package.
            (HWINFO_SENSOR_TYPE_TEMP, 1, "CPU (Tctl/Tdie)", "", "°C", 54.25),
        ];
        let buf = build_hwinfo_buf(&sensors, &readings);
        assert!(has_hwinfo_signature(&buf));
        let temp = parse_hwinfo_cpu_temp(&buf).expect("expected Tctl/Tdie temp");
        assert!((temp - 54.25).abs() < 0.01);

        // Fahrenheit unit converts cleanly to Celsius (140 F == 60 C).
        let fahr_buf = build_hwinfo_buf(
            &["Intel Core i7"],
            &[(HWINFO_SENSOR_TYPE_TEMP, 0, "CPU Package", "", "°F", 140.0)],
        );
        let c = parse_hwinfo_cpu_temp(&fahr_buf).expect("expected F->C converted temp");
        assert!((c - 60.0).abs() < 0.01);

        // Out-of-range value rejected.
        let bad_temp_buf = build_hwinfo_buf(
            &["CPU"],
            &[(HWINFO_SENSOR_TYPE_TEMP, 0, "CPU", "", "°C", 200.0)],
        );
        assert_eq!(parse_hwinfo_cpu_temp(&bad_temp_buf), None);

        // Truncated, empty, wrong-signature, and overflow-count buffers never panic.
        assert_eq!(parse_hwinfo_cpu_temp(&[]), None);
        assert_eq!(parse_hwinfo_cpu_temp(&buf[..10]), None);
        assert_eq!(parse_hwinfo_cpu_temp(&buf[..buf.len() - 50]), Some(66.5));
        let mut bad_sig = buf.clone();
        bad_sig[0] = b'X';
        assert!(!has_hwinfo_signature(&bad_sig));
        assert_eq!(parse_hwinfo_cpu_temp(&bad_sig), None);

        let mut overflow = buf;
        overflow[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse_hwinfo_cpu_temp(&overflow), None);
    }

    #[test]
    fn mahm_parser_prioritizes_cpu_temp_skips_f32_max_and_rejects_dead_or_truncated() {
        let entries = [
            ("GPU temperature", "°C", "GPU temperature", 59.0, 0x00),
            ("CPU temperature", "°C", "CPU temperature", f32::MAX, MAHM_SRC_ID_CPU_TEMP),
            ("CPU1 temperature", "°C", "CPU1 temperature", 57.5, 0x80),
        ];
        let buf = build_mahm_buf(&entries);
        assert!(has_afterburner_signature(&buf));
        let temp = parse_afterburner_cpu_temp(&buf).expect("should skip f32::MAX and take CPU1");
        assert!((temp - 57.5).abs() < 0.01);

        // Valid primary "CPU temperature" wins over "CPU1 temperature".
        let entries_primary = [
            ("CPU1 temperature", "°C", "CPU1 temperature", 61.0, 0x80),
            ("CPU temperature", "°C", "CPU temperature", 53.0, MAHM_SRC_ID_CPU_TEMP),
        ];
        let buf2 = build_mahm_buf(&entries_primary);
        assert!((parse_afterburner_cpu_temp(&buf2).unwrap() - 53.0).abs() < 0.01);

        // Closed Afterburner marks signature 0xDEAD.
        let mut dead = buf2.clone();
        dead[0..4].copy_from_slice(&0x0000_DEADu32.to_le_bytes());
        assert!(!has_afterburner_signature(&dead));
        assert_eq!(parse_afterburner_cpu_temp(&dead), None);

        // Truncated and overflowing buffers never panic.
        assert_eq!(parse_afterburner_cpu_temp(&[]), None);
        assert_eq!(parse_afterburner_cpu_temp(&buf[..16]), None);
        let mut bad_offset = buf;
        bad_offset[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse_afterburner_cpu_temp(&bad_offset), None);
    }

    #[test]
    fn rtss_parser_detects_alive_bridge_and_extracts_cpu_temp_from_osd() {
        let osd_with_temp =
            "<C0=FF8000>GPU<C> 45 °C 12%\n<C0=00A0FF>CPU<C> 22% 56.5°C 4100 MHz";
        let buf = build_rtss_buf(&[osd_with_temp]);
        let (alive, temp) = parse_rtss_bridge(&buf);
        assert!(alive);
        assert!((temp.expect("expected CPU temp from OSD") - 56.5).abs() < 0.01);

        // OSD showing CPU % and MHz only -> bridge alive, temp None (must not mistake % or MHz!).
        let osd_no_temp = "CPU 24% 4200 MHz 1.25V 45W";
        let buf_no_temp = build_rtss_buf(&[osd_no_temp]);
        assert_eq!(parse_rtss_bridge(&buf_no_temp), (true, None));

        // Truncated / bad signature -> (false, None) without panic.
        assert_eq!(parse_rtss_bridge(&[]), (false, None));
        assert_eq!(parse_rtss_bridge(&buf[..20]), (false, None));
        let mut truncated_entry = buf;
        truncated_entry[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse_rtss_bridge(&truncated_entry), (true, None));
    }

    #[test]
    fn builtin_only_mode_reports_disabled() {
        let mut bridge = CpuTempBridge::new();
        let sample = bridge.sample(MonitorTempSource::BuiltinOnly);
        assert_eq!(sample.cpu_temp_c, None);
        assert_eq!(sample.status, TempBridgeStatus::Disabled);
    }
}

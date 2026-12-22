//! Clock and date provider for AuraBar's right system segment.
//!
//! Uses a single minute-aligned (or second-aligned) `SetTimer` interval so the clock
//! consumes ~0% CPU when idle, and resynchronizes immediately on `WM_TIMECHANGE` or
//! `WM_POWERBROADCAST`.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::Globalization::{
    GetDateFormatEx, GetTimeFormatEx, DATE_LONGDATE, DATE_SHORTDATE, ENUM_DATE_FORMATS_FLAGS,
    TIME_FORMAT_FLAGS, TIME_NOSECONDS,
};
use windows::Win32::System::SystemInformation::GetLocalTime;

/// Minimal time breakdown extracted from `SYSTEMTIME` for pure formatting & timer math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockTimeParts {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
    pub milliseconds: u16,
}

impl From<SYSTEMTIME> for ClockTimeParts {
    fn from(st: SYSTEMTIME) -> Self {
        Self {
            year: st.wYear,
            month: st.wMonth,
            day: st.wDay,
            hour: st.wHour,
            minute: st.wMinute,
            second: st.wSecond,
            milliseconds: st.wMilliseconds,
        }
    }
}

/// Snapshot of formatted clock strings ready for DirectWrite rendering and tooltips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockState {
    pub time_text: String,
    pub date_text: String,
    pub tooltip_text: String,
}

impl Default for ClockState {
    fn default() -> Self {
        Self {
            time_text: "0:00".to_string(),
            date_text: "01.01.2026".to_string(),
            tooltip_text: String::new(),
        }
    }
}

/// Formats local time in Windows 11 compact style (`0:40`, `19:55`, or `19:55:08`).
pub fn format_time_parts(parts: ClockTimeParts, show_seconds: bool) -> String {
    if show_seconds {
        format!("{}:{:02}:{:02}", parts.hour, parts.minute, parts.second)
    } else {
        format!("{}:{:02}", parts.hour, parts.minute)
    }
}

/// Formats local date in numeric `DD.MM.YYYY` style (`22.12.2026`).
pub fn format_date_parts(parts: ClockTimeParts) -> String {
    format!("{:02}.{:02}.{:04}", parts.day, parts.month, parts.year)
}

/// Calculates the exact number of milliseconds remaining until the next minute
/// (or second, when `show_seconds == true`) boundary.
pub fn ms_until_next_clock_tick(parts: ClockTimeParts, show_seconds: bool) -> u32 {
    let ms = (parts.milliseconds.min(999)) as u32;
    if show_seconds {
        1000 - ms
    } else {
        let sec = (parts.second.min(59)) as u32;
        (60 - sec) * 1000 - ms
    }
}

/// Adds a tiny cushion to the exact boundary interval so `SetTimer` jitter never
/// wakes up a few milliseconds before the minute/second actually rolls over.
pub fn clock_timer_interval_ms(parts: ClockTimeParts, show_seconds: bool) -> u32 {
    ms_until_next_clock_tick(parts, show_seconds)
        .saturating_add(25)
        .max(50)
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(s.len());
    for c in first.to_uppercase() {
        out.push(c);
    }
    out.push_str(chars.as_str());
    out
}

fn format_win32_time(st: &SYSTEMTIME, show_seconds: bool) -> Option<String> {
    let flags = if show_seconds {
        TIME_FORMAT_FLAGS(0)
    } else {
        TIME_NOSECONDS
    };
    let mut buf = [0u16; 64];
    let len = unsafe {
        GetTimeFormatEx(
            PCWSTR::null(),
            flags,
            Some(st),
            PCWSTR::null(),
            Some(&mut buf),
        )
    };
    if len <= 1 {
        return None;
    }
    let text = String::from_utf16_lossy(&buf[..(len as usize - 1)]);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn format_win32_date(
    st: &SYSTEMTIME,
    flags: ENUM_DATE_FORMATS_FLAGS,
    pattern: PCWSTR,
) -> Option<String> {
    let mut buf = [0u16; 128];
    let len = unsafe {
        GetDateFormatEx(
            PCWSTR::null(),
            flags,
            Some(st),
            pattern,
            Some(&mut buf),
            PCWSTR::null(),
        )
    };
    if len <= 1 {
        return None;
    }
    let text = String::from_utf16_lossy(&buf[..(len as usize - 1)]);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Reads the current system local time and returns both raw parts and formatted UI strings.
pub fn read_local_clock(show_seconds: bool) -> (ClockTimeParts, ClockState) {
    let st = unsafe { GetLocalTime() };
    let parts = ClockTimeParts::from(st);

    let time_text = format_win32_time(&st, show_seconds)
        .unwrap_or_else(|| format_time_parts(parts, show_seconds));
    let date_text = format_win32_date(&st, DATE_SHORTDATE, PCWSTR::null())
        .unwrap_or_else(|| format_date_parts(parts));

    let long_date = format_win32_date(&st, DATE_LONGDATE, PCWSTR::null())
        .unwrap_or_else(|| date_text.clone());
    let weekday = format_win32_date(&st, ENUM_DATE_FORMATS_FLAGS(0), w!("dddd"));
    let tooltip_text = match weekday {
        Some(day) if !long_date.to_lowercase().contains(&day.to_lowercase()) => {
            format!("{}\n{}", capitalize_first(&long_date), capitalize_first(&day))
        }
        _ => capitalize_first(&long_date),
    };

    (
        parts,
        ClockState {
            time_text,
            date_text,
            tooltip_text,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(y: u16, mo: u16, d: u16, h: u16, mi: u16, s: u16, ms: u16) -> ClockTimeParts {
        ClockTimeParts {
            year: y,
            month: mo,
            day: d,
            hour: h,
            minute: mi,
            second: s,
            milliseconds: ms,
        }
    }

    #[test]
    fn minute_alignment_across_boundaries_and_midnight() {
        assert_eq!(ms_until_next_clock_tick(parts(2026, 12, 22, 19, 55, 0, 0), false), 60_000);
        assert_eq!(ms_until_next_clock_tick(parts(2026, 12, 22, 19, 55, 25, 250), false), 34_750);
        // 23:59 -> 00:00 rollover cases
        assert_eq!(ms_until_next_clock_tick(parts(2026, 12, 22, 23, 59, 0, 0), false), 60_000);
        assert_eq!(ms_until_next_clock_tick(parts(2026, 12, 22, 23, 59, 59, 500), false), 500);
        assert_eq!(ms_until_next_clock_tick(parts(2026, 12, 22, 23, 59, 59, 999), false), 1);
        // Leap second clamped to 59
        assert_eq!(ms_until_next_clock_tick(parts(2026, 12, 31, 23, 59, 60, 100), false), 900);

        assert_eq!(clock_timer_interval_ms(parts(2026, 12, 22, 23, 59, 59, 999), false), 50);
        assert_eq!(clock_timer_interval_ms(parts(2026, 12, 22, 23, 59, 0, 0), false), 60_025);
    }

    #[test]
    fn second_alignment_mode() {
        assert_eq!(ms_until_next_clock_tick(parts(2026, 12, 22, 23, 59, 59, 0), true), 1_000);
        assert_eq!(ms_until_next_clock_tick(parts(2026, 12, 22, 23, 59, 59, 400), true), 600);
        assert_eq!(ms_until_next_clock_tick(parts(2026, 12, 22, 23, 59, 59, 999), true), 1);
        assert_eq!(clock_timer_interval_ms(parts(2026, 12, 22, 0, 0, 0, 995), true), 50);
        assert_eq!(clock_timer_interval_ms(parts(2026, 12, 22, 0, 0, 0, 200), true), 825);
    }

    #[test]
    fn fallback_time_and_date_formatting() {
        let p = parts(2026, 12, 22, 0, 40, 5, 0);
        assert_eq!(format_time_parts(p, false), "0:40");
        assert_eq!(format_time_parts(p, true), "0:40:05");
        assert_eq!(format_date_parts(p), "22.12.2026");

        let p2 = parts(2026, 1, 7, 19, 55, 59, 0);
        assert_eq!(format_time_parts(p2, false), "19:55");
        assert_eq!(format_time_parts(p2, true), "19:55:59");
        assert_eq!(format_date_parts(p2), "07.01.2026");
    }
}

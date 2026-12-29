//! Network throughput sampler via `GetIfTable2` (`iphlpapi.dll`).
//!
//! Sums `InOctets` / `OutOctets` across active physical non-loopback, non-tunnel interfaces
//! and computes bytes/sec using monotonic `Instant::elapsed()`.

use std::ptr::null_mut;
use std::time::Instant;

use windows::Win32::Foundation::NO_ERROR;
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfTable2, IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL, MIB_IF_TABLE2,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;

struct MibIfTableGuard(*mut MIB_IF_TABLE2);

impl Drop for MibIfTableGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Pointer came from a successful `GetIfTable2` call.
            unsafe {
                FreeMibTable(self.0.cast());
            }
        }
    }
}

/// Pure throughput computation from cumulative byte counters and elapsed seconds.
pub fn compute_net_speed_bps(
    prev_rx: u64,
    prev_tx: u64,
    curr_rx: u64,
    curr_tx: u64,
    elapsed_secs: f64,
) -> Option<(u64, u64)> {
    if !elapsed_secs.is_finite() || elapsed_secs <= 0.001 {
        return None;
    }
    let rx_delta = curr_rx.saturating_sub(prev_rx);
    let tx_delta = curr_tx.saturating_sub(prev_tx);
    let rx_bps = (rx_delta as f64 / elapsed_secs).round().max(0.0) as u64;
    let tx_bps = (tx_delta as f64 / elapsed_secs).round().max(0.0) as u64;
    Some((rx_bps, tx_bps))
}

/// Reads cumulative `(rx_bytes, tx_bytes, active_interface_count)` across up physical interfaces.
///
/// Prefers interfaces with `HardwareInterface == 1 && FilterInterface == 0`, falling back to any
/// non-loopback, non-tunnel, non-filter `IfOperStatusUp` interface if no hardware flag matches.
pub fn read_total_octets() -> Option<(u64, u64, usize)> {
    let mut raw_ptr: *mut MIB_IF_TABLE2 = null_mut();
    let rc = unsafe { GetIfTable2(&mut raw_ptr) };
    if rc != NO_ERROR || raw_ptr.is_null() {
        return None;
    }
    let _guard = MibIfTableGuard(raw_ptr);

    let count = unsafe { (*raw_ptr).NumEntries as usize };
    if count == 0 {
        return Some((0, 0, 0));
    }

    let rows = unsafe { std::slice::from_raw_parts((*raw_ptr).Table.as_ptr(), count) };
    let mut hw_rx = 0u64;
    let mut hw_tx = 0u64;
    let mut hw_count = 0usize;

    let mut fallback_rx = 0u64;
    let mut fallback_tx = 0u64;
    let mut fallback_count = 0usize;

    for row in rows {
        if row.OperStatus != IfOperStatusUp {
            continue;
        }
        if row.Type == IF_TYPE_SOFTWARE_LOOPBACK || row.Type == IF_TYPE_TUNNEL {
            continue;
        }
        let flags = row.InterfaceAndOperStatusFlags._bitfield;
        let is_hardware = (flags & 0x01) != 0;
        let is_filter = (flags & 0x02) != 0;
        if is_filter {
            continue;
        }

        if is_hardware {
            hw_rx = hw_rx.saturating_add(row.InOctets);
            hw_tx = hw_tx.saturating_add(row.OutOctets);
            hw_count += 1;
        }
        fallback_rx = fallback_rx.saturating_add(row.InOctets);
        fallback_tx = fallback_tx.saturating_add(row.OutOctets);
        fallback_count += 1;
    }

    if hw_count > 0 {
        Some((hw_rx, hw_tx, hw_count))
    } else {
        Some((fallback_rx, fallback_tx, fallback_count))
    }
}

/// Stateful throughput sampler measuring real byte deltas over `Instant::elapsed()`.
#[derive(Debug, Default)]
pub struct NetSampler {
    prev: Option<(u64, u64, Instant)>,
}

impl NetSampler {
    pub const fn new() -> Self {
        Self { prev: None }
    }

    pub fn clear(&mut self) {
        self.prev = None;
    }

    pub fn reset_baseline(&mut self) {
        if let Some((rx, tx, _)) = read_total_octets() {
            self.prev = Some((rx, tx, Instant::now()));
        } else {
            self.prev = None;
        }
    }

    /// Samples `(rx_bytes_per_sec, tx_bytes_per_sec)`. Returns `None` on first tick (baseline).
    pub fn sample(&mut self) -> Option<(u64, u64)> {
        let now = Instant::now();
        let (rx, tx, _) = read_total_octets()?;
        let result = self.prev.and_then(|(prev_rx, prev_tx, prev_at)| {
            let elapsed = now.saturating_duration_since(prev_at).as_secs_f64();
            compute_net_speed_bps(prev_rx, prev_tx, rx, tx, elapsed)
        });
        self.prev = Some((rx, tx, now));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn net_speed_calculation_handles_normal_zero_elapsed_and_regression() {
        assert_eq!(
            compute_net_speed_bps(1_000, 2_000, 1_001_000, 502_000, 2.0),
            Some((500_000, 250_000))
        );
        assert_eq!(compute_net_speed_bps(100, 100, 200, 200, 0.0), None);
        assert_eq!(compute_net_speed_bps(100, 100, 200, 200, f64::NAN), None);
        assert_eq!(compute_net_speed_bps(500, 500, 100, 200, 1.0), Some((0, 0)));
    }
}

//! Event-driven network connectivity monitor via `INetworkListManager` and
//! `INetworkListManagerEvents` (`IConnectionPoint`), with adapter type classification
//! through `IpHelper` (`GetIfEntry2`) and optional Wi-Fi signal strength via `wlanapi`.

use std::mem::size_of;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;

use tracing::{debug, warn};
use windows::core::{implement, Interface, Result, GUID, IUnknown};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, NO_ERROR, WPARAM};
use windows::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceGuidToLuid, GetIfEntry2, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211,
    MIB_IF_ROW2,
};
use windows::Win32::NetworkManagement::Ndis::{
    IfOperStatusUp, NdisPhysicalMedium802_3, NdisPhysicalMediumNative802_11,
    NdisPhysicalMediumWirelessLan, NET_LUID_LH,
};
use windows::Win32::NetworkManagement::WiFi::{
    wlan_interface_state_connected, wlan_intf_opcode_current_connection, WlanCloseHandle,
    WlanFreeMemory, WlanOpenHandle, WlanQueryInterface, WLAN_CONNECTION_ATTRIBUTES,
};
use windows::Win32::Networking::NetworkListManager::{
    INetworkConnection, INetworkListManager, INetworkListManagerEvents,
    INetworkListManagerEvents_Impl, NetworkListManager, NLM_CONNECTIVITY_IPV4_INTERNET,
    NLM_CONNECTIVITY_IPV6_INTERNET,
};
use windows::Win32::System::Com::{
    CoCreateInstance, IConnectionPoint, IConnectionPointContainer, CLSCTX_ALL,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::win32::{TRAY_EVENT_NETWORK_CHANGED, WM_APP_TRAY_EVENT};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetworkKind {
    #[default]
    Offline,
    Ethernet {
        has_internet: bool,
    },
    WiFi {
        has_internet: bool,
        signal_quality: Option<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkState {
    pub kind: NetworkKind,
    pub network_name: String,
    pub tooltip_text: String,
}

impl Default for NetworkState {
    fn default() -> Self {
        Self {
            kind: NetworkKind::Offline,
            network_name: String::new(),
            tooltip_text: format_network_tooltip(NetworkKind::Offline, ""),
        }
    }
}

/// Pure representation of one enumerated network connection for deterministic ranking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkCandidate {
    pub is_connected: bool,
    pub has_internet: bool,
    pub is_wifi: bool,
    pub is_ethernet: bool,
    pub is_hardware: bool,
    pub name: String,
    pub signal_quality: Option<u8>,
}

/// Selects the primary network state to display in the system tray, ranking hardware
/// Ethernet/Wi-Fi adapters with internet access above Hyper-V switches and VPN tunnels.
pub fn select_best_network_candidate(
    candidates: &[NetworkCandidate],
    fallback_has_internet: bool,
) -> NetworkState {
    let best = candidates
        .iter()
        .filter(|c| c.is_connected || c.has_internet)
        .max_by_key(|c| {
            let is_phys_lan_or_wifi = c.is_hardware && (c.is_ethernet || c.is_wifi);
            (
                u8::from(c.has_internet),
                u8::from(c.is_connected),
                u8::from(is_phys_lan_or_wifi),
                u8::from(c.is_ethernet),
                u8::from(c.is_wifi),
                c.signal_quality.unwrap_or(0),
            )
        });

    let Some(c) = best else {
        let kind = if fallback_has_internet {
            NetworkKind::Ethernet { has_internet: true }
        } else {
            NetworkKind::Offline
        };
        let tooltip_text = format_network_tooltip(kind, "");
        return NetworkState {
            kind,
            network_name: String::new(),
            tooltip_text,
        };
    };

    let has_internet = c.has_internet;
    let kind = if c.is_wifi {
        NetworkKind::WiFi {
            has_internet,
            signal_quality: c.signal_quality,
        }
    } else {
        NetworkKind::Ethernet { has_internet }
    };
    let tooltip_text = format_network_tooltip(kind, &c.name);
    NetworkState {
        kind,
        network_name: c.name.clone(),
        tooltip_text,
    }
}

/// Formats a concise Russian tooltip string matching Windows 11 flyout style.
pub fn format_network_tooltip(kind: NetworkKind, network_name: &str) -> String {
    let name = network_name.trim();
    match kind {
        NetworkKind::Offline => "Нет подключения к сети".to_string(),
        NetworkKind::Ethernet { has_internet } => {
            let status = if has_internet {
                "Доступ к Интернету"
            } else {
                "Без доступа к Интернету"
            };
            if name.is_empty() {
                format!("Ethernet\n{status}")
            } else {
                format!("{name}\n{status}")
            }
        }
        NetworkKind::WiFi {
            has_internet,
            signal_quality,
        } => {
            let status = if has_internet {
                "Доступ к Интернету"
            } else {
                "Без доступа к Интернету"
            };
            let title = if name.is_empty() { "Wi-Fi" } else { name };
            match signal_quality {
                Some(q) => format!("{title} ({q}%)\n{status}"),
                None => format!("{title}\n{status}"),
            }
        }
    }
}

#[implement(INetworkListManagerEvents)]
struct NetworkEventsSink {
    coordinator_hwnd: Arc<AtomicIsize>,
}

impl INetworkListManagerEvents_Impl for NetworkEventsSink_Impl {
    fn ConnectivityChanged(
        &self,
        _newconnectivity: windows::Win32::Networking::NetworkListManager::NLM_CONNECTIVITY,
    ) -> Result<()> {
        let target_raw = self.coordinator_hwnd.load(Ordering::Acquire);
        if target_raw != 0 {
            let target = HWND(target_raw as *mut _);
            unsafe {
                let _ = PostMessageW(
                    Some(target),
                    WM_APP_TRAY_EVENT,
                    WPARAM(TRAY_EVENT_NETWORK_CHANGED),
                    LPARAM(0),
                );
            }
        }
        Ok(())
    }
}

struct WlanHandleGuard(HANDLE);

impl Drop for WlanHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = WlanCloseHandle(self.0, None);
            }
        }
    }
}

struct WlanMemGuard(*mut core::ffi::c_void);

impl Drop for WlanMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WlanFreeMemory(self.0);
            }
        }
    }
}

fn query_wifi_signal_quality(adapter_guid: &GUID) -> Option<u8> {
    let mut negotiated = 0u32;
    let mut client = HANDLE::default();
    let open_res = unsafe { WlanOpenHandle(2, None, &mut negotiated, &mut client) };
    if open_res != NO_ERROR.0 || client.is_invalid() {
        return None;
    }
    let _handle_guard = WlanHandleGuard(client);

    let mut data_size = 0u32;
    let mut data_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let res = unsafe {
        WlanQueryInterface(
            client,
            adapter_guid,
            wlan_intf_opcode_current_connection,
            None,
            &mut data_size,
            &mut data_ptr,
            None,
        )
    };
    if res != NO_ERROR.0 || data_ptr.is_null() {
        return None;
    }
    let _mem_guard = WlanMemGuard(data_ptr);

    if (data_size as usize) < size_of::<WLAN_CONNECTION_ATTRIBUTES>() {
        return None;
    }
    let attrs = unsafe { &*(data_ptr as *const WLAN_CONNECTION_ATTRIBUTES) };
    if attrs.isState != wlan_interface_state_connected {
        return None;
    }
    let q = attrs.wlanAssociationAttributes.wlanSignalQuality.min(100) as u8;
    Some(q)
}

fn classify_adapter(adapter_guid: &GUID) -> (bool, bool, bool) {
    let mut luid = NET_LUID_LH::default();
    if unsafe { ConvertInterfaceGuidToLuid(adapter_guid, &mut luid) } != NO_ERROR {
        return (false, false, false);
    }
    let mut row = MIB_IF_ROW2 {
        InterfaceLuid: luid,
        ..Default::default()
    };
    if unsafe { GetIfEntry2(&mut row) } != NO_ERROR {
        return (false, false, false);
    }
    if row.OperStatus != IfOperStatusUp {
        return (false, false, false);
    }

    // HardwareInterface is bit 0 of InterfaceAndOperStatusFlags in MIB_IF_ROW2.
    let is_hardware = (row.InterfaceAndOperStatusFlags._bitfield & 0x01) != 0;
    let is_wifi = row.Type == IF_TYPE_IEEE80211
        || row.PhysicalMediumType == NdisPhysicalMediumNative802_11
        || row.PhysicalMediumType == NdisPhysicalMediumWirelessLan;
    let is_ethernet = !is_wifi
        && (row.Type == IF_TYPE_ETHERNET_CSMACD
            || row.PhysicalMediumType == NdisPhysicalMedium802_3);
    (is_wifi, is_ethernet, is_hardware)
}

/// RAII wrapper around `INetworkListManager` and its `IConnectionPoint` event subscription.
pub struct NetworkMonitor {
    coordinator_hwnd: Arc<AtomicIsize>,
    manager: Option<INetworkListManager>,
    connection_point: Option<IConnectionPoint>,
    cookie: u32,
    state: NetworkState,
}

impl NetworkMonitor {
    pub fn new(coordinator_hwnd: HWND) -> Self {
        let shared_hwnd = Arc::new(AtomicIsize::new(coordinator_hwnd.0 as isize));
        let mut manager = None;
        let mut connection_point = None;
        let mut cookie = 0u32;

        match unsafe {
            CoCreateInstance::<_, INetworkListManager>(&NetworkListManager, None, CLSCTX_ALL)
        } {
            Ok(nlm) => {
                let sink: INetworkListManagerEvents = NetworkEventsSink {
                    coordinator_hwnd: Arc::clone(&shared_hwnd),
                }
                .into();
                match nlm.cast::<IConnectionPointContainer>() {
                    Ok(container) => {
                        match unsafe {
                            container.FindConnectionPoint(&INetworkListManagerEvents::IID)
                        } {
                            Ok(cp) => match sink.cast::<IUnknown>() {
                                Ok(unk) => match unsafe { cp.Advise(&unk) } {
                                    Ok(c) => {
                                        cookie = c;
                                        connection_point = Some(cp);
                                        debug!(cookie, "Subscribed to INetworkListManagerEvents");
                                    }
                                    Err(err) => {
                                        warn!(error = %err, "IConnectionPoint::Advise failed for NLM")
                                    }
                                },
                                Err(err) => warn!(error = %err, "Failed to cast NLM sink to IUnknown"),
                            },
                            Err(err) => {
                                warn!(error = %err, "FindConnectionPoint(INetworkListManagerEvents) failed")
                            }
                        }
                    }
                    Err(err) => warn!(error = %err, "NLM lacks IConnectionPointContainer"),
                }
                manager = Some(nlm);
            }
            Err(err) => {
                warn!(error = %err, "INetworkListManager unavailable");
            }
        }

        let mut monitor = Self {
            coordinator_hwnd: shared_hwnd,
            manager,
            connection_point,
            cookie,
            state: NetworkState::default(),
        };
        let _ = monitor.refresh();
        monitor
    }

    pub fn state(&self) -> &NetworkState {
        &self.state
    }

    /// Re-evaluates active network connections and adapter types.
    /// Returns `true` if `self.state` changed.
    pub fn refresh(&mut self) -> bool {
        let prev = self.state.clone();
        let Some(manager) = &self.manager else {
            self.state = NetworkState::default();
            return self.state != prev;
        };

        let connectivity_bits = unsafe { manager.GetConnectivity() }.map(|c| c.0).unwrap_or(0);
        let fallback_has_internet = (connectivity_bits
            & (NLM_CONNECTIVITY_IPV4_INTERNET.0 | NLM_CONNECTIVITY_IPV6_INTERNET.0))
            != 0;

        let mut candidates = Vec::new();
        if let Ok(enum_conn) = unsafe { manager.GetNetworkConnections() } {
            loop {
                let mut batch: [Option<INetworkConnection>; 1] = [None];
                let mut fetched = 0u32;
                let hr = unsafe { enum_conn.Next(&mut batch, Some(&mut fetched)) };
                if hr.is_err() || fetched == 0 {
                    break;
                }
                let Some(conn) = batch[0].take() else {
                    break;
                };

                let is_connected = unsafe { conn.IsConnected() }
                    .map(|b| b.0 != 0)
                    .unwrap_or(false);
                let has_internet = unsafe { conn.IsConnectedToInternet() }
                    .map(|b| b.0 != 0)
                    .unwrap_or(false);
                if !is_connected && !has_internet {
                    continue;
                }

                let name = unsafe { conn.GetNetwork() }
                    .ok()
                    .and_then(|net| unsafe { net.GetName().ok() })
                    .map(|bstr| bstr.to_string())
                    .unwrap_or_default();

                let (is_wifi, is_ethernet, is_hardware, signal_quality) =
                    match unsafe { conn.GetAdapterId() } {
                        Ok(guid) => {
                            let (wifi, eth, hw) = classify_adapter(&guid);
                            let sig = if wifi {
                                query_wifi_signal_quality(&guid)
                            } else {
                                None
                            };
                            (wifi, eth, hw, sig)
                        }
                        Err(_) => (false, false, false, None),
                    };

                candidates.push(NetworkCandidate {
                    is_connected,
                    has_internet,
                    is_wifi,
                    is_ethernet,
                    is_hardware,
                    name,
                    signal_quality,
                });
            }
        }

        self.state = select_best_network_candidate(&candidates, fallback_has_internet);
        self.state != prev
    }
}

impl Drop for NetworkMonitor {
    fn drop(&mut self) {
        self.coordinator_hwnd.store(0, Ordering::Release);
        if let Some(cp) = self.connection_point.take() {
            if self.cookie != 0 {
                let cookie = self.cookie;
                self.cookie = 0;
                if let Err(err) = unsafe { cp.Unadvise(cookie) } {
                    warn!(cookie, error = %err, "NLM IConnectionPoint::Unadvise failed");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(
        connected: bool,
        internet: bool,
        wifi: bool,
        eth: bool,
        hw: bool,
        name: &str,
        sig: Option<u8>,
    ) -> NetworkCandidate {
        NetworkCandidate {
            is_connected: connected,
            has_internet: internet,
            is_wifi: wifi,
            is_ethernet: eth,
            is_hardware: hw,
            name: name.to_string(),
            signal_quality: sig,
        }
    }

    #[test]
    fn prefers_hardware_ethernet_over_hyperv_and_vpn() {
        let candidates = vec![
            cand(true, false, false, true, false, "vEthernet (Default Switch)", None),
            cand(true, true, false, false, false, "AmneziaVPN", None),
            cand(true, true, false, true, true, "Сеть", None),
        ];
        let state = select_best_network_candidate(&candidates, true);
        assert_eq!(state.kind, NetworkKind::Ethernet { has_internet: true });
        assert_eq!(state.network_name, "Сеть");
        assert_eq!(state.tooltip_text, "Сеть\nДоступ к Интернету");
    }

    #[test]
    fn prefers_internet_wifi_over_local_only_ethernet() {
        let candidates = vec![
            cand(true, false, false, true, true, "Local LAN", None),
            cand(true, true, true, false, true, "Home5G", Some(82)),
        ];
        let state = select_best_network_candidate(&candidates, true);
        assert_eq!(
            state.kind,
            NetworkKind::WiFi {
                has_internet: true,
                signal_quality: Some(82),
            }
        );
        assert_eq!(state.tooltip_text, "Home5G (82%)\nДоступ к Интернету");
    }

    #[test]
    fn offline_and_no_internet_tooltips() {
        let off = select_best_network_candidate(&[], false);
        assert_eq!(off.kind, NetworkKind::Offline);
        assert_eq!(off.tooltip_text, "Нет подключения к сети");

        let local_only = vec![cand(true, false, true, false, true, "OfficeWiFi", None)];
        let state = select_best_network_candidate(&local_only, false);
        assert_eq!(
            state.kind,
            NetworkKind::WiFi {
                has_internet: false,
                signal_quality: None,
            }
        );
        assert_eq!(state.tooltip_text, "OfficeWiFi\nБез доступа к Интернету");
    }
}

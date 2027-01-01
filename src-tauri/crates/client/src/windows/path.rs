use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use ipnet::Ipv6Net;
use tokio::sync::Notify;
use windows_sys::Win32::Foundation::{HANDLE, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, ConvertInterfaceLuidToAlias, FreeMibTable, GetIpForwardTable2,
    GetIpInterfaceEntry, GetUnicastIpAddressTable, InitializeIpInterfaceEntry,
    NotifyIpInterfaceChange, NotifyRouteChange2, NotifyUnicastIpAddressChange,
    IF_TYPE_SOFTWARE_LOOPBACK, MIB_IPFORWARD_ROW2, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
    MIB_UNICASTIPADDRESS_ROW,
};
use windows_sys::Win32::NetworkManagement::Ndis::{IF_MAX_STRING_SIZE, NET_LUID_LH};
use windows_sys::Win32::Networking::WinSock::{
    IpDadStatePreferred, AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_INET,
};

use crate::network::{get_path, is_tunnel, NetworkPath, NetworkWatcher, Route};

const DEBOUNCE_INTERVAL: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(3);

pub struct ChangeMonitor {
    handles: Vec<HANDLE>,
    changes: Arc<Notify>,
}

unsafe impl Send for ChangeMonitor {}
unsafe impl Sync for ChangeMonitor {}

impl ChangeMonitor {
    pub fn new(changes: Arc<Notify>) -> io::Result<Self> {
        let mut ret = Self {
            handles: Vec::new(),
            changes,
        };
        let ctx = Arc::as_ptr(&ret.changes).cast::<c_void>();

        let mut handle: HANDLE = std::ptr::null_mut();
        check(unsafe {
            NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(on_interface_change),
                ctx,
                false,
                &mut handle,
            )
        })?;
        ret.handles.push(handle);

        let mut handle: HANDLE = std::ptr::null_mut();
        check(unsafe {
            NotifyRouteChange2(AF_UNSPEC, Some(on_route_change), ctx, false, &mut handle)
        })?;
        ret.handles.push(handle);

        let mut handle: HANDLE = std::ptr::null_mut();
        check(unsafe {
            NotifyUnicastIpAddressChange(
                AF_UNSPEC,
                Some(on_address_change),
                ctx,
                false,
                &mut handle,
            )
        })?;
        ret.handles.push(handle);

        Ok(ret)
    }
}

impl Drop for ChangeMonitor {
    fn drop(&mut self) {
        for itm in &self.handles {
            if let Err(err) = check(unsafe { CancelMibChangeNotify2(*itm) }) {
                log::warn!("Could not unsubscribe from the network changes: {err}");
                std::mem::forget(self.changes.clone());
            }
        }
    }
}

unsafe extern "system" fn on_interface_change(
    ctx: *const c_void,
    _row: *const MIB_IPINTERFACE_ROW,
    _typ: MIB_NOTIFICATION_TYPE,
) {
    on_change(ctx);
}

unsafe extern "system" fn on_route_change(
    ctx: *const c_void,
    _row: *const MIB_IPFORWARD_ROW2,
    _typ: MIB_NOTIFICATION_TYPE,
) {
    on_change(ctx);
}

unsafe extern "system" fn on_address_change(
    ctx: *const c_void,
    _row: *const MIB_UNICASTIPADDRESS_ROW,
    _typ: MIB_NOTIFICATION_TYPE,
) {
    on_change(ctx);
}

unsafe fn on_change(ctx: *const c_void) {
    if let Some(changes) = ctx.cast::<Notify>().as_ref() {
        changes.notify_one();
    }
}

pub async fn run_network_monitor(watcher: &NetworkWatcher) {
    let changes = Arc::new(Notify::new());
    let monitor = ChangeMonitor::new(changes.clone());
    if let Err(err) = &monitor {
        log::warn!("Could not subscribe to the network changes: {err}");
    }

    let poll_interval = if monitor.is_ok() {
        POLL_INTERVAL
    } else {
        FALLBACK_POLL_INTERVAL
    };

    loop {
        match tokio::task::spawn_blocking(get_current_path).await {
            Ok(Ok(ret)) => watcher.set(ret.into()),
            Ok(Err(err)) => log::warn!("Could not list the routes: {err}"),
            Err(err) => log::warn!("Could not check the network: {err}"),
        }

        tokio::select! {
            _ = changes.notified() => tokio::time::sleep(DEBOUNCE_INTERVAL).await,
            _ = tokio::time::sleep(poll_interval) => {}
        }
    }
}

struct Interface {
    name: String,
    metric: u32,
    addresses: Vec<String>,
}

type InterfaceKey = (u64, u16);

fn get_current_path() -> io::Result<NetworkPath> {
    Ok(get_path(&get_routes()?))
}

fn get_routes() -> io::Result<Vec<Route>> {
    let mut addresses = get_addresses()?;
    let mut interfaces: HashMap<InterfaceKey, Option<Interface>> = HashMap::new();

    let mut table = std::ptr::null_mut();
    check(unsafe { GetIpForwardTable2(AF_UNSPEC, &mut table) })?;

    unsafe {
        let rows = std::slice::from_raw_parts(
            (&raw const (*table).Table).cast::<MIB_IPFORWARD_ROW2>(),
            (*table).NumEntries as usize,
        );
        let ret = rows
            .iter()
            .filter_map(|row| {
                let key = (
                    row.InterfaceLuid.Value,
                    row.DestinationPrefix.Prefix.si_family,
                );
                let itf = interfaces.entry(key).or_insert_with(|| {
                    get_interface(key, addresses.remove(&key).unwrap_or_default())
                });
                get_route(row, itf.as_ref()?)
            })
            .collect();
        FreeMibTable(table.cast());

        Ok(ret)
    }
}

fn get_addresses() -> io::Result<HashMap<InterfaceKey, Vec<String>>> {
    let mut table = std::ptr::null_mut();
    check(unsafe { GetUnicastIpAddressTable(AF_UNSPEC, &mut table) })?;

    let mut ret: HashMap<InterfaceKey, Vec<String>> = HashMap::new();
    unsafe {
        let rows = std::slice::from_raw_parts(
            (&raw const (*table).Table).cast::<MIB_UNICASTIPADDRESS_ROW>(),
            (*table).NumEntries as usize,
        );
        for row in rows {
            let address = get_address(&row.Address)
                .filter(|itm| row.DadState == IpDadStatePreferred && is_routable(itm));
            if let Some(address) = address {
                ret.entry((row.InterfaceLuid.Value, row.Address.si_family))
                    .or_default()
                    .push(get_address_id(&address));
            }
        }
        FreeMibTable(table.cast());
    }

    for itm in ret.values_mut() {
        itm.sort();
        itm.dedup();
    }

    Ok(ret)
}

fn get_address_id(arg: &IpAddr) -> String {
    match arg {
        IpAddr::V4(arg) => arg.to_string(),
        IpAddr::V6(arg) => Ipv6Net::new_assert(*arg, 64).trunc().to_string(),
    }
}

fn get_interface((luid, family): InterfaceKey, addresses: Vec<String>) -> Option<Interface> {
    if luid >> 48 == u64::from(IF_TYPE_SOFTWARE_LOOPBACK) {
        return None;
    }

    let luid = NET_LUID_LH { Value: luid };
    let name = get_interface_name(&luid)?;
    if is_tunnel(&name) {
        return None;
    }

    let mut row = MIB_IPINTERFACE_ROW::default();
    unsafe { InitializeIpInterfaceEntry(&mut row) };
    row.Family = family;
    row.InterfaceLuid = luid;
    check(unsafe { GetIpInterfaceEntry(&mut row) }).ok()?;
    if !row.Connected {
        return None;
    }

    Some(Interface {
        name,
        metric: row.Metric,
        addresses,
    })
}

fn get_route(row: &MIB_IPFORWARD_ROW2, itf: &Interface) -> Option<Route> {
    let destination = get_address(&row.DestinationPrefix.Prefix)?;
    let is_default = row.DestinationPrefix.PrefixLength == 0;
    if !is_default && !is_routable(&destination) {
        return None;
    }

    Some(Route {
        is_v6: destination.is_ipv6(),
        is_default,
        metric: row.Metric.saturating_add(itf.metric),
        interface_name: itf.name.clone(),
        gateway: get_address(&row.NextHop)
            .map(|itm| get_gateway_id(&itm, row.InterfaceIndex))
            .unwrap_or_default(),
        addresses: itf.addresses.clone(),
    })
}

fn get_gateway_id(arg: &IpAddr, interface_index: u32) -> String {
    match arg {
        IpAddr::V6(arg) if arg.is_unicast_link_local() => format!("{arg}%{interface_index}"),
        arg => arg.to_string(),
    }
}

fn is_routable(arg: &IpAddr) -> bool {
    match arg {
        IpAddr::V4(arg) => {
            !arg.is_loopback()
                && !arg.is_link_local()
                && !arg.is_multicast()
                && !arg.is_broadcast()
                && !arg.is_unspecified()
        }
        IpAddr::V6(arg) => {
            !arg.is_loopback() && !arg.is_unicast_link_local() && !arg.is_multicast()
        }
    }
}

fn get_address(arg: &SOCKADDR_INET) -> Option<IpAddr> {
    unsafe {
        match arg.si_family {
            AF_INET => {
                let ret = arg.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes();
                Some(Ipv4Addr::from(ret).into())
            }
            AF_INET6 => Some(Ipv6Addr::from(arg.Ipv6.sin6_addr.u.Byte).into()),
            _ => None,
        }
    }
}

fn get_interface_name(arg: &NET_LUID_LH) -> Option<String> {
    let mut ret = [0u16; IF_MAX_STRING_SIZE as usize + 1];
    check(unsafe { ConvertInterfaceLuidToAlias(arg, ret.as_mut_ptr(), ret.len()) }).ok()?;

    let len = ret.iter().position(|itm| *itm == 0).unwrap_or(ret.len());
    Some(String::from_utf16_lossy(&ret[..len]))
}

fn check(code: u32) -> io::Result<()> {
    if code == NO_ERROR {
        return Ok(());
    }

    Err(io::Error::from_raw_os_error(code as i32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::NetworkState;

    #[tokio::test]
    async fn test_run_network_monitor() {
        let path = get_current_path().unwrap();
        assert!(!is_tunnel(&path.interface_name));
        if path.is_satisfied {
            assert!(!path.interface_name.is_empty());
            assert!(!path.addresses.is_empty());
        }

        let watcher = NetworkWatcher::new();
        watcher.set(NetworkState {
            is_available: true,
            id: "network-1".to_string(),
        });

        let mut rx = watcher.subscribe();
        rx.borrow_and_update();
        tokio::select! {
            _ = run_network_monitor(&watcher) => {}
            ret = tokio::time::timeout(Duration::from_secs(10), rx.changed()) => {
                ret.unwrap().unwrap();
            }
        }
        assert_eq!(*rx.borrow(), NetworkState::from(path));
    }

    #[tokio::test]
    async fn test_change_monitor() {
        let changes = Arc::new(Notify::new());
        let monitor = ChangeMonitor::new(changes.clone()).unwrap();
        assert_eq!(monitor.handles.len(), 3);

        unsafe {
            on_route_change(Arc::as_ptr(&changes).cast(), std::ptr::null(), 0);
        }
        tokio::time::timeout(Duration::from_secs(10), changes.notified())
            .await
            .unwrap();

        drop(monitor);
        assert_eq!(Arc::strong_count(&changes), 1);
    }

    #[test]
    fn test_get_address_id() {
        for (arg, expected) in [
            ("192.168.1.2", "192.168.1.2"),
            ("2001:db8:1:2:3:4:5:6", "2001:db8:1:2::/64"),
        ] {
            assert_eq!(get_address_id(&arg.parse().unwrap()), expected);
        }

        for (arg, expected) in [
            ("192.168.1.1", "192.168.1.1"),
            ("2001:db8::1", "2001:db8::1"),
            ("fe80::1", "fe80::1%7"),
        ] {
            assert_eq!(get_gateway_id(&arg.parse().unwrap(), 7), expected);
        }
    }

    #[test]
    fn test_is_routable() {
        for (arg, expected) in [
            ("192.168.1.0", true),
            ("169.254.0.0", false),
            ("224.0.0.0", false),
            ("255.255.255.255", false),
            ("127.0.0.1", false),
            ("fd00::", true),
            ("fe80::", false),
            ("ff00::", false),
        ] {
            assert_eq!(is_routable(&arg.parse().unwrap()), expected, "{arg}");
        }
    }
}

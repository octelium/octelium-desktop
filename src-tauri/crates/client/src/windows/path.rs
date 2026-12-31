use std::ffi::c_void;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use windows_sys::Win32::Foundation::{HANDLE, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, ConvertInterfaceLuidToAlias, FreeMibTable, GetIpForwardTable2,
    GetIpInterfaceEntry, InitializeIpInterfaceEntry, NotifyIpInterfaceChange, NotifyRouteChange2,
    IF_TYPE_SOFTWARE_LOOPBACK, MIB_IPFORWARD_ROW2, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
};
use windows_sys::Win32::NetworkManagement::Ndis::{IF_MAX_STRING_SIZE, NET_LUID_LH};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_INET};

use crate::network::{get_path, is_tunnel, NetworkWatcher, Route};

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

        Ok(ret)
    }
}

impl Drop for ChangeMonitor {
    fn drop(&mut self) {
        for itm in &self.handles {
            unsafe { CancelMibChangeNotify2(*itm) };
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
        match get_routes() {
            Ok(ret) => watcher.set(get_path(&ret).into()),
            Err(err) => log::warn!("Could not list the routes: {err}"),
        }

        tokio::select! {
            _ = changes.notified() => tokio::time::sleep(DEBOUNCE_INTERVAL).await,
            _ = tokio::time::sleep(poll_interval) => {}
        }
    }
}

fn get_routes() -> io::Result<Vec<Route>> {
    let mut table = std::ptr::null_mut();
    check(unsafe { GetIpForwardTable2(AF_UNSPEC, &mut table) })?;

    unsafe {
        let rows = std::slice::from_raw_parts(
            (&raw const (*table).Table).cast::<MIB_IPFORWARD_ROW2>(),
            (*table).NumEntries as usize,
        );
        let ret = rows.iter().filter_map(get_route).collect();
        FreeMibTable(table.cast());

        Ok(ret)
    }
}

fn get_route(row: &MIB_IPFORWARD_ROW2) -> Option<Route> {
    let destination = get_address(&row.DestinationPrefix.Prefix)?;
    let is_default = row.DestinationPrefix.PrefixLength == 0;
    if !is_default && !is_routable(&destination) {
        return None;
    }

    let interface_type = unsafe { row.InterfaceLuid.Value } >> 48;
    if interface_type == u64::from(IF_TYPE_SOFTWARE_LOOPBACK) {
        return None;
    }

    let interface_name = get_interface_name(&row.InterfaceLuid)?;
    if is_tunnel(&interface_name) {
        return None;
    }

    let mut itf = MIB_IPINTERFACE_ROW::default();
    unsafe { InitializeIpInterfaceEntry(&mut itf) };
    itf.Family = unsafe { row.DestinationPrefix.Prefix.si_family };
    itf.InterfaceLuid = row.InterfaceLuid;
    check(unsafe { GetIpInterfaceEntry(&mut itf) }).ok()?;
    if !itf.Connected {
        return None;
    }

    Some(Route {
        is_v6: destination.is_ipv6(),
        is_default,
        metric: row.Metric.saturating_add(itf.Metric),
        interface_name,
        gateway: get_address(&row.NextHop)
            .map(|itm| itm.to_string())
            .unwrap_or_default(),
    })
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
        let path = get_path(&get_routes().unwrap());
        assert!(!is_tunnel(&path.interface_name));
        if path.is_satisfied {
            assert!(!path.interface_name.is_empty());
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
        assert_eq!(monitor.handles.len(), 2);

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

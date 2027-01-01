#[cfg(target_os = "linux")]
use std::ffi::CStr;
#[cfg(target_os = "linux")]
use std::io;
#[cfg(any(target_os = "linux", windows))]
use std::net::IpAddr;
#[cfg(target_os = "linux")]
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant, SystemTime};

#[cfg(any(target_os = "linux", windows))]
use ipnet::Ipv6Net;
use tokio::sync::watch;

const RECONNECT_BACKOFF_MIN: Duration = Duration::from_secs(2);
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(120);
const WAKE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const WAKE_THRESHOLD: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkState {
    pub is_available: bool,
    pub id: String,
}

impl Default for NetworkState {
    fn default() -> Self {
        Self {
            is_available: true,
            id: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkPath {
    pub is_satisfied: bool,
    pub interface_name: String,
    pub gateways: Vec<String>,
    pub addresses: Vec<String>,
    pub has_ipv4: bool,
    pub has_ipv6: bool,
}

impl From<NetworkPath> for NetworkState {
    fn from(mut arg: NetworkPath) -> Self {
        if !arg.is_satisfied || (!arg.has_ipv4 && !arg.has_ipv6) {
            return Self {
                is_available: false,
                id: String::new(),
            };
        }

        arg.gateways.sort();

        let mut families = Vec::new();
        if arg.has_ipv4 {
            families.push("v4");
        }
        if arg.has_ipv6 {
            families.push("v6");
        }

        let mut id = format!(
            "{}/{}/{}",
            arg.interface_name,
            arg.gateways.join(","),
            families.join(",")
        );
        if !arg.addresses.is_empty() {
            arg.addresses.sort();
            id = format!("{id}/{}", arg.addresses.join(","));
        }

        Self {
            is_available: true,
            id,
        }
    }
}

pub struct NetworkWatcher {
    tx: watch::Sender<NetworkState>,
}

impl Default for NetworkWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl NetworkWatcher {
    pub fn new() -> Self {
        Self {
            tx: watch::Sender::new(NetworkState::default()),
        }
    }

    pub fn is_available(&self) -> bool {
        self.tx.borrow().is_available
    }

    pub fn set(&self, arg: NetworkState) {
        self.tx.send_if_modified(|itm| {
            if *itm == arg {
                return false;
            }

            log::debug!("The underlying network has changed: {arg:?}");
            *itm = arg;
            true
        });
    }

    pub fn verify(&self) {
        self.tx.send_modify(|_| {});
    }

    pub fn subscribe(&self) -> watch::Receiver<NetworkState> {
        self.tx.subscribe()
    }

    pub async fn wait_reconnect(&self, attempt: u32) {
        let mut rx = self.subscribe();
        let mut is_available = rx.borrow_and_update().is_available;
        let timer = tokio::time::sleep(get_reconnect_backoff(attempt));
        tokio::pin!(timer);

        loop {
            tokio::select! {
                _ = &mut timer, if !timer.is_elapsed() => {}
                ret = rx.changed() => {
                    if ret.is_err() {
                        return;
                    }

                    is_available = rx.borrow_and_update().is_available;
                    if is_available {
                        return;
                    }
                }
            }

            if timer.is_elapsed() && is_available {
                return;
            }
        }
    }

    pub async fn run_wake_monitor(&self) {
        loop {
            let at = Instant::now();
            let wall_at = SystemTime::now();

            tokio::time::sleep(WAKE_CHECK_INTERVAL).await;

            let wall_elapsed = wall_at.elapsed().unwrap_or_default();
            if is_woken_up(at.elapsed(), wall_elapsed) {
                log::debug!("The host has woken up");
                self.verify();
            }
        }
    }
}

fn is_woken_up(elapsed: Duration, wall_elapsed: Duration) -> bool {
    elapsed.max(wall_elapsed) > WAKE_CHECK_INTERVAL + WAKE_THRESHOLD
}

pub fn get_reconnect_backoff(attempt: u32) -> Duration {
    let ret = (RECONNECT_BACKOFF_MIN * (1 << attempt.saturating_sub(1).min(6)))
        .min(RECONNECT_BACKOFF_MAX);
    let jitter_max = (ret / 2).min(RECONNECT_BACKOFF_MAX - ret);

    let jitter = crate::db::get_random_bytes(1)
        .map(|itm| f64::from(itm[0]) / 255.0)
        .unwrap_or_default();

    ret + jitter_max.mul_f64(jitter)
}

#[cfg(target_os = "macos")]
pub use crate::macos::path::run_network_monitor;

#[cfg(windows)]
pub use crate::windows::path::run_network_monitor;

#[cfg(target_os = "linux")]
pub async fn run_network_monitor(watcher: &NetworkWatcher) {
    const POLL_INTERVAL: Duration = Duration::from_secs(3);

    loop {
        match tokio::task::spawn_blocking(get_current_path).await {
            Ok(Ok(ret)) => watcher.set(ret.into()),
            Ok(Err(err)) => log::warn!("Could not list the routes: {err}"),
            Err(err) => log::warn!("Could not check the network: {err}"),
        }

        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[cfg(target_os = "linux")]
fn get_current_path() -> io::Result<NetworkPath> {
    let v4 = std::fs::read_to_string("/proc/net/route")?;
    let v6 = std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default();

    let mut routes = parse_routes(&v4, &v6);
    let addresses = get_addresses()?;
    for itm in &mut routes {
        itm.addresses = addresses
            .iter()
            .filter(|(name, address)| *name == itm.interface_name && address.is_ipv6() == itm.is_v6)
            .map(|(_, address)| get_address_id(address))
            .collect();
        itm.addresses.sort();
        itm.addresses.dedup();
    }

    Ok(get_path(&routes))
}

#[cfg(target_os = "linux")]
fn get_addresses() -> io::Result<Vec<(String, IpAddr)>> {
    let mut addrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut addrs) } != 0 {
        return Err(io::Error::last_os_error());
    }

    let mut ret = Vec::new();
    unsafe {
        let mut cur = addrs;
        while let Some(itm) = cur.as_ref() {
            cur = itm.ifa_next;

            let Some(family) = itm.ifa_addr.as_ref().map(|itm| i32::from(itm.sa_family)) else {
                continue;
            };
            let address: IpAddr = match family {
                libc::AF_INET => {
                    let addr = itm.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned();
                    Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes()).into()
                }
                libc::AF_INET6 => {
                    let addr = itm.ifa_addr.cast::<libc::sockaddr_in6>().read_unaligned();
                    Ipv6Addr::from(addr.sin6_addr.s6_addr).into()
                }
                _ => continue,
            };

            if is_routable(&address) {
                let name = CStr::from_ptr(itm.ifa_name).to_string_lossy().into_owned();
                ret.push((name, address));
            }
        }
        libc::freeifaddrs(addrs);
    }

    Ok(ret)
}

#[cfg(any(target_os = "linux", windows))]
pub(crate) fn get_address_id(arg: &IpAddr) -> String {
    match arg {
        IpAddr::V4(arg) => arg.to_string(),
        IpAddr::V6(arg) => Ipv6Net::new_assert(*arg, 64).trunc().to_string(),
    }
}

#[cfg(any(target_os = "linux", windows))]
pub(crate) fn is_routable(arg: &IpAddr) -> bool {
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

#[cfg(any(target_os = "linux", windows, test))]
#[derive(Debug, Clone)]
pub(crate) struct Route {
    pub is_v6: bool,
    pub is_default: bool,
    pub metric: u32,
    pub interface_name: String,
    pub gateway: String,
    pub addresses: Vec<String>,
}

#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn is_tunnel(interface_name: &str) -> bool {
    interface_name.starts_with("octelium")
}

#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn get_path(routes: &[Route]) -> NetworkPath {
    let get_default_route = |is_v6: bool| {
        routes
            .iter()
            .filter(|itm| itm.is_default && itm.is_v6 == is_v6)
            .min_by_key(|itm| itm.metric)
    };
    let get_local_route = |is_v6: bool| {
        routes
            .iter()
            .filter(|itm| itm.is_v6 == is_v6 && !is_tunnel(&itm.interface_name))
            .min_by_key(|itm| (itm.metric, itm.interface_name.as_str()))
    };

    let mut ret = NetworkPath::default();

    if let Some(itm) = get_default_route(false) {
        ret.has_ipv4 = true;
        ret.interface_name = itm.interface_name.clone();
        ret.gateways.push(itm.gateway.clone());
        ret.addresses.extend(itm.addresses.iter().cloned());
    }

    if let Some(itm) = get_default_route(true) {
        ret.has_ipv6 = true;
        if ret.interface_name.is_empty() {
            ret.interface_name = itm.interface_name.clone();
        } else if ret.interface_name != itm.interface_name {
            ret.interface_name = format!("{},{}", ret.interface_name, itm.interface_name);
        }
        ret.gateways.push(itm.gateway.clone());
        ret.addresses.extend(itm.addresses.iter().cloned());
    }

    if !ret.has_ipv4 && !ret.has_ipv6 {
        if let Some(itm) = get_local_route(false).or_else(|| get_local_route(true)) {
            ret.has_ipv4 = !itm.is_v6;
            ret.has_ipv6 = itm.is_v6;
            ret.interface_name = itm.interface_name.clone();
            ret.addresses = itm.addresses.clone();
        }
    }

    ret.is_satisfied = ret.has_ipv4 || ret.has_ipv6;
    ret
}

#[cfg(any(target_os = "linux", test))]
fn parse_routes(v4: &str, v6: &str) -> Vec<Route> {
    const RTF_UP: u32 = 0x1;
    const RTF_REJECT: u32 = 0x200;

    let is_usable = |flags: &str| {
        u32::from_str_radix(flags, 16).is_ok_and(|itm| itm & RTF_UP != 0 && itm & RTF_REJECT == 0)
    };
    let is_local_v6 = |destination: &str| {
        ["fe8", "fe9", "fea", "feb", "ff"]
            .iter()
            .any(|itm| destination.starts_with(itm))
    };

    let v4 = v4
        .lines()
        .skip(1)
        .map(|itm| itm.split_whitespace().collect::<Vec<_>>())
        .filter(|itm| itm.len() >= 8 && itm[0] != "lo" && is_usable(itm[3]))
        .map(|itm| Route {
            is_v6: false,
            is_default: itm[1] == "00000000" && itm[7] == "00000000",
            metric: itm[6].parse().unwrap_or(u32::MAX),
            interface_name: itm[0].to_string(),
            gateway: itm[2].to_string(),
            addresses: Vec::new(),
        });

    let v6 = v6
        .lines()
        .map(|itm| itm.split_whitespace().collect::<Vec<_>>())
        .filter(|itm| {
            itm.len() >= 10 && itm[9] != "lo" && is_usable(itm[8]) && !is_local_v6(itm[0])
        })
        .map(|itm| Route {
            is_v6: true,
            is_default: itm[1] == "00" && itm[0].chars().all(|c| c == '0'),
            metric: u32::from_str_radix(itm[5], 16).unwrap_or(u32::MAX),
            interface_name: itm[9].to_string(),
            gateway: itm[4].to_string(),
            addresses: Vec::new(),
        });

    v4.chain(v6).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn test_network_state() {
        let path = NetworkPath {
            is_satisfied: true,
            interface_name: "en0".to_string(),
            gateways: vec!["fe80::1".to_string(), "192.168.1.1".to_string()],
            has_ipv4: true,
            has_ipv6: true,
            ..Default::default()
        };

        assert_eq!(
            NetworkState::from(path.clone()),
            NetworkState {
                is_available: true,
                id: "en0/192.168.1.1,fe80::1/v4,v6".to_string(),
            }
        );
        assert_eq!(
            NetworkState::from(NetworkPath {
                addresses: vec!["fd00::/64".to_string(), "192.168.1.2".to_string()],
                ..path.clone()
            })
            .id,
            "en0/192.168.1.1,fe80::1/v4,v6/192.168.1.2,fd00::/64"
        );

        for path in [
            NetworkPath {
                is_satisfied: false,
                ..path.clone()
            },
            NetworkPath {
                has_ipv4: false,
                has_ipv6: false,
                ..path
            },
        ] {
            assert!(!NetworkState::from(path).is_available);
        }
    }

    #[test]
    fn test_get_reconnect_backoff() {
        for (attempt, min, max) in [
            (0, 2, 3),
            (1, 2, 3),
            (2, 4, 6),
            (3, 8, 12),
            (6, 64, 96),
            (7, 120, 120),
            (100, 120, 120),
        ] {
            for _ in 0..20 {
                let ret = get_reconnect_backoff(attempt);
                assert!(ret >= Duration::from_secs(min), "{attempt}: {ret:?}");
                assert!(ret <= Duration::from_secs(max), "{attempt}: {ret:?}");
            }
        }
    }

    #[test]
    fn test_is_woken_up() {
        let secs = Duration::from_secs;

        assert!(!is_woken_up(secs(5), secs(5)));
        assert!(!is_woken_up(secs(6), secs(20)));
        assert!(is_woken_up(secs(5), secs(600)));
        assert!(is_woken_up(secs(600), secs(5)));
    }

    #[tokio::test(start_paused = true)]
    async fn test_wait_reconnect() {
        let watcher = Arc::new(NetworkWatcher::new());

        {
            let at = tokio::time::Instant::now();
            watcher.wait_reconnect(1).await;
            assert!(at.elapsed() >= RECONNECT_BACKOFF_MIN);
        }

        let wait = |attempt| {
            let watcher = watcher.clone();
            tokio::spawn(async move { watcher.wait_reconnect(attempt).await })
        };

        {
            let task = wait(7);
            tokio::time::sleep(Duration::from_secs(1)).await;
            watcher.set(NetworkState::default());
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(!task.is_finished());

            watcher.verify();
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(task.is_finished());
        }

        {
            let task = wait(7);
            tokio::time::sleep(Duration::from_secs(1)).await;
            watcher.set(NetworkState {
                is_available: true,
                id: "network-2".to_string(),
            });
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(task.is_finished());
        }

        {
            watcher.set(NetworkState {
                is_available: false,
                id: String::new(),
            });
            assert!(!watcher.is_available());

            let task = wait(1);
            tokio::time::sleep(Duration::from_secs(300)).await;
            watcher.verify();
            tokio::time::sleep(Duration::from_secs(300)).await;
            assert!(!task.is_finished());

            watcher.set(NetworkState::default());
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(task.is_finished());
        }
    }

    #[test]
    fn test_get_path() {
        let get_route = |is_v6, is_default, metric, interface_name: &str, gateway: &str| Route {
            is_v6,
            is_default,
            metric,
            interface_name: interface_name.to_string(),
            gateway: gateway.to_string(),
            addresses: vec![format!(
                "{interface_name}-{}",
                if is_v6 { "v6" } else { "v4" }
            )],
        };

        let routes = [
            get_route(false, true, 50, "Wi-Fi", "192.168.1.1"),
            get_route(false, true, 25, "Ethernet", "10.0.0.1"),
            get_route(false, false, 1, "Ethernet 2", "0.0.0.0"),
            get_route(true, true, 25, "Ethernet", "fe80::1"),
        ];

        assert_eq!(
            get_path(&routes),
            NetworkPath {
                is_satisfied: true,
                interface_name: "Ethernet".to_string(),
                gateways: vec!["10.0.0.1".to_string(), "fe80::1".to_string()],
                addresses: vec!["Ethernet-v4".to_string(), "Ethernet-v6".to_string()],
                has_ipv4: true,
                has_ipv6: true,
            }
        );

        assert_eq!(
            get_path(&[
                get_route(false, true, 25, "Ethernet", "10.0.0.1"),
                get_route(true, true, 25, "Wi-Fi", "fe80::1"),
            ])
            .interface_name,
            "Ethernet,Wi-Fi"
        );

        assert_eq!(
            get_path(&routes[2..3]),
            NetworkPath {
                is_satisfied: true,
                interface_name: "Ethernet 2".to_string(),
                addresses: vec!["Ethernet 2-v4".to_string()],
                has_ipv4: true,
                ..Default::default()
            }
        );

        assert_eq!(
            get_path(&[
                get_route(false, false, 1, "octelium-abcdef", "0.0.0.0"),
                get_route(true, false, 1, "Ethernet", "::"),
            ]),
            NetworkPath {
                is_satisfied: true,
                interface_name: "Ethernet".to_string(),
                addresses: vec!["Ethernet-v6".to_string()],
                has_ipv6: true,
                ..Default::default()
            }
        );
        assert_eq!(
            get_path(&[
                get_route(false, false, 1, "octelium-abcdef", "0.0.0.0"),
                get_route(true, false, 1, "octelium-abcdef", "::"),
            ]),
            NetworkPath::default()
        );
        assert_eq!(get_path(&[]), NetworkPath::default());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_get_addresses() {
        let addresses = get_addresses().unwrap();
        assert!(addresses.iter().all(|itm| !itm.1.is_loopback()));
        get_current_path().unwrap();
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn test_get_address_id() {
        for (arg, expected) in [
            ("192.168.1.2", "192.168.1.2"),
            ("2001:db8:1:2:3:4:5:6", "2001:db8:1:2::/64"),
        ] {
            assert_eq!(get_address_id(&arg.parse().unwrap()), expected);
        }
    }

    #[cfg(any(target_os = "linux", windows))]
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

    #[test]
    fn test_parse_routes() {
        let parse_routes = |v4: &str, v6: &str| get_path(&parse_routes(v4, v6));

        let v4 =
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
            wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
            eth0\t00000000\t0102A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
            eth0\t0002A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
        let v6 = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000064 00000001 00000000 00000003 eth0\n\
            00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200 lo\n";

        assert_eq!(
            parse_routes(v4, v6),
            NetworkPath {
                is_satisfied: true,
                interface_name: "eth0".to_string(),
                gateways: vec![
                    "0102A8C0".to_string(),
                    "fe800000000000000000000000000001".to_string()
                ],
                has_ipv4: true,
                has_ipv6: true,
                ..Default::default()
            }
        );

        let ret = parse_routes("", v6);
        assert!(ret.is_satisfied && ret.has_ipv6 && !ret.has_ipv4);
        assert_eq!(ret.interface_name, "eth0");

        let v4 =
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
            octelium-abcdef\t0000640A\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n";
        assert_eq!(parse_routes(v4, ""), NetworkPath::default());

        let v4 = format!("{v4}eth0\t0002A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n");
        let ret = parse_routes(&v4, "");
        assert!(ret.is_satisfied && ret.has_ipv4);
        assert_eq!(ret.interface_name, "eth0");

        let v6 = "fe800000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 eth0\n\
            ff000000000000000000000000000000 08 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 eth0\n";
        assert_eq!(parse_routes("", v6), NetworkPath::default());

        let v6 = format!("{v6}fd000000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 eth0\n");
        let ret = parse_routes("", &v6);
        assert!(ret.is_satisfied && ret.has_ipv6 && !ret.has_ipv4);
        assert_eq!(ret.interface_name, "eth0");

        assert_eq!(parse_routes("", ""), NetworkPath::default());
    }
}

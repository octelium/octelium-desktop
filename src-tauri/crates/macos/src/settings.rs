use std::net::Ipv4Addr;

use objc2::rc::Retained;
use objc2::AnyThread;
use objc2_foundation::{NSArray, NSNumber, NSString};
use objc2_network_extension::{
    NEDNSSettings, NEIPv4Route, NEIPv4Settings, NEIPv6Route, NEIPv6Settings,
    NEPacketTunnelNetworkSettings,
};
use octelium_client::spec::TunnelSpec;

const TUNNEL_REMOTE_ADDRESS: &str = "127.0.0.1";

type Prefix<T> = (T, u8);

pub fn get_network_settings(spec: &TunnelSpec) -> Retained<NEPacketTunnelNetworkSettings> {
    unsafe {
        let ret = NEPacketTunnelNetworkSettings::initWithTunnelRemoteAddress(
            NEPacketTunnelNetworkSettings::alloc(),
            &NSString::from_str(TUNNEL_REMOTE_ADDRESS),
        );

        if let Some(itm) = get_ipv4_settings(spec) {
            ret.setIPv4Settings(Some(&itm));
        }
        if let Some(itm) = get_ipv6_settings(spec) {
            ret.setIPv6Settings(Some(&itm));
        }
        if let Some(itm) = get_dns_settings(spec) {
            ret.setDNSSettings(Some(&itm));
        }
        if spec.mtu > 0 {
            ret.setMTU(Some(&NSNumber::new_u32(spec.mtu)));
        }

        ret
    }
}

unsafe fn get_ipv4_settings(spec: &TunnelSpec) -> Option<Retained<NEIPv4Settings>> {
    let addresses = get_ipv4_prefixes(&spec.addresses);
    if addresses.is_empty() {
        return None;
    }

    let ret = NEIPv4Settings::initWithAddresses_subnetMasks(
        NEIPv4Settings::alloc(),
        &get_strings(addresses.iter().map(|itm| itm.0)),
        &get_strings(addresses.iter().map(|itm| get_subnet_mask(itm.1))),
    );

    let routes: Vec<_> = get_ipv4_prefixes(&spec.routes)
        .into_iter()
        .map(|itm| {
            NEIPv4Route::initWithDestinationAddress_subnetMask(
                NEIPv4Route::alloc(),
                &NSString::from_str(&itm.0.to_string()),
                &NSString::from_str(&get_subnet_mask(itm.1).to_string()),
            )
        })
        .collect();
    ret.setIncludedRoutes(Some(&NSArray::from_retained_slice(&routes)));
    ret.setExcludedRoutes(Some(&NSArray::new()));

    Some(ret)
}

unsafe fn get_ipv6_settings(spec: &TunnelSpec) -> Option<Retained<NEIPv6Settings>> {
    let addresses = get_ipv6_prefixes(&spec.addresses);
    if addresses.is_empty() {
        return None;
    }

    let prefix_lens: Vec<_> = addresses
        .iter()
        .map(|itm| NSNumber::new_u8(itm.1))
        .collect();
    let ret = NEIPv6Settings::initWithAddresses_networkPrefixLengths(
        NEIPv6Settings::alloc(),
        &get_strings(addresses.iter().map(|itm| itm.0)),
        &NSArray::from_retained_slice(&prefix_lens),
    );

    let routes: Vec<_> = get_ipv6_prefixes(&spec.routes)
        .into_iter()
        .map(|itm| {
            NEIPv6Route::initWithDestinationAddress_networkPrefixLength(
                NEIPv6Route::alloc(),
                &NSString::from_str(&itm.0.to_string()),
                &NSNumber::new_u8(itm.1),
            )
        })
        .collect();
    ret.setIncludedRoutes(Some(&NSArray::from_retained_slice(&routes)));
    ret.setExcludedRoutes(Some(&NSArray::new()));

    Some(ret)
}

unsafe fn get_dns_settings(spec: &TunnelSpec) -> Option<Retained<NEDNSSettings>> {
    let dns = spec.dns.as_ref()?;

    let ret =
        NEDNSSettings::initWithServers(NEDNSSettings::alloc(), &get_strings(dns.servers.iter()));

    let match_domains = if dns.match_all_domains {
        get_strings([""])
    } else {
        get_strings(dns.match_domains.iter())
    };
    ret.setMatchDomains(Some(&match_domains));
    ret.setMatchDomainsNoSearch(true);
    if !dns.search_domains.is_empty() {
        ret.setSearchDomains(Some(&get_strings(dns.search_domains.iter())));
    }

    Some(ret)
}

fn get_strings<T: ToString>(arg: impl IntoIterator<Item = T>) -> Retained<NSArray<NSString>> {
    let ret: Vec<_> = arg
        .into_iter()
        .map(|itm| NSString::from_str(&itm.to_string()))
        .collect();
    NSArray::from_retained_slice(&ret)
}

fn get_ipv4_prefixes(arg: &[ipnet::IpNet]) -> Vec<Prefix<Ipv4Addr>> {
    arg.iter()
        .filter_map(|itm| match itm {
            ipnet::IpNet::V4(itm) => Some((itm.addr(), itm.prefix_len())),
            _ => None,
        })
        .collect()
}

fn get_ipv6_prefixes(arg: &[ipnet::IpNet]) -> Vec<Prefix<std::net::Ipv6Addr>> {
    arg.iter()
        .filter_map(|itm| match itm {
            ipnet::IpNet::V6(itm) => Some((itm.addr(), itm.prefix_len())),
            _ => None,
        })
        .collect()
}

fn get_subnet_mask(prefix_len: u8) -> Ipv4Addr {
    Ipv4Addr::from_bits(
        u32::MAX
            .checked_shl(32 - u32::from(prefix_len.min(32)))
            .unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use octelium_client::spec::TunnelDns;

    use super::*;

    fn get_vec(arg: &NSArray<NSString>) -> Vec<String> {
        arg.iter().map(|itm| itm.to_string()).collect()
    }

    fn get_spec() -> TunnelSpec {
        TunnelSpec {
            addresses: vec![
                "100.64.0.2/32".parse().unwrap(),
                "fdee::2/128".parse().unwrap(),
            ],
            routes: vec![
                "100.64.0.0/10".parse().unwrap(),
                "10.0.0.0/8".parse().unwrap(),
                "fdee::/64".parse().unwrap(),
            ],
            dns: Some(TunnelDns {
                servers: vec!["100.64.0.53".parse().unwrap()],
                search_domains: vec!["local.example.com".to_string()],
                match_domains: vec!["example.com".to_string()],
                match_all_domains: false,
            }),
            mtu: 1280,
        }
    }

    #[test]
    fn test_get_network_settings() {
        let ret = get_network_settings(&get_spec());

        unsafe {
            assert_eq!(ret.tunnelRemoteAddress().to_string(), "127.0.0.1");
            assert_eq!(ret.MTU().unwrap().as_u32(), 1280);

            let v4 = ret.IPv4Settings().unwrap();
            assert_eq!(get_vec(&v4.addresses()), ["100.64.0.2"]);
            assert_eq!(get_vec(&v4.subnetMasks()), ["255.255.255.255"]);
            let routes = v4.includedRoutes().unwrap();
            assert_eq!(routes.len(), 2);
            assert_eq!(
                routes.objectAtIndex(0).destinationAddress().to_string(),
                "100.64.0.0"
            );
            assert_eq!(
                routes.objectAtIndex(0).destinationSubnetMask().to_string(),
                "255.192.0.0"
            );

            let v6 = ret.IPv6Settings().unwrap();
            assert_eq!(get_vec(&v6.addresses()), ["fdee::2"]);
            let routes = v6.includedRoutes().unwrap();
            assert_eq!(routes.len(), 1);
            assert_eq!(
                routes
                    .objectAtIndex(0)
                    .destinationNetworkPrefixLength()
                    .as_u32(),
                64
            );

            let dns = ret.DNSSettings().unwrap();
            assert_eq!(get_vec(&dns.servers()), ["100.64.0.53"]);
            assert_eq!(get_vec(&dns.matchDomains().unwrap()), ["example.com"]);
            assert_eq!(
                get_vec(&dns.searchDomains().unwrap()),
                ["local.example.com"]
            );
            assert!(dns.matchDomainsNoSearch());
        }
    }

    #[test]
    fn test_get_network_settings_full_dns() {
        let mut spec = get_spec();
        spec.addresses.truncate(1);
        spec.dns.as_mut().unwrap().match_all_domains = true;

        let ret = get_network_settings(&spec);
        unsafe {
            assert!(ret.IPv6Settings().is_none());
            assert_eq!(
                get_vec(&ret.DNSSettings().unwrap().matchDomains().unwrap()),
                [""]
            );
        }

        spec.dns = None;
        assert!(unsafe { get_network_settings(&spec).DNSSettings() }.is_none());
    }

    #[test]
    fn test_get_subnet_mask() {
        for (prefix_len, expected) in [
            (0, "0.0.0.0"),
            (10, "255.192.0.0"),
            (24, "255.255.255.0"),
            (32, "255.255.255.255"),
        ] {
            assert_eq!(get_subnet_mask(prefix_len).to_string(), expected);
        }
    }
}

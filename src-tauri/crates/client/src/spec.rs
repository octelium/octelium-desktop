use std::net::IpAddr;

use ipnet::IpNet;

use crate::error::{Error, Result};
use crate::tunnel::NetworkConfig;

const MIN_MTU: u32 = 576;
const MIN_IPV6_MTU: u32 = 1280;
const MAX_MTU: u32 = 9000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelDns {
    pub servers: Vec<IpAddr>,
    pub search_domains: Vec<String>,
    pub match_domains: Vec<String>,
    pub match_all_domains: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelSpec {
    pub addresses: Vec<IpNet>,
    pub routes: Vec<IpNet>,
    pub dns: Option<TunnelDns>,
    pub mtu: u32,
}

impl TryFrom<&NetworkConfig> for TunnelSpec {
    type Error = Error;

    fn try_from(cfg: &NetworkConfig) -> Result<Self> {
        let addresses = cfg
            .addresses
            .iter()
            .map(|itm| parse_prefix(itm))
            .collect::<Result<Vec<_>>>()?;
        if addresses.is_empty() {
            return Err(Error::internal("The tunnel configuration has no addresses"));
        }

        let has_family = |arg: IpAddr| {
            addresses
                .iter()
                .any(|itm| itm.addr().is_ipv4() == arg.is_ipv4())
        };

        let mut routes = Vec::new();
        for itm in &cfg.routes {
            let route = parse_prefix(itm)?.trunc();
            if route.prefix_len() == 0 {
                return Err(Error::internal(format!(
                    "Default routes are not supported: {route}"
                )));
            }

            if !has_family(route.addr()) {
                return Err(Error::internal(format!(
                    "The route {route} has no address of the same family"
                )));
            }

            if !routes.contains(&route) {
                routes.push(route);
            }
        }

        if cfg.mtu != 0 && !(MIN_MTU..=MAX_MTU).contains(&cfg.mtu) {
            return Err(Error::internal(format!("Invalid MTU: {}", cfg.mtu)));
        }

        if cfg.mtu != 0
            && cfg.mtu < MIN_IPV6_MTU
            && addresses.iter().any(|itm| itm.addr().is_ipv6())
        {
            return Err(Error::internal(format!(
                "The MTU {} is lower than the minimum IPv6 MTU of {MIN_IPV6_MTU}",
                cfg.mtu
            )));
        }

        let mut dns = None;
        if let Some(cfg) = cfg.dns.as_ref().filter(|itm| !itm.servers.is_empty()) {
            let mut servers = Vec::new();
            for itm in &cfg.servers {
                let server = parse_ip(itm)?;
                if !has_family(server) {
                    return Err(Error::internal(format!(
                        "The DNS server {server} has no address of the same family"
                    )));
                }

                if !servers.contains(&server) {
                    servers.push(server);
                }
            }

            let search_domains = normalize_domains(&cfg.search_domains)?;
            let mut match_domains = normalize_domains(&cfg.match_domains)?;
            if cfg.match_all_domains {
                match_domains.clear();
            } else if match_domains.is_empty() {
                match_domains = search_domains.clone();
            }

            if cfg.match_all_domains || !match_domains.is_empty() {
                for itm in &servers {
                    if !routes.iter().any(|route| route.contains(itm)) {
                        routes.push(IpNet::from(*itm));
                    }
                }

                dns = Some(TunnelDns {
                    servers,
                    search_domains,
                    match_domains,
                    match_all_domains: cfg.match_all_domains,
                });
            }
        }

        Ok(Self {
            addresses,
            routes,
            dns,
            mtu: cfg.mtu,
        })
    }
}

fn parse_ip(arg: &str) -> Result<IpAddr> {
    match arg.parse::<IpAddr>() {
        Ok(IpAddr::V6(ret)) if ret.to_ipv4_mapped().is_some() => {
            Err(Error::internal(format!("Invalid IP address: {arg}")))
        }
        Ok(ret) => Ok(ret),
        Err(_) => Err(Error::internal(format!("Invalid IP address: {arg}"))),
    }
}

fn parse_prefix(arg: &str) -> Result<IpNet> {
    let ret: IpNet = arg
        .parse()
        .map_err(|_| Error::internal(format!("Invalid prefix: {arg}")))?;
    parse_ip(&ret.addr().to_string())?;

    Ok(ret)
}

fn normalize_domains(arg: &[String]) -> Result<Vec<String>> {
    let mut ret = Vec::new();

    for itm in arg {
        let domain = itm.trim().trim_end_matches('.').to_ascii_lowercase();
        let is_valid = domain.split('.').all(|itm| {
            !itm.is_empty()
                && !itm.starts_with('-')
                && !itm.ends_with('-')
                && itm.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
        if !is_valid {
            return Err(Error::internal(format!("Invalid DNS domain: {itm}")));
        }

        if !ret.contains(&domain) {
            ret.push(domain);
        }
    }

    Ok(ret)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::DnsConfig;

    fn get_strings(arg: &[&str]) -> Vec<String> {
        arg.iter().map(|itm| itm.to_string()).collect()
    }

    fn get_config() -> NetworkConfig {
        NetworkConfig {
            generation: 1,
            addresses: get_strings(&["10.200.0.2/32", "fdee:200::2/128"]),
            routes: get_strings(&["10.100.0.1/16", "10.100.0.0/16", "fdee:100::/64"]),
            dns: Some(DnsConfig {
                servers: get_strings(&["10.100.0.53", "10.101.0.53", "10.100.0.53"]),
                search_domains: get_strings(&["local.Example.com."]),
                match_domains: get_strings(&["example.com", "local.example.com"]),
                match_all_domains: false,
            }),
            mtu: 1300,
        }
    }

    #[test]
    fn test_tunnel_spec() {
        let ret = TunnelSpec::try_from(&get_config()).unwrap();
        assert_eq!(
            ret,
            TunnelSpec {
                addresses: vec![
                    "10.200.0.2/32".parse().unwrap(),
                    "fdee:200::2/128".parse().unwrap()
                ],
                routes: vec![
                    "10.100.0.0/16".parse().unwrap(),
                    "fdee:100::/64".parse().unwrap(),
                    "10.101.0.53/32".parse().unwrap(),
                ],
                dns: Some(TunnelDns {
                    servers: vec![
                        "10.100.0.53".parse().unwrap(),
                        "10.101.0.53".parse().unwrap()
                    ],
                    search_domains: get_strings(&["local.example.com"]),
                    match_domains: get_strings(&["example.com", "local.example.com"]),
                    match_all_domains: false,
                }),
                mtu: 1300,
            }
        );
    }

    #[test]
    fn test_tunnel_spec_dns() {
        let mut cfg = get_config();
        {
            cfg.dns.as_mut().unwrap().match_domains.clear();
            let ret = TunnelSpec::try_from(&cfg).unwrap().dns.unwrap();
            assert_eq!(ret.match_domains, ["local.example.com"]);
        }
        {
            cfg.dns.as_mut().unwrap().match_all_domains = true;
            let ret = TunnelSpec::try_from(&cfg).unwrap().dns.unwrap();
            assert!(ret.match_all_domains);
            assert!(ret.match_domains.is_empty());
        }
        {
            cfg.dns = Some(DnsConfig {
                servers: get_strings(&["10.101.0.53"]),
                ..Default::default()
            });
            let ret = TunnelSpec::try_from(&cfg).unwrap();
            assert_eq!(ret.dns, None);
            assert_eq!(ret.routes.len(), 2);
        }
        {
            cfg.dns = None;
            assert_eq!(TunnelSpec::try_from(&cfg).unwrap().dns, None);
        }
    }

    #[test]
    fn test_invalid_tunnel_spec() {
        for f in [
            (|cfg| cfg.addresses.clear()) as fn(&mut NetworkConfig),
            |cfg| cfg.addresses = vec!["10.200.0.2".to_string()],
            |cfg| cfg.addresses = vec!["10.200.0.2/33".to_string()],
            |cfg| cfg.addresses = vec!["::ffff:10.0.0.1/128".to_string()],
            |cfg| cfg.addresses = vec!["10.200.0.2/32".to_string()],
            |cfg| cfg.routes.push("0.0.0.0/0".to_string()),
            |cfg| cfg.routes.push("::/0".to_string()),
            |cfg| cfg.routes.push("invalid".to_string()),
            |cfg| cfg.mtu = 100,
            |cfg| cfg.mtu = 1000,
            |cfg| cfg.mtu = 10000,
            |cfg| {
                cfg.dns
                    .as_mut()
                    .unwrap()
                    .servers
                    .push("invalid".to_string())
            },
            |cfg| {
                cfg.dns
                    .as_mut()
                    .unwrap()
                    .match_domains
                    .push("-a.com".to_string())
            },
            |cfg| cfg.dns.as_mut().unwrap().search_domains.push(String::new()),
        ] {
            let mut cfg = get_config();
            f(&mut cfg);
            assert!(TunnelSpec::try_from(&cfg).is_err(), "{cfg:?}");
        }
    }
}

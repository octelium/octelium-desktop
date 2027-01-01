use crate::api::daemonv1::connection_options::{dns, L3Mode, TunnelMode as TunnelModePb};
use crate::api::daemonv1::connection_options::{Dns, ImplementationMode as ImplementationModePb};
use crate::api::daemonv1::{connection_status, ConnectionOptions, ConnectionStatus};
use crate::api::userv1::connect_request::{initialize, Initialize, Type as ConnectRequestType};
use crate::api::userv1::connect_response::Event;
use crate::api::userv1::{ConnectRequest, ConnectResponse, ConnectionState};
use crate::error::{Error, Result};
use crate::tunnel::{DnsMode, ImplementationMode, NetworkInfo, TunnelMode};

const MIN_MTU: i32 = 576;
const MIN_IPV6_MTU: i32 = 1280;
const MAX_MTU: i32 = 1500;
const MAX_DOMAIN_LEN: usize = 253;
const MAX_LABEL_LEN: usize = 63;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectOptions {
    pub l3_mode: initialize::L3Mode,
    pub tunnel_mode: TunnelMode,
    pub implementation_mode: ImplementationMode,
    pub dns_mode: DnsMode,
    pub mtu: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Connection {
    pub state: ConnectionState,
    pub opts: ConnectOptions,
    pub network: NetworkInfo,
}

pub fn get_connect_options(arg: &ConnectionOptions) -> Result<ConnectOptions> {
    let l3_mode = match L3Mode::try_from(arg.l3_mode) {
        Ok(L3Mode::V4) => initialize::L3Mode::V4,
        Ok(L3Mode::Both) => initialize::L3Mode::Both,
        Ok(L3Mode::V6 | L3Mode::Unspecified) => initialize::L3Mode::V6,
        Err(_) => {
            return Err(Error::invalid_argument(format!(
                "Unsupported l3Mode: {}",
                arg.l3_mode
            )))
        }
    };

    let tunnel_mode = match TunnelModePb::try_from(arg.tunnel_mode) {
        Ok(TunnelModePb::Quicv0) => TunnelMode::Quicv0,
        Ok(TunnelModePb::Wireguard | TunnelModePb::Unspecified) => TunnelMode::Wireguard,
        Err(_) => {
            return Err(Error::invalid_argument(format!(
                "Unsupported tunnelMode: {}",
                arg.tunnel_mode
            )))
        }
    };

    let implementation_mode = match ImplementationModePb::try_from(arg.implementation_mode) {
        Ok(ImplementationModePb::Unspecified) => ImplementationMode::Default,
        Ok(ImplementationModePb::Tun) => ImplementationMode::Tun,
        Ok(ImplementationModePb::Kernel) if cfg!(target_os = "linux") => ImplementationMode::Kernel,
        _ => {
            return Err(Error::invalid_argument(format!(
                "Unsupported implementationMode by liboctelium: {}",
                arg.implementation_mode
            )))
        }
    };

    let mut dns_mode = DnsMode::Default;
    if let Some(itm) = &arg.dns {
        dns_mode = match dns::Mode::try_from(itm.mode) {
            Ok(dns::Mode::Disabled) => DnsMode::Disabled,
            Ok(dns::Mode::Full) => DnsMode::Full,
            Ok(dns::Mode::Default | dns::Mode::Unspecified) => DnsMode::Default,
            Err(_) => {
                return Err(Error::invalid_argument(format!(
                    "Unsupported DNS mode: {}",
                    itm.mode
                )))
            }
        };

        if itm.enable_local_server || !itm.local_server_listen_address.is_empty() {
            return Err(Error::invalid_argument(
                "The local DNS server is not supported by liboctelium",
            ));
        }
    }

    if let Some(itm) = &arg.service_options {
        if itm.serve_all
            || !itm.serve.is_empty()
            || !itm.publish.is_empty()
            || itm.enable_embedded_ssh
            || itm.enable_embedded_socks5
        {
            return Err(Error::invalid_argument(
                "Serving and publishing Services are not supported by liboctelium",
            ));
        }
    }

    if arg.mtu != 0 && !(MIN_MTU..=MAX_MTU).contains(&arg.mtu) {
        return Err(Error::invalid_argument(format!(
            "The MTU must be between {MIN_MTU} and {MAX_MTU}"
        )));
    }

    if arg.mtu != 0 && arg.mtu < MIN_IPV6_MTU && l3_mode != initialize::L3Mode::V4 {
        return Err(Error::invalid_argument(format!(
            "The MTU must be at least {MIN_IPV6_MTU} unless the Connection only uses IPv4"
        )));
    }

    Ok(ConnectOptions {
        l3_mode,
        tunnel_mode,
        implementation_mode,
        dns_mode,
        mtu: arg.mtu,
    })
}

pub fn normalize_connection_options(arg: &ConnectionOptions) -> ConnectionOptions {
    let mut ret = arg.clone();

    let itm = ret.dns.get_or_insert_with(Dns::default);
    if itm.mode() == dns::Mode::Unspecified {
        itm.set_mode(dns::Mode::Default);
    }

    ret
}

pub fn set_connection_status(st: &mut ConnectionStatus, conn: &Connection) {
    let servers = conn
        .state
        .dns
        .as_ref()
        .map(|itm| itm.servers.clone())
        .unwrap_or_default();

    st.device_name = conn.network.device_name.clone();
    st.mtu = i32::try_from(conn.network.mtu).unwrap_or_default();
    st.addresses = conn.state.addresses.clone();
    st.set_implementation_mode(match conn.network.implementation_mode {
        ImplementationMode::Kernel => ImplementationModePb::Kernel,
        ImplementationMode::Default if cfg!(target_os = "linux") => {
            ImplementationModePb::Unspecified
        }
        ImplementationMode::Default | ImplementationMode::Tun => ImplementationModePb::Tun,
    });
    st.set_tunnel_mode(match conn.opts.tunnel_mode {
        TunnelMode::Quicv0 => TunnelModePb::Quicv0,
        TunnelMode::Wireguard => TunnelModePb::Wireguard,
    });
    st.dns = Some(connection_status::Dns {
        mode: match conn.opts.dns_mode {
            DnsMode::Disabled => dns::Mode::Disabled,
            DnsMode::Full => dns::Mode::Full,
            DnsMode::Default => dns::Mode::Default,
        } as i32,
        is_configured: conn.network.is_dns_configured && !servers.is_empty(),
        servers,
        local_server_listen_address: String::new(),
    });
}

pub fn get_initialize_request(opts: &ConnectOptions) -> ConnectRequest {
    ConnectRequest {
        r#type: Some(ConnectRequestType::Initialize(Initialize {
            l3_mode: opts.l3_mode as i32,
            connection_type: match opts.tunnel_mode {
                TunnelMode::Quicv0 => initialize::ConnectionType::Quicv0,
                TunnelMode::Wireguard => initialize::ConnectionType::Unset,
            } as i32,
            ignore_dns: opts.dns_mode == DnsMode::Disabled,
            wireguard_preshared_key: opts.tunnel_mode == TunnelMode::Wireguard,
            ..Default::default()
        })),
    }
}

pub fn reduce_connection_state(state: &mut ConnectionState, resp: ConnectResponse) -> bool {
    match resp.event {
        Some(Event::State(arg)) => {
            *state = arg;
            true
        }
        Some(Event::AddGateway(arg)) => {
            let Some(gw) = arg.gateway else {
                return false;
            };

            match state.gateways.iter_mut().find(|itm| itm.id == gw.id) {
                Some(itm) => *itm = gw,
                None => state.gateways.push(gw),
            }
            true
        }
        Some(Event::UpdateGateway(arg)) => {
            let Some(gw) = arg.gateway else {
                return false;
            };

            match state.gateways.iter_mut().find(|itm| itm.id == gw.id) {
                Some(itm) => {
                    *itm = gw;
                    true
                }
                None => false,
            }
        }
        Some(Event::DeleteGateway(arg)) => {
            let len = state.gateways.len();
            state.gateways.retain(|itm| itm.id != arg.id);
            state.gateways.len() != len
        }
        Some(Event::UpdateDns(arg)) => match arg.dns {
            Some(dns) if !dns.servers.is_empty() => {
                state.dns = Some(dns);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

pub fn canonicalize_domain(arg: &str) -> Result<String> {
    let domain = arg.trim();
    if domain.is_empty() {
        return Err(Error::invalid_argument("The Cluster domain is not set"));
    }

    let invalid_err = || Error::invalid_argument(format!("Invalid Cluster domain: {arg}"));

    let domain = domain.strip_suffix('.').unwrap_or(domain);
    let ret = idna::domain_to_ascii(domain)
        .map_err(|_| invalid_err())?
        .to_ascii_lowercase();

    let is_valid = ret.len() <= MAX_DOMAIN_LEN
        && ret.contains('.')
        && ret.split('.').all(is_valid_label)
        && !ret.chars().all(|c| c.is_ascii_digit() || c == '.');
    if !is_valid {
        return Err(invalid_err());
    }

    Ok(ret)
}

fn is_valid_label(arg: &str) -> bool {
    !arg.is_empty()
        && arg.len() <= MAX_LABEL_LEN
        && !arg.starts_with('-')
        && !arg.ends_with('-')
        && arg
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::daemonv1::connection_options::{ServiceOptions, ServiceReference};
    use crate::api::userv1::connect_response::{
        AddGateway, DeleteGateway, Disconnect, UpdateDns, UpdateGateway,
    };
    use crate::api::userv1::{self, Gateway};

    #[test]
    fn test_get_connect_options() {
        assert_eq!(
            get_connect_options(&ConnectionOptions::default()).unwrap(),
            ConnectOptions {
                l3_mode: initialize::L3Mode::V6,
                tunnel_mode: TunnelMode::Wireguard,
                implementation_mode: ImplementationMode::Default,
                dns_mode: DnsMode::Default,
                mtu: 0,
            }
        );

        assert_eq!(
            get_connect_options(&ConnectionOptions {
                l3_mode: L3Mode::Both as i32,
                tunnel_mode: TunnelModePb::Quicv0 as i32,
                implementation_mode: ImplementationModePb::Tun as i32,
                dns: Some(Dns {
                    mode: dns::Mode::Full as i32,
                    ..Default::default()
                }),
                service_options: Some(ServiceOptions::default()),
                mtu: 1300,
            })
            .unwrap(),
            ConnectOptions {
                l3_mode: initialize::L3Mode::Both,
                tunnel_mode: TunnelMode::Quicv0,
                implementation_mode: ImplementationMode::Tun,
                dns_mode: DnsMode::Full,
                mtu: 1300,
            }
        );

        let get_service_options = |f: fn(&mut ServiceOptions)| {
            let mut ret = ServiceOptions::default();
            f(&mut ret);
            ConnectionOptions {
                service_options: Some(ret),
                ..Default::default()
            }
        };

        for arg in [
            ConnectionOptions {
                l3_mode: 100,
                ..Default::default()
            },
            ConnectionOptions {
                tunnel_mode: 100,
                ..Default::default()
            },
            ConnectionOptions {
                implementation_mode: ImplementationModePb::Gvisor as i32,
                ..Default::default()
            },
            ConnectionOptions {
                implementation_mode: 100,
                ..Default::default()
            },
            ConnectionOptions {
                dns: Some(Dns {
                    mode: 100,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ConnectionOptions {
                dns: Some(Dns {
                    enable_local_server: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ConnectionOptions {
                mtu: 500,
                ..Default::default()
            },
            ConnectionOptions {
                mtu: 9000,
                ..Default::default()
            },
            ConnectionOptions {
                mtu: 1279,
                ..Default::default()
            },
            ConnectionOptions {
                l3_mode: L3Mode::Both as i32,
                mtu: 1279,
                ..Default::default()
            },
            ConnectionOptions {
                l3_mode: L3Mode::V4 as i32,
                mtu: 575,
                ..Default::default()
            },
            get_service_options(|itm| itm.serve_all = true),
            get_service_options(|itm| itm.serve.push(ServiceReference::default())),
            get_service_options(|itm| itm.publish.push(Default::default())),
            get_service_options(|itm| itm.enable_embedded_ssh = true),
            get_service_options(|itm| itm.enable_embedded_socks5 = true),
        ] {
            assert!(get_connect_options(&arg).is_err(), "{arg:?}");
        }

        for (l3_mode, mtu) in [
            (L3Mode::V4, 576),
            (L3Mode::V6, 1280),
            (L3Mode::Unspecified, 0),
        ] {
            let ret = get_connect_options(&ConnectionOptions {
                l3_mode: l3_mode as i32,
                mtu,
                ..Default::default()
            });
            assert_eq!(ret.unwrap().mtu, mtu);
        }
    }

    #[test]
    fn test_implementation_mode() {
        let ret = get_connect_options(&ConnectionOptions {
            implementation_mode: ImplementationModePb::Kernel as i32,
            ..Default::default()
        });
        if cfg!(target_os = "linux") {
            assert_eq!(ret.unwrap().implementation_mode, ImplementationMode::Kernel);
        } else {
            assert!(ret.is_err());
        }

        let unknown = if cfg!(target_os = "linux") {
            ImplementationModePb::Unspecified
        } else {
            ImplementationModePb::Tun
        };
        for (arg, expected) in [
            (ImplementationMode::Default, unknown),
            (ImplementationMode::Kernel, ImplementationModePb::Kernel),
            (ImplementationMode::Tun, ImplementationModePb::Tun),
        ] {
            let mut st = ConnectionStatus::default();
            set_connection_status(
                &mut st,
                &Connection {
                    state: ConnectionState::default(),
                    opts: get_connect_options(&ConnectionOptions::default()).unwrap(),
                    network: NetworkInfo {
                        implementation_mode: arg,
                        ..Default::default()
                    },
                },
            );
            assert_eq!(st.implementation_mode(), expected);
        }
    }

    #[test]
    fn test_get_initialize_request() {
        let mut opts = get_connect_options(&ConnectionOptions::default()).unwrap();
        {
            let Some(ConnectRequestType::Initialize(ret)) = get_initialize_request(&opts).r#type
            else {
                panic!("not an Initialize request");
            };
            assert_eq!(ret.connection_type(), initialize::ConnectionType::Unset);
            assert_eq!(ret.l3_mode(), initialize::L3Mode::V6);
            assert!(ret.wireguard_preshared_key);
            assert!(!ret.ignore_dns);
        }

        opts.tunnel_mode = TunnelMode::Quicv0;
        opts.dns_mode = DnsMode::Disabled;
        {
            let Some(ConnectRequestType::Initialize(ret)) = get_initialize_request(&opts).r#type
            else {
                panic!("not an Initialize request");
            };
            assert_eq!(ret.connection_type(), initialize::ConnectionType::Quicv0);
            assert!(!ret.wireguard_preshared_key);
            assert!(ret.ignore_dns);
        }
    }

    fn get_gateway(id: &str, hostname: &str) -> Gateway {
        Gateway {
            id: id.to_string(),
            hostname: hostname.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_reduce_connection_state() {
        let mut state = ConnectionState::default();
        let mut reduce = |event: Event| {
            let ret = reduce_connection_state(
                &mut state,
                ConnectResponse {
                    created_at: None,
                    event: Some(event),
                },
            );
            (ret, state.clone())
        };

        let (ret, state) = reduce(Event::State(ConnectionState {
            mtu: 1300,
            gateways: vec![get_gateway("gw-1", "a")],
            ..Default::default()
        }));
        assert!(ret);
        assert_eq!(state.mtu, 1300);

        let (ret, state) = reduce(Event::AddGateway(AddGateway {
            gateway: Some(get_gateway("gw-2", "b")),
        }));
        assert!(ret);
        assert_eq!(state.gateways.len(), 2);

        let (ret, state) = reduce(Event::AddGateway(AddGateway {
            gateway: Some(get_gateway("gw-2", "c")),
        }));
        assert!(ret);
        assert_eq!(state.gateways[1].hostname, "c");

        let (ret, state) = reduce(Event::UpdateGateway(UpdateGateway {
            gateway: Some(get_gateway("gw-1", "d")),
        }));
        assert!(ret);
        assert_eq!(state.gateways[0].hostname, "d");

        let (ret, _) = reduce(Event::UpdateGateway(UpdateGateway {
            gateway: Some(get_gateway("gw-3", "d")),
        }));
        assert!(!ret);

        let (ret, state) = reduce(Event::DeleteGateway(DeleteGateway {
            id: "gw-1".to_string(),
        }));
        assert!(ret);
        assert_eq!(state.gateways.len(), 1);

        let (ret, _) = reduce(Event::DeleteGateway(DeleteGateway {
            id: "gw-1".to_string(),
        }));
        assert!(!ret);

        let (ret, _) = reduce(Event::UpdateDns(UpdateDns { dns: None }));
        assert!(!ret);

        let (ret, state) = reduce(Event::UpdateDns(UpdateDns {
            dns: Some(userv1::Dns {
                servers: vec!["10.0.0.1".to_string()],
            }),
        }));
        assert!(ret);
        assert_eq!(state.dns.unwrap().servers, ["10.0.0.1"]);

        let (ret, _) = reduce(Event::Disconnect(Disconnect::default()));
        assert!(!ret);
    }

    #[test]
    fn test_canonicalize_domain() {
        for (arg, expected) in [
            ("example.com", "example.com"),
            (" Example.COM. ", "example.com"),
            ("a-1.example.com", "a-1.example.com"),
            ("bücher.example", "xn--bcher-kva.example"),
        ] {
            assert_eq!(canonicalize_domain(arg).unwrap(), expected);
        }

        for arg in [
            "",
            " ",
            ".",
            "localhost",
            "1.2.3.4",
            "::1",
            "-a.example.com",
            "a_b.example.com",
            "https://example.com",
            "example.com:443",
            "example.com/path",
            "a..example.com",
            "user@example.com",
        ] {
            assert!(canonicalize_domain(arg).is_err(), "{arg}");
        }
        assert!(canonicalize_domain(&format!("{}.com", "a".repeat(64))).is_err());
        assert!(canonicalize_domain(&format!("{}com", "a.".repeat(130))).is_err());
    }
}

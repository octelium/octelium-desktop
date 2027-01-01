#![cfg(any(unix, windows))]

#[path = "../../client/tests/common/mod.rs"]
mod common;
mod ipc;

use std::io;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use bytes::BytesMut;
use common::*;
use gotatun::device::{Device, DeviceBuilder, Peer};
use gotatun::packet::{Ip, Packet, PacketBufPool};
use gotatun::tun::{IpRecv, IpSend, MtuWatcher};
use gotatun::udp::socket::UdpSocketFactory;
use gotatun::x25519::{PublicKey, StaticSecret};
use octelium_client::api::daemonv1::authenticate_request::{
    AuthenticationToken, Type as AuthenticateType,
};
use octelium_client::api::daemonv1::connection_options::ImplementationMode;
use octelium_client::api::daemonv1::connection_status::State as ConnState;
use octelium_client::api::daemonv1::main_service_client::MainServiceClient;
use octelium_client::api::daemonv1::{
    AuthenticateRequest, ConnectRequest, ConnectionOptions, ConnectionStatus, DisconnectRequest,
    GetOperationRequest, GetStatusRequest, Operation,
};
use octelium_client::api::metav1::DualStackNetwork;
use octelium_client::api::userv1::{gateway, Dns, Gateway};
use octelium_client::liboctelium::{LibOctelium, Library, Platform};
use octelium_client::policy::Policy;
use octelium_daemon::{Opts, OwnerPolicy};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tonic::transport::Channel;

const TIMEOUT: Duration = Duration::from_secs(15);

struct ChanTun {
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

impl IpSend for ChanTun {
    async fn send(&mut self, packet: Packet<Ip>) -> io::Result<()> {
        let _ = self.tx.send(packet.into_bytes().to_vec());
        Ok(())
    }
}

struct IdleTun;

impl IpRecv for IdleTun {
    async fn recv<'a>(
        &'a mut self,
        _pool: &mut PacketBufPool,
    ) -> io::Result<impl Iterator<Item = Packet<Ip>> + Send + 'a> {
        std::future::pending::<()>().await;

        Ok(Packet::from_bytes(BytesMut::new())
            .try_into_ip()
            .into_iter())
    }

    fn mtu(&self) -> MtuWatcher {
        MtuWatcher::new(1420)
    }
}

struct TestGateway {
    _device: Device<(UdpSocketFactory, ChanTun, IdleTun)>,
    port: u16,
    public_key: String,
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
}

async fn new_gateway(client_secret: [u8; 32]) -> TestGateway {
    let port = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let secret = StaticSecret::from([2; 32]);
    let public_key = STANDARD.encode(PublicKey::from(&secret).as_bytes());
    let (tx, rx) = mpsc::unbounded_channel();

    let device = DeviceBuilder::new()
        .with_default_udp()
        .with_listen_port(port)
        .with_ip_pair(ChanTun { tx }, IdleTun)
        .with_private_key(secret)
        .with_peer(
            Peer::new(PublicKey::from(&StaticSecret::from(client_secret)))
                .with_allowed_ip("10.200.0.0/16".parse().unwrap()),
        )
        .build()
        .await
        .unwrap();

    TestGateway {
        _device: device,
        port,
        public_key,
        rx,
    }
}

async fn wait_op(c: &mut MainServiceClient<Channel>, op: Operation) {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let op = c
                .get_operation(GetOperationRequest { id: op.id.clone() })
                .await
                .unwrap()
                .into_inner();
            if op.completed_at.is_some() {
                assert_eq!(op.error, None);
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap()
}

async fn get_connection(c: &mut MainServiceClient<Channel>) -> ConnectionStatus {
    c.get_status(GetStatusRequest {})
        .await
        .unwrap()
        .into_inner()
        .domains
        .remove(0)
        .connection
        .unwrap()
}

#[cfg(target_os = "linux")]
fn read_resolv_conf() -> String {
    std::fs::read_to_string("/etc/resolv.conf").unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires root or an administrator and liboctelium. It is supposed to run within dedicated network and mount namespaces on Linux"]
async fn test_liboctelium() {
    #[cfg(target_os = "linux")]
    for args in [
        "link set lo up",
        "link add lan0 type dummy",
        "link set lan0 up",
        "addr add 192.0.2.1/24 dev lan0",
    ] {
        assert!(std::process::Command::new("ip")
            .args(args.split(' '))
            .status()
            .unwrap()
            .success());
    }

    #[cfg(target_os = "linux")]
    let resolv_conf = read_resolv_conf();

    let lib = PathBuf::from(std::env::var_os("OCTELIUM_LIB").expect("OCTELIUM_LIB is not set"));

    let client_secret = [1; 32];
    let mut gw = new_gateway(client_secret).await;

    let cluster = Cluster::new().await;
    {
        let mut st = cluster.state.lock().unwrap();
        st.connection.mtu = 1300;
        st.connection.x25519_key = client_secret.to_vec();
        st.connection.addresses = vec![DualStackNetwork {
            v4: "10.200.0.2/32".to_string(),
            v6: String::new(),
        }];
        st.connection.cidr = Some(DualStackNetwork {
            v4: "10.100.0.0/16".to_string(),
            v6: String::new(),
        });
        st.connection.dns = Some(Dns {
            servers: vec!["10.100.0.53".to_string()],
        });
        st.connection.gateways = vec![Gateway {
            id: "gw".to_string(),
            addresses: vec!["127.0.0.1".to_string()],
            cid_rs: vec!["10.100.0.0/16".to_string()],
            wireguard: Some(gateway::WireGuard {
                port: i32::from(gw.port),
                public_key: gw.public_key.clone(),
                keep_alive_seconds: 25,
                use_preshared_key: false,
            }),
            ..Default::default()
        }];
    }

    let dir = tempfile::tempdir().unwrap();
    let address = ipc::get_address(dir.path());
    let cancel = CancellationToken::new();
    let task = tokio::spawn(octelium_daemon::run(
        Opts {
            listen_address: address.clone(),
            state_dir: dir.path().join("state"),
            owner: None,
            owner_policy: OwnerPolicy::FirstCaller,
            version: String::new(),
            channels: cluster.channels(),
            tunnels: Arc::new(LibOctelium {
                lib: Library::open(&lib).unwrap(),
                platform: Platform::Native,
            }),
            policy: Arc::new(Policy::default),
            on_ready: Box::new(|| {}),
        },
        cancel.clone(),
    ));
    let mut c = ipc::wait_client(&address).await;

    let op = c
        .authenticate(AuthenticateRequest {
            domain: DOMAIN.to_string(),
            r#type: Some(AuthenticateType::AuthenticationToken(AuthenticationToken {
                authentication_token: AUTHENTICATION_TOKEN.to_string(),
            })),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    wait_op(&mut c, op).await;

    let modes = if cfg!(target_os = "linux") {
        vec![
            (ImplementationMode::Unspecified, ImplementationMode::Kernel),
            (ImplementationMode::Tun, ImplementationMode::Tun),
        ]
    } else {
        vec![(ImplementationMode::Unspecified, ImplementationMode::Tun)]
    };

    for (implementation_mode, expected) in modes {
        let op = c
            .connect(ConnectRequest {
                domain: DOMAIN.to_string(),
                options: Some(ConnectionOptions {
                    implementation_mode: implementation_mode as i32,
                    ..Default::default()
                }),
            })
            .await
            .unwrap()
            .into_inner();
        wait_op(&mut c, op).await;

        let conn = get_connection(&mut c).await;
        assert_eq!(conn.state(), ConnState::Connected);
        if cfg!(target_os = "macos") {
            assert!(conn.device_name.starts_with("utun"));
        } else {
            assert!(conn.device_name.starts_with("octelium-"));
        }
        assert_eq!(conn.implementation_mode(), expected);
        assert_eq!(conn.mtu, 1300);
        assert_eq!(conn.addresses[0].v4, "10.200.0.2/32");
        #[cfg(target_os = "linux")]
        {
            assert!(conn.dns.unwrap().is_configured);
            assert!(read_resolv_conf().contains("nameserver 10.100.0.53\n"));
        }

        let sock = UdpSocket::bind("10.200.0.2:0").unwrap();
        let pkt = tokio::time::timeout(TIMEOUT, async {
            loop {
                sock.send_to(b"hello", "10.100.1.1:5353").unwrap();

                let ret = tokio::time::timeout(Duration::from_millis(500), async {
                    loop {
                        let pkt = gw.rx.recv().await.unwrap();
                        if pkt.ends_with(b"hello") {
                            return pkt;
                        }
                    }
                })
                .await;
                if let Ok(ret) = ret {
                    return ret;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(&pkt[12..16], &[10, 200, 0, 2]);
        assert_eq!(&pkt[16..20], &[10, 100, 1, 1]);

        let op = c
            .disconnect(DisconnectRequest {
                domain: DOMAIN.to_string(),
            })
            .await
            .unwrap()
            .into_inner();
        wait_op(&mut c, op).await;
        assert_eq!(
            get_connection(&mut c).await.state(),
            ConnState::Disconnected
        );
        assert!(UdpSocket::bind("10.200.0.2:0").is_err());
        #[cfg(target_os = "linux")]
        assert_eq!(read_resolv_conf(), resolv_conf);
    }

    cancel.cancel();
    tokio::time::timeout(TIMEOUT, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    #[cfg(target_os = "linux")]
    {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let lib = lib.canonicalize().unwrap();
        assert!(maps.contains(lib.to_str().unwrap()));
    }
}

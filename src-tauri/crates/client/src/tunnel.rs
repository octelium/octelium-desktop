use std::sync::Arc;

use async_trait::async_trait;

use crate::api::userv1::ConnectionState;
use crate::error::Result;
use crate::network::NetworkState;
use crate::spec::TunnelSpec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelErrorCode {
    InvalidArgument = 1,
    InvalidState = 2,
    NotFound = 3,
    Unsupported = 4,
    Unauthenticated = 5,
    Unavailable = 6,
    Platform = 7,
    Transport = 8,
    Timeout = 9,
    Internal = 10,
}

impl From<i32> for TunnelErrorCode {
    fn from(arg: i32) -> Self {
        match arg {
            1 => Self::InvalidArgument,
            2 => Self::InvalidState,
            3 => Self::NotFound,
            4 => Self::Unsupported,
            5 => Self::Unauthenticated,
            6 => Self::Unavailable,
            7 => Self::Platform,
            8 => Self::Transport,
            9 => Self::Timeout,
            _ => Self::Internal,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelError {
    pub code: TunnelErrorCode,
    pub message: String,
}

impl TunnelError {
    pub fn new(code: TunnelErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for TunnelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            return write!(f, "The tunnel failed: {:?}", self.code);
        }

        f.write_str(&self.message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelState {
    Idle,
    Connecting,
    Connected,
    Reconnecting,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelStatus {
    pub state: TunnelState,
    pub error: Option<TunnelError>,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelMode {
    Wireguard,
    Quicv0,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ImplementationMode {
    #[default]
    Default,
    Kernel,
    Tun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsMode {
    Default,
    Disabled,
    Full,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TunnelConfig {
    pub domain: String,
    pub state: ConnectionState,
    pub tunnel_mode: TunnelMode,
    pub implementation_mode: ImplementationMode,
    pub dns_mode: DnsMode,
    pub mtu: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkInfo {
    pub device_name: String,
    pub implementation_mode: ImplementationMode,
    pub mtu: u32,
    pub is_dns_configured: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DnsConfig {
    pub servers: Vec<String>,
    pub search_domains: Vec<String>,
    pub match_domains: Vec<String>,
    pub match_all_domains: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkConfig {
    pub generation: u64,
    pub addresses: Vec<String>,
    pub routes: Vec<String>,
    pub dns: Option<DnsConfig>,
    pub mtu: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelRequest {
    ApplyNetworkConfig(NetworkConfig),
    GetAccessToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelResponse {
    ApplyNetworkConfig,
    GetAccessToken(String),
    Error(TunnelError),
}

pub trait TunnelHandler: Send + Sync {
    fn on_status(&self, status: TunnelStatus);

    fn on_network(&self, info: NetworkInfo);

    fn on_request(&self, request_id: u64, request: TunnelRequest);

    fn has_flow(&self) -> bool {
        false
    }

    fn read_packets(&self) {}

    fn write_packets(&self, _packets: &[&[u8]]) {}
}

pub trait Tunnel: Send + Sync {
    fn set_config(&self, config: &TunnelConfig) -> std::result::Result<u64, TunnelError>;

    fn set_network_state(&self, state: &NetworkState);

    fn complete(&self, request_id: u64, response: TunnelResponse);

    fn send_packets(&self, packets: &[&[u8]]);

    fn close(&self);
}

pub trait TunnelFactory: Send + Sync {
    fn create(&self, domain: &str, handler: Arc<dyn TunnelHandler>) -> Result<Arc<dyn Tunnel>>;

    fn has_ipv6(&self) -> bool {
        true
    }
}

pub type PacketHandler = Box<dyn FnOnce(&[&[u8]]) + Send>;

#[async_trait]
pub trait TunnelHost: Send + Sync {
    async fn apply(&self, domain: &str, spec: &TunnelSpec) -> Result<()>;

    fn read_packets(&self, handler: PacketHandler);

    fn write_packets(&self, packets: &[&[u8]]);
}

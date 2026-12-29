mod connector;
mod runtime;

use async_trait::async_trait;
use tokio::sync::watch;

pub use connector::{run_vpn_monitor, VpnConnector};
pub use runtime::{handle_message, run_tunnel, Provider};

use crate::api::daemonv1::error::Code as ErrorCode;
use crate::api::daemonv1::{self, ConnectionOptions, GetStatusResponse};
use crate::error::{get_error, Error, Result};

pub const DOMAIN_KEY: &str = "domain";
pub const CONNECTION_OPTIONS_KEY: &str = "connectionOptions";
pub const VPN_ERROR_DOMAIN: &str = "com.octelium.client.tunnel";
pub const VPN_MESSAGE_GET_STATUS: u8 = 1;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VpnState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Reasserting,
    Disconnecting,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VpnStatus {
    pub domain: Option<String>,
    pub state: VpnState,
    pub is_on_demand: bool,
    pub revision: u64,
}

impl VpnStatus {
    pub fn is_active(&self) -> bool {
        self.state != VpnState::Disconnected
    }

    pub fn has_domain(&self, domain: &str) -> bool {
        self.domain.as_deref() == Some(domain)
    }
}

#[async_trait]
pub trait Vpn: Send + Sync {
    fn subscribe(&self) -> watch::Receiver<VpnStatus>;

    async fn start(&self, domain: &str, opts: &ConnectionOptions, on_demand: bool) -> Result<()>;

    async fn stop(&self) -> Result<()>;

    async fn set_on_demand(&self, arg: bool) -> Result<()>;

    async fn get_status(&self) -> Option<GetStatusResponse>;

    async fn get_last_error(&self) -> Option<daemonv1::Error>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VpnErrorCode {
    MissingDomain = 1,
    StateUnavailable = 2,
    AuthenticationRequired = 3,
    InvalidConfiguration = 4,
    LibraryUnavailable = 5,
    StartTimeout = 6,
    ConnectionFailed = 7,
    ClusterUnreachable = 8,
    PermissionDenied = 9,
    Internal = 10,
}

impl TryFrom<i64> for VpnErrorCode {
    type Error = ();

    fn try_from(arg: i64) -> std::result::Result<Self, ()> {
        Ok(match arg {
            1 => Self::MissingDomain,
            2 => Self::StateUnavailable,
            3 => Self::AuthenticationRequired,
            4 => Self::InvalidConfiguration,
            5 => Self::LibraryUnavailable,
            6 => Self::StartTimeout,
            7 => Self::ConnectionFailed,
            8 => Self::ClusterUnreachable,
            9 => Self::PermissionDenied,
            10 => Self::Internal,
            _ => return Err(()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpnError {
    pub code: VpnErrorCode,
    pub message: String,
}

impl VpnError {
    pub fn new(code: VpnErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for VpnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<&daemonv1::Error> for VpnError {
    fn from(arg: &daemonv1::Error) -> Self {
        let code = match arg.code() {
            ErrorCode::AuthenticationRequired
            | ErrorCode::AuthenticationFailed
            | ErrorCode::AuthenticationTimedOut => VpnErrorCode::AuthenticationRequired,
            ErrorCode::ClusterUnreachable => VpnErrorCode::ClusterUnreachable,
            ErrorCode::ConnectionFailed => VpnErrorCode::ConnectionFailed,
            ErrorCode::NetworkConfigurationFailed | ErrorCode::DnsConfigurationFailed => {
                VpnErrorCode::InvalidConfiguration
            }
            ErrorCode::PermissionDenied => VpnErrorCode::PermissionDenied,
            _ => VpnErrorCode::Internal,
        };

        Self::new(code, arg.message.as_str())
    }
}

impl From<&Error> for VpnError {
    fn from(arg: &Error) -> Self {
        let code = match arg.code() {
            Some(tonic::Code::Unauthenticated | tonic::Code::NotFound) => {
                VpnErrorCode::AuthenticationRequired
            }
            Some(tonic::Code::InvalidArgument) => VpnErrorCode::InvalidConfiguration,
            Some(tonic::Code::FailedPrecondition) => VpnErrorCode::ConnectionFailed,
            _ => return Self::from(&get_error(arg, ErrorCode::Internal)),
        };

        Self::new(code, arg.to_string())
    }
}

impl From<VpnError> for daemonv1::Error {
    fn from(arg: VpnError) -> Self {
        let (code, retryable) = match arg.code {
            VpnErrorCode::AuthenticationRequired => (ErrorCode::AuthenticationRequired, false),
            VpnErrorCode::InvalidConfiguration => (ErrorCode::NetworkConfigurationFailed, false),
            VpnErrorCode::StartTimeout | VpnErrorCode::ConnectionFailed => {
                (ErrorCode::ConnectionFailed, true)
            }
            VpnErrorCode::ClusterUnreachable => (ErrorCode::ClusterUnreachable, true),
            VpnErrorCode::PermissionDenied => (ErrorCode::PermissionDenied, false),
            VpnErrorCode::StateUnavailable => (ErrorCode::Internal, true),
            VpnErrorCode::MissingDomain
            | VpnErrorCode::LibraryUnavailable
            | VpnErrorCode::Internal => (ErrorCode::Internal, false),
        };

        Self {
            code: code as i32,
            message: arg.message,
            retryable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vpn_error() {
        for (code, expected) in [
            (
                ErrorCode::AuthenticationFailed,
                ErrorCode::AuthenticationRequired,
            ),
            (ErrorCode::ClusterUnreachable, ErrorCode::ClusterUnreachable),
            (ErrorCode::ConnectionFailed, ErrorCode::ConnectionFailed),
            (
                ErrorCode::DnsConfigurationFailed,
                ErrorCode::NetworkConfigurationFailed,
            ),
            (ErrorCode::PermissionDenied, ErrorCode::PermissionDenied),
            (ErrorCode::OperationCanceled, ErrorCode::Internal),
        ] {
            let err = VpnError::from(&daemonv1::Error {
                code: code as i32,
                message: "message".to_string(),
                retryable: false,
            });
            assert_eq!(VpnErrorCode::try_from(err.code as i64), Ok(err.code));

            let ret = daemonv1::Error::from(err);
            assert_eq!(ret.code(), expected);
            assert_eq!(ret.message, "message");
        }

        assert!(VpnErrorCode::try_from(0).is_err());
        assert!(VpnErrorCode::try_from(11).is_err());
    }

    #[test]
    fn test_vpn_error_from_error() {
        for (err, code) in [
            (
                Error::status(tonic::Code::NotFound, ""),
                VpnErrorCode::AuthenticationRequired,
            ),
            (
                Error::AuthenticationRequired,
                VpnErrorCode::AuthenticationRequired,
            ),
            (
                Error::invalid_argument(""),
                VpnErrorCode::InvalidConfiguration,
            ),
            (
                Error::failed_precondition(""),
                VpnErrorCode::ConnectionFailed,
            ),
            (Error::internal(""), VpnErrorCode::Internal),
        ] {
            assert_eq!(VpnError::from(&err).code, code);
        }
    }
}

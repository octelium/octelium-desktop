use tonic::{Code, Status};

use crate::api::daemonv1;
use crate::api::daemonv1::error::Code as ErrorCode;
use crate::tunnel::{TunnelError, TunnelErrorCode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    AuthenticationRequired,
    AuthenticationTimedOut,
    Canceled,
    Status(Code, String),
    Tunnel(TunnelError),
    Daemon(daemonv1::Error),
    ConnectionClosed(String, Option<Box<Error>>),
    Internal(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn status(code: Code, message: impl Into<String>) -> Self {
        Self::Status(code, message.into())
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::status(Code::InvalidArgument, message)
    }

    pub fn failed_precondition(message: impl Into<String>) -> Self {
        Self::status(Code::FailedPrecondition, message)
    }

    pub fn code(&self) -> Option<Code> {
        match self {
            Self::Status(code, _) => Some(*code),
            Self::ConnectionClosed(_, Some(cause)) => cause.code(),
            _ => None,
        }
    }

    fn root(&self) -> &Error {
        match self {
            Self::ConnectionClosed(_, Some(cause)) => cause.root(),
            _ => self,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AuthenticationRequired => {
                f.write_str("You are not authenticated. Please authenticate yourself first")
            }
            Self::AuthenticationTimedOut => f.write_str(
                "You have not authenticated yourself after 5 minutes. Please authenticate yourself again.",
            ),
            Self::Canceled => f.write_str("The Operation was canceled"),
            Self::Status(code, message) if message.is_empty() => write!(f, "{code}"),
            Self::Status(_, message) => f.write_str(message),
            Self::Tunnel(err) => write!(f, "{err}"),
            Self::Daemon(err) => f.write_str(&err.message),
            Self::ConnectionClosed(message, _) => f.write_str(message),
            Self::Internal(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

impl From<Status> for Error {
    fn from(arg: Status) -> Self {
        Self::Status(arg.code(), arg.message().to_string())
    }
}

impl From<TunnelError> for Error {
    fn from(arg: TunnelError) -> Self {
        Self::Tunnel(arg)
    }
}

impl From<Error> for Status {
    fn from(arg: Error) -> Self {
        let code = match arg.root() {
            Error::AuthenticationRequired => Code::Unauthenticated,
            Error::AuthenticationTimedOut => Code::DeadlineExceeded,
            Error::Canceled => Code::Cancelled,
            Error::Status(code, _) => *code,
            _ => Code::Internal,
        };

        Status::new(code, arg.to_string())
    }
}

pub fn get_error(err: &Error, code: ErrorCode) -> daemonv1::Error {
    if let Error::Daemon(ret) = err {
        return ret.clone();
    }

    let mut is_retryable = false;

    let ret_code = match err.root() {
        Error::AuthenticationTimedOut => ErrorCode::AuthenticationTimedOut,
        Error::AuthenticationRequired => ErrorCode::AuthenticationRequired,
        Error::Canceled | Error::Status(Code::Cancelled, _) => ErrorCode::OperationCanceled,
        Error::Status(Code::Unauthenticated, _) => ErrorCode::AuthenticationRequired,
        Error::Status(Code::PermissionDenied, _) => ErrorCode::PermissionDenied,
        Error::Status(Code::DeadlineExceeded, _) => {
            is_retryable = true;
            code
        }
        Error::Status(Code::Unavailable, _) => ErrorCode::ClusterUnreachable,
        Error::Tunnel(err) => match err.code {
            TunnelErrorCode::Unauthenticated => ErrorCode::AuthenticationRequired,
            TunnelErrorCode::Platform => ErrorCode::NetworkConfigurationFailed,
            _ => code,
        },
        _ => code,
    };

    if matches!(
        ret_code,
        ErrorCode::ClusterUnreachable
            | ErrorCode::ConnectionFailed
            | ErrorCode::NetworkConfigurationFailed
            | ErrorCode::DnsConfigurationFailed
    ) {
        is_retryable = true;
    }

    daemonv1::Error {
        code: ret_code as i32,
        message: err.to_string(),
        retryable: is_retryable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_error() {
        for (err, code, retryable) in [
            (
                Error::AuthenticationTimedOut,
                ErrorCode::AuthenticationTimedOut,
                false,
            ),
            (
                Error::AuthenticationRequired,
                ErrorCode::AuthenticationRequired,
                false,
            ),
            (Error::Canceled, ErrorCode::OperationCanceled, false),
            (
                Error::status(Code::Unauthenticated, ""),
                ErrorCode::AuthenticationRequired,
                false,
            ),
            (
                Error::status(Code::PermissionDenied, ""),
                ErrorCode::PermissionDenied,
                false,
            ),
            (
                Error::status(Code::DeadlineExceeded, ""),
                ErrorCode::Internal,
                true,
            ),
            (
                Error::status(Code::Unavailable, ""),
                ErrorCode::ClusterUnreachable,
                true,
            ),
            (
                Error::Tunnel(TunnelError::new(TunnelErrorCode::Unauthenticated, "")),
                ErrorCode::AuthenticationRequired,
                false,
            ),
            (
                Error::Tunnel(TunnelError::new(TunnelErrorCode::Platform, "")),
                ErrorCode::NetworkConfigurationFailed,
                true,
            ),
            (
                Error::ConnectionClosed(
                    "closed".to_string(),
                    Some(Box::new(Error::status(Code::Unavailable, "reset"))),
                ),
                ErrorCode::ClusterUnreachable,
                true,
            ),
            (Error::internal("failed"), ErrorCode::Internal, false),
        ] {
            let ret = get_error(&err, ErrorCode::Internal);
            assert_eq!(ret.code(), code, "{err:?}");
            assert_eq!(ret.retryable, retryable, "{err:?}");
            assert_eq!(ret.message, err.to_string());
        }

        let ret = get_error(
            &Error::ConnectionClosed("closed".to_string(), None),
            ErrorCode::ConnectionFailed,
        );
        assert_eq!(ret.code(), ErrorCode::ConnectionFailed);
        assert!(ret.retryable);
        assert_eq!(ret.message, "closed");
    }

    #[test]
    fn test_status_from_error() {
        for (err, code) in [
            (Error::AuthenticationRequired, Code::Unauthenticated),
            (Error::AuthenticationTimedOut, Code::DeadlineExceeded),
            (Error::Canceled, Code::Cancelled),
            (Error::invalid_argument("invalid"), Code::InvalidArgument),
            (Error::internal("failed"), Code::Internal),
        ] {
            let ret = Status::from(err.clone());
            assert_eq!(ret.code(), code);
            assert_eq!(ret.message(), err.to_string());
        }
    }
}

use std::env;
use std::path::PathBuf;

pub const DEFAULT_UNIX_SOCKET: &str = "/var/run/octelium/daemon.sock";
pub const DEFAULT_WINDOWS_PIPE: &str = r"\\.\pipe\octelium-daemon";

pub fn get_default_address() -> String {
    if let Ok(ret) = env::var("OCTELIUM_DAEMON_SOCKET") {
        if !ret.is_empty() {
            return ret;
        }
    }

    if cfg!(windows) {
        DEFAULT_WINDOWS_PIPE.to_string()
    } else {
        DEFAULT_UNIX_SOCKET.to_string()
    }
}

pub fn get_unix_endpoint(address: &str) -> String {
    format!("unix:{}", PathBuf::from(address).display())
}

#[cfg(windows)]
pub async fn open_pipe(
    address: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::IntoRawHandle;
    use std::time::Duration;

    use tokio::net::windows::named_pipe::NamedPipeClient;
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_CREATE_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        SECURITY_IDENTIFICATION,
    };

    const BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(50);

    loop {
        let ret = std::fs::OpenOptions::new()
            .access_mode((FILE_GENERIC_READ | FILE_GENERIC_WRITE) & !FILE_CREATE_PIPE_INSTANCE)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(address);

        match ret {
            Ok(ret) => return unsafe { NamedPipeClient::from_raw_handle(ret.into_raw_handle()) },
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                tokio::time::sleep(BUSY_RETRY_INTERVAL).await;
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_unix_endpoint() {
        assert_eq!(
            get_unix_endpoint("/var/run/octelium/daemon.sock"),
            "unix:/var/run/octelium/daemon.sock"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn test_open_pipe() {
        use std::time::Duration;

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::ServerOptions;

        let address = format!(r"\\.\pipe\octelium-grpc-{}", std::process::id());
        assert!(open_pipe(&address).await.is_err());

        let mut server = ServerOptions::new().create(&address).unwrap();
        let mut client = open_pipe(&address).await.unwrap();
        server.connect().await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0; 4];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");

        let task = tokio::spawn({
            let address = address.clone();
            async move { open_pipe(&address).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!task.is_finished());

        let _server = ServerOptions::new().create(&address).unwrap();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

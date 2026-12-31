use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use octelium_client::error::{Error, Result};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::task::AbortOnDropHandle;
use tonic::transport::server::Connected;
use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;

use super::security::SecurityDescriptor;
use super::User;

const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x12019b;;;AU)";
const LISTEN_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_INTERVAL: Duration = Duration::from_millis(100);

pub struct Listener {
    path: PathBuf,
    descriptor: SecurityDescriptor,
    server: NamedPipeServer,
}

impl Listener {
    pub async fn new(path: &Path) -> Result<Self> {
        let get_err = |err: io::Error| {
            Error::internal(format!("Could not listen at {}: {err}", path.display()))
        };

        let descriptor = SecurityDescriptor::new(PIPE_SDDL).map_err(get_err)?;
        let deadline = Instant::now() + LISTEN_TIMEOUT;

        let server = loop {
            match new_server(path, &descriptor, true) {
                Ok(ret) => break ret,
                Err(err) if err.raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) => {
                    return Err(get_err(err));
                }
                Err(_) if Instant::now() >= deadline => {
                    return Err(Error::internal(format!(
                        "Another Octelium daemon is already serving at {}",
                        path.display()
                    )));
                }
                Err(_) => tokio::time::sleep(RETRY_INTERVAL).await,
            }
        };

        Ok(Self {
            path: path.to_path_buf(),
            descriptor,
            server,
        })
    }

    pub fn into_incoming(
        self,
    ) -> (
        ReceiverStream<io::Result<PipeConnection>>,
        AbortOnDropHandle<()>,
    ) {
        let (tx, rx) = mpsc::channel(1);
        let task = tokio::spawn(self.run(tx));

        (ReceiverStream::new(rx), AbortOnDropHandle::new(task))
    }

    async fn run(mut self, tx: mpsc::Sender<io::Result<PipeConnection>>) {
        loop {
            match self.accept().await {
                Ok(conn) => {
                    if tx.send(Ok(conn)).await.is_err() {
                        return;
                    }
                }
                Err(err) => {
                    log::warn!("Could not accept a connection: {err}");
                    tokio::time::sleep(RETRY_INTERVAL).await;
                }
            }
        }
    }

    async fn accept(&mut self) -> io::Result<PipeConnection> {
        if let Err(err) = self.server.connect().await {
            let _ = self.server.disconnect();
            return Err(err);
        }

        let next = new_server(&self.path, &self.descriptor, false)?;

        Ok(PipeConnection::new(std::mem::replace(
            &mut self.server,
            next,
        )))
    }
}

fn new_server(
    path: &Path,
    descriptor: &SecurityDescriptor,
    is_first: bool,
) -> io::Result<NamedPipeServer> {
    let mut attributes = descriptor.get_attributes();

    unsafe {
        ServerOptions::new()
            .first_pipe_instance(is_first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(path, (&raw mut attributes).cast())
    }
}

#[derive(Debug, Clone)]
pub struct PipeConnectInfo {
    pub user: Option<User>,
}

pub struct PipeConnection {
    inner: NamedPipeServer,
    user: Option<User>,
}

impl PipeConnection {
    fn new(inner: NamedPipeServer) -> Self {
        let user = User::from_pipe(&inner)
            .inspect_err(|err| log::warn!("Could not identify the OS user of a client: {err}"))
            .ok();

        Self { inner, user }
    }
}

impl Connected for PipeConnection {
    type ConnectInfo = PipeConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        PipeConnectInfo {
            user: self.user.clone(),
        }
    }
}

impl AsyncRead for PipeConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PipeConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::fs::OpenOptionsExt;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ClientOptions;
    use tokio_stream::StreamExt;
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;

    use super::*;

    fn get_path(name: &str) -> PathBuf {
        format!(r"\\.\pipe\octelium-daemon-{name}-{}", std::process::id()).into()
    }

    #[tokio::test]
    async fn test_listener() {
        let path = get_path("listener");
        let lis = Listener::new(&path).await.unwrap();
        assert!(Listener::new(&path).await.is_err());

        let (mut incoming, guard) = lis.into_incoming();

        for _ in 0..3 {
            let mut client = loop {
                match ClientOptions::new().open(&path) {
                    Ok(ret) => break ret,
                    Err(err) => assert_eq!(err.raw_os_error(), Some(ERROR_PIPE_BUSY as i32)),
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };

            let mut conn = incoming.next().await.unwrap().unwrap();
            let user = conn.connect_info().user.unwrap();
            assert_eq!(user, User::current().unwrap());

            client.write_all(b"ping").await.unwrap();
            let mut buf = [0; 4];
            conn.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
            conn.write_all(b"pong").await.unwrap();
            client.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"pong");
        }

        drop(guard);
        assert!(tokio::time::timeout(Duration::from_secs(10), async {
            while incoming.next().await.is_some() {}
        })
        .await
        .is_ok());
        Listener::new(&path).await.unwrap();
    }

    #[tokio::test]
    async fn test_listener_restricted_client() {
        let path = get_path("restricted");
        let (mut incoming, _guard) = Listener::new(&path).await.unwrap().into_incoming();

        let client = std::fs::OpenOptions::new()
            .access_mode(0x12019b)
            .open(&path)
            .unwrap();
        assert!(incoming.next().await.unwrap().is_ok());
        drop(client);
    }
}

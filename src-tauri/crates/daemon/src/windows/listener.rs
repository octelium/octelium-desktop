use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use octelium_client::error::{Error, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::task::AbortOnDropHandle;
use tonic::transport::server::Connected;
use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;

use super::security::SecurityDescriptor;
use super::User;

const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x12019b;;;AU)";
const LISTEN_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_INTERVAL: Duration = Duration::from_millis(100);

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_BUFFER_LEN: usize = 1024;
const MAX_HANDSHAKES: usize = 64;
const MAX_USER_CONNECTIONS: usize = 32;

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
        let connections = Connections::default();
        let mut handshakes = JoinSet::new();

        loop {
            tokio::select! {
                _ = tx.closed() => return,
                Some(_) = handshakes.join_next() => {}
                ret = self.accept() => match ret {
                    Ok(_) if handshakes.len() >= MAX_HANDSHAKES => {
                        log::warn!("Rejected a client since there are too many pending clients");
                    }
                    Ok(pipe) => {
                        let connections = connections.clone();
                        let tx = tx.clone();

                        handshakes.spawn(async move {
                            match PipeConnection::new(pipe, &connections).await {
                                Ok(conn) => {
                                    let _ = tx.send(Ok(conn)).await;
                                }
                                Err(err) => log::debug!("Rejected a client: {err}"),
                            }
                        });
                    }
                    Err(err) => {
                        log::warn!("Could not accept a connection: {err}");
                        tokio::time::sleep(RETRY_INTERVAL).await;
                    }
                }
            }
        }
    }

    async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        if let Err(err) = self.server.connect().await {
            let _ = self.server.disconnect();
            return Err(err);
        }

        let next = new_server(&self.path, &self.descriptor, false)?;

        Ok(std::mem::replace(&mut self.server, next))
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

#[derive(Clone, Default)]
struct Connections {
    users: Arc<Mutex<HashMap<String, usize>>>,
}

impl Connections {
    fn add(&self, user: &User) -> Option<ConnectionGuard> {
        let id = user.id();

        let mut users = self.users.lock().unwrap();
        let count = users.entry(id.clone()).or_default();
        if *count >= MAX_USER_CONNECTIONS {
            return None;
        }
        *count += 1;

        Some(ConnectionGuard {
            id,
            connections: self.clone(),
        })
    }
}

struct ConnectionGuard {
    id: String,
    connections: Connections,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let mut users = self.connections.users.lock().unwrap();
        if let Some(count) = users.get_mut(&self.id) {
            *count -= 1;
            if *count == 0 {
                users.remove(&self.id);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct PipeConnectInfo {
    pub user: User,
}

pub struct PipeConnection {
    inner: NamedPipeServer,
    user: User,
    received: Vec<u8>,
    _guard: ConnectionGuard,
}

impl PipeConnection {
    async fn new(mut inner: NamedPipeServer, connections: &Connections) -> io::Result<Self> {
        let mut received = vec![0; HANDSHAKE_BUFFER_LEN];
        let len = tokio::time::timeout(HANDSHAKE_TIMEOUT, inner.read(&mut received)).await??;
        if len == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        received.truncate(len);

        let user = User::from_pipe(&inner).inspect_err(|err| {
            log::warn!("Could not identify the OS user of a client: {err}");
        })?;

        let guard = connections.add(&user).ok_or_else(|| {
            log::warn!("The OS user {} has too many connections", user.id());
            io::Error::from(io::ErrorKind::QuotaExceeded)
        })?;

        Ok(Self {
            inner,
            user,
            received,
            _guard: guard,
        })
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
        if self.received.is_empty() {
            return Pin::new(&mut self.inner).poll_read(cx, buf);
        }

        let len = self.received.len().min(buf.remaining());
        buf.put_slice(&self.received[..len]);
        self.received.drain(..len);

        Poll::Ready(Ok(()))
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
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
    use tokio_stream::StreamExt;
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
    use windows_sys::Win32::Storage::FileSystem::SECURITY_ANONYMOUS;

    use super::*;

    fn get_path(name: &str) -> PathBuf {
        format!(r"\\.\pipe\octelium-daemon-{name}-{}", std::process::id()).into()
    }

    async fn open(path: &Path, opts: &ClientOptions) -> NamedPipeClient {
        loop {
            match opts.open(path) {
                Ok(ret) => return ret,
                Err(err) => assert_eq!(err.raw_os_error(), Some(ERROR_PIPE_BUSY as i32)),
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn test_listener() {
        let path = get_path("listener");
        let lis = Listener::new(&path).await.unwrap();
        assert!(Listener::new(&path).await.is_err());

        let (mut incoming, guard) = lis.into_incoming();

        for _ in 0..3 {
            let mut client = open(&path, &ClientOptions::new()).await;
            client.write_all(b"ping").await.unwrap();

            let mut conn = incoming.next().await.unwrap().unwrap();
            assert_eq!(conn.connect_info().user, User::current().unwrap());

            let mut buf = [0; 4];
            conn.read_exact(&mut buf[..1]).await.unwrap();
            conn.read_exact(&mut buf[1..]).await.unwrap();
            assert_eq!(&buf, b"ping");

            client.write_all(b"ping").await.unwrap();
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

        let mut client = std::fs::OpenOptions::new()
            .access_mode(0x12019b)
            .open(&path)
            .unwrap();
        client.write_all(b"ping").unwrap();
        assert!(incoming.next().await.unwrap().is_ok());
        drop(client);
    }

    #[tokio::test]
    async fn test_listener_rejected_clients() {
        let path = get_path("rejected");
        let (mut incoming, _guard) = Listener::new(&path).await.unwrap().into_incoming();

        let _idle = open(&path, &ClientOptions::new()).await;
        drop(open(&path, &ClientOptions::new()).await);

        let mut opts = ClientOptions::new();
        opts.security_qos_flags(SECURITY_ANONYMOUS);
        let mut anonymous = open(&path, &opts).await;
        anonymous.write_all(b"ping").await.unwrap();
        let mut buf = [0; 4];
        assert!(anonymous.read_exact(&mut buf).await.is_err());

        let mut client = open(&path, &ClientOptions::new()).await;
        client.write_all(b"pong").await.unwrap();
        let mut conn = incoming.next().await.unwrap().unwrap();
        conn.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
    }

    #[test]
    fn test_connections() {
        let connections = Connections::default();
        let user = User::current().unwrap();
        let other: User = "S-1-5-21-1-2-3-1001".parse().unwrap();

        let mut guards: Vec<_> = (0..MAX_USER_CONNECTIONS)
            .map(|_| connections.add(&user).unwrap())
            .collect();
        assert!(connections.add(&user).is_none());
        assert!(connections.add(&other).is_some());

        guards.pop();
        guards.push(connections.add(&user).unwrap());
        drop(guards);
        assert!(connections.users.lock().unwrap().is_empty());
    }
}

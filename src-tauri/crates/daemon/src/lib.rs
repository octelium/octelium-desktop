#![cfg(unix)]

mod listener;
mod owner;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use octelium_client::api::daemonv1::main_service_server::MainServiceServer;
use octelium_client::cluster::ChannelFactory;
use octelium_client::error::{Error, Result};
use octelium_client::service::ClientService;
use octelium_client::tunnel::TunnelFactory;
use tokio_stream::wrappers::UnixListenerStream;
use tokio_util::sync::CancellationToken;
use tonic::transport::Server;

pub use owner::OwnerPolicy;

use listener::Listener;
use owner::Owner;

const DEFAULT_SOCKET_PATH: &str = "/var/run/octelium/daemon.sock";
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(target_os = "macos")]
const DEFAULT_STATE_DIR: &str = "/Library/Application Support/Octelium Desktop/daemon-state";
#[cfg(not(target_os = "macos"))]
const DEFAULT_STATE_DIR: &str = "/var/lib/octelium-desktop";

pub struct Opts {
    pub listen_address: PathBuf,
    pub state_dir: PathBuf,
    pub owner_id: Option<u32>,
    pub owner_policy: OwnerPolicy,
    pub version: String,
    pub channels: ChannelFactory,
    pub tunnels: Arc<dyn TunnelFactory>,
}

pub fn get_default_address() -> PathBuf {
    get_env("OCTELIUM_DAEMON_SOCKET").unwrap_or_else(|| DEFAULT_SOCKET_PATH.into())
}

pub fn get_default_state_dir() -> PathBuf {
    get_env("OCTELIUM_DAEMON_STATE_DIR").unwrap_or_else(|| {
        get_env("OCTELIUM_HOME")
            .unwrap_or_else(|| DEFAULT_STATE_DIR.into())
            .join("liboctelium")
    })
}

fn get_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|itm| !itm.is_empty())
        .map(PathBuf::from)
}

pub async fn run(opts: Opts, cancel: CancellationToken) -> Result<()> {
    let listener = Listener::new(&opts.listen_address).await?;

    let owner = Owner::new(&opts);
    if let Some(id) = opts.owner_id {
        owner.bind(id).await?;
    }

    log::info!("Running the daemon at {}", opts.listen_address.display());

    let (lis, _lock) = listener.into_parts();
    let server_cancel = CancellationToken::new();
    let server = tokio::spawn({
        let server_cancel = server_cancel.clone();
        let svc = ClientService::new(owner.clone(), opts.version);

        async move {
            Server::builder()
                .add_service(MainServiceServer::new(svc))
                .serve_with_incoming_shutdown(
                    UnixListenerStream::new(lis),
                    server_cancel.cancelled(),
                )
                .await
        }
    });
    tokio::pin!(server);

    let ret = tokio::select! {
        _ = cancel.cancelled() => None,
        ret = &mut server => Some(ret),
    };

    log::info!("Shutting down the daemon");

    owner.close().await;
    server_cancel.cancel();

    let ret = match ret {
        Some(ret) => ret,
        None => match tokio::time::timeout(GRACEFUL_STOP_TIMEOUT, &mut server).await {
            Ok(ret) => ret,
            Err(_) => {
                log::debug!("Timed out gracefully stopping the daemon server");
                server.abort();
                return Ok(());
            }
        },
    };

    ret.map_err(|err| Error::internal(err.to_string()))?
        .map_err(|err| Error::internal(format!("Could not serve the daemon API: {err}")))
}

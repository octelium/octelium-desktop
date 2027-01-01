#![cfg(any(unix, windows))]

mod owner;
#[cfg_attr(unix, path = "unix/mod.rs")]
#[cfg_attr(windows, path = "windows/mod.rs")]
mod platform;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use octelium_client::api::daemonv1::main_service_server::MainServiceServer;
use octelium_client::cluster::ChannelFactory;
use octelium_client::error::{Error, Result};
use octelium_client::policy::PolicySource;
use octelium_client::service::ClientService;
use octelium_client::tunnel::TunnelFactory;
use tokio_util::sync::CancellationToken;
use tonic::transport::Server;

pub use owner::OwnerPolicy;
pub use platform::{create_private_dir, User};

use owner::Owner;
use platform::Listener;

const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(5);
const OWNER_CLOSE_TIMEOUT: Duration = Duration::from_secs(25);

pub struct Opts {
    pub listen_address: PathBuf,
    pub state_dir: PathBuf,
    pub owner: Option<User>,
    pub owner_policy: OwnerPolicy,
    pub version: String,
    pub channels: ChannelFactory,
    pub tunnels: Arc<dyn TunnelFactory>,
    pub policy: PolicySource,
    pub on_ready: Box<dyn FnOnce() + Send>,
}

pub fn get_default_address() -> PathBuf {
    get_env("OCTELIUM_DAEMON_SOCKET").unwrap_or_else(|| platform::DEFAULT_ADDRESS.into())
}

pub fn get_default_state_dir() -> PathBuf {
    get_env("OCTELIUM_DAEMON_STATE_DIR").unwrap_or_else(|| {
        get_state_dir(&get_env("OCTELIUM_HOME").unwrap_or_else(platform::get_default_home_dir))
    })
}

pub fn get_state_dir(home_dir: &Path) -> PathBuf {
    home_dir.join("liboctelium")
}

fn get_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|itm| !itm.is_empty())
        .map(PathBuf::from)
}

pub async fn run(opts: Opts, cancel: CancellationToken) -> Result<()> {
    let listener = Listener::new(&opts.listen_address).await?;

    let owner = Owner::new(&opts);
    if let Some(user) = &opts.owner {
        owner.bind(user).await?;
    }

    log::info!("Running the daemon at {}", opts.listen_address.display());
    (opts.on_ready)();

    let (incoming, _guard) = listener.into_incoming();
    let server_cancel = CancellationToken::new();
    let server = tokio::spawn({
        let server_cancel = server_cancel.clone();
        let svc = ClientService::new(owner.clone(), opts.version);

        async move {
            Server::builder()
                .add_service(MainServiceServer::new(svc))
                .serve_with_incoming_shutdown(incoming, server_cancel.cancelled())
                .await
        }
    });
    tokio::pin!(server);

    let ret = tokio::select! {
        _ = cancel.cancelled() => None,
        ret = &mut server => Some(ret),
    };

    log::info!("Shutting down the daemon");

    if tokio::time::timeout(OWNER_CLOSE_TIMEOUT, owner.close())
        .await
        .is_err()
    {
        log::warn!("Timed out closing the client of the daemon owner");
    }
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

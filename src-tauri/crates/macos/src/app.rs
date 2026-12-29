use std::sync::Arc;

use http::Extensions;
use nix::unistd::{Uid, User};
use octelium_client::api::daemonv1::{action, Principal};
use octelium_client::auth::Callback;
use octelium_client::cluster::get_channel_factory;
use octelium_client::db::Db;
use octelium_client::error::{Error, Result};
use octelium_client::network::run_network_monitor;
use octelium_client::secret::{get_or_create_installation_id, get_or_create_state_key};
use octelium_client::service::{get_in_process_channel, ClientProvider, ClientService};
use octelium_client::session::DeviceInfo;
use octelium_client::vpn::{run_vpn_monitor, VpnConnector};
use octelium_client::{Client, ClientOpts};
use tokio::sync::OnceCell;
use tonic::transport::Channel;
use tonic::Status;

use crate::config::{self, Config};
use crate::login;
use crate::vpn::VpnManager;

#[derive(Clone)]
pub struct AppClient {
    user_agent: String,
    client: Arc<OnceCell<Client>>,
}

impl AppClient {
    pub fn new(user_agent: impl Into<String>) -> Self {
        Self {
            user_agent: user_agent.into(),
            client: Arc::default(),
        }
    }

    pub fn is_supported() -> bool {
        config::has_tunnel_extension()
    }

    pub fn get_channel(&self, version: &str) -> Channel {
        get_in_process_channel(ClientService::new(self.clone(), version))
    }

    pub async fn open_login_url(&self, operation_id: &str) -> Result<()> {
        let client = self.get().await?;

        let op = client.get_operation(operation_id)?;
        let Some(action::Type::OpenUrl(action)) = op.action.and_then(|itm| itm.r#type) else {
            return Err(Error::failed_precondition(format!(
                "The Operation {operation_id} is not waiting for the browser"
            )));
        };

        let operation_id = operation_id.to_string();
        tokio::spawn(async move {
            let mut rx = client.subscribe();
            let is_done = rx.wait_for(|_| {
                client
                    .get_operation(&operation_id)
                    .map_or(true, |itm| itm.completed_at.is_some())
            });

            let ret = tokio::select! {
                _ = is_done => {
                    login::cancel_login();
                    return;
                }
                ret = login::open_login_url(&action.url) => ret,
            };

            let ret = match ret {
                Ok(Some(url)) => client.complete_authentication(&operation_id, &url),
                Ok(None) => return,
                Err(err) => Err(err),
            };
            if let Err(err) = ret {
                log::debug!("Could not complete the authentication: {err}");
                let _ = client.cancel_operation(&operation_id);
            }
        });

        Ok(())
    }

    async fn get(&self) -> Result<Client> {
        self.client
            .get_or_try_init(|| new_client(&self.user_agent))
            .await
            .cloned()
    }
}

#[tonic::async_trait]
impl ClientProvider for AppClient {
    async fn get_client(&self, _: &Extensions) -> std::result::Result<(Client, Principal), Status> {
        let client = self.get().await.map_err(|err| {
            log::error!("Could not open the local Octelium state: {err}");
            Status::unavailable(err.to_string())
        })?;

        let uid = Uid::current();

        Ok((
            client,
            Principal {
                id: uid.to_string(),
                name: User::from_uid(uid)
                    .ok()
                    .flatten()
                    .map(|itm| itm.name)
                    .unwrap_or_default(),
            },
        ))
    }
}

async fn new_client(user_agent: &str) -> Result<Client> {
    let cfg = Config::load()?;
    let state_dir = cfg.get_state_dir()?;
    let store = cfg.get_secret_store();

    let db = Db::open(&state_dir, &get_or_create_state_key(&store, &state_dir)?)?;
    let installation_id = get_or_create_installation_id(&store)?;
    let vpn = VpnManager::new(&cfg).await?;

    let ret = Client::new(ClientOpts {
        db,
        device: DeviceInfo {
            installation_id,
            name: get_device_name(),
        },
        channels: get_channel_factory(user_agent),
        callback: Callback::App,
        connector: Arc::new(VpnConnector::new(vpn.clone())),
    })?;

    tokio::spawn(run_vpn_monitor(ret.clone(), vpn));

    let client = ret.clone();
    tokio::spawn(async move { run_network_monitor(client.network()).await });

    Ok(ret)
}

pub(crate) fn get_device_name() -> String {
    nix::unistd::gethostname()
        .ok()
        .and_then(|itm| itm.into_string().ok())
        .unwrap_or_default()
}

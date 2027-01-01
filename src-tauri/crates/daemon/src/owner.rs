use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use octelium_client::api::daemonv1::Principal;
use octelium_client::auth::Callback;
use octelium_client::cluster::ChannelFactory;
use octelium_client::connector::TunnelConnector;
use octelium_client::db::Db;
use octelium_client::device::HostDevice;
use octelium_client::error::{Error, Result};
use octelium_client::network::run_network_monitor;
use octelium_client::policy::PolicySource;
use octelium_client::secret::get_or_create_state_key;
use octelium_client::service::ClientProvider;
use octelium_client::tunnel::TunnelFactory;
use octelium_client::{Client, ClientOpts};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tonic::{async_trait, Code, Extensions, Status};

use crate::platform::{create_private_dir, new_secret_store, User};
use crate::Opts;

const LOGIN_SESSION_TIMEOUT: Duration = Duration::from_secs(10);
const USER_NAME_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OwnerPolicy {
    #[default]
    LoginSession,
    FirstCaller,
}

impl FromStr for OwnerPolicy {
    type Err = String;

    fn from_str(arg: &str) -> std::result::Result<Self, String> {
        match arg {
            "login-session" => Ok(Self::LoginSession),
            "first-caller" => Ok(Self::FirstCaller),
            _ => Err(format!("Invalid owner policy: {arg}")),
        }
    }
}

#[derive(Clone)]
pub struct Owner {
    inner: Arc<Inner>,
}

struct Inner {
    state_dir: PathBuf,
    owner: Option<User>,
    owner_policy: OwnerPolicy,
    channels: ChannelFactory,
    tunnels: Arc<dyn TunnelFactory>,
    policy: PolicySource,
    closed: CancellationToken,
    bound: Mutex<Option<Bound>>,
}

struct Bound {
    client: Client,
    principal: Principal,
}

impl Owner {
    pub fn new(opts: &Opts) -> Self {
        Self {
            inner: Arc::new(Inner {
                state_dir: opts.state_dir.clone(),
                owner: opts.owner.clone(),
                owner_policy: opts.owner_policy,
                channels: opts.channels.clone(),
                tunnels: opts.tunnels.clone(),
                policy: opts.policy.clone(),
                closed: CancellationToken::new(),
                bound: Mutex::new(None),
            }),
        }
    }

    pub async fn bind(&self, user: &User) -> Result<(Client, Principal)> {
        let id = user.id();
        let mut bound = self.inner.bound.lock().await;

        if self.inner.closed.is_cancelled() {
            return Err(get_closed_error());
        }

        if let Some(itm) = bound.as_ref() {
            if itm.principal.id != id {
                return Err(get_owner_error(&get_display_name(&itm.principal)));
            }

            return Ok((itm.client.clone(), itm.principal.clone()));
        }

        let name = tokio::select! {
            _ = self.inner.closed.cancelled() => return Err(get_closed_error()),
            ret = self.check_user(user) => ret?,
        };

        let client = self.new_client(&id)?;
        let principal = Principal { id, name };

        log::info!(
            "Bound the daemon to its owner {}",
            get_display_name(&principal)
        );

        client.auto_connect();

        *bound = Some(Bound {
            client: client.clone(),
            principal: principal.clone(),
        });

        Ok((client, principal))
    }

    pub async fn close(&self) {
        self.inner.closed.cancel();

        if let Some(itm) = self.inner.bound.lock().await.take() {
            itm.client.close().await;
        }
    }

    fn new_client(&self, id: &str) -> Result<Client> {
        let dir = self.inner.state_dir.join("users").join(id);
        for dir in [&self.inner.state_dir, &dir] {
            create_private_dir(dir).map_err(|err| {
                Error::internal(format!(
                    "Could not create the state directory {}: {err}",
                    dir.display()
                ))
            })?;
        }

        let store = new_secret_store(&dir);

        let ret = Client::new(ClientOpts {
            db: Db::open(&dir, &get_or_create_state_key(&store, &dir)?)?,
            device: Arc::new(HostDevice::new(Some(id.to_string()))),
            channels: self.inner.channels.clone(),
            callback: Callback::Loopback,
            connector: Arc::new(TunnelConnector {
                tunnels: self.inner.tunnels.clone(),
                host: None,
            }),
            policy: self.inner.policy.clone(),
        })?;

        let client = ret.clone();
        let closed = self.inner.closed.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = closed.cancelled() => {}
                _ = run_network_monitor(client.network()) => {}
                _ = client.network().run_wake_monitor() => {}
            }
        });

        Ok(ret)
    }

    async fn check_user(&self, user: &User) -> Result<String> {
        match &self.inner.owner {
            Some(owner) if owner.id() != user.id() => return Err(get_owner_error(&owner.id())),
            Some(_) => {}
            None => self.check_policy(user).await?,
        }

        let itm = user.clone();
        let task = tokio::task::spawn_blocking(move || itm.name());
        let ret = tokio::time::timeout(USER_NAME_TIMEOUT, task).await;
        if ret.is_err() {
            log::warn!("Timed out getting the name of the OS user {}", user.id());
        }

        Ok(ret
            .ok()
            .and_then(|itm| itm.ok())
            .flatten()
            .unwrap_or_default())
    }

    async fn check_policy(&self, user: &User) -> Result<()> {
        if self.inner.owner_policy != OwnerPolicy::LoginSession || user.is_superuser() {
            return Ok(());
        }

        match tokio::time::timeout(LOGIN_SESSION_TIMEOUT, user.has_login_session()).await {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(Error::status(
                Code::PermissionDenied,
                "This Octelium daemon can only be owned by an OS user that has a login session",
            )),
            Ok(Err(err)) => {
                log::warn!(
                    "Could not check whether the OS user {} has a login session: {err}. Accepting it as the owner of the daemon",
                    user.id()
                );
                Ok(())
            }
            Err(_) => Err(Error::status(
                Code::Unavailable,
                "Could not check whether the OS user has a login session",
            )),
        }
    }
}

#[async_trait]
impl ClientProvider for Owner {
    async fn get_client(
        &self,
        ext: &Extensions,
    ) -> std::result::Result<(Client, Principal), Status> {
        let user = User::from_extensions(ext)
            .ok_or_else(|| Status::unauthenticated("Could not identify the OS user"))?;

        Ok(self.bind(&user).await?)
    }
}

fn get_closed_error() -> Error {
    Error::status(Code::Unavailable, "The daemon is shutting down")
}

fn get_owner_error(name: &str) -> Error {
    Error::status(
        Code::PermissionDenied,
        format!("This Octelium daemon is owned by the OS user {name}"),
    )
}

fn get_display_name(arg: &Principal) -> String {
    if arg.name.is_empty() {
        return arg.id.clone();
    }

    arg.name.clone()
}

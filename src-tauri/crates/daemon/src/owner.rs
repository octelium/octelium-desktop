use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use nix::unistd::{Uid, User};
use octelium_client::api::daemonv1::Principal;
use octelium_client::auth::Callback;
use octelium_client::cluster::ChannelFactory;
use octelium_client::connector::TunnelConnector;
use octelium_client::db::Db;
use octelium_client::error::{Error, Result};
use octelium_client::network::run_network_monitor;
use octelium_client::secret::{
    get_or_create_installation_id, get_or_create_state_key, FileSecretStore,
};
use octelium_client::service::ClientProvider;
use octelium_client::session::DeviceInfo;
use octelium_client::tunnel::TunnelFactory;
use octelium_client::{Client, ClientOpts};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tonic::transport::server::UdsConnectInfo;
use tonic::{async_trait, Code, Extensions, Status};

use crate::Opts;

const LOGIN_SESSION_TIMEOUT: Duration = Duration::from_secs(10);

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
    owner_id: Option<u32>,
    owner_policy: OwnerPolicy,
    channels: ChannelFactory,
    tunnels: Arc<dyn TunnelFactory>,
    closed: CancellationToken,
    bound: Mutex<Option<Bound>>,
}

struct Bound {
    id: u32,
    client: Client,
    principal: Principal,
}

impl Owner {
    pub fn new(opts: &Opts) -> Self {
        Self {
            inner: Arc::new(Inner {
                state_dir: opts.state_dir.clone(),
                owner_id: opts.owner_id,
                owner_policy: opts.owner_policy,
                channels: opts.channels.clone(),
                tunnels: opts.tunnels.clone(),
                closed: CancellationToken::new(),
                bound: Mutex::new(None),
            }),
        }
    }

    pub async fn bind(&self, id: u32) -> Result<(Client, Principal)> {
        let mut bound = self.inner.bound.lock().await;

        if self.inner.closed.is_cancelled() {
            return Err(Error::status(
                Code::Unavailable,
                "The daemon is shutting down",
            ));
        }

        if let Some(itm) = bound.as_ref() {
            if itm.id != id {
                return Err(get_owner_error(&get_display_name(&itm.principal)));
            }

            return Ok((itm.client.clone(), itm.principal.clone()));
        }

        if let Some(owner_id) = self.inner.owner_id {
            if owner_id != id {
                return Err(get_owner_error(&owner_id.to_string()));
            }
        } else {
            self.check_policy(id).await?;
        }

        let principal = Principal {
            id: id.to_string(),
            name: User::from_uid(Uid::from_raw(id))
                .ok()
                .flatten()
                .map(|itm| itm.name)
                .unwrap_or_default(),
        };
        let client = self.new_client(id)?;

        log::info!(
            "Bound the daemon to its owner {}",
            get_display_name(&principal)
        );

        client.auto_connect();

        *bound = Some(Bound {
            id,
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

    fn new_client(&self, id: u32) -> Result<Client> {
        let dir = self.inner.state_dir.join("users").join(id.to_string());
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|err| {
                Error::internal(format!(
                    "Could not create the state directory {}: {err}",
                    dir.display()
                ))
            })?;

        let store = FileSecretStore::new(&dir);

        let ret = Client::new(ClientOpts {
            db: Db::open(&dir, &get_or_create_state_key(&store, &dir)?)?,
            device: DeviceInfo {
                installation_id: get_or_create_installation_id(&store)?,
                name: get_hostname(),
            },
            channels: self.inner.channels.clone(),
            callback: Callback::Loopback,
            connector: Arc::new(TunnelConnector {
                tunnels: self.inner.tunnels.clone(),
                host: None,
            }),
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

    async fn check_policy(&self, id: u32) -> Result<()> {
        if self.inner.owner_policy != OwnerPolicy::LoginSession || id == 0 {
            return Ok(());
        }

        match tokio::time::timeout(LOGIN_SESSION_TIMEOUT, session::has_login_session(id)).await {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(Error::status(
                Code::PermissionDenied,
                "This Octelium daemon can only be owned by an OS user that has a login session",
            )),
            Ok(Err(err)) => {
                log::warn!(
                    "Could not check whether the OS user {id} has a login session: {err}. Accepting it as the owner of the daemon"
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
        let id = ext
            .get::<UdsConnectInfo>()
            .and_then(|itm| itm.peer_cred.as_ref())
            .map(|itm| itm.uid())
            .ok_or_else(|| Status::unauthenticated("Could not identify the OS user"))?;

        Ok(self.bind(id).await?)
    }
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

fn get_hostname() -> String {
    nix::unistd::gethostname()
        .ok()
        .and_then(|itm| itm.into_string().ok())
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
mod session {
    use std::os::unix::fs::MetadataExt;

    pub async fn has_login_session(id: u32) -> std::io::Result<bool> {
        Ok(std::fs::metadata("/dev/console")?.uid() == id)
    }
}

#[cfg(not(target_os = "macos"))]
mod session {
    use std::io::{Error, Result};

    use tokio::process::Command;

    const MAX_SESSION_ID_LEN: usize = 64;

    pub async fn has_login_session(id: u32) -> Result<bool> {
        let id = id.to_string();

        let out = match run_loginctl(&["--property=Sessions", "show-user", &id]).await {
            Ok(ret) => ret,
            Err(_) => {
                run_loginctl(&["--no-legend", "list-sessions"]).await?;
                return Ok(false);
            }
        };

        for itm in get_property(&out, "Sessions").split_whitespace() {
            if !is_valid_session_id(itm) {
                continue;
            }

            let Ok(out) = run_loginctl(&["--property=Class", "show-session", itm]).await else {
                continue;
            };
            if is_user_session_class(get_property(&out, "Class")) {
                return Ok(true);
            }
        }

        Ok(false)
    }

    async fn run_loginctl(args: &[&str]) -> Result<String> {
        let out = Command::new("loginctl")
            .arg("--no-pager")
            .args(args)
            .kill_on_drop(true)
            .output()
            .await?;
        if !out.status.success() {
            return Err(Error::other(format!("loginctl failed: {}", out.status)));
        }

        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn get_property<'a>(out: &'a str, name: &str) -> &'a str {
        out.lines()
            .filter_map(|itm| itm.trim().split_once('='))
            .find(|itm| itm.0 == name)
            .map(|itm| itm.1)
            .unwrap_or_default()
    }

    fn is_valid_session_id(arg: &str) -> bool {
        !arg.is_empty()
            && arg.len() <= MAX_SESSION_ID_LEN
            && arg.bytes().all(|itm| itm.is_ascii_alphanumeric())
    }

    fn is_user_session_class(arg: &str) -> bool {
        arg == "user" || arg.starts_with("user-")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn test_get_property() {
            let out = "Sessions=2 c1\nClass=user\n";
            assert_eq!(get_property(out, "Sessions"), "2 c1");
            assert_eq!(get_property(out, "Class"), "user");
            assert_eq!(get_property(out, "State"), "");
        }

        #[test]
        fn test_is_valid_session_id() {
            for (arg, expected) in [
                ("2", true),
                ("c1", true),
                ("", false),
                ("--all", false),
                ("1;2", false),
            ] {
                assert_eq!(is_valid_session_id(arg), expected, "{arg}");
            }
            assert!(!is_valid_session_id(&"1".repeat(MAX_SESSION_ID_LEN + 1)));
        }

        #[test]
        fn test_is_user_session_class() {
            for (arg, expected) in [
                ("user", true),
                ("user-early", true),
                ("greeter", false),
                ("manager", false),
                ("", false),
            ] {
                assert_eq!(is_user_session_class(arg), expected, "{arg}");
            }
        }
    }
}

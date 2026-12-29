#![cfg(unix)]

#[path = "../../client/tests/common/mod.rs"]
mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use octelium_client::api::daemonv1::authenticate_request::{
    AuthenticationToken, Browser, Type as AuthenticateType,
};
use octelium_client::api::daemonv1::authentication_status::State as AuthState;
use octelium_client::api::daemonv1::connection_status::State as ConnState;
use octelium_client::api::daemonv1::main_service_client::MainServiceClient;
use octelium_client::api::daemonv1::operation::State as OperationState;
use octelium_client::api::daemonv1::{
    action, AuthenticateRequest, CancelOperationRequest, ConnectRequest, DomainSettings,
    GetApiCredentialRequest, GetInfoRequest, GetStatusRequest, GetStatusResponse,
    UpdateDomainSettingsRequest, WatchStatusRequest,
};
use octelium_client::error::Result;
use octelium_daemon::{Opts, OwnerPolicy};
use tempfile::TempDir;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Streaming};

struct Daemon {
    cancel: CancellationToken,
    task: JoinHandle<Result<()>>,
}

impl Daemon {
    async fn stop(self) {
        self.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

struct Env {
    cluster: Cluster,
    tunnels: Arc<FakeTunnels>,
    dir: TempDir,
}

impl Env {
    async fn new() -> Self {
        Self {
            cluster: Cluster::new().await,
            tunnels: FakeTunnels::new(true),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn get_opts(&self) -> Opts {
        Opts {
            listen_address: self.get_address(),
            state_dir: self.dir.path().join("state"),
            owner_id: None,
            owner_policy: OwnerPolicy::FirstCaller,
            version: "1.2.3".to_string(),
            channels: self.cluster.channels(),
            tunnels: self.tunnels.clone(),
        }
    }

    fn get_address(&self) -> PathBuf {
        self.dir.path().join("daemon.sock")
    }

    async fn run(&self, opts: Opts) -> (Daemon, MainServiceClient<Channel>) {
        let cancel = CancellationToken::new();
        let task = tokio::spawn(octelium_daemon::run(opts, cancel.clone()));

        let address = self.get_address();
        wait_for(|| std::os::unix::net::UnixStream::connect(&address).ok()).await;

        (Daemon { cancel, task }, get_client(&address))
    }
}

fn get_client(address: &Path) -> MainServiceClient<Channel> {
    MainServiceClient::new(
        Endpoint::from_shared(format!("unix:{}", address.display()))
            .unwrap()
            .connect_lazy(),
    )
}

async fn wait_status(
    stream: &mut Streaming<GetStatusResponse>,
    mut f: impl FnMut(&GetStatusResponse) -> bool,
) -> GetStatusResponse {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ret = stream.message().await.unwrap().unwrap();
            if f(&ret) {
                return ret;
            }
        }
    })
    .await
    .unwrap()
}

fn auth_state(st: &GetStatusResponse) -> Option<AuthState> {
    Some(st.domains.first()?.authentication.as_ref()?.state())
}

fn conn_state(st: &GetStatusResponse) -> Option<ConnState> {
    Some(st.domains.first()?.connection.as_ref()?.state())
}

fn get_token_request() -> AuthenticateRequest {
    AuthenticateRequest {
        domain: DOMAIN.to_string(),
        r#type: Some(AuthenticateType::AuthenticationToken(AuthenticationToken {
            authentication_token: AUTHENTICATION_TOKEN.to_string(),
        })),
        ..Default::default()
    }
}

#[tokio::test]
async fn test_daemon() {
    let env = Env::new().await;
    let (daemon, mut c) = env.run(env.get_opts()).await;

    let uid = nix::unistd::getuid().as_raw();

    let info = c.get_info(GetInfoRequest {}).await.unwrap().into_inner();
    assert_eq!(info.version, "1.2.3");
    assert_eq!(info.api_major_version, 1);
    assert_eq!(info.principal.unwrap().id, uid.to_string());

    let mut stream = c
        .watch_status(WatchStatusRequest {})
        .await
        .unwrap()
        .into_inner();
    let st = wait_status(&mut stream, |_| true).await;
    assert_eq!(st.instance_id, info.instance_id);
    assert!(st.domains.is_empty());

    c.authenticate(get_token_request()).await.unwrap();
    wait_status(&mut stream, |itm| {
        auth_state(itm) == Some(AuthState::Authenticated)
    })
    .await;

    let ret = c
        .get_api_credential(GetApiCredentialRequest {
            domain: DOMAIN.to_string(),
            renew: false,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ret.access_token, "access-1");

    c.connect(ConnectRequest {
        domain: DOMAIN.to_string(),
        options: None,
    })
    .await
    .unwrap();
    wait_status(&mut stream, |itm| {
        conn_state(itm) == Some(ConnState::Connected)
    })
    .await;

    assert_eq!(
        c.connect(ConnectRequest {
            domain: DOMAIN.to_string(),
            options: None,
        })
        .await
        .unwrap_err()
        .code(),
        Code::FailedPrecondition
    );

    let state_dir = env
        .dir
        .path()
        .join("state")
        .join("users")
        .join(uid.to_string());
    for itm in ["octelium.db", "state-key", "installation-id"] {
        let mode = std::fs::metadata(state_dir.join(itm))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{itm}");
    }

    daemon.stop().await;
    assert!(env.tunnels.last().is_closed());
    loop {
        match stream.message().await {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(err) => {
                assert_eq!(err.code(), Code::Unavailable);
                break;
            }
        }
    }
}

#[tokio::test]
async fn test_daemon_browser() {
    let env = Env::new().await;
    let (daemon, mut c) = env.run(env.get_opts()).await;

    let op = c
        .authenticate(AuthenticateRequest {
            domain: DOMAIN.to_string(),
            r#type: Some(AuthenticateType::Browser(Browser::default())),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(op.state(), OperationState::WaitingForUser);
    let Some(action::Type::OpenUrl(itm)) = op.action.unwrap().r#type else {
        panic!("Invalid action");
    };
    assert!(itm.url.starts_with("https://example.com/login?"));

    let ret = c
        .cancel_operation(CancelOperationRequest { id: op.id })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ret.state(), OperationState::Canceled);

    daemon.stop().await;
}

#[tokio::test]
async fn test_daemon_restart() {
    let env = Env::new().await;
    let (daemon, mut c) = env.run(env.get_opts()).await;

    let op = c
        .authenticate(get_token_request())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(op.state(), OperationState::Running);
    c.update_domain_settings(UpdateDomainSettingsRequest {
        domain: DOMAIN.to_string(),
        settings: Some(DomainSettings {
            auto_connect: true,
            ..Default::default()
        }),
    })
    .await
    .unwrap();

    let mut stream = c
        .watch_status(WatchStatusRequest {})
        .await
        .unwrap()
        .into_inner();
    wait_status(&mut stream, |itm| {
        conn_state(itm) == Some(ConnState::Connected)
    })
    .await;
    daemon.stop().await;
    assert_eq!(env.tunnels.len(), 1);

    let (daemon, _) = env
        .run(Opts {
            owner_id: Some(nix::unistd::getuid().as_raw()),
            ..env.get_opts()
        })
        .await;
    wait_for(|| (env.tunnels.len() == 2).then_some(())).await;
    daemon.stop().await;
}

#[tokio::test]
async fn test_daemon_owner() {
    let env = Env::new().await;
    let uid = nix::unistd::getuid().as_raw();

    let (daemon, mut c) = env
        .run(Opts {
            owner_id: Some(uid + 1),
            ..env.get_opts()
        })
        .await;

    let err = c.get_status(GetStatusRequest {}).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);

    assert!(
        octelium_daemon::run(env.get_opts(), CancellationToken::new())
            .await
            .is_err()
    );

    daemon.stop().await;
}

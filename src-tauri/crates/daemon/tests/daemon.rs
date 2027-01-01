#![cfg(any(unix, windows))]

#[path = "../../client/tests/common/mod.rs"]
mod common;
mod ipc;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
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
use octelium_client::policy::Policy;
use octelium_daemon::{Opts, OwnerPolicy, User};
use tempfile::TempDir;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tonic::transport::Channel;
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
    starts: Arc<AtomicUsize>,
}

impl Env {
    async fn new() -> Self {
        Self {
            cluster: Cluster::new().await,
            tunnels: FakeTunnels::new(true),
            dir: tempfile::tempdir().unwrap(),
            starts: Arc::default(),
        }
    }

    fn get_opts(&self) -> Opts {
        let starts = self.starts.clone();

        Opts {
            listen_address: self.get_address(),
            state_dir: self.dir.path().join("state"),
            owner: None,
            owner_policy: OwnerPolicy::FirstCaller,
            version: "1.2.3".to_string(),
            channels: self.cluster.channels(),
            tunnels: self.tunnels.clone(),
            policy: Arc::new(Policy::default),
            on_ready: Box::new(move || {
                starts.fetch_add(1, Ordering::SeqCst);
            }),
        }
    }

    fn get_address(&self) -> PathBuf {
        ipc::get_address(self.dir.path())
    }

    async fn run(&self, opts: Opts) -> (Daemon, MainServiceClient<Channel>) {
        let cancel = CancellationToken::new();
        let task = tokio::spawn(octelium_daemon::run(opts, cancel.clone()));

        let client = ipc::wait_client(&self.get_address()).await;

        (Daemon { cancel, task }, client)
    }
}

fn get_other_user() -> User {
    let ret = if cfg!(windows) {
        "S-1-5-21-1-2-3-1001".to_string()
    } else {
        (User::current().unwrap().id().parse::<u32>().unwrap() + 1).to_string()
    };

    ret.parse().unwrap()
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

    let id = User::current().unwrap().id();

    let info = c.get_info(GetInfoRequest {}).await.unwrap().into_inner();
    assert_eq!(info.version, "1.2.3");
    assert_eq!(info.api_major_version, 1);
    let principal = info.principal.unwrap();
    assert_eq!(principal.id, id);
    assert!(!principal.name.is_empty());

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

    let state_dir = env.dir.path().join("state").join("users").join(id);
    for itm in ["octelium.db", "state-key"] {
        let info = std::fs::metadata(state_dir.join(itm)).unwrap();
        assert!(info.is_file(), "{itm}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            assert_eq!(info.permissions().mode() & 0o777, 0o600, "{itm}");
        }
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
            owner: Some(User::current().unwrap()),
            ..env.get_opts()
        })
        .await;
    wait_for(|| (env.tunnels.len() == 2).then_some(())).await;
    daemon.stop().await;
}

#[tokio::test]
async fn test_daemon_policy() {
    let env = Env::new().await;
    let (daemon, mut c) = env
        .run(Opts {
            policy: Arc::new(|| Policy {
                cluster_domains: Some(vec![DOMAIN.to_string()]),
                auto_connect: Some(true),
                ..Default::default()
            }),
            ..env.get_opts()
        })
        .await;

    let err = c
        .authenticate(AuthenticateRequest {
            domain: "example.org".to_string(),
            ..get_token_request()
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);

    c.authenticate(get_token_request()).await.unwrap();
    let mut stream = c
        .watch_status(WatchStatusRequest {})
        .await
        .unwrap()
        .into_inner();
    let ret = wait_status(&mut stream, |itm| {
        conn_state(itm) == Some(ConnState::Connected)
    })
    .await;
    assert_eq!(ret.domains.len(), 1);

    daemon.stop().await;
}

#[tokio::test]
async fn test_daemon_owner() {
    let env = Env::new().await;
    let (daemon, mut c) = env
        .run(Opts {
            owner: Some(get_other_user()),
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
    assert_eq!(env.starts.load(Ordering::SeqCst), 1);

    daemon.stop().await;
}

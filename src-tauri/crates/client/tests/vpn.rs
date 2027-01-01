mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use octelium_client::api::daemonv1::authenticate_request::{
    AuthenticationToken, Type as AuthenticateType,
};
use octelium_client::api::daemonv1::authentication_status::State as AuthState;
use octelium_client::api::daemonv1::connection_options::L3Mode;
use octelium_client::api::daemonv1::connection_status::State as ConnState;
use octelium_client::api::daemonv1::error::Code as ErrorCode;
use octelium_client::api::daemonv1::operation::{State as OperationState, Type as OperationType};
use octelium_client::api::daemonv1::{
    self, AuthenticateRequest, ConnectionOptions, DomainSettings, DomainState, GetStatusResponse,
    Operation,
};
use octelium_client::auth::Callback;
use octelium_client::connector::{Connector, TunnelConnector};
use octelium_client::db::Db;
use octelium_client::error::Result;
use octelium_client::policy::{Policy, PolicySource};
use octelium_client::tunnel::TunnelState;
use octelium_client::vpn::{
    handle_message, run_tunnel, run_vpn_monitor, Provider, Vpn, VpnConnector, VpnError,
    VpnErrorCode, VpnState, VpnStatus, VPN_MESSAGE_GET_STATUS,
};
use octelium_client::{Client, ClientOpts, Error};
use prost::Message;
use tempfile::TempDir;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tonic::Code;

struct Extension {
    client: Client,
    cancel: CancellationToken,
}

struct FakeVpn {
    cluster: Cluster,
    dir: std::path::PathBuf,
    tunnels: Arc<FakeTunnels>,
    status: watch::Sender<VpnStatus>,
    extension: Mutex<Option<Extension>>,
    last_err: Mutex<Option<daemonv1::Error>>,
    is_denied: Mutex<bool>,
    is_start_pending: Mutex<bool>,
    is_stop_denied: Mutex<bool>,
    is_unresponsive: Mutex<bool>,
    starts: Mutex<Vec<(ConnectionOptions, bool)>>,
    policy: Mutex<Policy>,
}

struct FakeProvider {
    vpn: Arc<FakeVpn>,
}

impl Provider for FakeProvider {
    fn on_started(&self, ret: std::result::Result<(), VpnError>) {
        match ret {
            Ok(()) => self.vpn.set_state(VpnState::Connected),
            Err(err) => self.cancel(err),
        }
    }

    fn on_status(&self) {
        self.vpn.status.send_modify(|itm| itm.revision += 1);
    }

    fn set_reasserting(&self, arg: bool) {
        self.vpn.set_state(if arg {
            VpnState::Reasserting
        } else {
            VpnState::Connected
        });
    }

    fn cancel(&self, err: VpnError) {
        *self.vpn.last_err.lock().unwrap() = Some(err.into());
        self.vpn.set_state(VpnState::Disconnecting);
    }
}

impl FakeVpn {
    fn get_policy_source(self: &Arc<Self>) -> PolicySource {
        let vpn = self.clone();
        Arc::new(move || vpn.policy.lock().unwrap().clone())
    }

    fn set_state(&self, state: VpnState) {
        self.status.send_modify(|itm| itm.state = state);
    }

    fn run(self: &Arc<Self>, domain: &str, opts: Option<ConnectionOptions>) {
        let client = Client::new(ClientOpts {
            db: Db::open(&self.dir, &[1; 32]).unwrap(),
            device: Arc::new(FakeDevice::default()),
            channels: self.cluster.channels(),
            callback: Callback::App,
            connector: Arc::new(TunnelConnector {
                tunnels: self.tunnels.clone(),
                host: None,
            }),
            policy: self.get_policy_source(),
        })
        .unwrap();

        let cancel = CancellationToken::new();
        *self.last_err.lock().unwrap() = None;
        *self.extension.lock().unwrap() = Some(Extension {
            client: client.clone(),
            cancel: cancel.clone(),
        });
        self.set_state(VpnState::Connecting);

        let vpn = self.clone();
        let domain = domain.to_string();
        tokio::spawn(async move {
            let provider = FakeProvider { vpn: vpn.clone() };
            run_tunnel(&client, &domain, opts, &provider, cancel).await;
            vpn.extension.lock().unwrap().take();
            vpn.set_state(VpnState::Disconnected);
        });
    }
}

struct SharedVpn(Arc<FakeVpn>);

#[tonic::async_trait]
impl Vpn for SharedVpn {
    fn subscribe(&self) -> watch::Receiver<VpnStatus> {
        self.0.status.subscribe()
    }

    async fn start(&self, domain: &str, opts: &ConnectionOptions, on_demand: bool) -> Result<()> {
        if *self.0.is_denied.lock().unwrap() {
            return Err(Error::status(Code::PermissionDenied, "Permission denied"));
        }

        if *self.0.is_start_pending.lock().unwrap() {
            std::future::pending::<()>().await;
        }

        self.0
            .starts
            .lock()
            .unwrap()
            .push((opts.clone(), on_demand));
        self.0.status.send_modify(|itm| {
            itm.domain = Some(domain.to_string());
            itm.is_on_demand = on_demand;
        });
        self.0.run(domain, Some(opts.clone()));

        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        if *self.0.is_stop_denied.lock().unwrap() {
            return Err(Error::internal("Could not save the VPN configuration"));
        }

        self.set_on_demand(false).await?;

        if let Some(itm) = self.0.extension.lock().unwrap().as_ref() {
            self.0.set_state(VpnState::Disconnecting);
            itm.cancel.cancel();
        }

        Ok(())
    }

    async fn set_on_demand(&self, arg: bool) -> Result<()> {
        self.0.status.send_modify(|itm| itm.is_on_demand = arg);
        Ok(())
    }

    async fn get_status(&self) -> Option<GetStatusResponse> {
        if *self.0.is_unresponsive.lock().unwrap() {
            return None;
        }

        let client = self
            .0
            .extension
            .lock()
            .unwrap()
            .as_ref()
            .map(|itm| itm.client.clone())?;

        assert!(handle_message(&client, &[]).is_none());
        let ret = handle_message(&client, &[VPN_MESSAGE_GET_STATUS])?;
        GetStatusResponse::decode(ret.as_slice()).ok()
    }

    async fn get_last_error(&self) -> Option<daemonv1::Error> {
        self.0.last_err.lock().unwrap().clone()
    }
}

struct Env {
    cluster: Cluster,
    vpn: Arc<FakeVpn>,
    dir: TempDir,
}

impl Env {
    async fn new(needs_connected: bool) -> Self {
        let cluster = Cluster::new().await;
        let dir = tempfile::tempdir().unwrap();

        Self {
            vpn: Arc::new(FakeVpn {
                cluster: cluster.clone(),
                dir: dir.path().to_path_buf(),
                tunnels: FakeTunnels::new(needs_connected),
                status: watch::Sender::default(),
                extension: Mutex::default(),
                last_err: Mutex::default(),
                is_denied: Mutex::default(),
                is_start_pending: Mutex::default(),
                is_stop_denied: Mutex::default(),
                is_unresponsive: Mutex::default(),
                starts: Mutex::default(),
                policy: Mutex::default(),
            }),
            cluster,
            dir,
        }
    }

    fn connector(&self) -> Arc<dyn Connector> {
        Arc::new(VpnConnector::new(Arc::new(SharedVpn(self.vpn.clone()))))
    }

    fn client(&self) -> Client {
        Client::new(ClientOpts {
            db: Db::open(self.dir.path(), &[1; 32]).unwrap(),
            device: Arc::new(FakeDevice::default()),
            channels: self.cluster.channels(),
            callback: Callback::App,
            connector: self.connector(),
            policy: self.vpn.get_policy_source(),
        })
        .unwrap()
    }

    async fn authenticated_client(&self) -> Client {
        let c = self.client();
        authenticate(&c, DOMAIN).await;
        c
    }

    fn provider_client(&self) -> Client {
        self.vpn
            .extension
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .client
            .clone()
    }

    fn is_active(&self) -> bool {
        self.vpn.status.borrow().is_active()
    }

    fn is_on_demand(&self) -> bool {
        self.vpn.status.borrow().is_on_demand
    }
}

async fn authenticate(c: &Client, domain: &str) {
    let op = c
        .authenticate(AuthenticateRequest {
            domain: domain.to_string(),
            r#type: Some(AuthenticateType::AuthenticationToken(AuthenticationToken {
                authentication_token: AUTHENTICATION_TOKEN.to_string(),
            })),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(wait_op(c, &op).await.state(), OperationState::Succeeded);
}

fn get_domain(c: &Client) -> DomainState {
    c.get_status()
        .domains
        .into_iter()
        .find(|itm| itm.domain == DOMAIN)
        .unwrap()
}

fn conn_state(c: &Client) -> ConnState {
    get_domain(c).connection.unwrap().state()
}

async fn wait_conn(c: &Client, state: ConnState) {
    wait_for(|| (conn_state(c) == state).then_some(())).await
}

async fn wait_op(c: &Client, op: &Operation) -> Operation {
    wait_for(|| {
        c.get_operation(&op.id)
            .ok()
            .filter(|itm| itm.completed_at.is_some())
    })
    .await
}

#[tokio::test]
async fn test_vpn() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;

    let op = c
        .connect(
            DOMAIN,
            Some(ConnectionOptions {
                mtu: 1300,
                ..Default::default()
            }),
        )
        .unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);

    let conn = get_domain(&c).connection.unwrap();
    assert_eq!(conn.state(), ConnState::Connected);
    assert!(conn.connected_at.is_some());
    assert_eq!(conn.addresses.len(), 1);
    assert_eq!(conn.options.unwrap().mtu, 1300);

    {
        let starts = env.vpn.starts.lock().unwrap();
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0].0.mtu, 1300);
        assert!(!starts[0].1);
    }

    let revision = c.get_status().revision;
    env.vpn.status.send_modify(|itm| itm.revision += 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(c.get_status().revision, revision);

    let op = c.disconnect(DOMAIN).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert_eq!(conn_state(&c), ConnState::Disconnected);
    assert!(!env.vpn.status.borrow().is_active());
    assert!(env.vpn.tunnels.last().is_closed());
    assert!(get_domain(&c).last_error.is_none());
    assert_eq!(env.cluster.state.lock().unwrap().disconnects, 1);
}

#[tokio::test]
async fn test_vpn_reconnect() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    let tunnel = env.vpn.tunnels.last();
    tunnel.set_status(TunnelState::Reconnecting, None);
    wait_conn(&c, ConnState::Reconnecting).await;
    assert_eq!(env.vpn.status.borrow().state, VpnState::Reasserting);

    tunnel.set_status(TunnelState::Connected, None);
    wait_conn(&c, ConnState::Connected).await;
    assert_eq!(env.vpn.status.borrow().state, VpnState::Connected);

    env.cluster.send_disconnect();
    wait_conn(&c, ConnState::Disconnected).await;
    assert_eq!(
        get_domain(&c).last_error.unwrap().code(),
        ErrorCode::ConnectionFailed
    );
}

#[tokio::test]
async fn test_vpn_errors() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;

    *env.vpn.is_denied.lock().unwrap() = true;
    let op = c.connect(DOMAIN, None).unwrap();
    let op = wait_op(&c, &op).await;
    assert_eq!(op.state(), OperationState::Failed);
    assert_eq!(op.error.unwrap().code(), ErrorCode::PermissionDenied);
    *env.vpn.is_denied.lock().unwrap() = false;

    env.cluster.state.lock().unwrap().connect_err = Some(Code::PermissionDenied);
    let op = c.connect(DOMAIN, None).unwrap();
    let op = wait_op(&c, &op).await;
    assert_eq!(op.state(), OperationState::Failed);
    assert_eq!(op.error.unwrap().code(), ErrorCode::PermissionDenied);
    assert_eq!(conn_state(&c), ConnState::Disconnected);
}

#[tokio::test]
async fn test_vpn_revoked_session() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    env.cluster.state.lock().unwrap().is_revoked = true;
    assert!(c.get_api_credential(DOMAIN, true).await.is_err());

    wait_conn(&c, ConnState::Disconnected).await;
    let state = get_domain(&c);
    assert_eq!(
        state.last_error.unwrap().code(),
        ErrorCode::AuthenticationRequired
    );
    assert_eq!(state.authentication.unwrap().state(), AuthState::LoggedOut);
    assert!(!env.is_active());
}

#[tokio::test]
async fn test_vpn_provider_revoked_session() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;
    c.update_domain_settings(
        DOMAIN,
        Some(DomainSettings {
            auto_connect: true,
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    wait_conn(&c, ConnState::Connected).await;
    assert!(env.is_on_demand());

    env.cluster.state.lock().unwrap().is_revoked = true;
    let provider = env.provider_client();
    assert!(provider.get_api_credential(DOMAIN, true).await.is_err());

    wait_conn(&provider, ConnState::Disconnected).await;
    wait_conn(&c, ConnState::Disconnected).await;
    let state = get_domain(&c);
    assert_eq!(
        state.last_error.unwrap().code(),
        ErrorCode::AuthenticationRequired
    );
    assert_eq!(state.authentication.unwrap().state(), AuthState::LoggedOut);
    wait_for(|| (!env.is_active()).then_some(())).await;
    assert!(!env.is_on_demand());
    assert!(env.vpn.tunnels.last().is_closed());
}

#[tokio::test]
async fn test_vpn_teardown_without_monitor() {
    for typ in [
        OperationType::Disconnect,
        OperationType::Logout,
        OperationType::Delete,
    ] {
        let env = Env::new(true).await;
        let c = env.authenticated_client().await;
        authenticate(&c, "example.org").await;
        authenticate(&c, DOMAIN).await;
        let op = c.connect(DOMAIN, None).unwrap();
        wait_op(&c, &op).await;

        let c = env.client();
        assert_eq!(conn_state(&c), ConnState::Disconnected);

        let op = c.disconnect("example.org").unwrap();
        assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
        assert!(env.is_active());

        let op = match typ {
            OperationType::Disconnect => c.disconnect(DOMAIN),
            OperationType::Logout => c.logout(DOMAIN),
            _ => c.delete_domain(DOMAIN),
        }
        .unwrap();
        assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
        assert!(!env.is_active(), "{typ:?}");
        assert!(env.vpn.tunnels.last().is_closed());
    }
}

#[tokio::test]
async fn test_vpn_teardown_failure() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    *env.vpn.is_stop_denied.lock().unwrap() = true;
    let op = c.disconnect(DOMAIN).unwrap();
    let op = wait_op(&c, &op).await;
    assert_eq!(op.state(), OperationState::Failed);
    assert!(get_domain(&c).last_error.is_some());
    assert!(env.is_active());

    let op = c.logout(DOMAIN).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Failed);
    let state = get_domain(&c);
    assert_eq!(state.authentication.unwrap().state(), AuthState::LoggedOut);
    assert!(state.last_error.is_some());

    *env.vpn.is_stop_denied.lock().unwrap() = false;
    let op = c.disconnect(DOMAIN).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert!(!env.is_active());
}

#[tokio::test]
async fn test_vpn_cancel_start() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;

    *env.vpn.is_start_pending.lock().unwrap() = true;
    let op = c.connect(DOMAIN, None).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    c.cancel_operation(&op.id).unwrap();
    wait_conn(&c, ConnState::Disconnected).await;

    c.connect(DOMAIN, None).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let op = c.disconnect(DOMAIN).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert!(env.vpn.starts.lock().unwrap().is_empty());
    assert!(!env.is_active());

    *env.vpn.is_start_pending.lock().unwrap() = false;
    let op = c.connect(DOMAIN, None).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
}

#[tokio::test]
async fn test_vpn_unresponsive() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;
    let conn = get_domain(&c).connection.unwrap();
    assert_eq!(conn.addresses.len(), 1);

    *env.vpn.is_unresponsive.lock().unwrap() = true;
    for _ in 0..3 {
        env.vpn.status.send_modify(|itm| itm.revision += 1);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(get_domain(&c).connection.unwrap(), conn);
}

#[tokio::test]
async fn test_handle_message_locked_state() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    let provider = env.provider_client();
    let lock = std::fs::File::open(env.dir.path().join("octelium.db.lock")).unwrap();
    lock.lock().unwrap();

    let at = std::time::Instant::now();
    let ret = handle_message(&provider, &[VPN_MESSAGE_GET_STATUS]).unwrap();
    assert!(at.elapsed() < Duration::from_secs(1));

    let ret = GetStatusResponse::decode(ret.as_slice()).unwrap();
    assert_eq!(ret.domains[0].domain, DOMAIN);
    assert_eq!(
        ret.domains[0].connection.as_ref().unwrap().state(),
        ConnState::Connected
    );
}

#[tokio::test]
async fn test_vpn_cancel() {
    let env = Env::new(false).await;
    let c = env.authenticated_client().await;

    let op = c.connect(DOMAIN, None).unwrap();
    wait_for(|| (env.vpn.tunnels.len() == 1).then_some(())).await;
    assert_eq!(
        c.cancel_operation(&op.id).unwrap().state(),
        OperationState::Canceled
    );
    wait_conn(&c, ConnState::Disconnected).await;
    assert!(!env.vpn.status.borrow().is_active());
    assert!(env.vpn.tunnels.last().is_closed());
}

#[tokio::test]
async fn test_vpn_exclusive() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;
    authenticate(&c, "example.org").await;

    let op = c.connect("example.org", None).unwrap();
    wait_op(&c, &op).await;
    assert_eq!(
        c.connect(DOMAIN, None).unwrap_err().code(),
        Some(Code::FailedPrecondition)
    );

    let op = c.disconnect("example.org").unwrap();
    wait_op(&c, &op).await;
    authenticate(&c, DOMAIN).await;
    let op = c.connect(DOMAIN, None).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
}

#[tokio::test]
async fn test_vpn_on_demand() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;

    let set_auto_connect = |arg: bool| {
        c.update_domain_settings(
            DOMAIN,
            Some(DomainSettings {
                auto_connect: arg,
                ..Default::default()
            }),
        )
    };

    set_auto_connect(true).await.unwrap();
    wait_conn(&c, ConnState::Connected).await;
    assert!(env.is_on_demand());

    set_auto_connect(false).await.unwrap();
    assert!(!env.is_on_demand());
    assert_eq!(conn_state(&c), ConnState::Connected);

    set_auto_connect(true).await.unwrap();
    assert!(env.is_on_demand());

    let op = c.logout(DOMAIN).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert!(!env.is_on_demand());
    assert_eq!(conn_state(&c), ConnState::Disconnected);
}

#[tokio::test]
async fn test_vpn_logout_auto_connect() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;
    c.update_domain_settings(
        "example.org",
        Some(DomainSettings {
            auto_connect: true,
            ..Default::default()
        }),
    )
    .await
    .unwrap();

    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;
    authenticate(&c, "example.org").await;
    assert_eq!(conn_state(&c), ConnState::Connected);

    env.cluster.state.lock().unwrap().is_revoked = false;
    let op = c.logout(DOMAIN).unwrap();
    wait_op(&c, &op).await;

    wait_for(|| {
        let st = env.vpn.status.borrow();
        (st.has_domain("example.org") && st.is_on_demand).then_some(())
    })
    .await;
}

#[tokio::test]
async fn test_vpn_launch_auto_connect() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;
    let set_auto_connect = |c: &Client, domain: &str, arg: bool| {
        let c = c.clone();
        let domain = domain.to_string();
        async move {
            c.update_domain_settings(
                &domain,
                Some(DomainSettings {
                    auto_connect: arg,
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
        }
    };
    let launch = || {
        let c = env.client();
        tokio::spawn(run_vpn_monitor(
            c.clone(),
            Arc::new(SharedVpn(env.vpn.clone())),
        ));
        c
    };

    set_auto_connect(&c, DOMAIN, true).await;
    wait_conn(&c, ConnState::Connected).await;

    let op = c.disconnect(DOMAIN).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert!(!env.is_active() && !env.is_on_demand());
    assert!(get_domain(&c).settings.unwrap().auto_connect);
    c.close().await;

    let c = launch();
    wait_conn(&c, ConnState::Connected).await;
    assert!(env.is_on_demand());
    assert_eq!(env.vpn.starts.lock().unwrap().len(), 2);

    let op = c.disconnect(DOMAIN).unwrap();
    wait_op(&c, &op).await;
    authenticate(&c, "example.org").await;
    set_auto_connect(&c, "example.org", true).await;
    wait_for(|| {
        let st = env.vpn.status.borrow();
        (st.has_domain("example.org") && st.state == VpnState::Connected).then_some(())
    })
    .await;
    let op = c.disconnect("example.org").unwrap();
    wait_op(&c, &op).await;
    c.close().await;

    let c = launch();
    wait_for(|| {
        let st = env.vpn.status.borrow();
        (st.has_domain("example.org") && st.state == VpnState::Connected).then_some(())
    })
    .await;

    wait_for(|| c.disconnect("example.org").ok()).await;
    wait_for(|| (!env.is_active()).then_some(())).await;
    for domain in [DOMAIN, "example.org"] {
        let op = wait_for(|| c.logout(domain).ok()).await;
        wait_op(&c, &op).await;
    }
    c.close().await;
    env.vpn.status.send_modify(|itm| itm.is_on_demand = true);

    launch();
    wait_for(|| (!env.is_on_demand()).then_some(())).await;
    assert!(!env.is_active());
}

#[tokio::test]
async fn test_vpn_policy() {
    let env = Env::new(true).await;
    *env.vpn.policy.lock().unwrap() = Policy {
        auto_connect: Some(true),
        l3_mode: Some(L3Mode::V4),
        ..Default::default()
    };

    let c = env.authenticated_client().await;
    wait_conn(&c, ConnState::Connected).await;
    assert!(env.is_on_demand());
    {
        let starts = env.vpn.starts.lock().unwrap();
        assert_eq!(starts[0].0.l3_mode(), L3Mode::V4);
        assert!(starts[0].1);
    }

    c.update_domain_settings(DOMAIN, Some(DomainSettings::default()))
        .await
        .unwrap();
    assert!(env.is_on_demand());

    env.vpn.policy.lock().unwrap().cluster_domains = Some(vec!["example.org".to_string()]);
    wait_conn(&c, ConnState::Disconnected).await;
    assert!(!env.is_active());
    c.close().await;

    env.vpn.status.send_modify(|itm| itm.is_on_demand = true);
    tokio::spawn(run_vpn_monitor(
        env.client(),
        Arc::new(SharedVpn(env.vpn.clone())),
    ));
    wait_for(|| (!env.is_on_demand()).then_some(())).await;
    assert!(!env.is_active());
}

#[tokio::test]
async fn test_vpn_policy_auto_connect() {
    let env = Env::new(true).await;
    env.vpn.policy.lock().unwrap().auto_connect = Some(true);
    let c = env.authenticated_client().await;
    wait_conn(&c, ConnState::Connected).await;
    tokio::spawn(run_vpn_monitor(
        c.clone(),
        Arc::new(SharedVpn(env.vpn.clone())),
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(env.is_on_demand());

    env.vpn.policy.lock().unwrap().auto_connect = Some(false);
    env.vpn.status.send_modify(|_| {});
    wait_for(|| (!env.is_on_demand()).then_some(())).await;
    assert!(env.is_active());
    assert_eq!(conn_state(&c), ConnState::Connected);
}

#[tokio::test]
async fn test_vpn_monitor() {
    let env = Env::new(true).await;
    let c = env.authenticated_client().await;
    let op = c
        .connect(
            DOMAIN,
            Some(ConnectionOptions {
                mtu: 1400,
                ..Default::default()
            }),
        )
        .unwrap();
    wait_op(&c, &op).await;

    let c = env.client();
    assert_eq!(conn_state(&c), ConnState::Disconnected);
    tokio::spawn(run_vpn_monitor(
        c.clone(),
        Arc::new(SharedVpn(env.vpn.clone())),
    ));

    wait_conn(&c, ConnState::Connected).await;
    assert_eq!(env.vpn.starts.lock().unwrap().len(), 1);
    assert_eq!(
        get_domain(&c)
            .connection
            .and_then(|itm| itm.options)
            .unwrap()
            .mtu,
        1400
    );

    let op = c.disconnect(DOMAIN).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert_eq!(conn_state(&c), ConnState::Disconnected);

    env.vpn
        .status
        .send_modify(|itm| itm.domain = Some(DOMAIN.to_string()));
    env.vpn.run(DOMAIN, None);
    wait_conn(&c, ConnState::Connected).await;
}

#[test]
fn test_vpn_error_code() {
    assert_eq!(
        VpnErrorCode::try_from(3),
        Ok(VpnErrorCode::AuthenticationRequired)
    );
}

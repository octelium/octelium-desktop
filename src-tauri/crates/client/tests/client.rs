mod common;

use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use common::*;
use octelium_client::api::authv1::{ClientLoginRequest, ClientLoginResponse};
use octelium_client::api::daemonv1::authenticate_request::{
    Assertion, AuthenticationToken, Browser, Type as AuthenticateType,
};
use octelium_client::api::daemonv1::authentication_status::State as AuthState;
use octelium_client::api::daemonv1::connection_status::State as ConnState;
use octelium_client::api::daemonv1::error::Code as ErrorCode;
use octelium_client::api::daemonv1::operation::State as OperationState;
use octelium_client::api::daemonv1::{
    action, AuthenticateRequest, ConnectionOptions, DomainSettings, DomainState, Operation,
};
use octelium_client::api::userv1::connect_response::{AddGateway, Event};
use octelium_client::api::userv1::Gateway;
use octelium_client::auth::Callback;
use octelium_client::connector::{Connector, TunnelConnector};
use octelium_client::db::Db;
use octelium_client::network::NetworkState;
use octelium_client::spec::TunnelSpec;
use octelium_client::tunnel::{
    NetworkConfig, TunnelError, TunnelErrorCode, TunnelHost, TunnelRequest, TunnelResponse,
    TunnelState,
};
use octelium_client::{Client, ClientOpts, Error};
use prost::Message;
use tempfile::TempDir;
use tonic::Code;

struct Env {
    cluster: Cluster,
    tunnels: Arc<FakeTunnels>,
    dir: TempDir,
}

impl Env {
    async fn new() -> Self {
        Self::with_tunnels(FakeTunnels::new(true)).await
    }

    async fn with_tunnels(tunnels: Arc<FakeTunnels>) -> Self {
        Self {
            cluster: Cluster::new().await,
            tunnels,
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn get_opts(&self) -> ClientOpts {
        ClientOpts {
            db: Db::open(self.dir.path(), &[1; 32]).unwrap(),
            device: get_device(),
            channels: self.cluster.channels(),
            callback: Callback::App,
            connector: self.connector(None),
        }
    }

    fn connector(&self, host: Option<Arc<dyn TunnelHost>>) -> Arc<dyn Connector> {
        Arc::new(TunnelConnector {
            tunnels: self.tunnels.clone(),
            host,
        })
    }

    fn client(&self) -> Client {
        Client::new(self.get_opts()).unwrap()
    }

    async fn authenticated_client(&self) -> Client {
        let c = self.client();
        let op = c.authenticate(get_token_request()).await.unwrap();
        assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
        c
    }
}

fn get_token_request() -> AuthenticateRequest {
    get_request(AuthenticateType::AuthenticationToken(AuthenticationToken {
        authentication_token: AUTHENTICATION_TOKEN.to_string(),
    }))
}

fn get_request(typ: AuthenticateType) -> AuthenticateRequest {
    AuthenticateRequest {
        domain: DOMAIN.to_string(),
        r#type: Some(typ),
        ..Default::default()
    }
}

fn get_domain(c: &Client) -> DomainState {
    c.get_status()
        .domains
        .into_iter()
        .find(|itm| itm.domain == DOMAIN)
        .unwrap()
}

fn auth_state(c: &Client) -> AuthState {
    get_domain(c).authentication.unwrap().state()
}

fn conn_state(c: &Client) -> ConnState {
    get_domain(c).connection.unwrap().state()
}

async fn wait_op(c: &Client, op: &Operation) -> Operation {
    wait_for(|| {
        c.get_operation(&op.id)
            .ok()
            .filter(|itm| itm.completed_at.is_some())
    })
    .await
}

async fn wait_conn(c: &Client, state: ConnState) {
    wait_for(|| (conn_state(c) == state).then_some(())).await
}

#[tokio::test]
async fn test_authenticate_with_token() {
    let env = Env::new().await;
    let c = env.client();
    assert!(c.get_status().domains.is_empty());

    for req in [
        AuthenticateRequest::default(),
        AuthenticateRequest {
            domain: DOMAIN.to_string(),
            ..Default::default()
        },
        get_request(AuthenticateType::AuthenticationToken(
            AuthenticationToken::default(),
        )),
        get_request(AuthenticateType::Assertion(Assertion::default())),
        AuthenticateRequest {
            domain: "invalid domain".to_string(),
            ..get_token_request()
        },
    ] {
        assert_eq!(
            c.authenticate(req).await.unwrap_err().code(),
            Some(Code::InvalidArgument)
        );
    }

    let op = c
        .authenticate(get_request(AuthenticateType::AuthenticationToken(
            AuthenticationToken {
                authentication_token: "invalid".to_string(),
            },
        )))
        .await
        .unwrap();
    let op = wait_op(&c, &op).await;
    assert_eq!(op.state(), OperationState::Failed);
    assert_eq!(auth_state(&c), AuthState::LoggedOut);
    assert!(get_domain(&c).last_error.is_some());

    let op = c.authenticate(get_token_request()).await.unwrap();
    assert_eq!(op.state(), OperationState::Running);
    assert!(op.cancellable);
    let op = wait_op(&c, &op).await;
    assert_eq!(op.state(), OperationState::Succeeded);
    assert_eq!(auth_state(&c), AuthState::Authenticated);
    assert!(get_domain(&c).last_error.is_none());

    let st = env.cluster.state.lock().unwrap();
    assert_eq!(st.devices.len(), 1);
    assert_eq!(st.devices[0].hostname, "device");
}

#[tokio::test]
async fn test_authenticate_with_assertion() {
    let env = Env::new().await;
    let c = env.client();

    for (assertion, state, code) in [
        (
            "invalid",
            OperationState::Failed,
            Some(ErrorCode::PermissionDenied),
        ),
        ("assertion", OperationState::Succeeded, None),
    ] {
        let op = c
            .authenticate(get_request(AuthenticateType::Assertion(Assertion {
                identity_provider_ref: None,
                assertion: assertion.to_string(),
            })))
            .await
            .unwrap();
        let op = wait_op(&c, &op).await;
        assert_eq!(op.state(), state);
        assert_eq!(op.error.map(|itm| itm.code()), code);
    }
}

#[tokio::test]
async fn test_authenticate_legacy_device_registration() {
    let env = Env::new().await;
    env.cluster.state.lock().unwrap().needs_legacy_register = true;

    env.authenticated_client().await;
    assert_eq!(env.cluster.state.lock().unwrap().devices.len(), 1);
}

#[tokio::test]
async fn test_authenticate_browser() {
    let env = Env::new().await;
    let c = env.client();

    let op = c
        .authenticate(get_request(AuthenticateType::Browser(Browser::default())))
        .await
        .unwrap();
    assert_eq!(op.state(), OperationState::WaitingForUser);
    assert_eq!(auth_state(&c), AuthState::Authenticating);

    assert_eq!(
        c.authenticate(get_token_request())
            .await
            .unwrap_err()
            .code(),
        Some(Code::FailedPrecondition)
    );

    let Some(action::Type::OpenUrl(itm)) = op.action.as_ref().unwrap().r#type.clone() else {
        panic!("Invalid action");
    };
    let req = itm
        .url
        .strip_prefix("https://example.com/login?octelium_req=")
        .unwrap();
    let req = ClientLoginRequest::decode(&*URL_SAFE_NO_PAD.decode(req).unwrap()).unwrap();

    let url = format!(
        "com.octelium.client:/callback/success?octelium_response={}",
        URL_SAFE_NO_PAD.encode(
            ClientLoginResponse {
                authentication_token: AUTHENTICATION_TOKEN.to_string(),
                code_challenge: req.code_challenge,
            }
            .encode_to_vec()
        )
    );

    assert!(c
        .complete_authentication(&op.id, "com.octelium.client:/")
        .is_err());
    assert_eq!(
        c.complete_authentication("unknown", &url)
            .unwrap_err()
            .code(),
        Some(Code::NotFound)
    );
    c.complete_authentication(&op.id, &url).unwrap();

    let ret = wait_op(&c, &op).await;
    assert_eq!(ret.state(), OperationState::Succeeded);
    assert!(ret.action.is_none());
    assert_eq!(auth_state(&c), AuthState::Authenticated);
    assert!(c.complete_authentication(&op.id, &url).is_err());

    assert_eq!(
        env.cluster.state.lock().unwrap().code_verifiers[0].len(),
        32
    );
}

#[tokio::test]
async fn test_cancel_authentication() {
    let env = Env::new().await;
    let c = env.client();

    let op = c
        .authenticate(get_request(AuthenticateType::Browser(Browser::default())))
        .await
        .unwrap();
    let ret = c.cancel_operation(&op.id).unwrap();
    assert_eq!(ret.state(), OperationState::Canceled);
    assert_eq!(
        c.cancel_operation(&op.id).unwrap().state(),
        OperationState::Canceled
    );

    wait_for(|| (auth_state(&c) == AuthState::LoggedOut).then_some(())).await;
    assert!(get_domain(&c).last_error.is_none());

    let op = c
        .authenticate(get_request(AuthenticateType::Browser(Browser::default())))
        .await
        .unwrap();
    let ret = c.logout(DOMAIN).unwrap();
    assert_eq!(
        c.get_operation(&op.id).unwrap().state(),
        OperationState::Canceled
    );
    assert_eq!(wait_op(&c, &ret).await.state(), OperationState::Succeeded);
    assert_eq!(auth_state(&c), AuthState::LoggedOut);
}

#[tokio::test]
async fn test_connect() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;

    assert_eq!(
        c.connect("unknown.com", None).unwrap_err().code(),
        Some(Code::NotFound)
    );
    assert_eq!(
        c.connect(
            DOMAIN,
            Some(ConnectionOptions {
                mtu: 1,
                ..Default::default()
            })
        )
        .unwrap_err()
        .code(),
        Some(Code::InvalidArgument)
    );

    let op = c.connect(DOMAIN, None).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert_eq!(conn_state(&c), ConnState::Connected);

    let conn = get_domain(&c).connection.unwrap();
    assert!(conn.connected_at.is_some());
    assert_eq!(conn.addresses.len(), 1);

    assert_eq!(
        c.connect(DOMAIN, None).unwrap_err().code(),
        Some(Code::FailedPrecondition)
    );

    let tunnel = env.tunnels.last();
    assert_eq!(tunnel.domain, DOMAIN);

    env.cluster.send(Event::AddGateway(AddGateway {
        gateway: Some(Gateway {
            id: "gw".to_string(),
            ..Default::default()
        }),
    }));
    wait_for(|| {
        let configs = tunnel.configs.lock().unwrap();
        (configs.last().unwrap().state.gateways.len() == 1).then_some(())
    })
    .await;

    c.network().set(NetworkState {
        is_available: true,
        id: "network".to_string(),
    });
    wait_for(|| {
        let networks = tunnel.networks.lock().unwrap();
        (networks.last().unwrap().id == "network").then_some(())
    })
    .await;

    let op = c.disconnect(DOMAIN).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert_eq!(conn_state(&c), ConnState::Disconnected);
    assert!(tunnel.is_closed());
    assert!(get_domain(&c).last_error.is_none());
    assert_eq!(auth_state(&c), AuthState::Authenticated);
    assert_eq!(env.cluster.state.lock().unwrap().disconnects, 1);
}

#[tokio::test]
async fn test_connect_requests() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    let tunnel = env.tunnels.last();
    tunnel.request(1, TunnelRequest::GetAccessToken);
    tunnel.request(
        2,
        TunnelRequest::ApplyNetworkConfig(NetworkConfig::default()),
    );

    let responses = wait_for(|| {
        let mut ret = tunnel.responses.lock().unwrap().clone();
        ret.sort_by_key(|itm| itm.0);
        (ret.len() == 2).then_some(ret)
    })
    .await;
    assert_eq!(
        responses[0],
        (1, TunnelResponse::GetAccessToken("access-1".to_string()))
    );
    assert!(matches!(
        &responses[1],
        (2, TunnelResponse::Error(err)) if err.code == TunnelErrorCode::Unsupported
    ));
}

struct FakeHost;

#[tonic::async_trait]
impl TunnelHost for FakeHost {
    async fn apply(&self, domain: &str, spec: &TunnelSpec) -> Result<(), Error> {
        assert_eq!(domain, DOMAIN);

        if spec.mtu == 1300 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        Ok(())
    }
}

#[tokio::test]
async fn test_connect_host() {
    let env = Env::new().await;
    let c = Client::new(ClientOpts {
        connector: env.connector(Some(Arc::new(FakeHost))),
        ..env.get_opts()
    })
    .unwrap();

    let op = c.authenticate(get_token_request()).await.unwrap();
    wait_op(&c, &op).await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    let tunnel = env.tunnels.last();
    for (generation, mtu) in [(1, 1300), (2, 1400), (3, 1280)] {
        tunnel.request(
            generation,
            TunnelRequest::ApplyNetworkConfig(NetworkConfig {
                generation,
                addresses: vec!["100.64.0.2/32".to_string()],
                routes: vec!["100.64.0.0/16".to_string()],
                dns: None,
                mtu,
            }),
        );
    }

    let responses = wait_for(|| {
        let mut ret = tunnel.responses.lock().unwrap().clone();
        ret.sort_by_key(|itm| itm.0);
        (ret.len() == 3).then_some(ret)
    })
    .await;
    assert!(matches!(
        &responses[1].1,
        TunnelResponse::Error(err) if err.code == TunnelErrorCode::Platform
    ));
    assert_eq!(responses[2].1, TunnelResponse::ApplyNetworkConfig);
}

#[tokio::test]
async fn test_connect_unauthenticated() {
    let env = Env::new().await;
    let c = env.client();
    c.update_domain_settings(DOMAIN, Some(DomainSettings::default()))
        .await
        .unwrap();

    assert_eq!(
        c.connect(DOMAIN, None).unwrap_err().code(),
        Some(Code::Unauthenticated)
    );
    assert_eq!(
        c.get_api_credential(DOMAIN, false)
            .await
            .unwrap_err()
            .code(),
        Some(Code::Unauthenticated)
    );
}

#[tokio::test]
async fn test_connect_permission_denied() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    env.cluster.state.lock().unwrap().connect_err = Some(Code::PermissionDenied);

    let op = c.connect(DOMAIN, None).unwrap();
    let op = wait_op(&c, &op).await;
    assert_eq!(op.state(), OperationState::Failed);
    assert_eq!(op.error.unwrap().code(), ErrorCode::PermissionDenied);
    assert_eq!(conn_state(&c), ConnState::Disconnected);
    assert_eq!(
        get_domain(&c).last_error.unwrap().code(),
        ErrorCode::PermissionDenied
    );
    assert!(env.tunnels.last().is_closed());
}

#[tokio::test]
async fn test_reconnect() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    env.cluster.close_connections(Code::Unavailable);
    wait_conn(&c, ConnState::Reconnecting).await;
    assert_eq!(
        get_domain(&c).last_error.unwrap().code(),
        ErrorCode::ClusterUnreachable
    );

    c.network().set(NetworkState {
        is_available: true,
        id: "network".to_string(),
    });
    wait_conn(&c, ConnState::Connected).await;
    assert!(get_domain(&c).last_error.is_none());
    assert_eq!(env.tunnels.len(), 1);
    assert_eq!(env.cluster.state.lock().unwrap().initializes.len(), 2);

    env.cluster.send_disconnect();
    wait_conn(&c, ConnState::Disconnected).await;
    assert!(get_domain(&c).last_error.is_none());
    assert_eq!(auth_state(&c), AuthState::Authenticated);
}

#[tokio::test]
async fn test_tunnel_status() {
    let env = Env::with_tunnels(FakeTunnels::new(false)).await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();

    wait_for(|| {
        (env.tunnels.len() == 1 && !env.tunnels.last().configs.lock().unwrap().is_empty())
            .then_some(())
    })
    .await;
    let tunnel = env.tunnels.last();

    let get_error = || TunnelError::new(TunnelErrorCode::Transport, "The Gateway is unreachable");

    tunnel.set_status(TunnelState::Connecting, Some(get_error()));
    wait_for(|| get_domain(&c).last_error).await;
    assert_eq!(conn_state(&c), ConnState::Connecting);
    assert_eq!(
        c.get_operation(&op.id).unwrap().state(),
        OperationState::Running
    );

    tunnel.set_status(TunnelState::Connected, None);
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert!(get_domain(&c).last_error.is_none());

    tunnel.set_status(TunnelState::Reconnecting, Some(get_error()));
    wait_conn(&c, ConnState::Reconnecting).await;
    assert!(!get_domain(&c).connection.unwrap().addresses.is_empty());

    tunnel.set_status(TunnelState::Connected, None);
    wait_conn(&c, ConnState::Connected).await;

    let op = c.disconnect(DOMAIN).unwrap();
    wait_op(&c, &op).await;
}

#[tokio::test]
async fn test_cancel_connect() {
    let env = Env::with_tunnels(FakeTunnels::new(false)).await;
    let c = env.authenticated_client().await;

    let op = c.connect(DOMAIN, None).unwrap();
    wait_for(|| (env.tunnels.len() == 1).then_some(())).await;
    let ret = c.cancel_operation(&op.id).unwrap();
    assert_eq!(ret.state(), OperationState::Canceled);
    wait_conn(&c, ConnState::Disconnected).await;
    assert!(env.tunnels.last().is_closed());

    let op = c.connect(DOMAIN, None).unwrap();
    let ret = c.disconnect(DOMAIN).unwrap();
    assert_eq!(
        c.get_operation(&op.id).unwrap().state(),
        OperationState::Canceled
    );
    assert_eq!(wait_op(&c, &ret).await.state(), OperationState::Succeeded);
    assert_eq!(conn_state(&c), ConnState::Disconnected);
}

#[tokio::test]
async fn test_revoked_session() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    env.cluster.state.lock().unwrap().is_revoked = true;
    assert_eq!(
        c.get_api_credential(DOMAIN, true).await.unwrap_err().code(),
        Some(Code::Unauthenticated)
    );
    assert_eq!(auth_state(&c), AuthState::LoggedOut);

    env.cluster.close_connections(Code::Unauthenticated);
    wait_conn(&c, ConnState::Disconnected).await;
    assert_eq!(
        get_domain(&c).last_error.unwrap().code(),
        ErrorCode::AuthenticationRequired
    );
}

#[tokio::test]
async fn test_get_api_credential() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;

    let ret = c.get_api_credential(DOMAIN, false).await.unwrap();
    assert_eq!(ret.access_token, "access-1");
    assert!(ret.expires_at.is_some());

    let ret = c.get_api_credential(DOMAIN, true).await.unwrap();
    assert_eq!(ret.access_token, "access-2");

    env.cluster.state.lock().unwrap().expires_in = 1;
    let ret = c.get_api_credential(DOMAIN, true).await.unwrap();
    assert_eq!(ret.access_token, "access-3");
    let ret = c.get_api_credential(DOMAIN, false).await.unwrap();
    assert_eq!(ret.access_token, "access-4");

    c.network().set(NetworkState {
        is_available: false,
        id: String::new(),
    });
    assert_eq!(
        c.get_api_credential(DOMAIN, true).await.unwrap_err().code(),
        Some(Code::Unavailable)
    );
    assert_eq!(auth_state(&c), AuthState::Authenticated);
}

#[tokio::test]
async fn test_renewed_by_another_client() {
    let env = Env::new().await;
    let c1 = env.authenticated_client().await;
    let c2 = env.client();
    assert_eq!(auth_state(&c2), AuthState::Authenticated);

    let ret = c2.get_api_credential(DOMAIN, true).await.unwrap();
    assert_eq!(ret.access_token, "access-2");
    let ret = c1.get_api_credential(DOMAIN, false).await.unwrap();
    assert_eq!(ret.access_token, "access-2");

    let op = c2.logout(DOMAIN).unwrap();
    wait_op(&c2, &op).await;
    assert_eq!(auth_state(&c1), AuthState::LoggedOut);
}

#[tokio::test]
async fn test_logout() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    let op = c.logout(DOMAIN).unwrap();
    assert_eq!(auth_state(&c), AuthState::LoggingOut);
    assert_eq!(
        c.logout(DOMAIN).unwrap_err().code(),
        Some(Code::FailedPrecondition)
    );
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert_eq!(auth_state(&c), AuthState::LoggedOut);
    assert_eq!(conn_state(&c), ConnState::Disconnected);
    assert!(env.tunnels.last().is_closed());
    assert_eq!(env.cluster.state.lock().unwrap().logouts, 1);
}

#[tokio::test]
async fn test_delete_domain() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;

    let op = c.delete_domain(DOMAIN).unwrap();
    assert_eq!(
        c.connect(DOMAIN, None).unwrap_err().code(),
        Some(Code::FailedPrecondition)
    );
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert!(c.get_status().domains.is_empty());
    assert_eq!(env.cluster.state.lock().unwrap().logouts, 1);

    assert!(env.client().get_status().domains.is_empty());
}

#[tokio::test]
async fn test_auto_connect() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;

    let settings = c
        .update_domain_settings(
            DOMAIN,
            Some(DomainSettings {
                auto_connect: true,
                connection_options: Some(ConnectionOptions {
                    mtu: 1300,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    assert_eq!(settings.domain, DOMAIN);
    wait_conn(&c, ConnState::Connected).await;
    assert_eq!(env.tunnels.last().configs.lock().unwrap()[0].mtu, 1300);

    c.close().await;
    assert!(env.tunnels.last().is_closed());
    assert_eq!(
        c.connect(DOMAIN, None).unwrap_err().code(),
        Some(Code::Unavailable)
    );

    let c = env.client();
    assert_eq!(get_domain(&c).settings.unwrap(), settings);
    assert_eq!(conn_state(&c), ConnState::Disconnected);
    c.auto_connect();
    wait_conn(&c, ConnState::Connected).await;
    assert_eq!(env.tunnels.len(), 2);

    let op = c.logout(DOMAIN).unwrap();
    wait_op(&c, &op).await;
    let op = c.authenticate(get_token_request()).await.unwrap();
    wait_op(&c, &op).await;
    wait_conn(&c, ConnState::Connected).await;
}

#[tokio::test]
async fn test_watch_status() {
    let env = Env::new().await;
    let c = env.client();

    let mut rx = c.subscribe();
    let revision = rx.borrow_and_update().revision;
    assert_eq!(rx.borrow().instance_id, c.instance_id());

    c.update_domain_settings(DOMAIN, Some(DomainSettings::default()))
        .await
        .unwrap();
    rx.changed().await.unwrap();
    let ret = rx.borrow_and_update().clone();
    assert!(ret.revision > revision);
    assert_eq!(ret.domains.len(), 1);

    let revision = ret.revision;
    c.get_status();
    assert_eq!(c.get_status().revision, revision);
}

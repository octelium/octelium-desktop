mod common;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use common::*;
use octelium_client::api::authv1::authenticator::status::Type as AuthenticatorType;
use octelium_client::api::authv1::{ClientLoginRequest, ClientLoginResponse, DeviceProbe};
use octelium_client::api::daemonv1::authenticate_request::{
    Assertion, AuthenticationToken, Browser, Type as AuthenticateType,
};
use octelium_client::api::daemonv1::authentication_status::State as AuthState;
use octelium_client::api::daemonv1::connection_options::{
    dns, ImplementationMode as ImplementationModePb, L3Mode, TunnelMode as TunnelModePb,
};
use octelium_client::api::daemonv1::connection_status::State as ConnState;
use octelium_client::api::daemonv1::error::Code as ErrorCode;
use octelium_client::api::daemonv1::operation::State as OperationState;
use octelium_client::api::daemonv1::{
    action, authenticate_with_authenticator_request, register_authenticator_begin_response,
    register_authenticator_finish_request, AuthenticateRequest,
    AuthenticateWithAuthenticatorRequest, ConnectionOptions, CreateAuthenticatorRequest,
    DeleteAuthenticatorRequest, DomainSettings, DomainState, Operation,
    RegisterAuthenticatorBeginRequest, RegisterAuthenticatorFinishRequest,
    UpdateAuthenticatorRequest,
};
use octelium_client::api::metav1::ObjectReference;
use octelium_client::api::userv1::connect_request::initialize;
use octelium_client::api::userv1::connect_response::{AddGateway, Event, UpdateDns};
use octelium_client::api::userv1::{Dns, Gateway};
use octelium_client::auth::Callback;
use octelium_client::connector::{Connector, TunnelConnector};
use octelium_client::db::Db;
use octelium_client::device::DeviceInfo;
use octelium_client::error::Result;
use octelium_client::network::NetworkState;
use octelium_client::policy::Policy;
use octelium_client::spec::TunnelSpec;
use octelium_client::tunnel::{
    ImplementationMode, NetworkConfig, NetworkInfo, PacketHandler, TunnelError, TunnelErrorCode,
    TunnelHost, TunnelRequest, TunnelResponse, TunnelState,
};
use octelium_client::{Client, ClientOpts};
use prost::Message;
use tempfile::TempDir;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tonic::Code;

struct Env {
    cluster: Cluster,
    tunnels: Arc<FakeTunnels>,
    device: Arc<FakeDevice>,
    policy: Arc<Mutex<Policy>>,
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
            device: Arc::new(FakeDevice::default()),
            policy: Arc::default(),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn get_opts(&self) -> ClientOpts {
        let policy = self.policy.clone();

        ClientOpts {
            db: Db::open(self.dir.path(), &[1; 32]).unwrap(),
            device: self.device.clone(),
            channels: self.cluster.channels(),
            callback: Callback::App,
            connector: self.connector(None),
            policy: Arc::new(move || policy.lock().unwrap().clone()),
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

    fn db(&self) -> Db {
        self.get_opts().db
    }

    async fn authenticated_client(&self) -> Client {
        let c = self.client();
        let op = c.authenticate(get_token_request()).await.unwrap();
        assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
        c
    }
}

fn get_probe() -> DeviceProbe {
    DeviceProbe {
        probe_id: "probe".to_string(),
        ..Default::default()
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

fn get_callback_url(op: &Operation) -> String {
    let Some(action::Type::OpenUrl(itm)) = op.action.as_ref().unwrap().r#type.clone() else {
        panic!("Invalid action");
    };
    let req = itm
        .url
        .strip_prefix("https://example.com/login?octelium_req=")
        .unwrap();
    let req = ClientLoginRequest::decode(&*URL_SAFE_NO_PAD.decode(req).unwrap()).unwrap();

    format!(
        "com.octelium.client:/callback/success?octelium_response={}",
        URL_SAFE_NO_PAD.encode(
            ClientLoginResponse {
                authentication_token: AUTHENTICATION_TOKEN.to_string(),
                code_challenge: req.code_challenge,
            }
            .encode_to_vec()
        )
    )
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
    assert_eq!(
        st.devices[0],
        DeviceInfo {
            id: "a".repeat(64),
            serial_number: "serial-number".to_string(),
            hostname: "device".to_string(),
            mac_addresses: vec!["02:00:00:00:00:01".to_string()],
        }
        .to_pb()
    );
    assert!(st.probe_results.is_empty());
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
    {
        let mut st = env.cluster.state.lock().unwrap();
        st.needs_legacy_register = true;
        st.probes = vec![get_probe()];
    }

    env.authenticated_client().await;
    let st = env.cluster.state.lock().unwrap();
    assert_eq!(st.devices.len(), 1);
    assert!(st.probe_results.is_empty());
}

#[tokio::test]
async fn test_device_registration() {
    for (code, devices, probes) in [
        (None, 1, 1),
        (Some(Code::AlreadyExists), 1, 1),
        (Some(Code::Unavailable), 2, 1),
        (Some(Code::PermissionDenied), 1, 0),
    ] {
        let env = Env::new().await;
        {
            let mut st = env.cluster.state.lock().unwrap();
            st.device_errs = code.into_iter().collect();
            st.probes = vec![get_probe()];
        }

        env.authenticated_client().await;
        let st = env.cluster.state.lock().unwrap();
        assert_eq!(st.devices.len(), devices, "{code:?}");
        assert_eq!(st.probe_results.len(), probes, "{code:?}");
        for itm in &st.probe_results {
            assert_eq!(itm.attempt_uid, "attempt");
            assert_eq!(itm.results.len(), 1);
            assert_eq!(itm.results[0].probe_id, "probe");
        }
    }
}

#[tokio::test]
async fn test_skipped_device_registration() {
    let run = |is_workload: bool, is_workload_host: bool, needs_info_err: bool| async move {
        let env = Env::new().await;
        {
            let mut st = env.cluster.state.lock().unwrap();
            st.is_workload = is_workload;
            st.add_authenticator("tpm", AuthenticatorType::Tpm, true);
            st.main_authenticator = Some("tpm-uid".to_string());
        }
        env.device
            .is_workload_host
            .store(is_workload_host, Ordering::SeqCst);
        env.device
            .needs_info_err
            .store(needs_info_err, Ordering::SeqCst);

        env.authenticated_client().await;
        let st = env.cluster.state.lock().unwrap();
        (st.devices.len(), st.authenticator_authentications.len())
    };

    assert_eq!(run(false, false, false).await, (1, 1));
    assert_eq!(run(true, false, false).await, (0, 0));
    assert_eq!(run(false, true, false).await, (0, 0));
    assert_eq!(run(false, false, true).await, (0, 1));
}

#[tokio::test]
async fn test_logout_during_probes() {
    let env = Env::new().await;
    env.cluster.state.lock().unwrap().probes = vec![get_probe()];
    *env.device.probe_gate.lock().unwrap() = Some(Arc::new(Semaphore::new(0)));
    let c = env.client();

    let op = c.authenticate(get_token_request()).await.unwrap();
    wait_for(|| (env.cluster.state.lock().unwrap().devices.len() == 1).then_some(())).await;
    c.get_api_credential(DOMAIN, false).await.unwrap();

    let ret = c.logout(DOMAIN).unwrap();
    assert_eq!(wait_op(&c, &ret).await.state(), OperationState::Succeeded);
    assert_eq!(
        c.get_operation(&op.id).unwrap().state(),
        OperationState::Canceled
    );
    assert_eq!(auth_state(&c), AuthState::LoggedOut);
    assert!(env.cluster.state.lock().unwrap().probe_results.is_empty());
}

#[tokio::test]
async fn test_authenticate_with_main_authenticator() {
    let env = Env::new().await;
    {
        let mut st = env.cluster.state.lock().unwrap();
        st.probes = vec![get_probe()];
        st.add_authenticator("tpm", AuthenticatorType::Tpm, true);
        st.main_authenticator = Some("tpm-uid".to_string());
    }

    let c = env.authenticated_client().await;
    {
        let st = env.cluster.state.lock().unwrap();
        assert_eq!(st.authenticator_authentications, ["tpm-uid"]);
        assert_eq!(st.probe_results.len(), 2);
        assert_eq!(st.session, 2);
    }
    let token = env.db().get_session_token(DOMAIN).unwrap().unwrap();
    assert_eq!(token.refresh_token, "refresh-2");

    let ret = c.get_api_credential(DOMAIN, true).await.unwrap();
    assert_eq!(ret.access_token, "access-3");
    {
        let st = env.cluster.state.lock().unwrap();
        assert_eq!(st.authenticator_authentications.len(), 2);
        assert_eq!(st.refreshes, 0);
    }

    env.device.needs_tpm_err.store(true, Ordering::SeqCst);
    let ret = c.get_api_credential(DOMAIN, true).await.unwrap();
    assert_eq!(ret.access_token, "access-4");
    assert_eq!(env.cluster.state.lock().unwrap().refreshes, 1);

    env.device.needs_tpm_err.store(false, Ordering::SeqCst);
    env.cluster.state.lock().unwrap().authenticator_err = Some(Code::AlreadyExists);
    let ret = c.get_api_credential(DOMAIN, true).await.unwrap();
    assert_eq!(ret.access_token, "access-4");

    {
        let mut st = env.cluster.state.lock().unwrap();
        st.authenticator_err = None;
        st.add_authenticator("fido", AuthenticatorType::Fido, true);
        st.main_authenticator = Some("fido-uid".to_string());
    }
    let ret = c.get_api_credential(DOMAIN, true).await.unwrap();
    assert_eq!(ret.access_token, "access-5");
    let st = env.cluster.state.lock().unwrap();
    assert_eq!(st.authenticator_authentications.len(), 2);
    assert_eq!(st.refreshes, 2);
}

#[tokio::test]
async fn test_failed_main_authenticator() {
    let env = Env::new().await;
    {
        let mut st = env.cluster.state.lock().unwrap();
        st.probes = vec![get_probe()];
        st.add_authenticator("tpm", AuthenticatorType::Tpm, true);
        st.main_authenticator = Some("tpm-uid".to_string());
    }
    env.device.needs_tpm_err.store(true, Ordering::SeqCst);

    let c = env.authenticated_client().await;
    assert_eq!(auth_state(&c), AuthState::Authenticated);
    let st = env.cluster.state.lock().unwrap();
    assert!(st.authenticator_authentications.is_empty());
    assert_eq!(st.probe_results.len(), 1);
}

#[tokio::test]
async fn test_totp_authenticator() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let get_ref = |name: &str| {
        Some(ObjectReference {
            name: name.to_string(),
            ..Default::default()
        })
    };

    let ret = c.list_authenticator(DOMAIN).await.unwrap();
    assert!(ret.items.is_empty());
    assert_eq!(ret.main_authenticator_ref, None);
    assert_eq!(ret.supported_types, [AuthenticatorType::Totp as i32]);

    let itm = c
        .create_authenticator(CreateAuthenticatorRequest {
            domain: DOMAIN.to_string(),
            r#type: AuthenticatorType::Totp as i32,
            display_name: "Phone".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(itm.spec.unwrap().display_name, "Phone");
    assert!(!itm.status.unwrap().is_registered);

    let authenticate = |code: Option<&str>| AuthenticateWithAuthenticatorRequest {
        domain: DOMAIN.to_string(),
        authenticator_ref: get_ref("authn-0"),
        r#type: code.map(|itm| {
            authenticate_with_authenticator_request::Type::Totp(
                authenticate_with_authenticator_request::Totp {
                    code: itm.to_string(),
                },
            )
        }),
    };
    assert_eq!(
        c.authenticate_with_authenticator(authenticate(Some(TOTP_CODE)))
            .await
            .unwrap_err()
            .code(),
        Some(Code::FailedPrecondition)
    );

    let ret = c
        .register_authenticator_begin(RegisterAuthenticatorBeginRequest {
            domain: DOMAIN.to_string(),
            authenticator_ref: get_ref("authn-0"),
        })
        .await
        .unwrap();
    assert_eq!(
        ret.r#type,
        Some(register_authenticator_begin_response::Type::Totp(
            register_authenticator_begin_response::Totp {
                url: TOTP_URL.to_string(),
            }
        ))
    );

    for (code, expected) in [
        ("", Some(Code::InvalidArgument)),
        ("000000", Some(Code::PermissionDenied)),
        (TOTP_CODE, None),
    ] {
        let ret = c
            .register_authenticator_finish(RegisterAuthenticatorFinishRequest {
                domain: DOMAIN.to_string(),
                authenticator_ref: get_ref("authn-0"),
                r#type: Some(register_authenticator_finish_request::Type::Totp(
                    register_authenticator_finish_request::Totp {
                        code: code.to_string(),
                    },
                )),
            })
            .await;
        match ret {
            Ok(itm) => {
                assert_eq!(expected, None);
                assert!(itm.status.unwrap().is_registered);
            }
            Err(err) => assert_eq!(err.code(), expected),
        }
    }

    for (code, expected) in [
        (None, Code::InvalidArgument),
        (Some("000000"), Code::PermissionDenied),
    ] {
        assert_eq!(
            c.authenticate_with_authenticator(authenticate(code))
                .await
                .unwrap_err()
                .code(),
            Some(expected)
        );
    }
    c.authenticate_with_authenticator(authenticate(Some(TOTP_CODE)))
        .await
        .unwrap();
    assert_eq!(
        env.cluster
            .state
            .lock()
            .unwrap()
            .authenticator_authentications,
        ["authn-0-uid"]
    );
    let ret = c.get_api_credential(DOMAIN, false).await.unwrap();
    assert_eq!(ret.access_token, "access-2");

    let itm = c
        .update_authenticator(UpdateAuthenticatorRequest {
            domain: DOMAIN.to_string(),
            authenticator_ref: get_ref("authn-0"),
            display_name: "Tablet".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(itm.spec.unwrap().display_name, "Tablet");
    assert!(itm.status.unwrap().is_registered);

    let delete = |name: &str| DeleteAuthenticatorRequest {
        domain: DOMAIN.to_string(),
        authenticator_ref: get_ref(name),
    };
    c.delete_authenticator(delete("authn-0")).await.unwrap();
    for (name, code) in [("authn-0", Code::NotFound), ("", Code::InvalidArgument)] {
        assert_eq!(
            c.delete_authenticator(delete(name))
                .await
                .unwrap_err()
                .code(),
            Some(code)
        );
    }
    assert!(c.list_authenticator(DOMAIN).await.unwrap().items.is_empty());
}

#[tokio::test]
async fn test_tpm_authenticator() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let create = |typ: AuthenticatorType| CreateAuthenticatorRequest {
        domain: DOMAIN.to_string(),
        r#type: typ as i32,
        display_name: String::new(),
    };

    for itm in [
        AuthenticatorType::Unknown,
        AuthenticatorType::Fido,
        AuthenticatorType::Tpm,
    ] {
        assert_eq!(
            c.create_authenticator(create(itm))
                .await
                .unwrap_err()
                .code(),
            Some(Code::FailedPrecondition)
        );
    }

    env.device.has_tpm.store(true, Ordering::SeqCst);
    let itm = c
        .create_authenticator(create(AuthenticatorType::Tpm))
        .await
        .unwrap();
    let authenticator_ref = Some(ObjectReference {
        uid: itm.metadata.unwrap().uid,
        ..Default::default()
    });

    let begin = || RegisterAuthenticatorBeginRequest {
        domain: DOMAIN.to_string(),
        authenticator_ref: authenticator_ref.clone(),
    };
    env.device.needs_tpm_err.store(true, Ordering::SeqCst);
    assert_eq!(
        c.register_authenticator_begin(begin())
            .await
            .unwrap_err()
            .code(),
        Some(Code::FailedPrecondition)
    );
    env.device.needs_tpm_err.store(false, Ordering::SeqCst);
    let ret = c.register_authenticator_begin(begin()).await.unwrap();
    assert_eq!(ret.r#type, None);

    {
        let mut st = env.cluster.state.lock().unwrap();
        st.add_authenticator("totp", AuthenticatorType::Totp, true);
        st.main_authenticator = Some("authn-0-uid".to_string());
    }
    let ret = c.list_authenticator(DOMAIN).await.unwrap();
    assert_eq!(ret.items.len(), 2);
    assert!(ret.items[0].status.as_ref().unwrap().is_registered);
    let main_authenticator_ref = ret.main_authenticator_ref.unwrap();
    assert_eq!(main_authenticator_ref.uid, "authn-0-uid");
    assert_eq!(main_authenticator_ref.kind, "Authenticator");
    assert_eq!(
        ret.supported_types,
        [
            AuthenticatorType::Totp as i32,
            AuthenticatorType::Tpm as i32
        ]
    );

    c.authenticate_with_authenticator(AuthenticateWithAuthenticatorRequest {
        domain: DOMAIN.to_string(),
        authenticator_ref,
        r#type: None,
    })
    .await
    .unwrap();
    let token = env.db().get_session_token(DOMAIN).unwrap().unwrap();
    assert_eq!(token.refresh_token, "refresh-2");
}

#[tokio::test]
async fn test_authenticators_unauthenticated() {
    let env = Env::new().await;
    let c = env.client();
    assert_eq!(
        c.list_authenticator(DOMAIN).await.unwrap_err().code(),
        Some(Code::NotFound)
    );
    assert_eq!(
        c.list_authenticator("invalid domain")
            .await
            .unwrap_err()
            .code(),
        Some(Code::InvalidArgument)
    );

    let c = env.authenticated_client().await;
    {
        let mut st = env.cluster.state.lock().unwrap();
        st.expires_in = 1;
        st.add_authenticator("totp", AuthenticatorType::Totp, true);
    }
    c.get_api_credential(DOMAIN, true).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;

    env.cluster.state.lock().unwrap().refresh_err = Some(Code::PermissionDenied);
    assert!(c.get_api_credential(DOMAIN, true).await.is_err());
    assert_eq!(c.list_authenticator(DOMAIN).await.unwrap().items.len(), 1);

    env.cluster.state.lock().unwrap().is_revoked = true;
    assert_eq!(
        c.list_authenticator(DOMAIN).await.unwrap_err().code(),
        Some(Code::Unauthenticated)
    );
    assert_eq!(auth_state(&c), AuthState::LoggedOut);

    let op = c.logout(DOMAIN).unwrap();
    wait_op(&c, &op).await;
    c.close().await;
    assert_eq!(
        c.list_authenticator(DOMAIN).await.unwrap_err().code(),
        Some(Code::Unavailable)
    );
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

    let url = get_callback_url(&op);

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
async fn test_cancel_committed_authentication() {
    let env = Env::new().await;
    let c = env.client();

    let gate = Arc::new(Semaphore::new(0));
    env.cluster.state.lock().unwrap().status_gate = Some(gate.clone());

    let op = c.authenticate(get_token_request()).await.unwrap();
    wait_for(|| (!c.get_operation(&op.id).unwrap().cancellable).then_some(())).await;
    assert_eq!(
        c.cancel_operation(&op.id).unwrap_err().code(),
        Some(Code::FailedPrecondition)
    );
    gate.add_permits(1);
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert_eq!(auth_state(&c), AuthState::Authenticated);

    env.cluster.state.lock().unwrap().status_gate = Some(Arc::new(Semaphore::new(0)));
    let op = c.authenticate(get_token_request()).await.unwrap();
    wait_for(|| (!c.get_operation(&op.id).unwrap().cancellable).then_some(())).await;
    let ret = c.logout(DOMAIN).unwrap();
    assert_eq!(
        c.get_operation(&op.id).unwrap().state(),
        OperationState::Canceled
    );
    assert_eq!(wait_op(&c, &ret).await.state(), OperationState::Succeeded);
    assert_eq!(auth_state(&c), AuthState::LoggedOut);
    assert!(env.db().get_session_token(DOMAIN).unwrap().is_none());
}

#[tokio::test]
async fn test_superseded_authentication() {
    let env = Env::new().await;
    let c = env.client();

    for _ in 0..20 {
        let op1 = c
            .authenticate(get_request(AuthenticateType::Browser(Browser::default())))
            .await
            .unwrap();
        c.cancel_operation(&op1.id).unwrap();
        let op2 = c
            .authenticate(get_request(AuthenticateType::Browser(Browser::default())))
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(auth_state(&c), AuthState::Authenticating);
        c.cancel_operation(&op2.id).unwrap();
        wait_for(|| (auth_state(&c) == AuthState::LoggedOut).then_some(())).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_wait_operation() {
    let env = Env::new().await;
    let c = env.client();
    c.wait_operation("unknown").await;

    for _ in 0..50 {
        let op = c
            .authenticate(get_request(AuthenticateType::Browser(Browser::default())))
            .await
            .unwrap();

        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let c = c.clone();
                let id = op.id.clone();
                tokio::spawn(async move { c.wait_operation(&id).await })
            })
            .collect();
        let updates: Vec<_> = (0..4)
            .map(|_| {
                let c = c.clone();
                tokio::spawn(async move {
                    c.update_domain_settings(DOMAIN, Some(DomainSettings::default()))
                        .await
                })
            })
            .collect();

        c.cancel_operation(&op.id).unwrap();
        for itm in tasks {
            tokio::time::timeout(Duration::from_secs(10), itm)
                .await
                .unwrap()
                .unwrap();
        }
        for itm in updates {
            itm.await.unwrap().unwrap();
        }
        wait_for(|| (auth_state(&c) == AuthState::LoggedOut).then_some(())).await;
    }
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

#[derive(Default)]
struct FakeHost {
    packets: Mutex<Vec<Vec<u8>>>,
}

#[tonic::async_trait]
impl TunnelHost for FakeHost {
    async fn apply(&self, domain: &str, spec: &TunnelSpec) -> Result<()> {
        assert_eq!(domain, DOMAIN);

        if spec.mtu == 1300 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        Ok(())
    }

    fn read_packets(&self, handler: PacketHandler) {
        std::thread::spawn(move || handler(&[&[1, 2], &[3]]));
    }

    fn write_packets(&self, packets: &[&[u8]]) {
        self.packets
            .lock()
            .unwrap()
            .extend(packets.iter().map(|itm| itm.to_vec()));
    }
}

#[tokio::test]
async fn test_connect_host() {
    let env = Env::new().await;
    let host = Arc::new(FakeHost::default());
    let c = Client::new(ClientOpts {
        connector: env.connector(Some(host.clone())),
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

    assert!(tunnel.handler.has_flow());
    tunnel.handler.write_packets(&[&[4, 5]]);
    assert_eq!(*host.packets.lock().unwrap(), [vec![4, 5]]);
    tunnel.handler.read_packets();
    let packets = wait_for(|| {
        let ret = tunnel.packets.lock().unwrap().clone();
        (!ret.is_empty()).then_some(ret)
    })
    .await;
    assert_eq!(packets, [vec![1, 2], vec![3]]);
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
async fn test_connect_v4_only() {
    let env = Env::new().await;
    env.cluster.state.lock().unwrap().is_v4_only = true;
    let c = env.authenticated_client().await;

    let op = c.connect(DOMAIN, None).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    {
        let st = env.cluster.state.lock().unwrap();
        assert_eq!(st.initializes.len(), 1);
        assert_eq!(st.initializes[0].l3_mode(), initialize::L3Mode::V4);
    }
    let op = c.disconnect(DOMAIN).unwrap();
    wait_op(&c, &op).await;

    let op = c
        .connect(
            DOMAIN,
            Some(ConnectionOptions {
                l3_mode: L3Mode::V6 as i32,
                ..Default::default()
            }),
        )
        .unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Failed);
    assert_eq!(conn_state(&c), ConnState::Disconnected);
}

#[tokio::test]
async fn test_connect_without_ipv6() {
    let env = Env::with_tunnels(FakeTunnels::new(false)).await;
    let c = env.authenticated_client().await;

    let wait_configs = |len: usize| {
        let env = &env;
        wait_for(move || {
            let itm = env.tunnels.tunnels.lock().unwrap().last().cloned()?;
            let has_configs = itm.configs.lock().unwrap().len() == len;
            has_configs.then_some(itm)
        })
    };
    let get_error = || {
        TunnelError::new(
            TunnelErrorCode::Unsupported,
            "IPv6 is disabled on this machine",
        )
    };

    let op = c.connect(DOMAIN, None).unwrap();
    wait_configs(1)
        .await
        .set_status(TunnelState::Failed, Some(get_error()));
    wait_configs(2)
        .await
        .set_status(TunnelState::Connected, None);
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    {
        let st = env.cluster.state.lock().unwrap();
        let modes: Vec<_> = st.initializes.iter().map(|itm| itm.l3_mode()).collect();
        assert_eq!(modes, [initialize::L3Mode::V6, initialize::L3Mode::V4]);
    }

    let op = c.disconnect(DOMAIN).unwrap();
    wait_op(&c, &op).await;
}

#[tokio::test]
async fn test_connect_ipv6_disabled() {
    let env = Env::new().await;
    env.tunnels.has_ipv6.store(false, Ordering::SeqCst);
    let c = env.authenticated_client().await;

    for (l3_mode, expected) in [
        (L3Mode::Unspecified, initialize::L3Mode::V4),
        (L3Mode::Both, initialize::L3Mode::Both),
        (L3Mode::V6, initialize::L3Mode::V6),
    ] {
        let op = c
            .connect(
                DOMAIN,
                Some(ConnectionOptions {
                    l3_mode: l3_mode as i32,
                    ..Default::default()
                }),
            )
            .unwrap();
        assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
        {
            let mut st = env.cluster.state.lock().unwrap();
            assert_eq!(st.initializes.len(), 1);
            assert_eq!(st.initializes.remove(0).l3_mode(), expected);
        }

        let op = c.disconnect(DOMAIN).unwrap();
        wait_op(&c, &op).await;
    }
}

#[tokio::test]
async fn test_close_after_panic() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    let tunnel = env.tunnels.last();
    assert!(!tunnel.is_closed());

    tunnel.needs_panic.store(true, Ordering::SeqCst);
    env.cluster.send(Event::UpdateDns(UpdateDns {
        dns: Some(Dns {
            servers: vec!["100.64.0.53".to_string()],
        }),
    }));
    wait_for(|| (tunnel.is_closed() && Arc::strong_count(&tunnel) == 2).then_some(())).await;
}

#[tokio::test]
async fn test_drop() {
    let dir = tempfile::tempdir().unwrap();
    let c = Client::new(ClientOpts {
        db: Db::open(dir.path(), &[1; 32]).unwrap(),
        device: Arc::new(FakeDevice::default()),
        channels: Arc::new(|_| unreachable!()),
        callback: Callback::App,
        connector: Arc::new(TunnelConnector {
            tunnels: FakeTunnels::new(true),
            host: None,
        }),
        policy: Arc::new(Policy::default),
    })
    .unwrap();
    let mut rx = c.subscribe();
    rx.borrow_and_update();

    drop(c);
    assert!(rx.changed().await.is_err());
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

    tunnel.set_status_revision(TunnelState::Connecting, Some(get_error()), 0);
    wait_for(|| get_domain(&c).last_error).await;
    assert_eq!(conn_state(&c), ConnState::Connecting);
    assert_eq!(
        c.get_operation(&op.id).unwrap().state(),
        OperationState::Running
    );

    tunnel.set_status_revision(TunnelState::Connected, None, 0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(conn_state(&c), ConnState::Connecting);

    tunnel.set_status(TunnelState::Connected, None);
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert!(get_domain(&c).last_error.is_none());

    tunnel.set_status(TunnelState::Reconnecting, Some(get_error()));
    wait_conn(&c, ConnState::Reconnecting).await;
    assert!(!get_domain(&c).connection.unwrap().addresses.is_empty());

    tunnel.set_status(TunnelState::Connected, None);
    wait_conn(&c, ConnState::Connected).await;

    let get_dns = || get_domain(&c).connection.unwrap().dns.unwrap().servers;
    for server in ["100.64.0.53", "100.64.0.54"] {
        env.cluster.send(Event::UpdateDns(UpdateDns {
            dns: Some(Dns {
                servers: vec![server.to_string()],
            }),
        }));
    }
    wait_for(|| (tunnel.configs.lock().unwrap().len() == 3).then_some(())).await;
    tunnel.set_status_revision(TunnelState::Connected, Some(get_error()), 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(conn_state(&c), ConnState::Connected);
    assert!(get_dns().is_empty());

    tunnel.set_status_revision(TunnelState::Connected, None, 3);
    wait_for(|| (get_dns() == ["100.64.0.54"]).then_some(())).await;
    assert!(get_domain(&c).last_error.is_none());

    let err = || TunnelError::new(TunnelErrorCode::Platform, "Could not set the DNS");
    tunnel.set_status(TunnelState::Connected, Some(err()));
    let ret = wait_for(|| get_domain(&c).last_error).await;
    assert_eq!(ret.code(), ErrorCode::DnsConfigurationFailed);
    assert!(!ret.retryable);
    assert_eq!(conn_state(&c), ConnState::Connected);

    let info = NetworkInfo {
        device_name: "octelium-abcdef".to_string(),
        implementation_mode: ImplementationMode::Kernel,
        mtu: 1280,
        is_dns_configured: true,
    };
    tunnel.handler.on_network(info);
    wait_for(|| {
        get_domain(&c)
            .last_error
            .filter(|itm| itm.code() == ErrorCode::NetworkConfigurationFailed)
    })
    .await;
    let connection = get_domain(&c).connection.unwrap();
    assert_eq!(connection.device_name, "octelium-abcdef");
    assert_eq!(
        connection.implementation_mode(),
        ImplementationModePb::Kernel
    );

    tunnel.handler.on_network(NetworkInfo::default());
    wait_for(|| {
        let connection = get_domain(&c).connection?;
        connection.device_name.is_empty().then_some(())
    })
    .await;

    tunnel.set_status(TunnelState::Connected, None);
    wait_for(|| get_domain(&c).last_error.is_none().then_some(())).await;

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

    wait_conn(&c, ConnState::Disconnected).await;
    assert!(env.tunnels.last().is_closed());
    assert_eq!(
        get_domain(&c).last_error.unwrap().code(),
        ErrorCode::AuthenticationRequired
    );
}

#[tokio::test]
async fn test_unavailable_session() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    env.cluster.state.lock().unwrap().refresh_err = Some(Code::Unavailable);
    assert_eq!(
        c.get_api_credential(DOMAIN, true).await.unwrap_err().code(),
        Some(Code::Unavailable)
    );
    assert_eq!(auth_state(&c), AuthState::Authenticated);
    assert_eq!(conn_state(&c), ConnState::Connected);
    assert!(!env.tunnels.last().is_closed());
}

#[tokio::test]
async fn test_expired_session() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    env.db().delete_session_token(DOMAIN).unwrap();
    assert_eq!(auth_state(&c), AuthState::LoggedOut);
    wait_conn(&c, ConnState::Disconnected).await;
    assert!(env.tunnels.last().is_closed());
}

#[tokio::test]
async fn test_rejected_access_token() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;

    env.cluster.state.lock().unwrap().rejected_token = Some("access-1".to_string());
    let op = c.connect(DOMAIN, None).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    assert_eq!(env.cluster.state.lock().unwrap().session, 2);
    let op = c.disconnect(DOMAIN).unwrap();
    wait_op(&c, &op).await;

    {
        let mut st = env.cluster.state.lock().unwrap();
        st.connect_err = Some(Code::Unauthenticated);
    }
    let op = c.connect(DOMAIN, None).unwrap();
    let op = wait_op(&c, &op).await;
    assert_eq!(op.state(), OperationState::Failed);
    assert_eq!(op.error.unwrap().code(), ErrorCode::AuthenticationRequired);
    assert_eq!(env.cluster.state.lock().unwrap().session, 3);
}

#[tokio::test]
async fn test_rejected_access_token_rate_limited() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;

    {
        let mut st = env.cluster.state.lock().unwrap();
        st.rejected_token = Some("access-1".to_string());
        st.refresh_err = Some(Code::AlreadyExists);
    }
    let op = c.connect(DOMAIN, None).unwrap();
    wait_for(|| get_domain(&c).last_error).await;
    assert_eq!(conn_state(&c), ConnState::Connecting);
    assert_eq!(auth_state(&c), AuthState::Authenticated);
    assert_eq!(
        c.get_api_credential(DOMAIN, true)
            .await
            .unwrap()
            .access_token,
        "access-1"
    );

    env.cluster.state.lock().unwrap().refresh_err = None;
    c.network().set(NetworkState {
        is_available: true,
        id: "network".to_string(),
    });
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
}

#[tokio::test]
async fn test_rejected_config() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    let tunnel = env.tunnels.last();
    let send_dns = |arg: &str| {
        env.cluster.send(Event::UpdateDns(UpdateDns {
            dns: Some(Dns {
                servers: vec![arg.to_string()],
            }),
        }))
    };
    let get_servers = || {
        get_domain(&c)
            .connection
            .and_then(|itm| itm.dns)
            .unwrap()
            .servers
    };

    *tunnel.config_err.lock().unwrap() = Some(TunnelError::new(
        TunnelErrorCode::InvalidArgument,
        "Invalid configuration",
    ));
    send_dns("invalid");
    wait_conn(&c, ConnState::Reconnecting).await;
    assert_eq!(
        get_domain(&c).last_error.unwrap().code(),
        ErrorCode::ConnectionFailed
    );
    assert!(!tunnel.is_closed());

    *tunnel.config_err.lock().unwrap() = None;
    env.cluster.state.lock().unwrap().connection.gateways = vec![Gateway {
        id: "gw".to_string(),
        ..Default::default()
    }];
    c.network().set(NetworkState {
        is_available: true,
        id: "network".to_string(),
    });
    wait_conn(&c, ConnState::Connected).await;
    assert_eq!(env.tunnels.len(), 1);
    assert_eq!(env.cluster.state.lock().unwrap().initializes.len(), 2);
    assert!(get_domain(&c).last_error.is_none());
    assert!(get_servers().is_empty());
    {
        let configs = tunnel.configs.lock().unwrap();
        assert_eq!(configs.last().unwrap().state.gateways.len(), 1);
    }

    send_dns("100.64.0.53");
    wait_for(|| (get_servers() == ["100.64.0.53"]).then_some(())).await;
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
    tokio::time::sleep(Duration::from_millis(600)).await;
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

async fn start_renewal(env: &Env, c: &Client) -> (Arc<Semaphore>, JoinHandle<Result<String>>) {
    let gate = Arc::new(Semaphore::new(0));
    let session = {
        let mut st = env.cluster.state.lock().unwrap();
        st.refresh_gate = Some(gate.clone());
        st.session
    };

    let c = c.clone();
    let task = tokio::spawn(async move {
        c.get_api_credential(DOMAIN, true)
            .await
            .map(|itm| itm.access_token)
    });
    wait_for(|| (env.cluster.state.lock().unwrap().session > session).then_some(())).await;

    (gate, task)
}

#[tokio::test]
async fn test_concurrent_renewal() {
    let env = Env::new().await;
    let c1 = env.authenticated_client().await;
    let c2 = env.client();

    let (gate, task) = start_renewal(&env, &c1).await;
    let itm = c2.clone();
    let other = tokio::spawn(async move { itm.get_api_credential(DOMAIN, true).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!other.is_finished());
    gate.add_permits(1);

    assert_eq!(task.await.unwrap().unwrap(), "access-2");
    assert_eq!(other.await.unwrap().unwrap().access_token, "access-2");
    assert_eq!(env.cluster.state.lock().unwrap().session, 2);
    assert_eq!(auth_state(&c1), AuthState::Authenticated);
    assert_eq!(auth_state(&c2), AuthState::Authenticated);
}

#[tokio::test]
async fn test_canceled_renewal() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;

    let (gate, task) = start_renewal(&env, &c).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    gate.add_permits(1);

    let ret = c.get_api_credential(DOMAIN, false).await.unwrap();
    assert_eq!(ret.access_token, "access-2");
    assert_eq!(auth_state(&c), AuthState::Authenticated);
}

#[tokio::test]
async fn test_replaced_during_renewal() {
    let env = Env::new().await;
    let c1 = env.authenticated_client().await;
    let c2 = env.client();

    let (gate, task) = start_renewal(&env, &c2).await;
    env.cluster.state.lock().unwrap().expires_in = 7200;
    let op = c1.authenticate(get_token_request()).await.unwrap();
    assert_eq!(wait_op(&c1, &op).await.state(), OperationState::Succeeded);
    gate.add_permits(1);

    assert_eq!(task.await.unwrap().unwrap(), "access-3");
    let token = env.db().get_session_token(DOMAIN).unwrap().unwrap();
    assert_eq!(token.refresh_token, "refresh-3");

    let expires_at = c2
        .get_api_credential(DOMAIN, false)
        .await
        .unwrap()
        .expires_at;
    let expires_at = SystemTime::try_from(expires_at.unwrap()).unwrap();
    assert!(expires_at > SystemTime::now() + Duration::from_secs(7000));
}

#[tokio::test]
async fn test_logout_during_renewal() {
    let env = Env::new().await;
    let c1 = env.authenticated_client().await;
    let c2 = env.client();

    let (gate, task) = start_renewal(&env, &c2).await;
    let op = c1.logout(DOMAIN).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    gate.add_permits(1);

    assert_eq!(wait_op(&c1, &op).await.state(), OperationState::Succeeded);
    let _ = task.await.unwrap();
    assert_eq!(env.cluster.state.lock().unwrap().logouts, 1);
    assert!(env.db().get_session_token(DOMAIN).unwrap().is_none());
    assert_eq!(auth_state(&c1), AuthState::LoggedOut);
    assert_eq!(auth_state(&c2), AuthState::LoggedOut);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_deletion() {
    let env = Env::new().await;
    let c = env.client();
    let is_done = CancellationToken::new();

    let reader = std::thread::spawn({
        let c = c.clone();
        let is_done = is_done.clone();
        move || {
            while !is_done.is_cancelled() {
                c.get_status();
            }
        }
    });

    for _ in 0..30 {
        c.update_domain_settings(DOMAIN, Some(DomainSettings::default()))
            .await
            .unwrap();

        let itm = c.clone();
        let update = tokio::spawn(async move {
            itm.update_domain_settings(DOMAIN, Some(DomainSettings::default()))
                .await
        });
        let op = c.delete_domain(DOMAIN).unwrap();
        c.wait_operation(&op.id).await;
        let _ = update.await.unwrap();

        let has_domain = !c.get_status().domains.is_empty();
        assert_eq!(env.db().get(DOMAIN).unwrap().is_some(), has_domain);

        if has_domain {
            let op = c.delete_domain(DOMAIN).unwrap();
            c.wait_operation(&op.id).await;
        }
        assert!(c.get_status().domains.is_empty());
        assert!(env.db().list().unwrap().is_empty());
    }

    is_done.cancel();
    reader.join().unwrap();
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
async fn test_policy_cluster_domains() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    env.policy.lock().unwrap().cluster_domains = Some(vec!["example.org".to_string()]);

    for err in [
        c.authenticate(get_token_request()).await.unwrap_err(),
        c.connect(DOMAIN, None).unwrap_err(),
        c.update_domain_settings(DOMAIN, Some(DomainSettings::default()))
            .await
            .unwrap_err(),
        c.get_api_credential(DOMAIN, false).await.unwrap_err(),
        c.list_authenticator(DOMAIN).await.unwrap_err(),
    ] {
        assert_eq!(err.code(), Some(Code::PermissionDenied));
    }

    wait_conn(&c, ConnState::Disconnected).await;
    assert!(env.tunnels.last().is_closed());
    let st = get_domain(&c);
    assert_eq!(st.last_error.unwrap().code(), ErrorCode::PermissionDenied);
    assert_eq!(st.authentication.unwrap().state(), AuthState::Authenticated);

    env.policy.lock().unwrap().cluster_domains = Some(vec![DOMAIN.to_string()]);
    let op = c.connect(DOMAIN, None).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);

    env.policy.lock().unwrap().cluster_domains = Some(Vec::new());
    assert_eq!(
        c.connect("example.net", None).unwrap_err().code(),
        Some(Code::PermissionDenied)
    );
    c.authenticate(AuthenticateRequest {
        domain: "example.net".to_string(),
        ..get_token_request()
    })
    .await
    .unwrap_err();
    assert_eq!(c.get_status().domains.len(), 1);

    let op = c.logout(DOMAIN).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    let op = c.delete_domain(DOMAIN).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
}

#[tokio::test]
async fn test_policy_cluster_domains_authenticating() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    let op = c
        .authenticate(get_request(AuthenticateType::Browser(Browser::default())))
        .await
        .unwrap();
    let url = get_callback_url(&op);
    assert_eq!(auth_state(&c), AuthState::Authenticating);
    assert_eq!(conn_state(&c), ConnState::Connected);

    env.policy.lock().unwrap().cluster_domains = Some(vec!["example.org".to_string()]);
    wait_conn(&c, ConnState::Disconnected).await;
    assert!(env.tunnels.last().is_closed());
    assert_eq!(auth_state(&c), AuthState::Authenticating);

    c.complete_authentication(&op.id, &url).unwrap();
    let ret = wait_op(&c, &op).await;
    assert_eq!(ret.state(), OperationState::Failed);
    assert_eq!(ret.error.unwrap().code(), ErrorCode::PermissionDenied);
    assert_eq!(env.cluster.state.lock().unwrap().code_verifiers.len(), 1);
}

#[tokio::test]
async fn test_policy_cluster_domains_unreadable_state() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let op = c.connect(DOMAIN, None).unwrap();
    wait_op(&c, &op).await;

    std::fs::write(env.dir.path().join("octelium.db"), "invalid").unwrap();
    env.policy.lock().unwrap().cluster_domains = Some(Vec::new());
    wait_conn(&c, ConnState::Disconnected).await;
    assert!(env.tunnels.last().is_closed());
}

#[tokio::test]
async fn test_policy_require_browser_sign_in() {
    let env = Env::new().await;
    env.policy.lock().unwrap().require_browser_sign_in = true;
    let c = env.client();

    for req in [
        get_token_request(),
        get_request(AuthenticateType::Assertion(Assertion {
            identity_provider_ref: None,
            assertion: "assertion".to_string(),
        })),
    ] {
        assert_eq!(
            c.authenticate(req).await.unwrap_err().code(),
            Some(Code::PermissionDenied)
        );
    }
    assert!(c.get_status().domains.is_empty());

    let op = c
        .authenticate(get_request(AuthenticateType::Browser(Browser::default())))
        .await
        .unwrap();
    assert_eq!(op.state(), OperationState::WaitingForUser);
}

#[tokio::test]
async fn test_policy_connection_options() {
    let env = Env::new().await;
    let c = env.authenticated_client().await;
    let settings = c
        .update_domain_settings(
            DOMAIN,
            Some(DomainSettings {
                connection_options: Some(ConnectionOptions {
                    tunnel_mode: TunnelModePb::Quicv0 as i32,
                    l3_mode: L3Mode::V6 as i32,
                    mtu: 1300,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    *env.policy.lock().unwrap() = Policy {
        tunnel_mode: Some(TunnelModePb::Wireguard),
        l3_mode: Some(L3Mode::Both),
        dns_mode: Some(dns::Mode::Disabled),
        ..Default::default()
    };

    for opts in [
        None,
        Some(ConnectionOptions {
            tunnel_mode: TunnelModePb::Quicv0 as i32,
            mtu: 1300,
            ..Default::default()
        }),
    ] {
        let op = c.connect(DOMAIN, opts).unwrap();
        assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);

        let st = get_domain(&c);
        let opts = st.connection.unwrap().options.unwrap();
        assert_eq!(opts.tunnel_mode(), TunnelModePb::Wireguard);
        assert_eq!(opts.l3_mode(), L3Mode::Both);
        assert_eq!(opts.dns.unwrap().mode(), dns::Mode::Disabled);
        assert_eq!(opts.mtu, 1300);
        assert_eq!(st.settings.unwrap(), settings);

        let op = c.disconnect(DOMAIN).unwrap();
        wait_op(&c, &op).await;
    }

    for (policy, l3_mode, is_valid) in [
        (L3Mode::V4, L3Mode::V6, true),
        (L3Mode::V6, L3Mode::V4, false),
    ] {
        env.policy.lock().unwrap().l3_mode = Some(policy);
        let ret = c
            .update_domain_settings(
                DOMAIN,
                Some(DomainSettings {
                    connection_options: Some(ConnectionOptions {
                        l3_mode: l3_mode as i32,
                        mtu: 1000,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            )
            .await;
        assert_eq!(ret.is_ok(), is_valid);
        if let Ok(itm) = ret {
            assert_eq!(itm.connection_options.unwrap().l3_mode(), l3_mode);
        }
    }
}

#[tokio::test]
async fn test_policy_auto_connect() {
    let env = Env::new().await;
    env.policy.lock().unwrap().auto_connect = Some(true);
    let c = env.authenticated_client().await;
    wait_conn(&c, ConnState::Connected).await;
    assert!(!get_domain(&c).settings.unwrap().auto_connect);

    let op = c.disconnect(DOMAIN).unwrap();
    assert_eq!(wait_op(&c, &op).await.state(), OperationState::Succeeded);
    c.close().await;

    let c = env.client();
    c.auto_connect();
    wait_conn(&c, ConnState::Connected).await;
    let op = c.disconnect(DOMAIN).unwrap();
    wait_op(&c, &op).await;

    env.policy.lock().unwrap().auto_connect = Some(false);
    let settings = c
        .update_domain_settings(
            DOMAIN,
            Some(DomainSettings {
                auto_connect: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    assert!(settings.auto_connect);
    c.auto_connect();
    assert_eq!(conn_state(&c), ConnState::Disconnected);

    *env.policy.lock().unwrap() = Policy {
        cluster_domains: Some(vec!["example.org".to_string()]),
        auto_connect: Some(true),
        ..Default::default()
    };
    c.auto_connect();
    assert_eq!(conn_state(&c), ConnState::Disconnected);

    *env.policy.lock().unwrap() = Policy::default();
    c.auto_connect();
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

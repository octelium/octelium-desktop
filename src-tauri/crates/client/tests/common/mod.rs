#![allow(dead_code)]

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octelium_client::api::authv1::authenticate_authenticator_begin_response::{
    challenge_request as authenticate_challenge, ChallengeRequest as AuthenticateChallengeRequest,
};
use octelium_client::api::authv1::authenticator::status::Type as AuthenticatorType;
use octelium_client::api::authv1::challenge_response;
use octelium_client::api::authv1::main_service_server::{
    MainService as AuthService, MainServiceServer as AuthServer,
};
use octelium_client::api::authv1::register_authenticator_begin_request::pre_challenge;
use octelium_client::api::authv1::register_authenticator_begin_response::{
    challenge_request as register_challenge, ChallengeRequest as RegisterChallengeRequest,
};
use octelium_client::api::userv1::connect_request::initialize::L3Mode;
use octelium_client::api::userv1::connect_response::{Disconnect, Event};
use octelium_client::api::userv1::get_status_response::user;
use octelium_client::api::userv1::get_status_response::User;
use octelium_client::api::userv1::main_service_server::{
    MainService as UserService, MainServiceServer as UserServer,
};
use octelium_client::api::userv1::{ConnectRequest, ConnectResponse, ConnectionState};
use octelium_client::api::{authv1, metav1, userv1};
use octelium_client::cluster::ChannelFactory;
use octelium_client::device::{Device, DeviceInfo};
use octelium_client::error::Result;
use octelium_client::network::NetworkState;
use octelium_client::tunnel::{
    Tunnel, TunnelConfig, TunnelError, TunnelFactory, TunnelHandler, TunnelRequest, TunnelResponse,
    TunnelState, TunnelStatus,
};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Semaphore};
use tokio_stream::wrappers::{TcpListenerStream, UnboundedReceiverStream};
use tokio_stream::Stream;
use tonic::transport::{Endpoint, Server};
use tonic::{Code, Request, Response, Status, Streaming};

pub const DOMAIN: &str = "example.com";
pub const AUTHENTICATION_TOKEN: &str = "authentication-token";
pub const TOTP_CODE: &str = "123456";
pub const TOTP_URL: &str = "otpauth://totp/Octelium:user?secret=ABC&issuer=Octelium";

const ATTESTATION_KEY: &[u8] = b"attestation-key";
const TPM_CREDENTIAL: &[u8] = b"credential";
const TPM_SECRET: &[u8] = b"secret";
const TPM_RESPONSE: &[u8] = b"response";

type BoxStream<T> = Pin<Box<dyn Stream<Item = std::result::Result<T, Status>> + Send>>;
type ConnectSender = mpsc::UnboundedSender<std::result::Result<ConnectResponse, Status>>;

#[derive(Default)]
pub struct ClusterState {
    pub session: usize,
    pub is_revoked: bool,
    pub expires_in: i64,
    pub needs_legacy_register: bool,
    pub connect_err: Option<Code>,
    pub is_v4_only: bool,
    pub refresh_err: Option<Code>,
    pub rejected_token: Option<String>,
    pub refresh_gate: Option<Arc<Semaphore>>,
    pub status_gate: Option<Arc<Semaphore>>,
    pub connection: ConnectionState,
    pub code_verifiers: Vec<Vec<u8>>,
    pub is_workload: bool,
    pub devices: Vec<authv1::register_device_request::Info>,
    pub device_errs: Vec<Code>,
    pub probes: Vec<authv1::DeviceProbe>,
    pub probe_results: Vec<authv1::RunDeviceProbeFinishRequest>,
    pub authenticators: Vec<authv1::Authenticator>,
    pub main_authenticator: Option<String>,
    pub authenticator_err: Option<Code>,
    pub authenticator_authentications: Vec<String>,
    pub refreshes: usize,
    pub connections: Vec<ConnectSender>,
    pub initializes: Vec<userv1::connect_request::Initialize>,
    pub disconnects: usize,
    pub logouts: usize,
}

impl ClusterState {
    fn issue(&mut self) -> authv1::SessionToken {
        self.session += 1;

        authv1::SessionToken {
            access_token: format!("access-{}", self.session),
            refresh_token: format!("refresh-{}", self.session),
            expires_in: self.expires_in,
            refresh_token_expires_in: 86400,
        }
    }

    fn check<T>(
        &self,
        req: &Request<T>,
        key: &str,
        prefix: &str,
    ) -> std::result::Result<(), Status> {
        let token = req.metadata().get(key).and_then(|itm| itm.to_str().ok());

        if self.is_revoked || token != Some(format!("{prefix}-{}", self.session).as_str()) {
            return Err(Status::unauthenticated("Invalid credentials"));
        }

        Ok(())
    }

    pub fn add_authenticator(&mut self, name: &str, typ: AuthenticatorType, is_registered: bool) {
        self.authenticators.push(authv1::Authenticator {
            api_version: "auth/v1".to_string(),
            kind: "Authenticator".to_string(),
            metadata: Some(metav1::Metadata {
                uid: format!("{name}-uid"),
                name: name.to_string(),
                ..Default::default()
            }),
            spec: Some(Default::default()),
            status: Some(authv1::authenticator::Status {
                is_registered,
                r#type: typ as i32,
                ..Default::default()
            }),
        });
    }

    fn get_authenticator(
        &mut self,
        uid: &str,
        name: &str,
    ) -> std::result::Result<&mut authv1::Authenticator, Status> {
        self.authenticators
            .iter_mut()
            .find(|itm| {
                let metadata = itm.metadata.as_ref().unwrap();
                metadata.uid == uid || (uid.is_empty() && metadata.name == name)
            })
            .ok_or_else(|| Status::not_found("The Authenticator does not exist"))
    }

    fn get_authenticator_ref(
        &mut self,
        arg: &Option<metav1::ObjectReference>,
    ) -> std::result::Result<&mut authv1::Authenticator, Status> {
        let arg = arg.as_ref().unwrap();
        self.get_authenticator(&arg.uid, &arg.name)
    }
}

fn check_response(
    typ: AuthenticatorType,
    arg: Option<authv1::ChallengeResponse>,
) -> std::result::Result<(), Status> {
    let is_valid = match arg.and_then(|itm| itm.r#type) {
        Some(challenge_response::Type::Totp(itm)) => {
            typ == AuthenticatorType::Totp && itm.response == TOTP_CODE
        }
        Some(challenge_response::Type::Tpm(itm)) => {
            typ == AuthenticatorType::Tpm && itm.response == TPM_RESPONSE
        }
        _ => false,
    };
    if !is_valid {
        return Err(Status::permission_denied("Invalid response"));
    }

    Ok(())
}

#[derive(Clone)]
pub struct Cluster {
    pub state: Arc<Mutex<ClusterState>>,
    addr: std::net::SocketAddr,
}

impl Cluster {
    pub async fn new() -> Self {
        let lis = TcpListener::bind("127.0.0.1:0").await.unwrap();

        let ret = Self {
            state: Arc::new(Mutex::new(ClusterState {
                expires_in: 3600,
                connection: ConnectionState {
                    mtu: 1280,
                    addresses: vec![metav1::DualStackNetwork {
                        v4: "100.64.0.2/32".to_string(),
                        v6: "fd00::2/128".to_string(),
                    }],
                    ..Default::default()
                },
                ..Default::default()
            })),
            addr: lis.local_addr().unwrap(),
        };

        tokio::spawn(
            Server::builder()
                .add_service(AuthServer::new(ret.clone()))
                .add_service(UserServer::new(ret.clone()))
                .serve_with_incoming(TcpListenerStream::new(lis)),
        );

        ret
    }

    pub fn channels(&self) -> ChannelFactory {
        let addr = self.addr;

        Arc::new(move |_| {
            Ok(Endpoint::from_shared(format!("http://{addr}"))
                .unwrap()
                .connect_lazy())
        })
    }

    pub fn send(&self, event: Event) {
        let st = self.state.lock().unwrap();
        let _ = st.connections.last().unwrap().send(Ok(ConnectResponse {
            created_at: Some(std::time::SystemTime::now().into()),
            event: Some(event),
        }));
    }

    pub fn send_disconnect(&self) {
        self.send(Event::Disconnect(Disconnect::default()));
    }

    pub fn close_connections(&self, code: Code) {
        for itm in self.state.lock().unwrap().connections.drain(..) {
            let _ = itm.send(Err(Status::new(code, "closed")));
        }
    }
}

#[tonic::async_trait]
impl AuthService for Cluster {
    async fn authenticate_with_authentication_token(
        &self,
        req: Request<authv1::AuthenticateWithAuthenticationTokenRequest>,
    ) -> std::result::Result<Response<authv1::SessionToken>, Status> {
        let req = req.into_inner();
        if req.authentication_token != AUTHENTICATION_TOKEN {
            return Err(Status::unauthenticated("Invalid authentication token"));
        }

        let mut st = self.state.lock().unwrap();
        st.is_revoked = false;
        st.code_verifiers.push(req.code_verifier);
        Ok(Response::new(st.issue()))
    }

    async fn authenticate_with_assertion(
        &self,
        req: Request<authv1::AuthenticateWithAssertionRequest>,
    ) -> std::result::Result<Response<authv1::SessionToken>, Status> {
        if req.get_ref().assertion != "assertion" {
            return Err(Status::permission_denied("Invalid assertion"));
        }

        Ok(Response::new(self.state.lock().unwrap().issue()))
    }

    async fn authenticate_with_refresh_token(
        &self,
        req: Request<authv1::AuthenticateWithRefreshTokenRequest>,
    ) -> std::result::Result<Response<authv1::SessionToken>, Status> {
        let (ret, gate) = {
            let mut st = self.state.lock().unwrap();
            st.check(&req, "x-octelium-refresh-token", "refresh")?;
            if let Some(code) = st.refresh_err {
                return Err(Status::new(code, "Could not refresh"));
            }
            st.refreshes += 1;
            (st.issue(), st.refresh_gate.clone())
        };
        wait_gate(gate).await;

        Ok(Response::new(ret))
    }

    async fn logout(
        &self,
        req: Request<authv1::LogoutRequest>,
    ) -> std::result::Result<Response<authv1::LogoutResponse>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        st.logouts += 1;
        st.is_revoked = true;
        Ok(Response::new(authv1::LogoutResponse {}))
    }

    async fn register_device(
        &self,
        req: Request<authv1::RegisterDeviceRequest>,
    ) -> std::result::Result<Response<authv1::RegisterDeviceResponse>, Status> {
        let mut st = self.state.lock().unwrap();
        if st.needs_legacy_register {
            return Err(Status::unimplemented(""));
        }

        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        st.devices.push(req.into_inner().info.unwrap());
        if let Some(code) = st.device_errs.pop() {
            return Err(Status::new(code, "Could not register the Device"));
        }
        Ok(Response::new(Default::default()))
    }

    async fn register_device_begin(
        &self,
        req: Request<authv1::RegisterDeviceBeginRequest>,
    ) -> std::result::Result<Response<authv1::RegisterDeviceBeginResponse>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        st.devices.push(req.into_inner().info.unwrap());
        Ok(Response::new(authv1::RegisterDeviceBeginResponse {
            uid: "uid".to_string(),
        }))
    }

    async fn register_device_finish(
        &self,
        req: Request<authv1::RegisterDeviceFinishRequest>,
    ) -> std::result::Result<Response<authv1::RegisterDeviceFinishResponse>, Status> {
        assert_eq!(req.get_ref().uid, "uid");
        Ok(Response::new(Default::default()))
    }

    async fn run_device_probe_begin(
        &self,
        req: Request<authv1::RunDeviceProbeBeginRequest>,
    ) -> std::result::Result<Response<authv1::RunDeviceProbeBeginResponse>, Status> {
        let st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        Ok(Response::new(authv1::RunDeviceProbeBeginResponse {
            attempt_uid: if st.probes.is_empty() {
                String::new()
            } else {
                "attempt".to_string()
            },
            probes: st.probes.clone(),
        }))
    }

    async fn run_device_probe_finish(
        &self,
        req: Request<authv1::RunDeviceProbeFinishRequest>,
    ) -> std::result::Result<Response<authv1::RunDeviceProbeFinishResponse>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        st.probe_results.push(req.into_inner());
        Ok(Response::new(Default::default()))
    }

    async fn get_available_authenticator(
        &self,
        req: Request<authv1::GetAvailableAuthenticatorRequest>,
    ) -> std::result::Result<Response<authv1::GetAvailableAuthenticatorResponse>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        let main_authenticator = match st.main_authenticator.clone() {
            Some(uid) => Some(st.get_authenticator(&uid, "")?.clone()),
            None => None,
        };
        Ok(Response::new(authv1::GetAvailableAuthenticatorResponse {
            available_authenticators: main_authenticator.iter().cloned().collect(),
            main_authenticator,
        }))
    }

    async fn get_authenticator(
        &self,
        req: Request<metav1::GetOptions>,
    ) -> std::result::Result<Response<authv1::Authenticator>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        let req = req.into_inner();
        Ok(Response::new(
            st.get_authenticator(&req.uid, &req.name)?.clone(),
        ))
    }

    async fn list_authenticator(
        &self,
        req: Request<authv1::ListAuthenticatorOptions>,
    ) -> std::result::Result<Response<authv1::AuthenticatorList>, Status> {
        let st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        let page = req.get_ref().page as usize;
        Ok(Response::new(authv1::AuthenticatorList {
            items: st
                .authenticators
                .iter()
                .skip(page)
                .take(1)
                .cloned()
                .collect(),
            list_response_meta: Some(metav1::ListResponseMeta {
                has_more: page + 1 < st.authenticators.len(),
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn create_authenticator(
        &self,
        req: Request<authv1::CreateAuthenticatorRequest>,
    ) -> std::result::Result<Response<authv1::Authenticator>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        let req = req.into_inner();
        let name = format!("authn-{}", st.authenticators.len());
        st.add_authenticator(&name, req.r#type(), false);
        let itm = st.get_authenticator("", &name)?;
        itm.spec.as_mut().unwrap().display_name = req.display_name;
        Ok(Response::new(itm.clone()))
    }

    async fn update_authenticator(
        &self,
        req: Request<authv1::Authenticator>,
    ) -> std::result::Result<Response<authv1::Authenticator>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        let req = req.into_inner();
        let itm = st.get_authenticator(&req.metadata.as_ref().unwrap().uid, "")?;
        *itm = req;
        Ok(Response::new(itm.clone()))
    }

    async fn delete_authenticator(
        &self,
        req: Request<metav1::DeleteOptions>,
    ) -> std::result::Result<Response<metav1::OperationResult>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        let req = req.into_inner();
        let uid = st
            .get_authenticator(&req.uid, &req.name)?
            .metadata
            .clone()
            .unwrap()
            .uid;
        st.authenticators
            .retain(|itm| itm.metadata.as_ref().unwrap().uid != uid);
        Ok(Response::new(metav1::OperationResult {}))
    }

    async fn register_authenticator_begin(
        &self,
        req: Request<authv1::RegisterAuthenticatorBeginRequest>,
    ) -> std::result::Result<Response<authv1::RegisterAuthenticatorBeginResponse>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        let req = req.into_inner();
        let itm = st.get_authenticator_ref(&req.authenticator_ref)?;

        let typ = match itm.status.as_ref().unwrap().r#type() {
            AuthenticatorType::Totp => {
                assert_eq!(req.pre_challenge, None);
                register_challenge::Type::Totp(register_challenge::Totp {
                    url: TOTP_URL.to_string(),
                })
            }
            _ => {
                let Some(pre_challenge::Type::Tpm(tpm)) =
                    req.pre_challenge.and_then(|itm| itm.r#type)
                else {
                    return Err(Status::invalid_argument("Invalid preChallenge"));
                };
                register_challenge::Type::Tpm(register_challenge::Tpm {
                    encrypted_credential: Some(register_challenge::tpm::EncryptedCredential {
                        credential: TPM_CREDENTIAL.to_vec(),
                        secret: TPM_SECRET.to_vec(),
                    }),
                    ak_bytes: tpm.ak_bytes,
                })
            }
        };

        Ok(Response::new(authv1::RegisterAuthenticatorBeginResponse {
            challenge_request: Some(RegisterChallengeRequest { r#type: Some(typ) }),
        }))
    }

    async fn register_authenticator_finish(
        &self,
        req: Request<authv1::RegisterAuthenticatorFinishRequest>,
    ) -> std::result::Result<Response<authv1::RegisterAuthenticatorFinishResponse>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        let req = req.into_inner();
        let itm = st.get_authenticator_ref(&req.authenticator_ref)?;
        let status = itm.status.as_mut().unwrap();
        check_response(status.r#type(), req.challenge_response)?;
        status.is_registered = true;
        Ok(Response::new(Default::default()))
    }

    async fn authenticate_authenticator_begin(
        &self,
        req: Request<authv1::AuthenticateAuthenticatorBeginRequest>,
    ) -> std::result::Result<Response<authv1::AuthenticateAuthenticatorBeginResponse>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        if let Some(code) = st.authenticator_err {
            return Err(Status::new(code, "Could not use the Authenticator"));
        }

        let itm = st.get_authenticator_ref(&req.get_ref().authenticator_ref)?;
        let typ = match itm.status.as_ref().unwrap().r#type() {
            AuthenticatorType::Totp => {
                authenticate_challenge::Type::Totp(authenticate_challenge::Totp {})
            }
            _ => authenticate_challenge::Type::Tpm(authenticate_challenge::Tpm {
                encrypted_credential: Some(authenticate_challenge::tpm::EncryptedCredential {
                    credential: TPM_CREDENTIAL.to_vec(),
                    secret: TPM_SECRET.to_vec(),
                }),
                ak_bytes: ATTESTATION_KEY.to_vec(),
            }),
        };

        Ok(Response::new(
            authv1::AuthenticateAuthenticatorBeginResponse {
                challenge_request: Some(AuthenticateChallengeRequest { r#type: Some(typ) }),
            },
        ))
    }

    async fn authenticate_with_authenticator(
        &self,
        req: Request<authv1::AuthenticateWithAuthenticatorRequest>,
    ) -> std::result::Result<Response<authv1::SessionToken>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-refresh-token", "refresh")?;
        let req = req.into_inner();
        let itm = st.get_authenticator_ref(&req.authenticator_ref)?;
        check_response(
            itm.status.as_ref().unwrap().r#type(),
            req.challenge_response,
        )?;
        let uid = itm.metadata.as_ref().unwrap().uid.clone();
        st.authenticator_authentications.push(uid);
        Ok(Response::new(st.issue()))
    }
}

#[tonic::async_trait]
impl UserService for Cluster {
    async fn get_status(
        &self,
        req: Request<userv1::GetStatusRequest>,
    ) -> std::result::Result<Response<userv1::GetStatusResponse>, Status> {
        let (gate, typ) = {
            let st = self.state.lock().unwrap();
            st.check(&req, "x-octelium-auth", "access")?;
            let typ = if st.is_workload {
                user::spec::Type::Workload
            } else {
                user::spec::Type::Human
            };
            (st.status_gate.clone(), typ)
        };
        wait_gate(gate).await;

        Ok(Response::new(userv1::GetStatusResponse {
            domain: DOMAIN.to_string(),
            user: Some(User {
                spec: Some(user::Spec {
                    r#type: typ as i32,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn disconnect(
        &self,
        req: Request<userv1::DisconnectRequest>,
    ) -> std::result::Result<Response<userv1::DisconnectResponse>, Status> {
        let mut st = self.state.lock().unwrap();
        st.check(&req, "x-octelium-auth", "access")?;
        st.disconnects += 1;
        Ok(Response::new(Default::default()))
    }

    async fn connect(
        &self,
        req: Request<Streaming<ConnectRequest>>,
    ) -> std::result::Result<Response<BoxStream<ConnectResponse>>, Status> {
        {
            let st = self.state.lock().unwrap();
            st.check(&req, "x-octelium-auth", "access")?;
            if let Some(token) = &st.rejected_token {
                if req.metadata().get("x-octelium-auth").unwrap() == token.as_str() {
                    return Err(Status::unauthenticated("The access token is rejected"));
                }
            }
            if let Some(code) = st.connect_err {
                return Err(Status::new(code, "Could not connect"));
            }
        }

        let mut stream = req.into_inner();
        let Some(ConnectRequest {
            r#type: Some(userv1::connect_request::Type::Initialize(init)),
        }) = stream.message().await?
        else {
            return Err(Status::invalid_argument("Invalid initialize request"));
        };

        if init.l3_mode() != L3Mode::V4 && self.state.lock().unwrap().is_v4_only {
            return Err(Status::invalid_argument(
                "The Cluster does not support v6 only networking",
            ));
        }

        let (tx, rx) = mpsc::unbounded_channel();

        let mut st = self.state.lock().unwrap();
        let _ = tx.send(Ok(ConnectResponse {
            created_at: Some(std::time::SystemTime::now().into()),
            event: Some(Event::State(st.connection.clone())),
        }));
        st.initializes.push(init);
        st.connections.push(tx);

        Ok(Response::new(Box::pin(UnboundedReceiverStream::new(rx))))
    }
}

async fn wait_gate(arg: Option<Arc<Semaphore>>) {
    if let Some(gate) = arg {
        let _ = gate.acquire().await;
    }
}

pub struct FakeTunnel {
    pub domain: String,
    pub handler: Arc<dyn TunnelHandler>,
    pub configs: Mutex<Vec<TunnelConfig>>,
    pub config_err: Mutex<Option<TunnelError>>,
    pub networks: Mutex<Vec<NetworkState>>,
    pub responses: Mutex<Vec<(u64, TunnelResponse)>>,
    pub packets: Mutex<Vec<Vec<u8>>>,
    pub revision: AtomicU64,
    pub is_closed: Mutex<bool>,
    pub needs_panic: AtomicBool,
    needs_connected: bool,
}

impl FakeTunnel {
    pub fn set_status(&self, state: TunnelState, error: Option<TunnelError>) {
        self.set_status_revision(state, error, self.revision.load(Ordering::SeqCst));
    }

    pub fn set_status_revision(
        &self,
        state: TunnelState,
        error: Option<TunnelError>,
        revision: u64,
    ) {
        self.handler.on_status(TunnelStatus {
            state,
            error,
            revision,
        });
    }

    pub fn request(&self, request_id: u64, request: TunnelRequest) {
        self.handler.on_request(request_id, request);
    }

    pub fn is_closed(&self) -> bool {
        *self.is_closed.lock().unwrap()
    }
}

impl Tunnel for FakeTunnel {
    fn set_config(&self, config: &TunnelConfig) -> std::result::Result<u64, TunnelError> {
        self.configs.lock().unwrap().push(config.clone());
        assert!(!self.needs_panic.load(Ordering::SeqCst));
        if let Some(err) = self.config_err.lock().unwrap().clone() {
            return Err(err);
        }

        let revision = self.revision.fetch_add(1, Ordering::SeqCst) + 1;

        if self.needs_connected {
            self.set_status(TunnelState::Connecting, None);
            self.set_status(TunnelState::Connected, None);
        }

        Ok(revision)
    }

    fn set_network_state(&self, state: &NetworkState) {
        self.networks.lock().unwrap().push(state.clone());
    }

    fn complete(&self, request_id: u64, response: TunnelResponse) {
        self.responses.lock().unwrap().push((request_id, response));
    }

    fn send_packets(&self, packets: &[&[u8]]) {
        self.packets
            .lock()
            .unwrap()
            .extend(packets.iter().map(|itm| itm.to_vec()));
    }

    fn close(&self) {
        *self.is_closed.lock().unwrap() = true;
    }
}

pub struct FakeTunnels {
    pub tunnels: Mutex<Vec<Arc<FakeTunnel>>>,
    pub has_ipv6: AtomicBool,
    needs_connected: bool,
}

impl FakeTunnels {
    pub fn new(needs_connected: bool) -> Arc<Self> {
        Arc::new(Self {
            tunnels: Mutex::new(Vec::new()),
            has_ipv6: AtomicBool::new(true),
            needs_connected,
        })
    }

    pub fn last(&self) -> Arc<FakeTunnel> {
        self.tunnels.lock().unwrap().last().unwrap().clone()
    }

    pub fn len(&self) -> usize {
        self.tunnels.lock().unwrap().len()
    }
}

impl TunnelFactory for FakeTunnels {
    fn create(&self, domain: &str, handler: Arc<dyn TunnelHandler>) -> Result<Arc<dyn Tunnel>> {
        let ret = Arc::new(FakeTunnel {
            domain: domain.to_string(),
            handler,
            configs: Mutex::default(),
            config_err: Mutex::default(),
            networks: Mutex::default(),
            responses: Mutex::default(),
            packets: Mutex::default(),
            revision: AtomicU64::default(),
            is_closed: Mutex::default(),
            needs_panic: AtomicBool::default(),
            needs_connected: self.needs_connected,
        });
        self.tunnels.lock().unwrap().push(ret.clone());

        Ok(ret)
    }

    fn has_ipv6(&self) -> bool {
        self.has_ipv6.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
pub struct FakeDevice {
    pub is_workload_host: AtomicBool,
    pub has_tpm: AtomicBool,
    pub needs_info_err: AtomicBool,
    pub needs_tpm_err: AtomicBool,
    pub probe_gate: Mutex<Option<Arc<Semaphore>>>,
}

impl FakeDevice {
    fn check_tpm(&self) -> std::io::Result<()> {
        if self.needs_tpm_err.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("The key does not exist"));
        }

        Ok(())
    }
}

#[tonic::async_trait]
impl Device for FakeDevice {
    fn is_workload_host(&self) -> bool {
        self.is_workload_host.load(Ordering::SeqCst)
    }

    async fn get_info(&self) -> std::io::Result<DeviceInfo> {
        if self.needs_info_err.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("Could not find the serial number"));
        }

        Ok(DeviceInfo {
            id: "a".repeat(64),
            serial_number: "serial-number".to_string(),
            hostname: "device".to_string(),
            mac_addresses: vec!["02:00:00:00:00:01".to_string()],
        })
    }

    async fn run_probes(&self, probes: Vec<authv1::DeviceProbe>) -> Vec<authv1::DeviceProbeResult> {
        let gate = self.probe_gate.lock().unwrap().clone();
        wait_gate(gate).await;

        probes
            .into_iter()
            .map(|itm| authv1::DeviceProbeResult {
                probe_id: itm.probe_id,
                ..Default::default()
            })
            .collect()
    }

    async fn has_tpm(&self) -> bool {
        self.has_tpm.load(Ordering::SeqCst)
    }

    async fn create_attestation_key(&self) -> std::io::Result<pre_challenge::Tpm> {
        self.check_tpm()?;

        Ok(pre_challenge::Tpm {
            ak_bytes: ATTESTATION_KEY.to_vec(),
            ..Default::default()
        })
    }

    async fn activate_credential(
        &self,
        ak_bytes: Vec<u8>,
        credential: Vec<u8>,
        secret: Vec<u8>,
    ) -> std::io::Result<Vec<u8>> {
        self.check_tpm()?;
        assert_eq!(ak_bytes, ATTESTATION_KEY);
        assert_eq!(credential, TPM_CREDENTIAL);
        assert_eq!(secret, TPM_SECRET);

        Ok(TPM_RESPONSE.to_vec())
    }
}

pub async fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> T {
    for _ in 0..1500 {
        if let Some(ret) = f() {
            return ret;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    panic!("Timed out waiting for the condition");
}

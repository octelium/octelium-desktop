#![allow(dead_code)]

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octelium_client::api::authv1::main_service_server::{
    MainService as AuthService, MainServiceServer as AuthServer,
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
use octelium_client::error::Result;
use octelium_client::network::NetworkState;
use octelium_client::session::DeviceInfo;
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
    pub devices: Vec<authv1::register_device_request::Info>,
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
}

#[tonic::async_trait]
impl UserService for Cluster {
    async fn get_status(
        &self,
        req: Request<userv1::GetStatusRequest>,
    ) -> std::result::Result<Response<userv1::GetStatusResponse>, Status> {
        let gate = {
            let st = self.state.lock().unwrap();
            st.check(&req, "x-octelium-auth", "access")?;
            st.status_gate.clone()
        };
        wait_gate(gate).await;

        Ok(Response::new(userv1::GetStatusResponse {
            domain: DOMAIN.to_string(),
            user: Some(User {
                spec: Some(user::Spec {
                    r#type: user::spec::Type::Human as i32,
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

pub fn get_device() -> DeviceInfo {
    DeviceInfo {
        installation_id: "installation".to_string(),
        name: "device".to_string(),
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

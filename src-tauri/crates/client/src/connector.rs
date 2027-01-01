use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinError, JoinHandle};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_util::task::AbortOnDropHandle;
use tonic::{Code, Streaming};

use crate::api::daemonv1::connection_options::L3Mode;
use crate::api::daemonv1::{ConnectionOptions, ConnectionStatus};
use crate::api::userv1::connect_request::{initialize, KeepAlive, Type as ConnectRequestType};
use crate::api::userv1::connect_response::Event;
use crate::api::userv1::{ConnectRequest, ConnectResponse, ConnectionState};
use crate::client::Client;
use crate::error::{Error, Result};
use crate::job::Job;
use crate::options::{
    get_connect_options, get_initialize_request, reduce_connection_state, set_connection_status,
    ConnectOptions, Connection,
};
use crate::spec::TunnelSpec;
use crate::tunnel::{
    ImplementationMode, NetworkInfo, Tunnel, TunnelConfig, TunnelError, TunnelErrorCode,
    TunnelFactory, TunnelHandler, TunnelHost, TunnelRequest, TunnelResponse, TunnelState,
    TunnelStatus,
};

const STATE_TIMEOUT: Duration = Duration::from_secs(20);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(300);
const ACCESS_TOKEN_RENEW_INTERVAL: Duration = Duration::from_secs(60);
const HOST_APPLY_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_PENDING_STATES: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub enum ConnectEvent {
    Connecting(Option<Error>),
    Connected(ConnectionStatus, Option<Error>),
    Reconnecting(Option<Error>, Option<ConnectionStatus>),
}

pub struct Connect {
    pub client: Client,
    pub domain: String,
    pub opts: ConnectionOptions,
    pub auto_connect: bool,
    pub job: Job,
    pub(crate) on_event: Box<dyn Fn(ConnectEvent) + Send + Sync>,
}

impl Connect {
    pub fn notify(&self, event: ConnectEvent) {
        (self.on_event)(event);
    }
}

#[async_trait]
pub trait Connector: Send + Sync {
    async fn connect(&self, conn: &Connect) -> Result<()>;

    fn is_remote(&self) -> bool {
        false
    }

    fn get_domain(&self) -> Option<String> {
        None
    }

    async fn set_auto_connect(&self, _domain: &str, _arg: bool) -> Result<()> {
        Ok(())
    }

    async fn disconnect(&self, _domain: &str) -> Result<()> {
        Ok(())
    }
}

pub struct TunnelConnector {
    pub tunnels: Arc<dyn TunnelFactory>,
    pub host: Option<Arc<dyn TunnelHost>>,
}

#[async_trait]
impl Connector for TunnelConnector {
    async fn connect(&self, conn: &Connect) -> Result<()> {
        let mut runner = Runner {
            conn,
            opts: get_connect_options(&conn.opts)?,
            has_fallback: conn.opts.l3_mode() == L3Mode::Unspecified,
        };
        if runner.has_fallback && !self.tunnels.has_ipv6() {
            log::debug!("Using IPv4 for {} since IPv6 is disabled", conn.domain);
            runner.has_fallback = false;
            runner.opts.l3_mode = initialize::L3Mode::V4;
        }

        conn.notify(ConnectEvent::Connecting(None));

        let handler = Arc::new(Handler::new(
            conn.client.clone(),
            &conn.domain,
            self.host.clone(),
        ));
        let tunnel = self.tunnels.create(&conn.domain, handler.clone())?;
        handler.set_tunnel(&tunnel);
        let guard = TunnelGuard {
            tunnel: Some(tunnel.clone()),
            runtime: Handle::current(),
        };

        let ret = conn.job.run(runner.run(&tunnel, &handler)).await;

        drop(tunnel);
        if let Err(err) = guard.close().await {
            log::error!("Could not close the tunnel of {}: {err}", conn.domain);
        }

        ret
    }
}

struct TunnelGuard {
    tunnel: Option<Arc<dyn Tunnel>>,
    runtime: Handle,
}

impl TunnelGuard {
    async fn close(mut self) -> std::result::Result<(), JoinError> {
        match self.start_close() {
            Some(task) => task.await,
            None => Ok(()),
        }
    }

    fn start_close(&mut self) -> Option<JoinHandle<()>> {
        let tunnel = self.tunnel.take()?;

        Some(self.runtime.spawn_blocking(move || tunnel.close()))
    }
}

impl Drop for TunnelGuard {
    fn drop(&mut self) {
        self.start_close();
    }
}

struct Attempt {
    err: Option<Error>,
    needs_reconnect: bool,
    is_connected: bool,
}

impl From<Error> for Attempt {
    fn from(err: Error) -> Self {
        Self {
            needs_reconnect: needs_reconnect(&err),
            err: Some(err),
            is_connected: false,
        }
    }
}

#[derive(Default)]
struct AccessToken {
    value: String,
    is_rejected: bool,
    rejected_at: Option<Instant>,
}

impl AccessToken {
    fn reject(&mut self) -> bool {
        if self
            .rejected_at
            .is_some_and(|itm| itm.elapsed() < ACCESS_TOKEN_RENEW_INTERVAL)
        {
            return false;
        }

        self.is_rejected = true;
        self.rejected_at = Some(Instant::now());

        true
    }
}

struct Runner<'a> {
    conn: &'a Connect,
    opts: ConnectOptions,
    has_fallback: bool,
}

impl Runner<'_> {
    async fn run(&mut self, tunnel: &Arc<dyn Tunnel>, handler: &Handler) -> Result<()> {
        let _network_task = {
            let mut rx = self.conn.client.network().subscribe();
            let tunnel = tunnel.clone();

            AbortOnDropHandle::new(tokio::spawn(async move {
                loop {
                    let state = rx.borrow_and_update().clone();
                    tunnel.set_network_state(&state);

                    if rx.changed().await.is_err() {
                        return;
                    }
                }
            }))
        };

        let mut is_connected = false;
        let mut attempt = 0;
        let mut token = AccessToken::default();

        loop {
            let ret = self
                .try_connect(tunnel.as_ref(), handler, is_connected, &mut token)
                .await
                .unwrap_or_else(Attempt::from);

            if self.set_fallback(ret.err.as_ref()) {
                continue;
            }

            if !ret.needs_reconnect {
                return ret.err.map_or(Ok(()), Err);
            }

            if ret.is_connected {
                is_connected = true;
                attempt = 0;
            }

            if is_unauthenticated(ret.err.as_ref()) && token.reject() {
                log::debug!(
                    "Renewing the access token of {} since it was rejected by the Cluster",
                    self.conn.domain
                );
                if is_connected {
                    self.conn.notify(ConnectEvent::Reconnecting(None, None));
                }
                continue;
            }

            if let Some(err) = &ret.err {
                log::warn!(
                    "Could not connect to {}: {err}. Reconnecting...",
                    self.conn.domain
                );
            }

            self.conn.notify(if is_connected {
                ConnectEvent::Reconnecting(ret.err, None)
            } else {
                ConnectEvent::Connecting(ret.err)
            });

            attempt += 1;
            self.conn.client.network().wait_reconnect(attempt).await;
        }
    }

    fn set_fallback(&mut self, err: Option<&Error>) -> bool {
        if !needs_fallback(err) {
            return false;
        }

        if !std::mem::take(&mut self.has_fallback) {
            return false;
        }

        log::debug!("Falling back to IPv4 for {}", self.conn.domain);
        self.opts.l3_mode = initialize::L3Mode::V4;

        true
    }

    async fn try_connect(
        &self,
        tunnel: &dyn Tunnel,
        handler: &Handler,
        was_connected: bool,
        token: &mut AccessToken,
    ) -> Result<Attempt> {
        token.value = self
            .conn
            .client
            .get_connect_access_token(
                &self.conn.domain,
                token.is_rejected.then_some(token.value.as_str()),
            )
            .await?;
        token.is_rejected = false;

        log::debug!("Connecting to the Cluster API of {}", self.conn.domain);

        let (requests, rx) = mpsc::unbounded_channel();
        let _ = requests.send(get_initialize_request(&self.opts));

        handler.reset();

        let (mut stream, mut state, init_at) =
            tokio::time::timeout(STATE_TIMEOUT, self.open_stream(&token.value, rx))
                .await
                .map_err(|_| {
                    Error::ConnectionClosed(
                        "Could not get the initial Connection state in time".to_string(),
                        None,
                    )
                })??;

        let revision = tunnel.set_config(&self.get_tunnel_config(&state))?;
        let mut pending = VecDeque::from([(revision, get_status_state(&state))]);
        let mut applied = None;

        let mut status_rx = handler.status.subscribe();
        status_rx.mark_changed();
        let mut info_rx = handler.info.subscribe();

        let mut keepalive = tokio::time::interval_at(
            tokio::time::Instant::now() + KEEPALIVE_INTERVAL,
            KEEPALIVE_INTERVAL,
        );

        let mut is_connected = false;

        let get_connection = |state: &ConnectionState| {
            let mut ret = ConnectionStatus::default();
            set_connection_status(
                &mut ret,
                &Connection {
                    state: state.clone(),
                    opts: self.opts,
                    network: handler.info.borrow().clone(),
                },
            );
            ret
        };

        loop {
            tokio::select! {
                _ = status_rx.changed() => {
                    let status = status_rx.borrow_and_update().clone();
                    let err = status.error.map(Error::Tunnel);

                    while pending.front().is_some_and(|itm| itm.0 <= status.revision) {
                        applied = pending.pop_front().map(|itm| itm.1);
                    }

                    match (status.state, &applied) {
                        (TunnelState::Connected, Some(state)) => {
                            if !is_connected {
                                log::info!("Connected to {}", self.conn.domain);
                            }
                            if let Some(err) = err {
                                log::warn!(
                                    "The Connection to {} is degraded: {err}",
                                    self.conn.domain
                                );
                            }
                            is_connected = true;
                            self.conn.notify(ConnectEvent::Connected(
                                get_connection(state),
                                handler.get_platform_error(),
                            ));
                        }
                        (
                            TunnelState::Connected
                            | TunnelState::Connecting
                            | TunnelState::Reconnecting,
                            state,
                        ) => {
                            if let Some(state) = state.as_ref().filter(|_| is_connected) {
                                self.conn.notify(ConnectEvent::Reconnecting(
                                    err,
                                    Some(get_connection(state)),
                                ));
                            } else if err.is_some() {
                                self.conn.notify(if was_connected {
                                    ConnectEvent::Reconnecting(err, None)
                                } else {
                                    ConnectEvent::Connecting(err)
                                });
                            }
                        }
                        (TunnelState::Failed, _) => {
                            return Ok(Attempt {
                                err: Some(err.unwrap_or_else(|| {
                                    Error::Tunnel(TunnelError::new(
                                        TunnelErrorCode::Internal,
                                        "The tunnel could not be established",
                                    ))
                                })),
                                needs_reconnect: true,
                                is_connected,
                            });
                        }
                        (TunnelState::Idle, _) => {}
                    }
                }
                _ = info_rx.changed() => {
                    info_rx.borrow_and_update();
                    if let Some(state) = applied
                        .as_ref()
                        .filter(|_| is_connected && handler.is_connected())
                    {
                        self.conn.notify(ConnectEvent::Connected(
                            get_connection(state),
                            handler.get_platform_error(),
                        ));
                    }
                }
                _ = keepalive.tick() => {
                    let _ = requests.send(get_keepalive_request());
                }
                ret = stream.message() => {
                    let msg = match ret {
                        Ok(Some(msg)) => msg,
                        ret => {
                            return Ok(Attempt {
                                err: Some(get_closed_error(ret.err().map(Error::from))),
                                needs_reconnect: true,
                                is_connected,
                            });
                        }
                    };

                    if should_skip_response(&msg, init_at) {
                        log::debug!("Skipping an old response message");
                        continue;
                    }

                    if let Some(Event::Disconnect(_)) = &msg.event {
                        log::info!("Disconnected by the Cluster of {}", self.conn.domain);
                        return Ok(Attempt {
                            err: None,
                            needs_reconnect: false,
                            is_connected,
                        });
                    }

                    let mut next = state.clone();
                    if !reduce_connection_state(&mut next, msg) {
                        continue;
                    }

                    match tunnel.set_config(&self.get_tunnel_config(&next)) {
                        Ok(revision) => {
                            if pending.len() >= MAX_PENDING_STATES {
                                pending.pop_front();
                            }
                            pending.push_back((revision, get_status_state(&next)));
                        }
                        Err(err) => {
                            log::error!("Could not handle the Connection state: {err}");
                            return Ok(Attempt {
                                err: Some(err.into()),
                                needs_reconnect: true,
                                is_connected,
                            });
                        }
                    }
                    state = next;
                }
            }
        }
    }

    async fn open_stream(
        &self,
        token: &str,
        requests: mpsc::UnboundedReceiver<ConnectRequest>,
    ) -> Result<(
        Streaming<ConnectResponse>,
        ConnectionState,
        Option<SystemTime>,
    )> {
        let mut stream = self
            .conn
            .client
            .cluster()
            .connect(
                &self.conn.domain,
                token,
                UnboundedReceiverStream::new(requests),
            )
            .await?;

        loop {
            let msg = stream
                .message()
                .await?
                .ok_or_else(|| get_closed_error(None))?;

            let created_at = get_created_at(&msg);
            if let Some(Event::State(state)) = msg.event {
                return Ok((stream, state, created_at));
            }

            log::debug!("Found an initial message that is not a Connection state");
        }
    }

    fn get_tunnel_config(&self, state: &ConnectionState) -> TunnelConfig {
        TunnelConfig {
            domain: self.conn.domain.clone(),
            state: state.clone(),
            tunnel_mode: self.opts.tunnel_mode,
            implementation_mode: self.opts.implementation_mode,
            dns_mode: self.opts.dns_mode,
            mtu: self.opts.mtu,
        }
    }
}

struct Handler {
    client: Client,
    domain: String,
    runtime: Handle,
    tunnel: Mutex<Option<Weak<dyn Tunnel>>>,
    status: watch::Sender<TunnelStatus>,
    info: watch::Sender<NetworkInfo>,
    host: Option<Arc<HostApplier>>,
}

impl Handler {
    fn new(client: Client, domain: &str, host: Option<Arc<dyn TunnelHost>>) -> Self {
        Self {
            host: host.map(|host| {
                Arc::new(HostApplier {
                    host,
                    latest: Mutex::new(0),
                    lock: tokio::sync::Mutex::new(()),
                })
            }),
            client,
            domain: domain.to_string(),
            runtime: Handle::current(),
            tunnel: Mutex::new(None),
            status: watch::Sender::new(TunnelStatus {
                state: TunnelState::Idle,
                error: None,
                revision: 0,
            }),
            info: watch::Sender::new(NetworkInfo::default()),
        }
    }

    fn set_tunnel(&self, arg: &Arc<dyn Tunnel>) {
        *self.tunnel.lock().unwrap() = Some(Arc::downgrade(arg));
    }

    fn get_tunnel(&self) -> Option<Arc<dyn Tunnel>> {
        self.tunnel.lock().unwrap().as_ref()?.upgrade()
    }

    fn reset(&self) {
        self.status.send_if_modified(|itm| {
            if !matches!(itm.state, TunnelState::Idle | TunnelState::Failed) {
                return false;
            }

            itm.state = TunnelState::Connecting;
            itm.error = None;
            true
        });
    }

    fn is_connected(&self) -> bool {
        self.status.borrow().state == TunnelState::Connected
    }

    fn get_platform_error(&self) -> Option<Error> {
        self.status
            .borrow()
            .error
            .clone()
            .filter(|itm| itm.code == TunnelErrorCode::Platform)
            .map(Error::Tunnel)
    }
}

impl TunnelHandler for Handler {
    fn on_status(&self, status: TunnelStatus) {
        self.status.send_replace(status);
    }

    fn on_network(&self, info: NetworkInfo) {
        self.info.send_replace(info);
    }

    fn has_flow(&self) -> bool {
        self.host.is_some()
    }

    fn read_packets(&self) {
        let Some(tunnel) = self.tunnel.lock().unwrap().clone() else {
            return;
        };

        if let Some(itm) = &self.host {
            itm.host.read_packets(Box::new(move |packets| {
                if let Some(tunnel) = tunnel.upgrade() {
                    tunnel.send_packets(packets);
                }
            }));
        }
    }

    fn write_packets(&self, packets: &[&[u8]]) {
        if let Some(itm) = &self.host {
            itm.host.write_packets(packets);
        }
    }

    fn on_request(&self, request_id: u64, request: TunnelRequest) {
        let Some(tunnel) = self.get_tunnel() else {
            return;
        };

        let client = self.client.clone();
        let domain = self.domain.clone();

        match request {
            TunnelRequest::GetAccessToken => {
                self.runtime.spawn(async move {
                    let resp = match client.get_connect_access_token(&domain, None).await {
                        Ok(token) => TunnelResponse::GetAccessToken(token),
                        Err(err) => TunnelResponse::Error(get_access_token_error(&err)),
                    };
                    tunnel.complete(request_id, resp);
                });
            }
            TunnelRequest::ApplyNetworkConfig(cfg) => {
                let Some(host) = self.host.clone() else {
                    tunnel.complete(
                        request_id,
                        TunnelResponse::Error(TunnelError::new(
                            TunnelErrorCode::Unsupported,
                            "The network interface cannot be configured by the host",
                        )),
                    );
                    return;
                };

                host.set_latest(cfg.generation);
                let info = self.info.clone();

                self.runtime.spawn(async move {
                    let ret = async {
                        let spec = TunnelSpec::try_from(&cfg)?;
                        host.apply(&domain, cfg.generation, &spec).await?;
                        Ok::<_, Error>(spec)
                    }
                    .await;

                    let resp = match ret {
                        Ok(spec) => {
                            info.send_replace(NetworkInfo {
                                device_name: String::new(),
                                implementation_mode: ImplementationMode::Tun,
                                mtu: spec.mtu,
                                is_dns_configured: spec.dns.is_some(),
                            });
                            TunnelResponse::ApplyNetworkConfig
                        }
                        Err(err) => TunnelResponse::Error(TunnelError::new(
                            TunnelErrorCode::Platform,
                            err.to_string(),
                        )),
                    };
                    tunnel.complete(request_id, resp);
                });
            }
        }
    }
}

struct HostApplier {
    host: Arc<dyn TunnelHost>,
    latest: Mutex<u64>,
    lock: tokio::sync::Mutex<()>,
}

impl HostApplier {
    fn set_latest(&self, generation: u64) {
        let mut latest = self.latest.lock().unwrap();
        *latest = generation.max(*latest);
    }

    async fn apply(&self, domain: &str, generation: u64, spec: &TunnelSpec) -> Result<()> {
        tokio::time::timeout(HOST_APPLY_TIMEOUT, async {
            let _guard = self.lock.lock().await;

            self.check_generation(generation)?;
            self.host.apply(domain, spec).await?;
            self.check_generation(generation)
        })
        .await
        .map_err(|_| Error::internal("Timed out applying the tunnel configuration"))?
    }

    fn check_generation(&self, generation: u64) -> Result<()> {
        if generation < *self.latest.lock().unwrap() {
            return Err(Error::internal("The tunnel configuration is stale"));
        }

        Ok(())
    }
}

fn get_access_token_error(err: &Error) -> TunnelError {
    let code = match err {
        Error::AuthenticationRequired => TunnelErrorCode::Unauthenticated,
        _ => match err.code() {
            Some(Code::Unauthenticated) => TunnelErrorCode::Unauthenticated,
            Some(Code::Unavailable) => TunnelErrorCode::Unavailable,
            Some(Code::DeadlineExceeded) => TunnelErrorCode::Timeout,
            _ => TunnelErrorCode::Internal,
        },
    };

    TunnelError::new(code, err.to_string())
}

fn get_closed_error(err: Option<Error>) -> Error {
    match err {
        None => {
            Error::ConnectionClosed("The Connection was closed by the Cluster".to_string(), None)
        }
        Some(err) => Error::ConnectionClosed(
            format!("Abruptly disconnected by the Cluster: {err}"),
            Some(Box::new(err)),
        ),
    }
}

fn get_status_state(arg: &ConnectionState) -> ConnectionState {
    ConnectionState {
        addresses: arg.addresses.clone(),
        dns: arg.dns.clone(),
        ..Default::default()
    }
}

fn get_keepalive_request() -> ConnectRequest {
    ConnectRequest {
        r#type: Some(ConnectRequestType::KeepAlive(KeepAlive {
            set_at: Some(SystemTime::now().into()),
        })),
    }
}

fn get_created_at(msg: &ConnectResponse) -> Option<SystemTime> {
    msg.created_at.as_ref().and_then(crate::session::get_time)
}

fn should_skip_response(msg: &ConnectResponse, init_at: Option<SystemTime>) -> bool {
    match (get_created_at(msg), init_at) {
        (Some(created_at), Some(init_at)) => created_at < init_at,
        _ => false,
    }
}

fn is_unauthenticated(err: Option<&Error>) -> bool {
    err.and_then(Error::code) == Some(Code::Unauthenticated)
}

fn needs_fallback(err: Option<&Error>) -> bool {
    match err {
        Some(Error::Tunnel(err)) => err.code == TunnelErrorCode::Unsupported,
        err => err.and_then(Error::code) == Some(Code::InvalidArgument),
    }
}

fn needs_reconnect(err: &Error) -> bool {
    !matches!(
        err.code(),
        Some(Code::InvalidArgument | Code::PermissionDenied | Code::NotFound)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::{NetworkConfig, PacketHandler};

    #[test]
    fn test_needs_reconnect() {
        for (err, expected) in [
            (Error::status(Code::InvalidArgument, ""), false),
            (Error::status(Code::PermissionDenied, ""), false),
            (Error::status(Code::NotFound, ""), false),
            (Error::status(Code::Unavailable, ""), true),
            (Error::AuthenticationRequired, true),
            (get_closed_error(None), true),
            (
                get_closed_error(Some(Error::status(Code::PermissionDenied, ""))),
                false,
            ),
        ] {
            assert_eq!(needs_reconnect(&err), expected, "{err:?}");
        }
    }

    #[test]
    fn test_needs_fallback() {
        let get_err = |code| Error::Tunnel(TunnelError::new(code, ""));

        for (err, expected) in [
            (Error::status(Code::InvalidArgument, ""), true),
            (Error::status(Code::Unavailable, ""), false),
            (get_err(TunnelErrorCode::Unsupported), true),
            (get_err(TunnelErrorCode::InvalidArgument), false),
            (get_err(TunnelErrorCode::Platform), false),
        ] {
            assert_eq!(needs_fallback(Some(&err)), expected, "{err:?}");
        }
        assert!(!needs_fallback(None));
    }

    #[test]
    fn test_access_token() {
        for (err, expected) in [
            (Error::status(Code::Unauthenticated, ""), true),
            (
                get_closed_error(Some(Error::status(Code::Unauthenticated, ""))),
                true,
            ),
            (Error::AuthenticationRequired, false),
            (Error::status(Code::PermissionDenied, ""), false),
        ] {
            assert_eq!(is_unauthenticated(Some(&err)), expected, "{err:?}");
        }
        assert!(!is_unauthenticated(None));

        let mut token = AccessToken::default();
        assert!(token.reject());
        assert!(token.is_rejected);

        token.is_rejected = false;
        assert!(!token.reject());
        assert!(!token.is_rejected);

        token.rejected_at = Instant::now().checked_sub(ACCESS_TOKEN_RENEW_INTERVAL);
        assert!(token.reject());
    }

    struct PendingHost;

    #[async_trait]
    impl TunnelHost for PendingHost {
        async fn apply(&self, _: &str, _: &TunnelSpec) -> Result<()> {
            std::future::pending().await
        }

        fn read_packets(&self, _: PacketHandler) {}

        fn write_packets(&self, _: &[&[u8]]) {}
    }

    #[tokio::test(start_paused = true)]
    async fn test_host_apply_timeout() {
        let host = Arc::new(PendingHost);
        let applier = HostApplier {
            host: host.clone(),
            latest: Mutex::new(1),
            lock: tokio::sync::Mutex::new(()),
        };

        let spec = TunnelSpec::try_from(&NetworkConfig {
            generation: 1,
            addresses: vec!["100.64.0.2/32".to_string()],
            mtu: 1280,
            ..Default::default()
        })
        .unwrap();
        assert!(applier.apply("example.com", 1, &spec).await.is_err());
        assert!(applier.lock.try_lock().is_ok());
        drop(applier);
        assert_eq!(Arc::strong_count(&host), 1);
    }

    #[test]
    fn test_should_skip_response() {
        let now = SystemTime::now();
        let get_msg = |at: Option<SystemTime>| ConnectResponse {
            created_at: at.map(Into::into),
            event: None,
        };

        assert!(!should_skip_response(&get_msg(None), Some(now)));
        assert!(!should_skip_response(&get_msg(Some(now)), None));
        assert!(!should_skip_response(
            &get_msg(Some(now + Duration::from_secs(1))),
            Some(now)
        ));
        assert!(should_skip_response(
            &get_msg(Some(now - Duration::from_secs(1))),
            Some(now)
        ));
    }

    #[test]
    fn test_get_access_token_error() {
        for (err, code) in [
            (
                Error::AuthenticationRequired,
                TunnelErrorCode::Unauthenticated,
            ),
            (
                Error::status(Code::Unauthenticated, ""),
                TunnelErrorCode::Unauthenticated,
            ),
            (
                Error::status(Code::Unavailable, ""),
                TunnelErrorCode::Unavailable,
            ),
            (
                Error::status(Code::DeadlineExceeded, ""),
                TunnelErrorCode::Timeout,
            ),
            (Error::internal(""), TunnelErrorCode::Internal),
        ] {
            assert_eq!(get_access_token_error(&err).code, code);
        }
    }
}

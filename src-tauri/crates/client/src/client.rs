use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use tokio::sync::{watch, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;
use tonic::Code;

use crate::api::daemonv1::authenticate_request::Type as AuthenticateType;
use crate::api::daemonv1::authentication_status::State as AuthState;
use crate::api::daemonv1::connection_options::dns;
use crate::api::daemonv1::connection_status::State as ConnState;
use crate::api::daemonv1::error::Code as ErrorCode;
use crate::api::daemonv1::operation::{State as OperationState, Type as OperationType};
use crate::api::daemonv1::{
    self, action, AuthenticateRequest, ConnectionOptions, ConnectionStatus, DomainSettings,
    GetApiCredentialResponse, GetStatusResponse,
};
use crate::api::{authv1, configv1};
use crate::auth::{Callback, WebAuthenticator, WEB_AUTHENTICATION_TIMEOUT};
use crate::cluster::{ChannelFactory, ClusterClient};
use crate::connector::{Connect, ConnectEvent, Connector};
use crate::db::Db;
use crate::device::Device;
use crate::domain::Domain;
use crate::error::{get_error, Error, Result};
use crate::job::Job;
use crate::network::NetworkWatcher;
use crate::operation::Operation;
use crate::options::{canonicalize_domain, get_connect_options, normalize_connection_options};
use crate::policy::{Policy, PolicySource};
use crate::session::{
    get_access_token_expires_at, get_access_token_renew_at, has_valid_refresh_token,
    needs_new_access_token,
};

const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CLUSTER_CALL_TIMEOUT: Duration = Duration::from_secs(10);
const ACCESS_TOKEN_TIMEOUT: Duration = Duration::from_secs(25);
const REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(10);
const REFRESH_MAX_INTERVAL: Duration = Duration::from_secs(300);
const POST_AUTHENTICATION_TIMEOUT: Duration = Duration::from_secs(60);

pub struct ClientOpts {
    pub db: Db,
    pub device: Arc<dyn Device>,
    pub channels: ChannelFactory,
    pub callback: Callback,
    pub connector: Arc<dyn Connector>,
    pub policy: PolicySource,
}

#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    instance_id: String,
    db: Db,
    device: Arc<dyn Device>,
    cluster: ClusterClient,
    callback: Callback,
    connector: Arc<dyn Connector>,
    policy: PolicySource,
    network: NetworkWatcher,
    status: watch::Sender<GetStatusResponse>,
    closed: CancellationToken,
    commit_lock: Mutex<()>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    revision: u64,
    deletions: u64,
    domains: BTreeMap<String, Domain>,
    ops: HashMap<String, Operation>,
    policy: Policy,
}

impl State {
    fn get_domain(&mut self, domain: &str) -> Result<&mut Domain> {
        let ret = self
            .domains
            .get_mut(domain)
            .ok_or_else(|| get_unknown_domain_error(domain))?;
        if ret.is_deleting {
            return Err(get_deleting_error(domain));
        }

        Ok(ret)
    }

    fn get_op(&mut self, id: &str) -> Result<&mut Operation> {
        self.ops
            .get_mut(id)
            .ok_or_else(|| Error::status(Code::NotFound, format!("Unknown Operation: {id}")))
    }

    fn begin_operation(
        &mut self,
        domain: &str,
        typ: OperationType,
        job: Option<Job>,
        can_supersede: bool,
    ) -> Result<String> {
        let d = self
            .domains
            .get_mut(domain)
            .ok_or_else(|| get_unknown_domain_error(domain))?;
        if d.is_deleting {
            return Err(get_deleting_error(domain));
        }

        if let Some(cur) = d.op_id.as_ref().and_then(|itm| self.ops.get_mut(itm)) {
            if !cur.is_done() {
                if !can_supersede || cur.job.is_none() {
                    return Err(Error::failed_precondition(format!(
                        "There is already an active Operation for the domain {domain}"
                    )));
                }

                if let Some(job) = cur.job.take() {
                    job.cancel(None);
                }
                cur.set_canceled("The Operation was superseded");
                d.web_auth = None;
            }
        }

        let op = Operation::new(domain, typ, job);
        let ret = op.id.clone();

        d.op_id = Some(ret.clone());
        self.ops.insert(ret.clone(), op);

        Ok(ret)
    }

    fn get_operation(&self, id: &str) -> daemonv1::Operation {
        self.ops.get(id).map(Operation::to_pb).unwrap_or_default()
    }

    fn finish_operation(&mut self, id: &str, err: Option<daemonv1::Error>) {
        let Some(op) = self.ops.get_mut(id) else {
            return;
        };

        match err {
            Some(err) => op.set_failed(err),
            None => op.set_state(OperationState::Succeeded),
        }
    }

    fn prune_operations(&mut self) {
        let domains = &self.domains;
        self.ops.retain(|id, op| {
            !op.is_expired()
                || domains
                    .get(&op.domain)
                    .is_some_and(|itm| itm.op_id.as_ref() == Some(id))
        });
    }
}

impl Client {
    pub fn new(opts: ClientOpts) -> Result<Self> {
        let mut state = State::default();

        for (domain, itm) in opts.db.list()? {
            match canonicalize_domain(&domain) {
                Ok(canonical) if canonical == domain => {
                    let itm = Domain::new(&domain, Some(&itm));
                    state.domains.insert(domain, itm);
                }
                _ => log::warn!("Skipping an invalid stored domain"),
            }
        }

        let ret = Self {
            inner: Arc::new(Inner {
                instance_id: uuid::Uuid::new_v4().to_string(),
                db: opts.db,
                device: opts.device,
                cluster: ClusterClient::new(opts.channels),
                callback: opts.callback,
                connector: opts.connector,
                policy: opts.policy,
                network: NetworkWatcher::new(),
                status: watch::Sender::new(GetStatusResponse::default()),
                closed: CancellationToken::new(),
                commit_lock: Mutex::new(()),
                state: Mutex::new(state),
            }),
        };

        ret.update(|_| ());

        let inner = Arc::downgrade(&ret.inner);
        ret.spawn(async move {
            loop {
                tokio::time::sleep(RECONCILE_INTERVAL).await;

                match inner.upgrade() {
                    Some(inner) => Client { inner }.reconcile(),
                    None => return,
                }
            }
        });

        Ok(ret)
    }

    pub fn instance_id(&self) -> &str {
        &self.inner.instance_id
    }

    pub fn network(&self) -> &NetworkWatcher {
        &self.inner.network
    }

    pub fn subscribe(&self) -> watch::Receiver<GetStatusResponse> {
        self.inner.status.subscribe()
    }

    pub fn closed(&self) -> CancellationToken {
        self.inner.closed.clone()
    }

    pub(crate) fn cluster(&self) -> &ClusterClient {
        &self.inner.cluster
    }

    pub(crate) fn device(&self) -> &dyn Device {
        &*self.inner.device
    }

    pub fn get_status(&self) -> GetStatusResponse {
        self.reconcile();
        self.inner.status.borrow().clone()
    }

    pub async fn authenticate(&self, req: AuthenticateRequest) -> Result<daemonv1::Operation> {
        self.check_closed()?;

        let domain = canonicalize_domain(&req.domain)?;
        let typ = req
            .r#type
            .ok_or_else(|| Error::invalid_argument("The authentication type is not set"))?;

        let policy = self.get_policy();
        policy.check_domain(&domain)?;
        if policy.require_browser_sign_in && !matches!(typ, AuthenticateType::Browser(_)) {
            return Err(Error::status(
                Code::PermissionDenied,
                "Your organization only allows signing in with the browser on this device",
            ));
        }

        match typ {
            AuthenticateType::Browser(_) => {
                self.add_domain(&domain)?;
                self.start_authenticate_browser(&domain, req.scopes).await
            }
            AuthenticateType::AuthenticationToken(itm) => {
                if itm.authentication_token.is_empty() {
                    return Err(Error::invalid_argument(
                        "The authentication Token is not set",
                    ));
                }

                self.add_domain(&domain)?;

                let c = self.clone();
                self.start_authenticate(&domain, None, move |domain, id| async move {
                    c.authenticate_with_token(
                        &domain,
                        &id,
                        itm.authentication_token,
                        req.scopes,
                        None,
                    )
                    .await
                })
            }
            AuthenticateType::Assertion(itm) => {
                if itm.assertion.is_empty() {
                    return Err(Error::invalid_argument("The assertion is not set"));
                }

                self.add_domain(&domain)?;

                let c = self.clone();
                self.start_authenticate(&domain, None, move |domain, id| async move {
                    let refresh_token = c.get_refresh_token(&domain)?;
                    let token = c
                        .cluster()
                        .authenticate_with_assertion(
                            &domain,
                            authv1::AuthenticateWithAssertionRequest {
                                identity_provider_ref: itm.identity_provider_ref,
                                assertion: itm.assertion,
                                scopes: req.scopes,
                            },
                            refresh_token.as_deref(),
                        )
                        .await?;
                    c.commit_session(&domain, &id, token)
                })
            }
        }
    }

    async fn start_authenticate_browser(
        &self,
        domain: &str,
        scopes: Vec<String>,
    ) -> Result<daemonv1::Operation> {
        let auth = WebAuthenticator::new(domain, self.inner.callback).await?;

        let c = self.clone();
        let itm = auth.clone();
        self.start_authenticate(domain, Some(auth), move |domain, id| async move {
            let resp = itm.wait().await?;
            c.set_authenticating(&domain, &itm);
            c.authenticate_with_token(
                &domain,
                &id,
                resp.authentication_token,
                scopes,
                Some(itm.code_verifier().to_vec()),
            )
            .await
        })
    }

    fn start_authenticate<F>(
        &self,
        domain: &str,
        auth: Option<Arc<WebAuthenticator>>,
        f: impl FnOnce(String, String) -> F + Send + 'static,
    ) -> Result<daemonv1::Operation>
    where
        F: Future<Output = Result<()>> + Send,
    {
        let job = Job::new();

        let (id, ret) = self.try_update(|st| {
            let id = st.begin_operation(
                domain,
                OperationType::Authenticate,
                Some(job.clone()),
                false,
            )?;

            if let Some(auth) = &auth {
                let op = st.get_op(&id)?;
                op.action = Some(daemonv1::Action {
                    expires_at: Some((SystemTime::now() + WEB_AUTHENTICATION_TIMEOUT).into()),
                    r#type: Some(action::Type::OpenUrl(action::OpenUrl {
                        url: auth.login_url().to_string(),
                    })),
                });
                op.set_state(OperationState::WaitingForUser);
            }

            let d = st.get_domain(domain)?;
            d.web_auth = auth;
            d.auth_state = AuthState::Authenticating;
            d.last_err = None;

            let ret = st.get_operation(&id);
            Ok((id, ret))
        })?;

        let c = self.clone();
        let domain = domain.to_string();
        let itm = job.clone();
        job.start(async move {
            let ret = itm.run(f(domain.clone(), id.clone())).await;
            c.finish_authenticate(&domain, &id, ret);
        });

        Ok(ret)
    }

    fn set_authenticating(&self, domain: &str, auth: &Arc<WebAuthenticator>) {
        self.update(|st| {
            let Some(d) = st.domains.get_mut(domain) else {
                return;
            };
            if !d
                .web_auth
                .as_ref()
                .is_some_and(|itm| Arc::ptr_eq(itm, auth))
            {
                return;
            }

            d.web_auth = None;
            if let Some(op) = d.op_id.as_ref().and_then(|itm| st.ops.get_mut(itm)) {
                op.action = None;
                op.set_state(OperationState::Running);
            }
        });
    }

    pub fn complete_authentication(
        &self,
        id: &str,
        callback_url: &str,
    ) -> Result<daemonv1::Operation> {
        self.check_closed()?;

        let mut st = self.lock();
        let op = st.get_op(id)?;
        let is_waiting = op.state() == OperationState::WaitingForUser;
        let domain = op.domain.clone();

        let auth = st
            .get_domain(&domain)?
            .web_auth
            .clone()
            .filter(|_| is_waiting)
            .ok_or_else(|| {
                Error::failed_precondition(format!(
                    "The Operation {id} is not waiting for an authentication callback"
                ))
            })?;
        auth.complete(callback_url)?;

        Ok(st.get_operation(id))
    }

    fn finish_authenticate(&self, domain: &str, id: &str, ret: Result<()>) {
        let itm = self.get_stored_domain(domain);
        let policy = self.get_policy();

        let ret = self.update(|st| {
            let mut ret = ret;
            let mut needs_connect = false;

            if let Some(d) = st.domains.get_mut(domain) {
                let is_current = d.op_id.as_deref() == Some(id);

                if is_current {
                    d.set_authentication(itm.as_ref());

                    if ret.is_ok() && d.auth_state != AuthState::Authenticated {
                        ret = Err(Error::internal(
                            "The Cluster did not provide usable credentials",
                        ));
                    }

                    d.web_auth = None;
                    d.last_err = ret
                        .as_ref()
                        .err()
                        .map(|err| get_error(err, ErrorCode::AuthenticationFailed))
                        .filter(|err| err.code() != ErrorCode::OperationCanceled);
                }

                needs_connect = is_current && ret.is_ok() && d.needs_auto_connect(&policy);
            }

            st.finish_operation(
                id,
                ret.as_ref()
                    .err()
                    .map(|err| get_error(err, ErrorCode::AuthenticationFailed)),
            );

            ret.map(|_| needs_connect)
        });

        match ret {
            Err(err) => log::debug!("Could not authenticate to {domain}: {err}"),
            Ok(needs_connect) => {
                log::debug!("Successfully authenticated to {domain}");

                if needs_connect {
                    self.auto_connect_domain(domain);
                }
            }
        }
    }

    async fn authenticate_with_token(
        &self,
        domain: &str,
        id: &str,
        authentication_token: String,
        scopes: Vec<String>,
        code_verifier: Option<Vec<u8>>,
    ) -> Result<()> {
        self.get_policy().check_domain(domain)?;

        let refresh_token = self.get_refresh_token(domain)?;

        let token = self
            .cluster()
            .authenticate_with_authentication_token(
                domain,
                authv1::AuthenticateWithAuthenticationTokenRequest {
                    authentication_token,
                    scopes,
                    code_verifier: code_verifier.unwrap_or_default(),
                },
                refresh_token.as_deref(),
            )
            .await?;

        self.commit_session(domain, id, token)?;
        self.run_post_auth(domain).await;

        Ok(())
    }

    fn commit_session(&self, domain: &str, id: &str, token: authv1::SessionToken) -> Result<()> {
        let _guard = self.inner.commit_lock.lock().unwrap();

        self.try_update(|st| {
            let op = st.get_op(id)?;
            if op.is_done() {
                return Err(Error::Canceled);
            }
            op.set_committed();

            Ok(())
        })?;

        self.inner.db.set_session_token(domain, token)
    }

    async fn run_post_auth(&self, domain: &str) {
        let job = Job::new();
        let canceled = CancellationToken::new();
        let guard = canceled.clone().drop_guard();

        let c = self.clone();
        let name = domain.to_string();
        job.start(async move {
            let closed = c.closed();
            let ret = tokio::select! {
                _ = closed.cancelled() => return,
                _ = canceled.cancelled() => return,
                ret = c.do_post_auth(&name) => ret,
            };
            if let Err(err) = ret {
                log::debug!("Could not finish the post-authentication steps of {name}: {err}");
            }
        });

        if !job.join(POST_AUTHENTICATION_TIMEOUT).await {
            log::debug!("The post-authentication steps of {domain} are still running");
            guard.disarm();
        }
    }

    pub fn auto_connect(&self) {
        let policy = self.get_policy();
        let mut domains: Vec<String> = self
            .lock()
            .domains
            .values()
            .filter(|itm| itm.needs_auto_connect(&policy))
            .map(|itm| itm.domain.clone())
            .collect();

        if self.inner.connector.is_remote() {
            let current = self.inner.connector.get_domain();
            domains.sort_by_key(|itm| Some(itm) != current.as_ref());
            domains.truncate(1);
        }

        for itm in &domains {
            self.auto_connect_domain(itm);
        }
    }

    pub(crate) fn can_auto_connect(&self, domain: &str) -> bool {
        let policy = self.get_policy();

        self.lock().domains.get(domain).is_some_and(|itm| {
            itm.is_auto_connect(&policy) && itm.auth_state == AuthState::Authenticated
        })
    }

    pub(crate) fn is_auto_connect(&self, domain: &str) -> bool {
        let policy = self.get_policy();

        self.lock()
            .domains
            .get(domain)
            .is_some_and(|itm| itm.is_auto_connect(&policy))
    }

    fn auto_connect_domain(&self, domain: &str) {
        if let Err(err) = self.connect(domain, None) {
            log::warn!("Could not auto-connect to {domain}: {err}");
        }
    }

    pub fn connect(
        &self,
        domain: &str,
        opts: Option<ConnectionOptions>,
    ) -> Result<daemonv1::Operation> {
        self.check_closed()?;

        let domain = canonicalize_domain(domain)?;
        let is_remote = self.inner.connector.is_remote();

        let policy = self.get_policy();
        policy.check_domain(&domain)?;

        self.reconcile();

        let job = Job::new();

        let (id, gen, opts, auto_connect, ret) = self.try_update(|st| {
            let active = st
                .domains
                .values()
                .find(|itm| itm.domain != domain && itm.conn_state != ConnState::Disconnected)
                .map(|itm| itm.domain.clone());

            let d = st.get_domain(&domain)?;

            if d.auth_state != AuthState::Authenticated {
                return Err(get_unauthenticated_error(&domain));
            }

            match d.conn_state {
                ConnState::Disconnected => {}
                ConnState::Disconnecting => {
                    return Err(Error::failed_precondition(format!(
                        "The domain {domain} is still disconnecting"
                    )))
                }
                _ => {
                    return Err(Error::failed_precondition(format!(
                        "The domain {domain} is already connected"
                    )))
                }
            }

            if let Some(active) = active.filter(|_| is_remote) {
                return Err(Error::failed_precondition(format!(
                    "The domain {active} is already connected. Only a single Cluster can be connected at a time"
                )));
            }

            let settings = d.get_settings();
            let mut opts = opts
                .or(settings.connection_options)
                .unwrap_or_default();
            policy.apply(&mut opts);
            get_connect_options(&opts)?;
            let opts = normalize_connection_options(&opts);

            let id =
                st.begin_operation(&domain, OperationType::Connect, Some(job.clone()), false)?;

            let d = st.get_domain(&domain)?;
            d.conn_gen += 1;
            d.conn_state = ConnState::Connecting;
            d.conn_opts = Some(opts.clone());
            d.conn_job = Some(job.clone());
            d.last_err = None;

            let gen = d.conn_gen;
            let auto_connect = d.is_auto_connect(&policy);
            let ret = st.get_operation(&id);
            Ok((id, gen, opts, auto_connect, ret))
        })?;

        let conn = Connect {
            client: self.clone(),
            domain: domain.clone(),
            opts,
            auto_connect,
            job: job.clone(),
            on_event: {
                let c = self.clone();
                let domain = domain.clone();
                let id = id.clone();
                Box::new(move |ev| c.on_connect_event(&domain, &id, gen, ev))
            },
        };

        let c = self.clone();
        job.start(async move {
            let ret = c.inner.connector.connect(&conn).await;
            let err = if conn.job.is_canceled() {
                conn.job.cause()
            } else {
                ret.err()
            };

            c.finish_connect(&domain, &id, gen, err);
        });

        Ok(ret)
    }

    pub(crate) fn is_disconnected(&self, domain: &str) -> bool {
        self.lock()
            .domains
            .get(domain)
            .is_some_and(|itm| itm.conn_state == ConnState::Disconnected)
    }

    fn finish_connect(&self, domain: &str, id: &str, gen: u64, err: Option<Error>) {
        self.stop_refresh_loop(domain);

        let err = err.map(|err| get_error(&err, ErrorCode::ConnectionFailed));
        if let Some(err) = &err {
            log::warn!("The Connection to {domain} failed: {}", err.message);
        }

        self.update(|st| {
            if let Some(d) = st.domains.get_mut(domain).filter(|itm| itm.conn_gen == gen) {
                d.reset_connection();
                if err.is_some() {
                    d.last_err = err.clone();
                }
            }

            if let Some(op) = st.ops.get_mut(id) {
                match err {
                    Some(err) => op.set_failed(err),
                    None => op.set_canceled("The Connection was closed"),
                }
            }
        });
    }

    fn on_connect_event(&self, domain: &str, id: &str, gen: u64, ev: ConnectEvent) {
        let stored = self.get_stored_domain(domain);

        let is_connected = self.update(|st| {
            let Some(d) = st.domains.get_mut(domain).filter(|itm| itm.conn_gen == gen) else {
                return false;
            };
            if d.conn_state == ConnState::Disconnecting {
                return false;
            }

            let err = match ev {
                ConnectEvent::Connecting(err) => {
                    d.conn_state = ConnState::Connecting;
                    err
                }
                ConnectEvent::Reconnecting(err, connection) => {
                    d.conn_state = ConnState::Reconnecting;
                    d.connection = connection;
                    err
                }
                ConnectEvent::Connected(connection, err) => {
                    d.conn_state = ConnState::Connected;
                    d.connected_at = connection
                        .connected_at
                        .or(d.connected_at)
                        .or_else(|| Some(SystemTime::now().into()));
                    d.last_err = err.map(|err| get_degraded_error(&err, &connection));
                    d.connection = Some(connection);
                    st.finish_operation(id, None);
                    return true;
                }
            };

            let Some(err) = err else {
                return false;
            };

            let conn_err = get_error(&err, ErrorCode::ConnectionFailed);
            if conn_err.code() == ErrorCode::AuthenticationRequired {
                log::debug!(
                    "Stopping the Connection to {domain} since the authentication is required"
                );
                if d.can_reconcile() {
                    d.set_authentication(stored.as_ref());
                }
                if let Some(job) = &d.conn_job {
                    job.cancel(Some(err));
                }
            }
            d.last_err = Some(conn_err);

            false
        });

        if is_connected && !self.inner.connector.is_remote() {
            self.start_refresh_loop(domain);
        }
    }

    pub fn disconnect(&self, domain: &str) -> Result<daemonv1::Operation> {
        let c = self.clone();
        self.start_teardown(
            domain,
            OperationType::Disconnect,
            |_| {},
            move |domain, job| async move { c.do_disconnect(&domain, job).await },
        )
    }

    pub fn logout(&self, domain: &str) -> Result<daemonv1::Operation> {
        let c = self.clone();
        self.start_teardown(
            domain,
            OperationType::Logout,
            |d| d.auth_state = AuthState::LoggingOut,
            move |domain, job| async move { c.do_logout(&domain, job).await },
        )
    }

    pub fn delete_domain(&self, domain: &str) -> Result<daemonv1::Operation> {
        let c = self.clone();
        self.start_teardown(
            domain,
            OperationType::Delete,
            |d| d.is_deleting = true,
            move |domain, job| async move {
                c.do_logout(&domain, job).await?;

                let _guard = c.inner.commit_lock.lock().unwrap();
                c.inner.db.delete(&domain)
            },
        )
    }

    fn start_teardown<F>(
        &self,
        domain: &str,
        typ: OperationType,
        on_begin: impl FnOnce(&mut Domain),
        f: impl FnOnce(String, Option<Job>) -> F + Send + 'static,
    ) -> Result<daemonv1::Operation>
    where
        F: Future<Output = Result<()>> + Send,
    {
        self.check_closed()?;

        let domain = canonicalize_domain(domain)?;

        let (id, job, ret) = self.try_update(|st| {
            let id = st.begin_operation(&domain, typ, None, true)?;

            let d = st.get_domain(&domain)?;
            let job = d.conn_job.clone();
            if job.is_some() {
                d.conn_state = ConnState::Disconnecting;
            }
            on_begin(d);

            let ret = st.get_operation(&id);
            Ok((id, job, ret))
        })?;

        let needs_auto_connect =
            job.is_some() && typ != OperationType::Disconnect && self.inner.connector.is_remote();

        let c = self.clone();
        self.spawn(async move {
            let ret = f(domain.clone(), job).await;
            c.finish_teardown(&domain, &id, typ, ret);

            if needs_auto_connect {
                c.auto_connect();
            }
        });

        Ok(ret)
    }

    fn finish_teardown(&self, domain: &str, id: &str, typ: OperationType, ret: Result<()>) {
        let itm = self.get_stored_domain(domain);
        let err = ret.err().map(|err| get_error(&err, ErrorCode::Internal));

        if typ == OperationType::Delete && err.is_none() {
            self.cluster().remove(domain);
        }

        self.update(|st| {
            if typ == OperationType::Delete && err.is_none() {
                st.domains.remove(domain);
                st.deletions += 1;
            } else if let Some(d) = st.domains.get_mut(domain) {
                match typ {
                    OperationType::Delete => {
                        d.is_deleting = false;
                        d.set_authentication(itm.as_ref());
                    }
                    OperationType::Logout => {
                        d.set_authentication(itm.as_ref());
                    }
                    _ if d.can_reconcile() || d.auth_state == AuthState::Authenticating => {
                        d.set_authentication(itm.as_ref());
                    }
                    _ => {}
                }
                d.last_err = err.clone();
            }

            st.finish_operation(id, err);
        });
    }

    async fn do_disconnect(&self, domain: &str, job: Option<Job>) -> Result<()> {
        let connector = &self.inner.connector;

        let mut is_closed = true;
        if let Some(job) = &job {
            job.cancel(None);
            is_closed = job.join(DISCONNECT_TIMEOUT).await;
        }

        if connector.is_remote() {
            connector.disconnect(domain).await?;
        } else if job.is_some() && matches!(self.inner.db.get_session_token(domain), Ok(Some(_))) {
            let ret = tokio::time::timeout(CLUSTER_CALL_TIMEOUT, async {
                let itm = self.get_session(domain, false, None).await?;
                self.cluster()
                    .disconnect(domain, &get_access_token(itm)?)
                    .await
            })
            .await;

            match ret {
                Ok(Ok(())) => {}
                Ok(Err(err)) => log::debug!("Could not disconnect at the Cluster: {err}"),
                Err(_) => log::debug!("Timed out disconnecting at the Cluster"),
            }
        }

        if !is_closed {
            return Err(Error::internal(format!(
                "Timed out waiting for the Connection to {domain} to be closed"
            )));
        }

        Ok(())
    }

    async fn do_logout(&self, domain: &str, job: Option<Job>) -> Result<()> {
        let ret = self.do_disconnect(domain, job).await;

        self.stop_refresh_loop(domain);

        let lock = self.get_cred_lock(domain)?;
        let _guard = lock.lock().await;

        let _renewal_lock =
            tokio::time::timeout(CLUSTER_CALL_TIMEOUT, self.inner.db.lock_renewal(domain)).await;

        let token = {
            let _guard = self.inner.commit_lock.lock().unwrap();
            self.inner.db.get_session_token(domain)?
        };

        if let Some(token) = token {
            if let Err(err) = self.cluster().logout(domain, &token.refresh_token).await {
                log::debug!("Could not log out at the Cluster of {domain}: {err}");
            }

            self.inner.db.delete_session_token(domain)?;
        }

        ret
    }

    pub fn get_operation(&self, id: &str) -> Result<daemonv1::Operation> {
        if id.is_empty() {
            return Err(Error::invalid_argument("The Operation ID is not set"));
        }

        let mut st = self.lock();
        st.prune_operations();
        st.get_op(id).map(|itm| itm.to_pb())
    }

    pub async fn wait_operation(&self, id: &str) {
        let mut rx = self.subscribe();

        while self
            .get_operation(id)
            .is_ok_and(|itm| itm.completed_at.is_none())
        {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    pub fn cancel_operation(&self, id: &str) -> Result<daemonv1::Operation> {
        if id.is_empty() {
            return Err(Error::invalid_argument("The Operation ID is not set"));
        }

        self.try_update(|st| {
            let op = st.get_op(id)?;
            if op.is_done() {
                return Ok(op.to_pb());
            }

            let is_cancellable = op.is_cancellable();
            let job = op
                .job
                .take_if(|_| is_cancellable)
                .ok_or_else(|| Error::failed_precondition("The Operation cannot be canceled"))?;
            job.cancel(None);
            op.set_canceled("The Operation was canceled");

            Ok(op.to_pb())
        })
    }

    pub async fn update_domain_settings(
        &self,
        domain: &str,
        settings: Option<DomainSettings>,
    ) -> Result<DomainSettings> {
        self.check_closed()?;

        let domain = canonicalize_domain(domain)?;
        let settings =
            settings.ok_or_else(|| Error::invalid_argument("The settings are not set"))?;

        let policy = self.get_policy();
        policy.check_domain(&domain)?;

        let mut opts = settings.connection_options.clone().unwrap_or_default();
        policy.apply(&mut opts);
        get_connect_options(&opts)?;

        self.add_domain(&domain)?;

        let ret = DomainSettings {
            domain: domain.clone(),
            ..settings
        };
        {
            let _guard = self.inner.commit_lock.lock().unwrap();
            self.lock().get_domain(&domain)?;
            self.inner.db.set_domain_settings(&domain, ret.clone())?;
        }

        let needs_connect = self.try_update(|st| {
            let d = st.get_domain(&domain)?;
            d.settings = Some(ret.clone());
            Ok(d.needs_auto_connect(&policy))
        })?;

        if needs_connect {
            self.auto_connect_domain(&domain);
            return Ok(ret);
        }

        self.inner
            .connector
            .set_auto_connect(&domain, policy.get_auto_connect(ret.auto_connect))
            .await
            .map_err(|err| {
                Error::failed_precondition(format!(
                    "The settings were saved but auto connect could not be updated: {err}"
                ))
            })?;

        Ok(ret)
    }

    pub async fn get_api_credential(
        &self,
        domain: &str,
        renew: bool,
    ) -> Result<GetApiCredentialResponse> {
        self.check_closed()?;

        let domain = canonicalize_domain(domain)?;
        self.get_policy().check_domain(&domain)?;

        let auth_state = self.lock().get_domain(&domain)?.auth_state;
        if !matches!(
            auth_state,
            AuthState::Authenticated | AuthState::Authenticating
        ) {
            return Err(get_unauthenticated_error(&domain));
        }

        let itm = match self.get_session(&domain, renew, None).await {
            Ok(ret) => ret,
            Err(err) => {
                let itm = self.get_stored_domain(&domain);

                self.update(|st| {
                    if let Some(d) = st.domains.get_mut(&domain) {
                        if d.can_reconcile() {
                            d.set_authentication(itm.as_ref());
                        }
                        d.last_err = Some(get_error(&err, ErrorCode::AuthenticationFailed));
                    }
                });

                return Err(match err.code() {
                    Some(Code::Unauthenticated) => get_unauthenticated_error(&domain),
                    Some(Code::Unavailable | Code::DeadlineExceeded) => err,
                    _ if err == Error::AuthenticationRequired => get_unauthenticated_error(&domain),
                    _ => Error::internal(format!("Could not get an access token: {err}")),
                });
            }
        };

        self.update_if(|st| {
            let Some(d) = st.domains.get_mut(&domain) else {
                return false;
            };

            let mut ret = d.can_reconcile() && d.set_authentication(Some(&itm));
            if d.conn_state == ConnState::Disconnected && d.last_err.is_some() {
                let is_credential_err = d.last_err.as_ref().is_some_and(|itm| {
                    matches!(
                        itm.code(),
                        ErrorCode::AuthenticationRequired
                            | ErrorCode::AuthenticationFailed
                            | ErrorCode::ClusterUnreachable
                    )
                });
                if is_credential_err {
                    d.last_err = None;
                    ret = true;
                }
            }

            ret
        });

        Ok(GetApiCredentialResponse {
            expires_at: get_access_token_expires_at(Some(&itm)).map(Into::into),
            access_token: get_access_token(itm)?,
        })
    }

    pub(crate) async fn get_connect_access_token(
        &self,
        domain: &str,
        rejected: Option<&str>,
    ) -> Result<String> {
        get_access_token(self.get_session(domain, false, rejected).await?)
    }

    async fn get_session(
        &self,
        domain: &str,
        renew: bool,
        rejected: Option<&str>,
    ) -> Result<configv1::state::Domain> {
        let task = tokio::spawn({
            let c = self.clone();
            let domain = domain.to_string();
            let rejected = rejected.map(str::to_string);
            async move { c.do_get_session(&domain, renew, rejected.as_deref()).await }
        });

        let ret = tokio::time::timeout(ACCESS_TOKEN_TIMEOUT, task)
            .await
            .map_err(|_| {
                Error::status(
                    Code::DeadlineExceeded,
                    format!("Timed out getting an access token for {domain}"),
                )
            })?
            .map_err(|err| Error::internal(format!("Could not get an access token: {err}")))?;

        if matches!(ret, Err(Error::AuthenticationRequired)) {
            self.reconcile();
        }

        ret
    }

    async fn do_get_session(
        &self,
        domain: &str,
        renew: bool,
        rejected: Option<&str>,
    ) -> Result<configv1::state::Domain> {
        let lock = self.get_cred_lock(domain)?;
        let _guard = lock.lock().await;

        let (itm, cur) = self.get_valid_session(domain)?;
        let is_rejected = rejected == Some(cur.access_token.as_str());

        if !renew && !is_rejected && !needs_new_access_token(Some(&itm)) {
            return Ok(itm);
        }

        if !self.network().is_available() {
            return Err(Error::status(
                Code::Unavailable,
                format!("The network is not available to renew the access token of {domain}"),
            ));
        }

        let _renewal_lock = self.inner.db.lock_renewal(domain).await?;

        let (itm, token) = self.get_valid_session(domain)?;
        if token.refresh_token != cur.refresh_token && !needs_new_access_token(Some(&itm)) {
            log::debug!("The session of {domain} has already been renewed by another client");
            return Ok(itm);
        }

        let err = match self.get_new_session(domain, &token.refresh_token).await {
            Ok(ret) => return self.renew_session(domain, &token.refresh_token, ret),
            Err(err) => err,
        };

        if !matches!(
            err.code(),
            Some(Code::AlreadyExists | Code::Unauthenticated)
        ) {
            return Err(err);
        }

        let (itm, cur) = self.get_valid_session(domain)?;
        if cur.refresh_token != token.refresh_token {
            log::debug!("The session of {domain} has been replaced by another client");
            return Ok(itm);
        }

        if err.code() == Some(Code::AlreadyExists) {
            if is_rejected {
                return Err(err);
            }

            return Ok(itm);
        }

        self.inner
            .db
            .delete_stale_session_token(domain, &token.refresh_token)?;

        Err(Error::AuthenticationRequired)
    }

    async fn get_new_session(
        &self,
        domain: &str,
        refresh_token: &str,
    ) -> Result<authv1::SessionToken> {
        if let Some(authenticator_ref) = self.get_main_authenticator(domain, refresh_token).await? {
            match self
                .do_authenticate_with_authenticator(domain, authenticator_ref, None, refresh_token)
                .await
            {
                Err(err) if err.code() != Some(Code::AlreadyExists) => {
                    log::warn!(
                        "Could not authenticate with the main Authenticator of {domain}: {err}"
                    );
                }
                ret => return ret,
            }
        }

        self.cluster()
            .authenticate_with_refresh_token(domain, refresh_token)
            .await
    }

    pub(crate) fn renew_session(
        &self,
        domain: &str,
        refresh_token: &str,
        token: authv1::SessionToken,
    ) -> Result<configv1::state::Domain> {
        self.inner
            .db
            .renew_session_token(domain, refresh_token, token)?
            .filter(|itm| has_valid_refresh_token(Some(itm)))
            .ok_or(Error::AuthenticationRequired)
    }

    pub(crate) async fn get_credential(
        &self,
        domain: &str,
    ) -> Result<(OwnedMutexGuard<()>, authv1::SessionToken)> {
        self.check_closed()?;
        self.get_policy().check_domain(domain)?;

        let ret = match self.get_session(domain, false, None).await {
            Err(Error::AuthenticationRequired) => Err(Error::AuthenticationRequired),
            Err(err) if err.code() == Some(Code::NotFound) => Err(err),
            ret => {
                if let Err(err) = ret {
                    log::debug!("Could not renew the session of {domain}: {err}");
                }
                self.lock_credential(domain).await
            }
        };

        ret.map_err(|err| match err {
            Error::AuthenticationRequired => get_unauthenticated_error(domain),
            err => err,
        })
    }

    pub(crate) async fn lock_credential(
        &self,
        domain: &str,
    ) -> Result<(OwnedMutexGuard<()>, authv1::SessionToken)> {
        let guard = self.get_cred_lock(domain)?.lock_owned().await;

        Ok((guard, self.get_valid_session(domain)?.1))
    }

    pub(crate) async fn lock_session(
        &self,
        domain: &str,
    ) -> Result<((OwnedMutexGuard<()>, File), authv1::SessionToken)> {
        let guard = self.get_cred_lock(domain)?.lock_owned().await;
        let renewal_lock = self.inner.db.lock_renewal(domain).await?;

        Ok(((guard, renewal_lock), self.get_valid_session(domain)?.1))
    }

    pub(crate) fn get_valid_session(
        &self,
        domain: &str,
    ) -> Result<(configv1::state::Domain, authv1::SessionToken)> {
        let itm = self
            .inner
            .db
            .get(domain)?
            .filter(|itm| has_valid_refresh_token(Some(itm)))
            .ok_or(Error::AuthenticationRequired)?;
        let token = itm
            .session_token
            .clone()
            .ok_or(Error::AuthenticationRequired)?;

        Ok((itm, token))
    }

    fn start_refresh_loop(&self, domain: &str) {
        let job = Job::new();

        {
            let mut st = self.lock();
            match st.domains.get_mut(domain) {
                Some(d) if d.refresh_job.is_none() => d.refresh_job = Some(job.clone()),
                _ => return,
            }
        }

        let c = self.clone();
        let domain = domain.to_string();
        let itm = job.clone();
        job.start(async move {
            let _ = itm
                .run(async {
                    loop {
                        tokio::time::sleep(c.get_refresh_wait(&domain)).await;

                        if !c.network().is_available() {
                            continue;
                        }

                        if let Err(err) = c.get_api_credential(&domain, false).await {
                            log::debug!("Could not renew the access token of {domain}: {err}");
                        }
                    }
                    #[allow(unreachable_code)]
                    Ok(())
                })
                .await;
        });
    }

    fn stop_refresh_loop(&self, domain: &str) {
        let job = self
            .lock()
            .domains
            .get_mut(domain)
            .and_then(|itm| itm.refresh_job.take());
        if let Some(job) = job {
            job.cancel(None);
        }
    }

    fn get_refresh_wait(&self, domain: &str) -> Duration {
        let itm = self.get_stored_domain(domain);

        get_access_token_renew_at(itm.as_ref())
            .map_or(REFRESH_MAX_INTERVAL, |itm| {
                itm.duration_since(SystemTime::now()).unwrap_or_default()
            })
            .clamp(REFRESH_MIN_INTERVAL, REFRESH_MAX_INTERVAL)
    }

    pub async fn close(&self) {
        self.inner.closed.cancel();

        let jobs: Vec<Job> = {
            let st = self.lock();
            let conn_jobs = st.domains.values().filter_map(|itm| itm.conn_job.clone());
            let refresh_jobs = st
                .domains
                .values()
                .filter_map(|itm| itm.refresh_job.clone());
            let op_jobs = st.ops.values().filter_map(|itm| itm.job.clone());
            conn_jobs.chain(refresh_jobs).chain(op_jobs).collect()
        };

        for itm in &jobs {
            itm.cancel(None);
        }

        let ret = tokio::time::timeout(DISCONNECT_TIMEOUT, async {
            for itm in &jobs {
                itm.join(DISCONNECT_TIMEOUT).await;
            }
        })
        .await;
        if ret.is_err() {
            log::warn!("Timed out waiting for the Connections to be closed");
        }

        self.cluster().close();
    }

    fn check_closed(&self) -> Result<()> {
        if self.inner.closed.is_cancelled() {
            return Err(Error::status(Code::Unavailable, "The client is closed"));
        }

        Ok(())
    }

    fn get_policy(&self) -> Policy {
        let ret = (self.inner.policy)();

        let mut st = self.lock();
        if st.policy != ret {
            log::info!("The managed policy is {ret:?}");
            for itm in &ret.errors {
                log::warn!("The managed policy is invalid: {itm}");
            }
            st.policy = ret.clone();
        }

        ret
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap()
    }

    fn update<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        let mut st = self.lock();
        let ret = f(&mut st);
        self.notify(&mut st);

        ret
    }

    fn try_update<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let mut st = self.lock();
        let ret = f(&mut st)?;
        self.notify(&mut st);

        Ok(ret)
    }

    fn update_if(&self, f: impl FnOnce(&mut State) -> bool) {
        let mut st = self.lock();
        if f(&mut st) {
            self.notify(&mut st);
        }
    }

    fn notify(&self, st: &mut State) {
        st.prune_operations();
        st.revision += 1;

        self.inner.status.send_replace(GetStatusResponse {
            instance_id: self.inner.instance_id.clone(),
            revision: st.revision,
            updated_at: Some(SystemTime::now().into()),
            domains: st
                .domains
                .values()
                .map(|itm| {
                    let op = itm.op_id.as_ref().and_then(|itm| st.ops.get(itm));
                    itm.to_pb(op.map(Operation::to_pb))
                })
                .collect(),
        });
    }

    fn spawn(&self, fut: impl Future<Output = ()> + Send + 'static) {
        let closed = self.closed();

        tokio::spawn(async move {
            tokio::select! {
                _ = closed.cancelled() => {}
                _ = fut => {}
            }
        });
    }

    pub(crate) fn reconcile(&self) {
        let policy = self.get_policy();

        let deletions = {
            let st = self.lock();
            for d in st.domains.values() {
                d.cancel_disallowed(&policy);
            }
            st.deletions
        };

        let stored = match self.inner.db.list() {
            Ok(ret) => ret,
            Err(err) => {
                log::debug!("Could not read the state to reconcile it: {err}");
                return;
            }
        };

        self.update_if(|st| {
            if st.deletions != deletions {
                return false;
            }

            let mut ret = false;

            for (domain, itm) in &stored {
                match st.domains.get_mut(domain) {
                    Some(d) => {
                        if !d.can_reconcile() {
                            continue;
                        }

                        if itm.settings.is_some() && d.settings != itm.settings {
                            d.settings = itm.settings.clone();
                            ret = true;
                        }
                        ret |= d.set_authentication(Some(itm));
                    }
                    None if canonicalize_domain(domain).is_ok_and(|itm| itm == *domain) => {
                        st.domains
                            .insert(domain.clone(), Domain::new(domain, Some(itm)));
                        ret = true;
                    }
                    None => {}
                }
            }

            for d in st.domains.values_mut().filter(|itm| itm.can_reconcile()) {
                if !stored.contains_key(&d.domain) {
                    ret |= d.set_authentication(None);
                }
                d.cancel_unauthenticated();
            }

            ret
        });
    }

    fn add_domain(&self, domain: &str) -> Result<()> {
        let itm = self.inner.db.get(domain)?;

        let mut st = self.lock();
        let d = st
            .domains
            .entry(domain.to_string())
            .or_insert_with(|| Domain::new(domain, itm.as_ref()));
        if d.is_deleting {
            return Err(get_deleting_error(domain));
        }

        Ok(())
    }

    fn get_stored_domain(&self, domain: &str) -> Option<configv1::state::Domain> {
        self.inner.db.get(domain).unwrap_or_else(|err| {
            log::debug!("Could not read the stored state of {domain}: {err}");
            None
        })
    }

    fn get_refresh_token(&self, domain: &str) -> Result<Option<String>> {
        Ok(self
            .inner
            .db
            .get_session_token(domain)?
            .map(|itm| itm.refresh_token))
    }

    fn get_cred_lock(&self, domain: &str) -> Result<Arc<tokio::sync::Mutex<()>>> {
        self.lock()
            .domains
            .get(domain)
            .map(|itm| itm.cred_lock.clone())
            .ok_or_else(|| get_unknown_domain_error(domain))
    }
}

fn get_access_token(arg: configv1::state::Domain) -> Result<String> {
    arg.session_token
        .map(|itm| itm.access_token)
        .filter(|itm| !itm.is_empty())
        .ok_or(Error::AuthenticationRequired)
}

fn get_degraded_error(err: &Error, connection: &ConnectionStatus) -> daemonv1::Error {
    let needs_dns = connection.dns.as_ref().is_some_and(|itm| {
        !itm.is_configured && !itm.servers.is_empty() && itm.mode() != dns::Mode::Disabled
    });

    let mut ret = get_error(err, ErrorCode::NetworkConfigurationFailed);
    if needs_dns {
        ret.set_code(ErrorCode::DnsConfigurationFailed);
    }
    ret.retryable = false;

    ret
}

fn get_unknown_domain_error(domain: &str) -> Error {
    Error::status(Code::NotFound, format!("Unknown Cluster domain: {domain}"))
}

fn get_deleting_error(domain: &str) -> Error {
    Error::failed_precondition(format!("The domain {domain} is being deleted"))
}

fn get_unauthenticated_error(domain: &str) -> Error {
    Error::status(
        Code::Unauthenticated,
        format!("You are not authenticated to the domain {domain}"),
    )
}

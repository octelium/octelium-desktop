use std::sync::Arc;

use prost_types::Timestamp;

use crate::api::configv1;
use crate::api::daemonv1::authentication_status::State as AuthState;
use crate::api::daemonv1::connection_status::State as ConnState;
use crate::api::daemonv1::{
    self, AuthenticationStatus, ConnectionOptions, ConnectionStatus, DomainSettings,
};
use crate::auth::WebAuthenticator;
use crate::error::Error;
use crate::job::Job;
use crate::policy::Policy;
use crate::session::{get_refresh_token_expires_at, has_valid_refresh_token};

pub struct Domain {
    pub domain: String,
    pub auth_state: AuthState,
    pub authenticated_at: Option<Timestamp>,
    pub auth_expires_at: Option<Timestamp>,
    pub web_auth: Option<Arc<WebAuthenticator>>,
    pub conn_state: ConnState,
    pub connected_at: Option<Timestamp>,
    pub connection: Option<ConnectionStatus>,
    pub conn_opts: Option<ConnectionOptions>,
    pub conn_gen: u64,
    pub conn_job: Option<Job>,
    pub refresh_job: Option<Job>,
    pub settings: Option<DomainSettings>,
    pub op_id: Option<String>,
    pub last_err: Option<daemonv1::Error>,
    pub is_deleting: bool,
    pub cred_lock: Arc<tokio::sync::Mutex<()>>,
}

impl Domain {
    pub fn new(domain: &str, itm: Option<&configv1::state::Domain>) -> Self {
        let mut ret = Self {
            domain: domain.to_string(),
            auth_state: AuthState::LoggedOut,
            authenticated_at: None,
            auth_expires_at: None,
            web_auth: None,
            conn_state: ConnState::Disconnected,
            connected_at: None,
            connection: None,
            conn_opts: None,
            conn_gen: 0,
            conn_job: None,
            refresh_job: None,
            settings: itm.and_then(|itm| itm.settings.clone()),
            op_id: None,
            last_err: None,
            is_deleting: false,
            cred_lock: Arc::new(tokio::sync::Mutex::new(())),
        };
        ret.set_authentication(itm);

        ret
    }

    pub fn set_authentication(&mut self, itm: Option<&configv1::state::Domain>) -> bool {
        let mut state = AuthState::LoggedOut;
        let mut authenticated_at = None;
        let mut expires_at = None;

        if has_valid_refresh_token(itm) {
            state = AuthState::Authenticated;
            authenticated_at = itm.and_then(|itm| itm.session_token_set_at);
            expires_at = get_refresh_token_expires_at(itm).map(Timestamp::from);
        }

        if self.auth_state == state
            && self.authenticated_at == authenticated_at
            && self.auth_expires_at == expires_at
        {
            return false;
        }

        self.auth_state = state;
        self.authenticated_at = authenticated_at;
        self.auth_expires_at = expires_at;

        true
    }

    pub fn can_reconcile(&self) -> bool {
        !self.is_deleting
            && !matches!(
                self.auth_state,
                AuthState::Authenticating | AuthState::LoggingOut
            )
    }

    pub fn get_settings(&self) -> DomainSettings {
        self.settings.clone().unwrap_or_else(|| DomainSettings {
            domain: self.domain.clone(),
            ..Default::default()
        })
    }

    pub fn is_auto_connect(&self, policy: &Policy) -> bool {
        policy.is_domain_allowed(&self.domain)
            && policy.get_auto_connect(self.settings.as_ref().is_some_and(|itm| itm.auto_connect))
    }

    pub fn needs_auto_connect(&self, policy: &Policy) -> bool {
        self.is_auto_connect(policy)
            && !self.is_deleting
            && self.auth_state == AuthState::Authenticated
            && self.conn_state == ConnState::Disconnected
    }

    pub fn cancel_unauthenticated(&self) {
        if self.auth_state != AuthState::LoggedOut {
            return;
        }

        if let Some(job) = &self.conn_job {
            job.cancel(Some(Error::AuthenticationRequired));
        }
    }

    pub fn cancel_disallowed(&self, policy: &Policy) {
        if let (Some(job), Err(err)) = (&self.conn_job, policy.check_domain(&self.domain)) {
            job.cancel(Some(err));
        }
    }

    pub fn reset_connection(&mut self) {
        self.conn_state = ConnState::Disconnected;
        self.connected_at = None;
        self.connection = None;
        self.conn_opts = None;
        self.conn_job = None;
    }

    pub fn to_pb(&self, last_operation: Option<daemonv1::Operation>) -> daemonv1::DomainState {
        let connection = self.connection.clone().unwrap_or_default();
        let connection = ConnectionStatus {
            state: self.conn_state as i32,
            connected_at: self.connected_at,
            options: connection.options.or_else(|| self.conn_opts.clone()),
            ..connection
        };

        daemonv1::DomainState {
            domain: self.domain.clone(),
            authentication: Some(AuthenticationStatus {
                state: self.auth_state as i32,
                authenticated_at: self.authenticated_at,
                expires_at: self.auth_expires_at,
            }),
            connection: Some(connection),
            last_operation,
            last_error: self.last_err.clone(),
            settings: Some(self.get_settings()),
        }
    }
}

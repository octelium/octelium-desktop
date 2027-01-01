use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hyper_util::client::legacy::connect::HttpConnector;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic::{Code, Request, Response, Status, Streaming};

use crate::api::authv1::main_service_client::MainServiceClient as AuthClient;
use crate::api::userv1::main_service_client::MainServiceClient as UserClient;
use crate::api::{authv1, metav1, userv1};
use crate::error::{Error, Result};
use crate::resolver::Resolver;

const AUTH_METADATA_KEY: &str = "x-octelium-auth";
const REFRESH_TOKEN_METADATA_KEY: &str = "x-octelium-refresh-token";
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);

const CLIENT_USER_AGENT: &str = "octelium-cli";

pub type ChannelFactory = Arc<dyn Fn(&str) -> Result<Channel> + Send + Sync>;

pub fn get_channel_factory(user_agent: impl Into<String>) -> ChannelFactory {
    let user_agent = get_user_agent(&user_agent.into());

    Arc::new(move |domain| {
        let get_err = |err: tonic::transport::Error| Error::invalid_argument(err.to_string());

        Ok(
            Endpoint::from_shared(format!("https://octelium-api.{domain}:443"))
                .map_err(get_err)?
                .user_agent(user_agent.clone())
                .map_err(get_err)?
                .connect_timeout(CONNECT_TIMEOUT)
                .http2_keep_alive_interval(KEEPALIVE_INTERVAL)
                .keep_alive_timeout(KEEPALIVE_TIMEOUT)
                .tls_config(ClientTlsConfig::new().with_native_roots())
                .map_err(get_err)?
                .connect_with_connector_lazy(get_connector()),
        )
    })
}

fn get_user_agent(arg: &str) -> String {
    format!("{CLIENT_USER_AGENT} ({arg})")
}

fn get_connector() -> HttpConnector<Resolver> {
    let mut ret = HttpConnector::new_with_resolver(Resolver::default());
    ret.enforce_http(false);
    ret.set_nodelay(true);
    ret.set_connect_timeout(Some(CONNECT_TIMEOUT));

    ret
}

pub struct ClusterClient {
    factory: ChannelFactory,
    channels: Mutex<HashMap<String, Channel>>,
}

impl ClusterClient {
    pub fn new(factory: ChannelFactory) -> Self {
        Self {
            factory,
            channels: Mutex::new(HashMap::new()),
        }
    }

    pub async fn authenticate_with_authentication_token(
        &self,
        domain: &str,
        req: authv1::AuthenticateWithAuthenticationTokenRequest,
        refresh_token: Option<&str>,
    ) -> Result<authv1::SessionToken> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, refresh_token)?;
        call(c.authenticate_with_authentication_token(req)).await
    }

    pub async fn authenticate_with_assertion(
        &self,
        domain: &str,
        req: authv1::AuthenticateWithAssertionRequest,
        refresh_token: Option<&str>,
    ) -> Result<authv1::SessionToken> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, refresh_token)?;
        call(c.authenticate_with_assertion(req)).await
    }

    pub async fn authenticate_with_refresh_token(
        &self,
        domain: &str,
        refresh_token: &str,
    ) -> Result<authv1::SessionToken> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(
            authv1::AuthenticateWithRefreshTokenRequest {},
            REFRESH_TOKEN_METADATA_KEY,
            Some(refresh_token),
        )?;
        call(c.authenticate_with_refresh_token(req)).await
    }

    pub async fn logout(&self, domain: &str, refresh_token: &str) -> Result<()> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(
            authv1::LogoutRequest {},
            REFRESH_TOKEN_METADATA_KEY,
            Some(refresh_token),
        )?;
        call(c.logout(req)).await.map(|_| ())
    }

    pub async fn register_device(
        &self,
        domain: &str,
        info: authv1::register_device_request::Info,
        refresh_token: &str,
    ) -> Result<()> {
        let mut c = self.get_auth_client(domain)?;

        let req = get_request(
            authv1::RegisterDeviceRequest { info: Some(info) },
            REFRESH_TOKEN_METADATA_KEY,
            Some(refresh_token),
        )?;
        call(c.register_device(req)).await.map(|_| ())
    }

    pub async fn register_device_legacy(
        &self,
        domain: &str,
        info: authv1::register_device_request::Info,
        refresh_token: &str,
    ) -> Result<()> {
        let mut c = self.get_auth_client(domain)?;

        let req = get_request(
            authv1::RegisterDeviceBeginRequest { info: Some(info) },
            REFRESH_TOKEN_METADATA_KEY,
            Some(refresh_token),
        )?;
        let resp = call(c.register_device_begin(req)).await?;

        let req = get_request(
            authv1::RegisterDeviceFinishRequest { uid: resp.uid },
            REFRESH_TOKEN_METADATA_KEY,
            Some(refresh_token),
        )?;
        call(c.register_device_finish(req)).await.map(|_| ())
    }

    pub async fn run_device_probe_begin(
        &self,
        domain: &str,
        req: authv1::RunDeviceProbeBeginRequest,
        refresh_token: &str,
    ) -> Result<authv1::RunDeviceProbeBeginResponse> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, Some(refresh_token))?;
        call(c.run_device_probe_begin(req)).await
    }

    pub async fn run_device_probe_finish(
        &self,
        domain: &str,
        req: authv1::RunDeviceProbeFinishRequest,
        refresh_token: &str,
    ) -> Result<authv1::RunDeviceProbeFinishResponse> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, Some(refresh_token))?;
        call(c.run_device_probe_finish(req)).await
    }

    pub async fn get_available_authenticator(
        &self,
        domain: &str,
        req: authv1::GetAvailableAuthenticatorRequest,
        refresh_token: &str,
    ) -> Result<authv1::GetAvailableAuthenticatorResponse> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, Some(refresh_token))?;
        call(c.get_available_authenticator(req)).await
    }

    pub async fn get_authenticator(
        &self,
        domain: &str,
        req: metav1::GetOptions,
        refresh_token: &str,
    ) -> Result<authv1::Authenticator> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, Some(refresh_token))?;
        call(c.get_authenticator(req)).await
    }

    pub async fn list_authenticator(
        &self,
        domain: &str,
        req: authv1::ListAuthenticatorOptions,
        refresh_token: &str,
    ) -> Result<authv1::AuthenticatorList> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, Some(refresh_token))?;
        call(c.list_authenticator(req)).await
    }

    pub async fn create_authenticator(
        &self,
        domain: &str,
        req: authv1::CreateAuthenticatorRequest,
        refresh_token: &str,
    ) -> Result<authv1::Authenticator> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, Some(refresh_token))?;
        call(c.create_authenticator(req)).await
    }

    pub async fn update_authenticator(
        &self,
        domain: &str,
        req: authv1::Authenticator,
        refresh_token: &str,
    ) -> Result<authv1::Authenticator> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, Some(refresh_token))?;
        call(c.update_authenticator(req)).await
    }

    pub async fn delete_authenticator(
        &self,
        domain: &str,
        req: metav1::DeleteOptions,
        refresh_token: &str,
    ) -> Result<metav1::OperationResult> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, Some(refresh_token))?;
        call(c.delete_authenticator(req)).await
    }

    pub async fn register_authenticator_begin(
        &self,
        domain: &str,
        req: authv1::RegisterAuthenticatorBeginRequest,
        refresh_token: &str,
    ) -> Result<authv1::RegisterAuthenticatorBeginResponse> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, Some(refresh_token))?;
        call(c.register_authenticator_begin(req)).await
    }

    pub async fn register_authenticator_finish(
        &self,
        domain: &str,
        req: authv1::RegisterAuthenticatorFinishRequest,
        refresh_token: &str,
    ) -> Result<authv1::RegisterAuthenticatorFinishResponse> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, Some(refresh_token))?;
        call(c.register_authenticator_finish(req)).await
    }

    pub async fn authenticate_authenticator_begin(
        &self,
        domain: &str,
        req: authv1::AuthenticateAuthenticatorBeginRequest,
        refresh_token: &str,
    ) -> Result<authv1::AuthenticateAuthenticatorBeginResponse> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, Some(refresh_token))?;
        call(c.authenticate_authenticator_begin(req)).await
    }

    pub async fn authenticate_with_authenticator(
        &self,
        domain: &str,
        req: authv1::AuthenticateWithAuthenticatorRequest,
        refresh_token: &str,
    ) -> Result<authv1::SessionToken> {
        let mut c = self.get_auth_client(domain)?;
        let req = get_request(req, REFRESH_TOKEN_METADATA_KEY, Some(refresh_token))?;
        call(c.authenticate_with_authenticator(req)).await
    }

    pub async fn get_status(
        &self,
        domain: &str,
        access_token: &str,
    ) -> Result<userv1::GetStatusResponse> {
        let mut c = self.get_user_client(domain)?;
        let req = get_request(
            userv1::GetStatusRequest {},
            AUTH_METADATA_KEY,
            Some(access_token),
        )?;
        call(c.get_status(req)).await
    }

    pub async fn disconnect(&self, domain: &str, access_token: &str) -> Result<()> {
        let mut c = self.get_user_client(domain)?;
        let req = get_request(
            userv1::DisconnectRequest {},
            AUTH_METADATA_KEY,
            Some(access_token),
        )?;
        call(c.disconnect(req)).await.map(|_| ())
    }

    pub async fn connect(
        &self,
        domain: &str,
        access_token: &str,
        requests: UnboundedReceiverStream<userv1::ConnectRequest>,
    ) -> Result<Streaming<userv1::ConnectResponse>> {
        let mut c = self.get_user_client(domain)?;
        let req = get_request(requests, AUTH_METADATA_KEY, Some(access_token))?;
        Ok(c.connect(req).await?.into_inner())
    }

    pub fn remove(&self, domain: &str) {
        self.channels.lock().unwrap().remove(domain);
    }

    pub fn close(&self) {
        self.channels.lock().unwrap().clear();
    }

    fn get_channel(&self, domain: &str) -> Result<Channel> {
        let mut channels = self.channels.lock().unwrap();
        if let Some(ret) = channels.get(domain) {
            return Ok(ret.clone());
        }

        let ret = (self.factory)(domain)?;
        channels.insert(domain.to_string(), ret.clone());

        Ok(ret)
    }

    fn get_auth_client(&self, domain: &str) -> Result<AuthClient<Channel>> {
        Ok(AuthClient::new(self.get_channel(domain)?))
    }

    fn get_user_client(&self, domain: &str) -> Result<UserClient<Channel>> {
        Ok(UserClient::new(self.get_channel(domain)?))
    }
}

fn get_request<T>(arg: T, key: &'static str, value: Option<&str>) -> Result<Request<T>> {
    let mut ret = Request::new(arg);

    if let Some(value) = value.filter(|itm| !itm.is_empty()) {
        let value = value
            .parse()
            .map_err(|_| Error::internal("Invalid Cluster credential"))?;
        ret.metadata_mut().insert(key, value);
    }

    Ok(ret)
}

async fn call<T>(fut: impl Future<Output = std::result::Result<Response<T>, Status>>) -> Result<T> {
    let ret = tokio::time::timeout(CALL_TIMEOUT, fut)
        .await
        .map_err(|_| Error::status(Code::DeadlineExceeded, "The Cluster API call timed out"))??;

    Ok(ret.into_inner())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn test_get_user_agent() {
        assert_eq!(
            get_user_agent("octelium-desktop/0.1.0"),
            "octelium-cli (octelium-desktop/0.1.0)"
        );
    }

    #[tokio::test]
    async fn test_remove() {
        let count = Arc::new(AtomicUsize::new(0));
        let c = ClusterClient::new({
            let count = count.clone();
            Arc::new(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(Endpoint::from_static("http://127.0.0.1:1").connect_lazy())
            })
        });

        for domain in ["example.com", "example.org", "example.com"] {
            c.get_channel(domain).unwrap();
        }
        assert_eq!(count.load(Ordering::SeqCst), 2);

        c.remove("example.com");
        c.get_channel("example.org").unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
        c.get_channel("example.com").unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }
}

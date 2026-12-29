use std::convert::Infallible;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use http::{header, Method, StatusCode};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use prost::Message;
use ring::digest;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_util::sync::{CancellationToken, DropGuard};
use url::Url;

use crate::api::authv1::client_login_request::{ApiVersion, CallbackType};
use crate::api::authv1::{ClientLoginRequest, ClientLoginResponse};
use crate::db::get_random_bytes;
use crate::error::{Error, Result};

pub const WEB_AUTHENTICATION_TIMEOUT: Duration = Duration::from_secs(300);
pub const APP_CALLBACK_SCHEME: &str = "com.octelium.client";

const APP_CALLBACK_PATH: &str = "/callback/success";
const MAX_CALLBACK_URL_LEN: usize = 16 * 1024;
const CODE_VERIFIER_LEN: usize = 32;
const CALLBACK_SUFFIX_LEN: usize = 8;
const MIN_CALLBACK_PORT: u16 = 10000;
const MAX_LISTEN_ATTEMPTS: usize = 16;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Callback {
    App,
    Loopback,
}

pub struct WebAuthenticator {
    login_url: String,
    code_verifier: Vec<u8>,
    code_challenge: Vec<u8>,
    callback: Callback,
    tx: Mutex<Option<oneshot::Sender<ClientLoginResponse>>>,
    rx: Mutex<Option<oneshot::Receiver<ClientLoginResponse>>>,
    server: Mutex<Option<DropGuard>>,
}

impl WebAuthenticator {
    pub async fn new(domain: &str, callback: Callback) -> Result<Arc<Self>> {
        let code_verifier = get_random_bytes(CODE_VERIFIER_LEN)?;
        let code_challenge = digest::digest(&digest::SHA256, &code_verifier)
            .as_ref()
            .to_vec();

        let mut req = ClientLoginRequest {
            api_version: ApiVersion::V1 as i32,
            code_challenge: code_challenge.clone(),
            ..Default::default()
        };

        let mut listeners = Vec::new();
        match callback {
            Callback::App => {
                req.callback_type = CallbackType::App as i32;
            }
            Callback::Loopback => {
                let (itms, port) = listen_loopback().await?;
                listeners = itms;
                req.callback_type = CallbackType::Loopback as i32;
                req.callback_port = u32::from(port);
                req.callback_suffix = get_callback_suffix()?;
            }
        }

        let (tx, rx) = oneshot::channel();

        let ret = Arc::new(Self {
            login_url: format!(
                "https://{domain}/login?octelium_req={}",
                URL_SAFE_NO_PAD.encode(req.encode_to_vec())
            ),
            code_verifier,
            code_challenge,
            callback,
            tx: Mutex::new(Some(tx)),
            rx: Mutex::new(Some(rx)),
            server: Mutex::new(None),
        });

        if !listeners.is_empty() {
            let server = Arc::new(CallbackServer {
                path: format!("{APP_CALLBACK_PATH}/{}", req.callback_suffix),
                redirect_url: format!("https://{domain}"),
                authenticator: Arc::downgrade(&ret),
            });

            let cancel = CancellationToken::new();
            for lis in listeners {
                tokio::spawn(server.clone().serve(lis, cancel.clone()));
            }

            *ret.server.lock().unwrap() = Some(cancel.drop_guard());
        }

        Ok(ret)
    }

    pub fn login_url(&self) -> &str {
        &self.login_url
    }

    pub fn code_verifier(&self) -> &[u8] {
        &self.code_verifier
    }

    pub fn complete(&self, callback_url: &str) -> Result<()> {
        if self.callback != Callback::App {
            return Err(Error::failed_precondition(
                "The authentication does not use an app callback",
            ));
        }

        self.complete_with_query(get_app_callback_query(callback_url)?)
    }

    fn complete_with_query(&self, query: &str) -> Result<()> {
        let resp = get_login_response(query)?;

        let is_verified = match self.callback {
            Callback::Loopback if resp.code_challenge.is_empty() => {
                log::warn!(
                    "This Cluster does not support verified client logins. Please ask your Cluster administrators to upgrade it"
                );
                true
            }
            _ => is_equal(&resp.code_challenge, &self.code_challenge),
        };

        if !is_verified {
            return Err(Error::invalid_argument(
                "The callback does not belong to this authentication",
            ));
        }

        let tx =
            self.tx.lock().unwrap().take().ok_or_else(|| {
                Error::failed_precondition("The authentication is already completed")
            })?;

        tx.send(resp)
            .map_err(|_| Error::failed_precondition("The authentication is no longer active"))
    }

    pub async fn wait(&self) -> Result<ClientLoginResponse> {
        let rx = self
            .rx
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| Error::internal("The authentication is already waited for"))?;

        tokio::time::timeout(WEB_AUTHENTICATION_TIMEOUT, rx)
            .await
            .map_err(|_| Error::AuthenticationTimedOut)?
            .map_err(|_| Error::Canceled)
    }
}

struct CallbackServer {
    path: String,
    redirect_url: String,
    authenticator: std::sync::Weak<WebAuthenticator>,
}

impl CallbackServer {
    async fn serve(self: Arc<Self>, lis: TcpListener, cancel: CancellationToken) {
        loop {
            let conn = tokio::select! {
                _ = cancel.cancelled() => return,
                ret = lis.accept() => match ret {
                    Ok((conn, _)) => conn,
                    Err(err) => {
                        log::debug!("Could not accept an authentication callback connection: {err}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                },
            };

            let server = self.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req| {
                    let ret = server.handle(&req);
                    async move { Ok::<_, Infallible>(ret) }
                });

                if let Err(err) = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(HEADER_READ_TIMEOUT)
                    .keep_alive(false)
                    .serve_connection(TokioIo::new(conn), svc)
                    .await
                {
                    log::debug!("Could not serve an authentication callback: {err}");
                }
            });
        }
    }

    fn handle(&self, req: &http::Request<Incoming>) -> http::Response<Full<Bytes>> {
        if req.uri().path() != self.path {
            return get_response(StatusCode::NOT_FOUND, "Not Found");
        }

        if req.method() != Method::GET {
            return get_response(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
        }

        let ret = self
            .authenticator
            .upgrade()
            .ok_or_else(|| Error::failed_precondition("The authentication is no longer active"))
            .and_then(|itm| itm.complete_with_query(req.uri().query().unwrap_or_default()));

        if let Err(err) = ret {
            log::debug!("Ignoring an invalid callback request: {err}");
            return get_response(StatusCode::BAD_REQUEST, "Invalid request");
        }

        http::Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, &self.redirect_url)
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::REFERRER_POLICY, "no-referrer")
            .body(Full::default())
            .unwrap_or_default()
    }
}

fn get_response(status: StatusCode, message: &'static str) -> http::Response<Full<Bytes>> {
    let mut ret = http::Response::new(Full::from(message));
    *ret.status_mut() = status;

    ret
}

async fn listen_loopback() -> Result<(Vec<TcpListener>, u16)> {
    let get_err = |err: std::io::Error| {
        Error::internal(format!(
            "Could not bind to a local port for the authentication callback: {err}"
        ))
    };

    for _ in 0..MAX_LISTEN_ATTEMPTS {
        let v4 = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await {
            Ok(ret) => ret,
            Err(_) => {
                let v6 = TcpListener::bind((Ipv6Addr::LOCALHOST, 0))
                    .await
                    .map_err(get_err)?;
                let port = v6.local_addr().map_err(get_err)?.port();
                return Ok((vec![v6], port));
            }
        };

        let port = v4.local_addr().map_err(get_err)?.port();
        if port < MIN_CALLBACK_PORT {
            continue;
        }

        match TcpListener::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, port))).await {
            Ok(v6) => return Ok((vec![v4, v6], port)),
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(_) => return Ok((vec![v4], port)),
        }
    }

    Err(Error::internal(
        "Could not bind to a local port for the authentication callback",
    ))
}

fn get_callback_suffix() -> Result<String> {
    let mut ret = uuid::Uuid::from_slice(&get_random_bytes(16)?)
        .map_err(|err| Error::internal(err.to_string()))?
        .simple()
        .to_string();
    ret.truncate(CALLBACK_SUFFIX_LEN);

    Ok(ret)
}

fn get_app_callback_query(arg: &str) -> Result<&str> {
    let invalid_err = || Error::invalid_argument("Invalid callback URL");

    if arg.len() > MAX_CALLBACK_URL_LEN {
        return Err(invalid_err());
    }

    let (scheme, rest) = arg.split_once(':').ok_or_else(invalid_err)?;
    if !scheme.eq_ignore_ascii_case(APP_CALLBACK_SCHEME) {
        return Err(invalid_err());
    }

    let rest = rest.split_once('#').map_or(rest, |(ret, _)| ret);
    let (path, query) = rest.split_once('?').ok_or_else(invalid_err)?;
    if path != APP_CALLBACK_PATH {
        return Err(invalid_err());
    }

    Ok(query)
}

fn get_login_response(query: &str) -> Result<ClientLoginResponse> {
    let encoded = url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == "octelium_response")
        .map(|(_, ret)| ret)
        .ok_or_else(|| Error::invalid_argument("No login response is set"))?;

    let data = URL_SAFE_NO_PAD
        .decode(encoded.trim_end_matches('='))
        .map_err(|_| Error::invalid_argument("Invalid login response encoding"))?;

    let ret = ClientLoginResponse::decode(data.as_slice())
        .map_err(|_| Error::invalid_argument("Could not unmarshal the login response"))?;

    if ret.authentication_token.is_empty() {
        return Err(Error::invalid_argument("No authentication token is set"));
    }

    Ok(ret)
}

fn is_equal(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |ret, (a, b)| ret | (a ^ b)) == 0
}

pub fn is_login_url_allowed(arg: &str) -> bool {
    Url::parse(arg).is_ok_and(|itm| {
        itm.scheme() == "https"
            && itm.host().is_some()
            && itm.username().is_empty()
            && itm.password().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn get_login_request(arg: &WebAuthenticator) -> ClientLoginRequest {
        let u = Url::parse(arg.login_url()).unwrap();
        assert_eq!(u.host_str(), Some("example.com"));
        assert_eq!(u.path(), "/login");

        let (key, value) = u.query_pairs().next().unwrap();
        assert_eq!(key, "octelium_req");

        ClientLoginRequest::decode(URL_SAFE_NO_PAD.decode(value.as_ref()).unwrap().as_slice())
            .unwrap()
    }

    fn encode_response(token: &str, code_challenge: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(
            ClientLoginResponse {
                authentication_token: token.to_string(),
                code_challenge: code_challenge.to_vec(),
            }
            .encode_to_vec(),
        )
    }

    #[tokio::test]
    async fn test_app_callback() {
        let auth = WebAuthenticator::new("example.com", Callback::App)
            .await
            .unwrap();
        assert!(is_login_url_allowed(auth.login_url()));

        let req = get_login_request(&auth);
        assert_eq!(req.callback_type(), CallbackType::App);
        assert_eq!(req.api_version(), ApiVersion::V1);
        assert_eq!(req.callback_port, 0);
        assert_eq!(req.callback_suffix, "");
        assert_eq!(
            req.code_challenge,
            digest::digest(&digest::SHA256, auth.code_verifier()).as_ref()
        );

        let resp = encode_response("token", &req.code_challenge);

        for arg in [
            String::new(),
            "com.octelium.client:/callback/success".to_string(),
            "com.octelium.client:/callback/success?octelium_response=%%%".to_string(),
            format!("https://example.com/callback/success?octelium_response={resp}"),
            format!("com.octelium.client://callback/success?octelium_response={resp}"),
            format!("com.octelium.client:/callback/failure?octelium_response={resp}"),
            format!(
                "com.octelium.client:/callback/success?octelium_response={}",
                encode_response("", &req.code_challenge)
            ),
            format!(
                "com.octelium.client:/callback/success?octelium_response={}",
                encode_response("token", &[1; 32])
            ),
            format!(
                "com.octelium.client:/callback/success?octelium_response={}",
                encode_response("token", &[])
            ),
            format!(
                "com.octelium.client:/callback/success?octelium_response={resp}&a={}",
                "a".repeat(MAX_CALLBACK_URL_LEN)
            ),
        ] {
            assert!(auth.complete(&arg).is_err(), "{arg}");
        }

        let url = format!("com.octelium.client:/callback/success?octelium_response={resp}");
        auth.complete(&url).unwrap();
        assert!(auth.complete(&url).is_err());

        assert_eq!(auth.wait().await.unwrap().authentication_token, "token");
    }

    async fn send_request(port: u32, req: &str) -> String {
        let mut conn = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port as u16))
            .await
            .unwrap();
        conn.write_all(req.as_bytes()).await.unwrap();

        let mut ret = String::new();
        conn.read_to_string(&mut ret).await.unwrap();
        ret
    }

    #[tokio::test]
    async fn test_loopback_callback() {
        let auth = WebAuthenticator::new("example.com", Callback::Loopback)
            .await
            .unwrap();

        let req = get_login_request(&auth);
        assert_eq!(req.callback_type(), CallbackType::Loopback);
        assert!(req.callback_port >= u32::from(MIN_CALLBACK_PORT));
        assert_eq!(req.callback_suffix.len(), CALLBACK_SUFFIX_LEN);

        let path = format!("/callback/success/{}", req.callback_suffix);
        let resp = encode_response("token", &req.code_challenge);

        for (method, path, status) in [
            ("GET", "/".to_string(), "404"),
            ("GET", "/callback/success".to_string(), "404"),
            ("POST", format!("{path}?octelium_response={resp}"), "405"),
            ("GET", path.clone(), "400"),
            (
                "GET",
                format!(
                    "{path}?octelium_response={}",
                    encode_response("token", &[1; 32])
                ),
                "400",
            ),
        ] {
            let ret = send_request(
                req.callback_port,
                &format!(
                    "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
                ),
            )
            .await;
            assert!(ret.starts_with(&format!("HTTP/1.1 {status} ")), "{ret}");
        }

        let ret = send_request(
            req.callback_port,
            &format!("GET {path}?octelium_response={resp} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        )
        .await;
        assert!(ret.starts_with("HTTP/1.1 302 "), "{ret}");
        assert!(ret.contains("location: https://example.com\r\n"), "{ret}");

        assert_eq!(auth.wait().await.unwrap().authentication_token, "token");

        drop(auth);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, req.callback_port as u16))
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_wait_timeout() {
        let auth = WebAuthenticator::new("example.com", Callback::App)
            .await
            .unwrap();
        assert_eq!(auth.wait().await, Err(Error::AuthenticationTimedOut));
    }

    #[test]
    fn test_is_login_url_allowed() {
        assert!(is_login_url_allowed("https://example.com/login"));

        for arg in [
            "",
            "http://example.com",
            "file:///etc/passwd",
            "https://user@example.com",
            "https://:pass@example.com",
        ] {
            assert!(!is_login_url_allowed(arg), "{arg}");
        }
    }
}

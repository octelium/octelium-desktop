use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use octelium_client::policy::{get_host_policy, Policy};
use octelium_grpc::{Error as GrpcError, Target};
use serde::{Deserialize, Serialize};
use tauri::ipc::Channel;
use tauri::window::Color;
use tauri::{AppHandle, Manager, Runtime, State};
use tauri_plugin_notification::NotificationExt;
use url::Url;

const UNARY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const AUTHENTICATOR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

use crate::backend::ENGINE;
use crate::state::AppState;
use crate::tray::{self, TraySummary};

#[derive(Debug, Serialize)]
pub struct CommandError {
    pub code: i32,
    pub message: String,
}

impl From<GrpcError> for CommandError {
    fn from(arg: GrpcError) -> Self {
        Self {
            code: arg.code,
            message: arg.message,
        }
    }
}

impl CommandError {
    fn invalid_argument(message: impl Into<String>) -> Self {
        Self {
            code: tonic_code_invalid_argument(),
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            code: tonic_code_internal(),
            message: message.into(),
        }
    }

    fn deadline_exceeded(message: impl Into<String>) -> Self {
        Self {
            code: 4,
            message: message.into(),
        }
    }
}

fn tonic_code_invalid_argument() -> i32 {
    3
}

fn tonic_code_internal() -> i32 {
    13
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetArg {
    Daemon,
    Cluster,
}

impl From<TargetArg> for Target {
    fn from(arg: TargetArg) -> Self {
        match arg {
            TargetArg::Daemon => Target::Daemon,
            TargetArg::Cluster => Target::Cluster,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum StreamEvent {
    Message { data: String },
    End { code: i32, message: String },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub version: String,
    pub platform: String,
    pub arch: String,
    pub engine: String,
    pub backend: String,
    pub daemon_address: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyInfo {
    pub is_managed: bool,
    pub organization_name: Option<String>,
    pub cluster_domains: Option<Vec<String>>,
    pub require_browser_sign_in: bool,
    pub auto_connect: Option<bool>,
    pub tunnel_mode: Option<i32>,
    pub l3_mode: Option<i32>,
    pub dns_mode: Option<i32>,
    pub launch_at_login: Option<bool>,
    pub check_for_updates: Option<bool>,
    pub errors: Vec<String>,
}

impl From<Policy> for PolicyInfo {
    fn from(arg: Policy) -> Self {
        Self {
            is_managed: arg.is_managed(),
            organization_name: arg.organization_name,
            cluster_domains: arg.cluster_domains,
            require_browser_sign_in: arg.require_browser_sign_in,
            auto_connect: arg.auto_connect,
            tunnel_mode: arg.tunnel_mode.map(Into::into),
            l3_mode: arg.l3_mode.map(Into::into),
            dns_mode: arg.dns_mode.map(Into::into),
            launch_at_login: arg.launch_at_login,
            check_for_updates: arg.check_for_updates,
            errors: arg.errors,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Appearance {
    pub background: String,
    pub foreground: String,
    pub muted: String,
}

fn decode_request(arg: &str) -> Result<Vec<u8>, CommandError> {
    STANDARD
        .decode(arg)
        .map_err(|err| CommandError::invalid_argument(err.to_string()))
}

fn parse_color(arg: &str) -> Result<Color, CommandError> {
    let hex = arg
        .strip_prefix('#')
        .filter(|itm| itm.len() == 6 && itm.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| CommandError::invalid_argument(format!("Invalid color: {arg}")))?;

    let value = u32::from_str_radix(hex, 16)
        .map_err(|err| CommandError::invalid_argument(err.to_string()))?;

    Ok(Color(
        (value >> 16) as u8,
        (value >> 8) as u8,
        value as u8,
        255,
    ))
}

fn get_unary_timeout(method: &str) -> std::time::Duration {
    match method.rsplit('/').next() {
        Some("RegisterAuthenticatorBegin" | "AuthenticateWithAuthenticator") => {
            AUTHENTICATOR_TIMEOUT
        }
        _ => UNARY_TIMEOUT,
    }
}

#[tauri::command(rename_all = "camelCase")]
pub async fn grpc_unary(
    state: State<'_, AppState>,
    target: TargetArg,
    domain: Option<String>,
    method: String,
    request: String,
) -> Result<String, CommandError> {
    let request = decode_request(&request)?;

    let ret = tokio::time::timeout(
        get_unary_timeout(&method),
        state
            .backend
            .client
            .unary(target.into(), domain.as_deref(), &method, request),
    )
    .await
    .map_err(|_| CommandError::deadline_exceeded("The request timed out"))??;

    Ok(STANDARD.encode(ret))
}

#[tauri::command(rename_all = "camelCase")]
pub async fn grpc_server_streaming<R: Runtime>(
    app: AppHandle<R>,
    target: TargetArg,
    domain: Option<String>,
    method: String,
    request: String,
    on_event: Channel<StreamEvent>,
) -> Result<u64, CommandError> {
    let request = decode_request(&request)?;
    let target = Target::from(target);

    let mut stream = app
        .state::<AppState>()
        .backend
        .client
        .server_streaming(target, domain.as_deref(), &method, request)
        .await?;

    let (id, mut cancel) = app.state::<AppState>().add_call();
    let handle = app.clone();

    tauri::async_runtime::spawn(async move {
        let pump = async {
            loop {
                match stream.message().await {
                    Ok(Some(message)) => {
                        if on_event
                            .send(StreamEvent::Message {
                                data: STANDARD.encode(message),
                            })
                            .is_err()
                        {
                            return None;
                        }
                    }
                    Ok(None) => {
                        return Some(StreamEvent::End {
                            code: 0,
                            message: String::new(),
                        })
                    }
                    Err(status) => {
                        return Some(StreamEvent::End {
                            code: status.code() as i32,
                            message: status.message().to_string(),
                        })
                    }
                }
            }
        };

        let ret = tokio::select! {
            _ = &mut cancel => Some(StreamEvent::End {
                code: 1,
                message: "The call was canceled".to_string(),
            }),
            ret = pump => {
                ret
            }
        };

        if let Some(ret) = ret {
            let _ = on_event.send(ret);
        }

        handle.state::<AppState>().finish_call(id);
    });

    Ok(id)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn grpc_cancel(state: State<'_, AppState>, call_id: u64) -> Result<(), CommandError> {
    state.cancel_call(call_id);
    Ok(())
}

#[tauri::command(rename_all = "camelCase")]
pub async fn grpc_invalidate_domain(
    state: State<'_, AppState>,
    domain: String,
) -> Result<(), CommandError> {
    state.backend.client.invalidate_domain(&domain).await;
    Ok(())
}

#[tauri::command(rename_all = "camelCase")]
pub async fn get_app_info<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<AppInfo, CommandError> {
    Ok(AppInfo {
        version: app.package_info().version.to_string(),
        platform: tauri_plugin_os::platform().to_string(),
        arch: tauri_plugin_os::arch().to_string(),
        engine: ENGINE.to_string(),
        backend: state.backend.name().to_string(),
        daemon_address: state.backend.client.address().map(str::to_string),
    })
}

#[tauri::command(rename_all = "camelCase")]
pub async fn get_policy() -> PolicyInfo {
    get_host_policy().into()
}

#[tauri::command(rename_all = "camelCase")]
pub async fn get_system_theme<R: Runtime>(app: AppHandle<R>) -> Option<tauri::Theme> {
    #[cfg(target_os = "linux")]
    {
        app.state::<crate::theme::SystemTheme>().get()
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = app;
        None
    }
}

#[tauri::command(rename_all = "camelCase")]
pub async fn set_appearance<R: Runtime>(
    app: AppHandle<R>,
    appearance: Appearance,
) -> Result<(), CommandError> {
    let background = parse_color(&appearance.background)?;
    parse_color(&appearance.foreground)?;
    parse_color(&appearance.muted)?;

    if let Some(window) = app.get_webview_window(crate::window::MAIN_WINDOW) {
        window
            .set_background_color(Some(background))
            .map_err(|err| CommandError::internal(err.to_string()))?;
    }

    #[cfg(target_os = "linux")]
    crate::theme::set_titlebar(
        &app,
        &appearance.background,
        &appearance.foreground,
        &appearance.muted,
    )
    .map_err(|err| CommandError::internal(err.to_string()))?;

    Ok(())
}

fn parse_external_url(url: &str) -> Result<Url, CommandError> {
    let ret = Url::parse(url).map_err(|err| CommandError::invalid_argument(err.to_string()))?;

    if ret.scheme() != "https" {
        return Err(CommandError::invalid_argument(
            "Only HTTPS URLs can be opened by this application",
        ));
    }

    if ret.host().is_none() {
        return Err(CommandError::invalid_argument("The URL has no host"));
    }

    Ok(ret)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn open_external(state: State<'_, AppState>, url: String) -> Result<(), CommandError> {
    let url = parse_external_url(&url)?;

    state
        .backend
        .open_url(url.as_str())
        .map_err(CommandError::internal)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn open_login_url(
    state: State<'_, AppState>,
    operation_id: String,
    url: String,
) -> Result<(), CommandError> {
    let url = parse_external_url(&url)?;

    state
        .backend
        .open_login_url(&operation_id, url.as_str())
        .await
        .map_err(CommandError::internal)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn get_launch_at_login<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<bool, CommandError> {
    state
        .backend
        .is_launch_at_login(&app)
        .map_err(CommandError::internal)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn set_launch_at_login<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<(), CommandError> {
    state
        .backend
        .set_launch_at_login(&app, enabled)
        .map_err(CommandError::internal)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn update_tray<R: Runtime>(
    app: AppHandle<R>,
    summary: TraySummary,
) -> Result<(), CommandError> {
    tray::update(&app, &summary).map_err(|err| CommandError::internal(err.to_string()))
}

#[tauri::command(rename_all = "camelCase")]
pub async fn notify<R: Runtime>(
    app: AppHandle<R>,
    title: String,
    body: String,
) -> Result<(), CommandError> {
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .map_err(|err| CommandError::internal(err.to_string()))
}

#[tauri::command(rename_all = "camelCase")]
pub async fn show_window<R: Runtime>(app: AppHandle<R>) -> Result<(), CommandError> {
    crate::window::show(&app);
    Ok(())
}

#[tauri::command(rename_all = "camelCase")]
pub async fn quit_app<R: Runtime>(app: AppHandle<R>) -> Result<(), CommandError> {
    app.state::<AppState>().cancel_every_call();
    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use octelium_client::api::daemonv1::connection_options::{dns, L3Mode, TunnelMode};

    use super::*;

    #[test]
    fn test_parse_external_url() {
        assert!(parse_external_url("https://example.com/login?octelium_req=a").is_ok());

        for arg in [
            "",
            "example.com",
            "http://example.com",
            "file:///etc/passwd",
        ] {
            assert!(parse_external_url(arg).is_err(), "{arg}");
        }
    }

    #[test]
    fn test_get_unary_timeout() {
        let service = "/octelium.api.client.daemon.v1.MainService";
        for (method, timeout) in [
            ("GetStatus", UNARY_TIMEOUT),
            ("RegisterAuthenticatorFinish", UNARY_TIMEOUT),
            ("RegisterAuthenticatorBegin", AUTHENTICATOR_TIMEOUT),
            ("AuthenticateWithAuthenticator", AUTHENTICATOR_TIMEOUT),
        ] {
            assert_eq!(get_unary_timeout(&format!("{service}/{method}")), timeout);
        }
    }

    #[test]
    fn test_policy_info() {
        let get_info = |arg: Policy| serde_json::to_value(PolicyInfo::from(arg)).unwrap();

        let ret = get_info(Policy::default());
        assert_eq!(ret["isManaged"], false);
        assert_eq!(ret["autoConnect"], serde_json::Value::Null);

        let ret = get_info(Policy {
            cluster_domains: Some(vec!["example.com".to_string()]),
            auto_connect: Some(false),
            tunnel_mode: Some(TunnelMode::Quicv0),
            l3_mode: Some(L3Mode::Both),
            dns_mode: Some(dns::Mode::Full),
            ..Default::default()
        });
        assert_eq!(ret["isManaged"], true);
        assert_eq!(ret["clusterDomains"], serde_json::json!(["example.com"]));
        assert_eq!(ret["autoConnect"], false);
        assert_eq!(ret["tunnelMode"], TunnelMode::Quicv0 as i32);
        assert_eq!(ret["l3Mode"], L3Mode::Both as i32);
        assert_eq!(ret["dnsMode"], dns::Mode::Full as i32);
    }

    #[test]
    fn test_parse_color() {
        assert_eq!(parse_color("#0c0c0e").unwrap(), Color(12, 12, 14, 255));
        assert_eq!(parse_color("#F1F5F9").unwrap(), Color(241, 245, 249, 255));

        for arg in [
            "", "#", "0c0c0e", "#0c0c0", "#0c0c0e0", "#0c0c0g", "red", "#fff;}",
        ] {
            assert!(parse_color(arg).is_err(), "{arg}");
        }
    }
}

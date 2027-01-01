use octelium_grpc::Client;
use tauri::{AppHandle, Runtime};
use tauri_plugin_autostart::ManagerExt;

pub const ENGINE: &str = if cfg!(engine = "liboctelium") {
    "liboctelium"
} else {
    "daemon"
};

pub struct Backend {
    pub client: Client,
    #[cfg(all(target_os = "macos", engine = "liboctelium"))]
    app: Option<octelium_macos::app::AppClient>,
}

impl Backend {
    #[cfg(all(target_os = "macos", engine = "liboctelium"))]
    pub fn new(version: &str, user_agent: &str) -> Self {
        use octelium_macos::app::AppClient;

        if !AppClient::is_supported() {
            return Self {
                client: new_daemon_client(user_agent),
                app: None,
            };
        }

        let app = AppClient::new(user_agent);
        let channel = tauri::async_runtime::block_on(async { app.get_channel(version) });

        Self {
            client: Client::with_channel(channel, user_agent),
            app: Some(app),
        }
    }

    #[cfg(not(all(target_os = "macos", engine = "liboctelium")))]
    pub fn new(_version: &str, user_agent: &str) -> Self {
        Self {
            client: new_daemon_client(user_agent),
        }
    }

    pub fn name(&self) -> &'static str {
        if self.client.address().is_some() {
            "daemon"
        } else {
            "extension"
        }
    }

    pub fn open_url(&self, url: &str) -> Result<(), String> {
        #[cfg(all(target_os = "macos", engine = "liboctelium"))]
        if self.app.is_some() {
            return octelium_macos::browser::open_url(url).map_err(|err| err.to_string());
        }

        tauri_plugin_opener::open_url(url, None::<&str>).map_err(|err| err.to_string())
    }

    pub async fn open_login_url(&self, _operation_id: &str, url: &str) -> Result<(), String> {
        #[cfg(all(target_os = "macos", engine = "liboctelium"))]
        if let Some(app) = &self.app {
            return app
                .open_login_url(_operation_id)
                .await
                .map_err(|err| err.to_string());
        }

        self.open_url(url)
    }

    pub fn is_launch_at_login<R: Runtime>(&self, app: &AppHandle<R>) -> Result<bool, String> {
        #[cfg(all(target_os = "macos", engine = "liboctelium"))]
        if self.app.is_some() {
            return Ok(octelium_macos::login_item::is_enabled());
        }

        app.autolaunch().is_enabled().map_err(|err| err.to_string())
    }

    pub fn set_launch_at_login<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        enabled: bool,
    ) -> Result<(), String> {
        #[cfg(all(target_os = "macos", engine = "liboctelium"))]
        if self.app.is_some() {
            return octelium_macos::login_item::set_enabled(enabled).map_err(|err| err.to_string());
        }

        let manager = app.autolaunch();
        if enabled {
            manager.enable()
        } else {
            manager.disable()
        }
        .map_err(|err| err.to_string())
    }
}

fn new_daemon_client(user_agent: &str) -> Client {
    Client::new(std::env::var("OCTELIUM_DAEMON_SOCKET").ok(), user_agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_engine() {
        if cfg!(feature = "liboctelium") {
            assert_eq!(ENGINE, "liboctelium");
        } else if cfg!(feature = "daemon") {
            assert_eq!(ENGINE, "daemon");
        } else {
            assert_eq!(
                ENGINE == "liboctelium",
                cfg!(any(target_os = "macos", windows))
            );
        }
    }

    #[test]
    fn test_backend() {
        let backend = Backend::new("1.2.3", "octelium-desktop/1.2.3");
        assert_eq!(backend.name(), "daemon");
        assert!(backend.client.address().is_some());
    }
}

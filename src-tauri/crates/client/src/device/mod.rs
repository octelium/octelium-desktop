mod command;
mod elevated;
mod info;
mod probe;
mod registry;
mod tpm;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

pub use info::DeviceInfo;
#[cfg(windows)]
pub(crate) use windows::registry as windows_registry;

use crate::api::authv1::register_authenticator_begin_request::pre_challenge;
use crate::api::authv1::{DeviceProbe, DeviceProbeResult};

#[async_trait]
pub trait Device: Send + Sync {
    fn is_workload_host(&self) -> bool;

    async fn get_info(&self) -> io::Result<DeviceInfo>;

    async fn run_probes(&self, probes: Vec<DeviceProbe>) -> Vec<DeviceProbeResult>;

    async fn has_tpm(&self) -> bool;

    async fn create_attestation_key(&self) -> io::Result<pre_challenge::Tpm>;

    async fn activate_credential(
        &self,
        ak_bytes: Vec<u8>,
        credential: Vec<u8>,
        secret: Vec<u8>,
    ) -> io::Result<Vec<u8>>;
}

#[derive(Default)]
pub struct HostDevice {
    user_id: Option<String>,
    tpm_lock: Arc<Mutex<()>>,
}

impl HostDevice {
    pub fn new(user_id: Option<String>) -> Self {
        Self {
            user_id,
            ..Default::default()
        }
    }

    async fn run_tpm<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let lock = self.tpm_lock.clone();

        run_blocking(move || {
            let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
            f()
        })
        .await
    }
}

#[async_trait]
impl Device for HostDevice {
    fn is_workload_host(&self) -> bool {
        is_workload_host(|itm| std::env::var(itm).ok(), |itm| Path::new(itm).exists())
    }

    async fn get_info(&self) -> io::Result<DeviceInfo> {
        run_blocking(info::get_device_info).await
    }

    async fn run_probes(&self, probes: Vec<DeviceProbe>) -> Vec<DeviceProbeResult> {
        probe::run_probes(probes, self.user_id.clone()).await
    }

    async fn has_tpm(&self) -> bool {
        run_blocking(|| Ok(tpm::is_available()))
            .await
            .unwrap_or_default()
    }

    async fn create_attestation_key(&self) -> io::Result<pre_challenge::Tpm> {
        self.run_tpm(tpm::create_attestation_key).await
    }

    async fn activate_credential(
        &self,
        ak_bytes: Vec<u8>,
        credential: Vec<u8>,
        secret: Vec<u8>,
    ) -> io::Result<Vec<u8>> {
        self.run_tpm(move || tpm::activate_credential(&ak_bytes, &credential, &secret))
            .await
    }
}

async fn run_blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(io::Error::other)?
}

fn is_workload_host(
    get_env: impl Fn(&str) -> Option<String>,
    path_exists: impl Fn(&str) -> bool,
) -> bool {
    let is_env = |key: &str, value: &str| get_env(key).is_some_and(|itm| itm == value);
    let has_env = |key: &str| get_env(key).is_some_and(|itm| !itm.is_empty());

    is_env("OCTELIUM_CONTAINER_MODE", "true")
        || has_env("KUBERNETES_SERVICE_HOST")
        || path_exists("/.dockerenv")
        || path_exists("/run/.containerenv")
        || is_env("container", "podman")
        || (cfg!(target_os = "linux") && is_env("CI", "true"))
        || has_env("AWS_LAMBDA_FUNCTION_NAME")
        || has_env("AWS_EXECUTION_ENV")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_workload_host() {
        let check = |env: &[(&str, &str)], paths: &[&str]| {
            is_workload_host(
                |key| {
                    env.iter()
                        .find(|(itm, _)| *itm == key)
                        .map(|(_, value)| value.to_string())
                },
                |path| paths.contains(&path),
            )
        };

        assert!(!check(&[], &[]));
        assert!(!check(
            &[
                ("OCTELIUM_CONTAINER_MODE", "false"),
                ("KUBERNETES_SERVICE_HOST", ""),
                ("container", "flatpak"),
                ("CI", "false"),
            ],
            &[]
        ));

        for env in [
            ("OCTELIUM_CONTAINER_MODE", "true"),
            ("KUBERNETES_SERVICE_HOST", "10.0.0.1"),
            ("container", "podman"),
            ("AWS_LAMBDA_FUNCTION_NAME", "fn"),
            ("AWS_EXECUTION_ENV", "AWS_ECS_FARGATE"),
        ] {
            assert!(check(&[env], &[]), "{env:?}");
        }
        assert_eq!(check(&[("CI", "true")], &[]), cfg!(target_os = "linux"));

        for path in ["/.dockerenv", "/run/.containerenv"] {
            assert!(check(&[], &[path]), "{path}");
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_tpm_unsupported() {
        let device = HostDevice::new(None);
        assert!(!device.has_tpm().await);
        assert_eq!(
            device.create_attestation_key().await.unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
}

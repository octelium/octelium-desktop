use std::path::{Path, PathBuf};

use octelium_client::api::daemonv1::main_service_client::MainServiceClient;
use tonic::transport::Channel;

use crate::common::wait_for;

pub fn get_address(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        let name = dir.file_name().unwrap().to_string_lossy();
        return format!(r"\\.\pipe\octelium-daemon-{name}").into();
    }

    dir.join("daemon.sock")
}

pub async fn wait_client(address: &Path) -> MainServiceClient<Channel> {
    wait_for(|| is_listening(address).then_some(())).await;

    MainServiceClient::new(
        octelium_grpc::new_daemon_channel(address.to_str().unwrap(), "octelium-desktop/1.2.3")
            .unwrap(),
    )
}

#[cfg(unix)]
fn is_listening(address: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(address).is_ok()
}

#[cfg(windows)]
fn is_listening(address: &Path) -> bool {
    std::fs::File::open(address).is_ok()
}

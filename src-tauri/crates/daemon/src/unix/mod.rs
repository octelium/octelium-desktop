mod listener;
#[cfg_attr(target_os = "macos", path = "session_macos.rs")]
#[cfg_attr(not(target_os = "macos"), path = "session_linux.rs")]
mod session;
mod user;

use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use octelium_client::secret::{FileSecretStore, SecretStore};

pub use listener::Listener;
pub use user::User;

pub const DEFAULT_ADDRESS: &str = "/var/run/octelium/daemon.sock";

#[cfg(target_os = "macos")]
const DEFAULT_HOME_DIR: &str = "/Library/Application Support/Octelium Desktop/daemon-state";
#[cfg(not(target_os = "macos"))]
const DEFAULT_HOME_DIR: &str = "/var/lib/octelium-desktop";

pub fn get_default_home_dir() -> PathBuf {
    DEFAULT_HOME_DIR.into()
}

pub fn create_private_dir(path: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

pub fn new_secret_store(dir: &Path) -> impl SecretStore {
    FileSecretStore::new(dir)
}

pub fn get_hostname() -> String {
    nix::unistd::gethostname()
        .ok()
        .and_then(|itm| itm.into_string().ok())
        .unwrap_or_default()
}

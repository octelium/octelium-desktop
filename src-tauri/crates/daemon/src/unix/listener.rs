use std::fs::{File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use octelium_client::error::{Error, Result};
use tokio::net::{UnixListener, UnixStream};
use tokio_stream::wrappers::UnixListenerStream;

const DIAL_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub struct Listener {
    lis: UnixListener,
    lock: File,
}

impl Listener {
    pub async fn new(path: &Path) -> Result<Self> {
        let get_err = |err: std::io::Error| {
            Error::internal(format!("Could not listen at {}: {err}", path.display()))
        };

        if let Some(dir) = path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(dir)
                .map_err(get_err)?;
        }

        let lock = acquire_lock(path)?;
        remove_stale_socket(path).await?;

        let lis = UnixListener::bind(path).map_err(get_err)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666)).map_err(get_err)?;

        Ok(Self { lis, lock })
    }

    pub fn into_incoming(self) -> (UnixListenerStream, File) {
        (UnixListenerStream::new(self.lis), self.lock)
    }
}

fn acquire_lock(path: &Path) -> Result<File> {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);

    let get_err = |err: std::io::Error| {
        Error::internal(format!(
            "Could not acquire the daemon lock file at {}: {err}",
            lock_path.display()
        ))
    };

    let ret = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o644)
        .open(&lock_path)
        .map_err(get_err)?;

    match ret.try_lock() {
        Ok(()) => Ok(ret),
        Err(TryLockError::WouldBlock) => Err(Error::internal(format!(
            "Another Octelium daemon is already running. The lock file {} is held by it",
            lock_path.display()
        ))),
        Err(TryLockError::Error(err)) => Err(get_err(err)),
    }
}

async fn remove_stale_socket(path: &Path) -> Result<()> {
    let get_err = |err: std::io::Error| {
        Error::internal(format!(
            "Could not remove the stale socket at {}: {err}",
            path.display()
        ))
    };

    let info = match std::fs::symlink_metadata(path) {
        Ok(ret) => ret,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(get_err(err)),
    };

    if !info.file_type().is_socket() {
        return Err(Error::internal(format!(
            "The daemon API address {} is not a Unix domain socket",
            path.display()
        )));
    }

    if let Ok(Ok(_)) = tokio::time::timeout(DIAL_PROBE_TIMEOUT, UnixStream::connect(path)).await {
        return Err(Error::internal(format!(
            "Another Octelium daemon is already serving at {}",
            path.display()
        )));
    }

    log::debug!("Removing a stale daemon socket at {}", path.display());

    std::fs::remove_file(path).map_err(get_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_listener() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run").join("daemon.sock");

        let lis = Listener::new(&path).await.unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o666);

        assert!(Listener::new(&path).await.is_err());

        drop(lis);
        assert!(path.exists());
        let lis = Listener::new(&path).await.unwrap();
        drop(lis);

        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"").unwrap();
        assert!(Listener::new(&path).await.is_err());
        assert!(path.exists());
    }

    #[tokio::test]
    async fn test_listener_active_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");

        let _lis = UnixListener::bind(&path).unwrap();
        assert!(Listener::new(&path).await.is_err());
        assert!(path.exists());
    }
}

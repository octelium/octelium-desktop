use std::path::{Path, PathBuf};

use crate::db::{create_file_atomically, get_random_bytes, DB_FILE_NAME, ENCRYPTION_KEY_LEN};
use crate::error::{Error, Result};

pub const STATE_KEY_ACCOUNT: &str = "state-key";
pub const INSTALLATION_ID_ACCOUNT: &str = "installation-id";

pub trait SecretStore: Send + Sync {
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>>;

    fn add(&self, account: &str, data: &[u8]) -> Result<bool>;

    fn delete(&self, account: &str) -> Result<()>;
}

pub struct FileSecretStore {
    dir: PathBuf,
}

impl FileSecretStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn get_path(&self, account: &str) -> PathBuf {
        self.dir.join(account)
    }
}

impl SecretStore for FileSecretStore {
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>> {
        match std::fs::read(self.get_path(account)) {
            Ok(ret) => Ok(Some(ret)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(Error::internal(format!(
                "Could not read the secret {account}: {err}"
            ))),
        }
    }

    fn add(&self, account: &str, data: &[u8]) -> Result<bool> {
        match create_file_atomically(&self.get_path(account), data) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(err) => Err(Error::internal(format!(
                "Could not write the secret {account}: {err}"
            ))),
        }
    }

    fn delete(&self, account: &str) -> Result<()> {
        match std::fs::remove_file(self.get_path(account)) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(Error::internal(
                format!("Could not delete the secret {account}: {err}"),
            )),
            _ => Ok(()),
        }
    }
}

pub fn get_state_key(store: &dyn SecretStore) -> Result<Vec<u8>> {
    read_state_key(store)?.ok_or_else(|| {
        Error::internal("The state key does not exist. Open Octelium in order to set it up")
    })
}

pub fn get_or_create_state_key(store: &dyn SecretStore, state_dir: &Path) -> Result<Vec<u8>> {
    if let Some(ret) = read_state_key(store)? {
        return Ok(ret);
    }

    if !state_dir.join(DB_FILE_NAME).exists() {
        store.add(STATE_KEY_ACCOUNT, &get_random_bytes(ENCRYPTION_KEY_LEN)?)?;
    }

    read_state_key(store)?.ok_or_else(|| {
        Error::internal("The state exists but its key is missing from the secure storage")
    })
}

fn read_state_key(store: &dyn SecretStore) -> Result<Option<Vec<u8>>> {
    match store.get(STATE_KEY_ACCOUNT)? {
        Some(ret) if ret.len() != ENCRYPTION_KEY_LEN => {
            Err(Error::internal("The stored state key is invalid"))
        }
        ret => Ok(ret),
    }
}

pub fn get_installation_id(store: &dyn SecretStore) -> Result<Option<String>> {
    let Some(ret) = store.get(INSTALLATION_ID_ACCOUNT)? else {
        return Ok(None);
    };

    String::from_utf8(ret)
        .ok()
        .filter(|itm| !itm.is_empty())
        .map(Some)
        .ok_or_else(|| Error::internal("The stored installation ID is invalid"))
}

pub fn get_or_create_installation_id(store: &dyn SecretStore) -> Result<String> {
    if let Some(ret) = get_installation_id(store)? {
        return Ok(ret);
    }

    store.add(
        INSTALLATION_ID_ACCOUNT,
        uuid::Uuid::new_v4().to_string().as_bytes(),
    )?;

    get_installation_id(store)?
        .ok_or_else(|| Error::internal("The installation ID could not be stored"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_file_secret_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSecretStore::new(dir.path());

        assert_eq!(store.get("key").unwrap(), None);
        store.delete("key").unwrap();

        assert!(store.add("key", b"1").unwrap());
        assert!(!store.add("key", b"2").unwrap());
        assert_eq!(store.get("key").unwrap(), Some(b"1".to_vec()));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = std::fs::metadata(dir.path().join("key"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        store.delete("key").unwrap();
        assert_eq!(store.get("key").unwrap(), None);

        assert!(FileSecretStore::new(dir.path().join("missing"))
            .add("key", b"1")
            .is_err());
    }

    #[test]
    fn test_concurrent_creation() {
        let dir = tempfile::tempdir().unwrap();

        let get = || {
            let store = FileSecretStore::new(dir.path());
            (
                get_or_create_state_key(&store, dir.path()).unwrap(),
                get_or_create_installation_id(&store).unwrap(),
            )
        };

        std::thread::scope(|s| {
            let tasks: Vec<_> = (0..8).map(|_| s.spawn(get)).collect();
            for itm in tasks {
                assert_eq!(itm.join().unwrap(), get());
            }
        });
    }

    #[test]
    fn test_state_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSecretStore::new(dir.path());

        assert!(get_state_key(&store).is_err());

        let key = get_or_create_state_key(&store, dir.path()).unwrap();
        assert_eq!(key.len(), ENCRYPTION_KEY_LEN);
        assert_eq!(get_state_key(&store).unwrap(), key);
        assert_eq!(get_or_create_state_key(&store, dir.path()).unwrap(), key);

        store.delete(STATE_KEY_ACCOUNT).unwrap();
        store.add(STATE_KEY_ACCOUNT, b"short").unwrap();
        assert!(get_or_create_state_key(&store, dir.path()).is_err());

        store.delete(STATE_KEY_ACCOUNT).unwrap();
        std::fs::write(dir.path().join(DB_FILE_NAME), b"state").unwrap();
        assert!(get_or_create_state_key(&store, dir.path()).is_err());
        assert_eq!(store.get(STATE_KEY_ACCOUNT).unwrap(), None);
    }

    #[test]
    fn test_installation_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSecretStore::new(dir.path());

        assert_eq!(get_installation_id(&store).unwrap(), None);

        let id = get_or_create_installation_id(&store).unwrap();
        assert_eq!(id.len(), 36);
        assert_eq!(get_or_create_installation_id(&store).unwrap(), id);
        assert_eq!(get_installation_id(&store).unwrap(), Some(id));

        store.delete(INSTALLATION_ID_ACCOUNT).unwrap();
        store.add(INSTALLATION_ID_ACCOUNT, &[0xff]).unwrap();
        assert!(get_or_create_installation_id(&store).is_err());
    }
}

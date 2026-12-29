use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use prost::Message;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::rand::{SecureRandom, SystemRandom};

use crate::api::authv1::SessionToken;
use crate::api::configv1::state::Domain;
use crate::api::configv1::State;
use crate::api::daemonv1::DomainSettings;
use crate::error::{Error, Result};
use crate::session::get_digest;

pub const DB_FILE_NAME: &str = "octelium.db";
pub const ENCRYPTION_KEY_LEN: usize = 32;

const ENCRYPTED_STATE_PREFIX: &[u8] = b"octelium-db-v1:";
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);
const RENEWAL_LOCK_TIMEOUT: Duration = Duration::from_secs(25);
const RENEWAL_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);

pub struct Db {
    path: PathBuf,
    lock_path: PathBuf,
    key: LessSafeKey,
    lock: Mutex<()>,
}

impl Db {
    pub fn open(dir: &Path, key: &[u8]) -> Result<Self> {
        let key = UnboundKey::new(&AES_256_GCM, key).map_err(|_| {
            Error::internal(format!(
                "The encryption key must be {ENCRYPTION_KEY_LEN} bytes"
            ))
        })?;

        let ret = Self {
            path: dir.join(DB_FILE_NAME),
            lock_path: dir.join(format!("{DB_FILE_NAME}.lock")),
            key: LessSafeKey::new(key),
            lock: Mutex::new(()),
        };

        ret.with_lock(|| {
            if !ret.path.exists() {
                return ret.write(&State::default());
            }

            ret.read().map(|_| ())
        })?;

        Ok(ret)
    }

    pub fn get(&self, domain: &str) -> Result<Option<Domain>> {
        self.with_lock(|| Ok(self.read()?.domain_map.remove(domain)))
    }

    pub fn list(&self) -> Result<HashMap<String, Domain>> {
        self.with_lock(|| Ok(self.read()?.domain_map))
    }

    pub fn get_session_token(&self, domain: &str) -> Result<Option<SessionToken>> {
        Ok(self.get(domain)?.and_then(|itm| itm.session_token))
    }

    pub fn set_session_token(&self, domain: &str, arg: SessionToken) -> Result<()> {
        self.update(|state| {
            let itm = state.domain_map.entry(domain.to_string()).or_default();
            itm.session_token = Some(arg);
            itm.session_token_set_at = Some(SystemTime::now().into());
            true
        })
    }

    pub fn renew_session_token(
        &self,
        domain: &str,
        refresh_token: &str,
        arg: SessionToken,
    ) -> Result<Option<Domain>> {
        self.with_lock(|| {
            let mut state = self.read()?;
            let Some(itm) = state.domain_map.get_mut(domain) else {
                return Ok(None);
            };
            if !has_refresh_token(itm, refresh_token) {
                return Ok(Some(itm.clone()));
            }

            itm.session_token = Some(arg);
            itm.session_token_set_at = Some(SystemTime::now().into());

            let ret = itm.clone();
            self.write(&state)?;

            Ok(Some(ret))
        })
    }

    pub fn set_domain_settings(&self, domain: &str, arg: DomainSettings) -> Result<()> {
        self.update(|state| {
            let itm = state.domain_map.entry(domain.to_string()).or_default();
            itm.settings = Some(arg);
            true
        })
    }

    pub fn delete_session_token(&self, domain: &str) -> Result<()> {
        self.update(|state| match state.domain_map.get_mut(domain) {
            Some(itm) => {
                itm.session_token = None;
                itm.session_token_set_at = None;
                true
            }
            None => false,
        })
    }

    pub fn delete_stale_session_token(&self, domain: &str, refresh_token: &str) -> Result<()> {
        self.update(|state| match state.domain_map.get_mut(domain) {
            Some(itm) if has_refresh_token(itm, refresh_token) => {
                itm.session_token = None;
                itm.session_token_set_at = None;
                true
            }
            _ => false,
        })
    }

    pub fn delete(&self, domain: &str) -> Result<()> {
        self.update(|state| state.domain_map.remove(domain).is_some())
    }

    pub async fn lock_renewal(&self, domain: &str) -> Result<File> {
        let path = self.lock_path.with_file_name(format!(
            "{DB_FILE_NAME}.{}.lock",
            &get_digest(domain.as_bytes())[..16]
        ));
        let ret = open_lock_file(&path)?;
        let deadline = Instant::now() + RENEWAL_LOCK_TIMEOUT;

        while !try_lock_file(&ret, &path, deadline)? {
            tokio::time::sleep(RENEWAL_LOCK_RETRY_INTERVAL).await;
        }

        Ok(ret)
    }

    fn update(&self, f: impl FnOnce(&mut State) -> bool) -> Result<()> {
        self.with_lock(|| {
            let mut state = self.read()?;
            if !f(&mut state) {
                return Ok(());
            }

            self.write(&state)
        })
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let _guard = self.lock.lock().unwrap();
        let _file = self.lock_file()?;

        f()
    }

    fn lock_file(&self) -> Result<File> {
        let ret = open_lock_file(&self.lock_path)?;
        let deadline = Instant::now() + LOCK_TIMEOUT;

        while !try_lock_file(&ret, &self.lock_path, deadline)? {
            std::thread::sleep(LOCK_RETRY_INTERVAL);
        }

        Ok(ret)
    }

    fn read(&self) -> Result<State> {
        let data = match std::fs::read(&self.path) {
            Ok(ret) => ret,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
            Err(err) => {
                return Err(Error::internal(format!("Could not read the state: {err}")));
            }
        };

        if data.is_empty() {
            return Ok(State::default());
        }

        State::decode(self.decrypt(&data)?.as_slice())
            .map_err(|err| Error::internal(format!("Could not unmarshal the state: {err}")))
    }

    fn write(&self, state: &State) -> Result<()> {
        let data = self.encrypt(&state.encode_to_vec())?;

        write_file_atomically(&self.path, &data)
            .map_err(|err| Error::internal(format!("Could not write the state: {err}")))
    }

    fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let nonce: [u8; NONCE_LEN] = get_random_bytes(NONCE_LEN)?
            .try_into()
            .map_err(|_| Error::internal("Could not encrypt the state"))?;

        let mut data = plaintext.to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(ENCRYPTED_STATE_PREFIX),
                &mut data,
            )
            .map_err(|_| Error::internal("Could not encrypt the state"))?;

        Ok([ENCRYPTED_STATE_PREFIX, &nonce, &data].concat())
    }

    fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let (nonce, data) = ciphertext
            .strip_prefix(ENCRYPTED_STATE_PREFIX)
            .and_then(|itm| itm.split_first_chunk::<NONCE_LEN>())
            .ok_or_else(|| Error::internal("The state is not encrypted"))?;

        let mut data = data.to_vec();
        let len = self
            .key
            .open_in_place(
                Nonce::assume_unique_for_key(*nonce),
                Aad::from(ENCRYPTED_STATE_PREFIX),
                &mut data,
            )
            .map_err(|_| Error::internal("Could not decrypt the state"))?
            .len();
        data.truncate(len);

        Ok(data)
    }
}

fn has_refresh_token(arg: &Domain, refresh_token: &str) -> bool {
    arg.session_token
        .as_ref()
        .is_some_and(|itm| itm.refresh_token == refresh_token)
}

fn open_lock_file(path: &Path) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    set_private_mode(&mut opts);

    opts.open(path).map_err(|err| {
        Error::internal(format!(
            "Could not open the file lock at {}: {err}",
            path.display()
        ))
    })
}

fn try_lock_file(file: &File, path: &Path, deadline: Instant) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) if Instant::now() < deadline => Ok(false),
        Err(err) => Err(Error::internal(format!(
            "Could not acquire the file lock at {}: {err}",
            path.display()
        ))),
    }
}

pub fn get_random_bytes(len: usize) -> Result<Vec<u8>> {
    let mut ret = vec![0u8; len];
    SystemRandom::new()
        .fill(&mut ret)
        .map_err(|_| Error::internal("Could not generate random bytes"))?;

    Ok(ret)
}

pub fn write_file_atomically(path: &Path, data: &[u8]) -> std::io::Result<()> {
    do_write_file(path, data, |tmp| std::fs::rename(tmp, path))
}

pub fn create_file_atomically(path: &Path, data: &[u8]) -> std::io::Result<()> {
    do_write_file(path, data, |tmp| {
        std::fs::hard_link(tmp, path)?;
        std::fs::remove_file(tmp)
    })
}

fn do_write_file(
    path: &Path,
    data: &[u8],
    commit: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("The file has no directory"))?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.tmp-{}", uuid::Uuid::new_v4()));

    let ret = (|| {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        set_private_mode(&mut opts);

        let mut file = opts.open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);

        commit(&tmp)
    })();

    if ret.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return ret;
    }

    #[cfg(unix)]
    if let Ok(dir) = File::open(dir) {
        let _ = dir.sync_all();
    }

    Ok(())
}

#[cfg(unix)]
fn set_private_mode(opts: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;

    opts.mode(0o600);
}

#[cfg(not(unix))]
fn set_private_mode(_opts: &mut OpenOptions) {}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; ENCRYPTION_KEY_LEN] = [7; ENCRYPTION_KEY_LEN];

    fn get_token(arg: &str) -> SessionToken {
        SessionToken {
            access_token: format!("access-{arg}"),
            refresh_token: format!("refresh-{arg}"),
            expires_in: 3600,
            refresh_token_expires_in: 7200,
        }
    }

    #[test]
    fn test_db() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &KEY).unwrap();

        assert!(db.list().unwrap().is_empty());
        assert!(db.get("example.com").unwrap().is_none());

        db.set_session_token("example.com", get_token("1")).unwrap();
        db.set_domain_settings(
            "example.com",
            DomainSettings {
                domain: "example.com".to_string(),
                auto_connect: true,
                connection_options: None,
            },
        )
        .unwrap();

        {
            let itm = db.get("example.com").unwrap().unwrap();
            assert_eq!(itm.session_token, Some(get_token("1")));
            assert!(itm.session_token_set_at.is_some());
            assert!(itm.settings.unwrap().auto_connect);
        }

        db.delete_stale_session_token("example.com", "refresh-2")
            .unwrap();
        assert!(db.get_session_token("example.com").unwrap().is_some());
        db.delete_stale_session_token("example.com", "refresh-1")
            .unwrap();
        assert!(db.get_session_token("example.com").unwrap().is_none());

        db.set_session_token("example.com", get_token("2")).unwrap();
        db.delete_session_token("example.com").unwrap();
        assert!(db.get_session_token("example.com").unwrap().is_none());
        assert!(db.get("example.com").unwrap().unwrap().settings.is_some());

        db.delete("example.com").unwrap();
        db.delete("example.com").unwrap();
        assert!(db.list().unwrap().is_empty());
    }

    #[test]
    fn test_renew_session_token() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path(), &KEY).unwrap();

        let renew = |refresh_token: &str| {
            db.renew_session_token("example.com", refresh_token, get_token("renewed"))
                .unwrap()
        };

        assert!(renew("refresh-1").is_none());
        assert!(db.list().unwrap().is_empty());

        db.set_session_token("example.com", get_token("1")).unwrap();
        let ret = renew("refresh-1").unwrap();
        assert_eq!(ret.session_token, Some(get_token("renewed")));
        assert_eq!(db.get("example.com").unwrap(), Some(ret));

        db.set_session_token("example.com", get_token("2")).unwrap();
        assert_eq!(
            renew("refresh-1").unwrap().session_token,
            Some(get_token("2"))
        );

        db.delete_session_token("example.com").unwrap();
        assert!(renew("refresh-2").unwrap().session_token.is_none());
        assert!(db.get_session_token("example.com").unwrap().is_none());
    }

    #[tokio::test]
    async fn test_lock_renewal() {
        let dir = tempfile::tempdir().unwrap();
        let db1 = Db::open(dir.path(), &KEY).unwrap();
        let db2 = Db::open(dir.path(), &KEY).unwrap();

        let lock = db1.lock_renewal("example.com").await.unwrap();
        drop(db2.lock_renewal("example.org").await.unwrap());

        let ret =
            tokio::time::timeout(Duration::from_millis(200), db2.lock_renewal("example.com")).await;
        assert!(ret.is_err());

        drop(lock);
        db2.lock_renewal("example.com").await.unwrap();
    }

    #[test]
    fn test_db_encryption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_FILE_NAME);

        {
            let db = Db::open(dir.path(), &KEY).unwrap();
            db.set_session_token("example.com", get_token("1")).unwrap();
        }

        let data = std::fs::read(&path).unwrap();
        assert!(data.starts_with(ENCRYPTED_STATE_PREFIX));
        for itm in ["example.com", "access-1", "refresh-1"] {
            assert!(!data
                .windows(itm.len())
                .any(|window| window == itm.as_bytes()));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        assert_eq!(
            Db::open(dir.path(), &KEY)
                .unwrap()
                .get_session_token("example.com")
                .unwrap(),
            Some(get_token("1"))
        );

        assert!(Db::open(dir.path(), &[8; ENCRYPTION_KEY_LEN]).is_err());
        assert!(Db::open(dir.path(), &[7; 16]).is_err());

        std::fs::write(&path, b"plaintext").unwrap();
        assert!(Db::open(dir.path(), &KEY).is_err());

        let mut data = data;
        *data.last_mut().unwrap() ^= 1;
        std::fs::write(&path, data).unwrap();
        assert!(Db::open(dir.path(), &KEY).is_err());
    }

    #[test]
    fn test_db_concurrent() {
        let dir = tempfile::tempdir().unwrap();

        std::thread::scope(|s| {
            for idx in 0..8 {
                let dir = dir.path();
                s.spawn(move || {
                    let db = Db::open(dir, &KEY).unwrap();
                    db.set_session_token(&format!("{idx}.example.com"), get_token("1"))
                        .unwrap();
                });
            }
        });

        let db = Db::open(dir.path(), &KEY).unwrap();
        assert_eq!(db.list().unwrap().len(), 8);

        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|itm| itm.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["octelium.db", "octelium.db.lock"]);
    }
}

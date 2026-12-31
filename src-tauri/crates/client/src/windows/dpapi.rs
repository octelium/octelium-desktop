use std::io;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

use crate::error::{Error, Result};
use crate::secret::{FileSecretStore, SecretStore};

pub struct DpapiSecretStore {
    store: FileSecretStore,
}

impl DpapiSecretStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            store: FileSecretStore::new(dir),
        }
    }
}

impl SecretStore for DpapiSecretStore {
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>> {
        let Some(ret) = self.store.get(account)? else {
            return Ok(None);
        };

        unprotect(account, &ret).map(Some).map_err(|err| {
            Error::internal(format!(
                "Could not decrypt the secret {account}. It can only be decrypted by the Windows account that has stored it: {err}"
            ))
        })
    }

    fn add(&self, account: &str, data: &[u8]) -> Result<bool> {
        let data = protect(account, data).map_err(|err| {
            Error::internal(format!("Could not encrypt the secret {account}: {err}"))
        })?;

        self.store.add(account, &data)
    }

    fn delete(&self, account: &str) -> Result<()> {
        self.store.delete(account)
    }
}

fn protect(account: &str, data: &[u8]) -> io::Result<Vec<u8>> {
    let mut ret = CRYPT_INTEGER_BLOB::default();
    let is_ok = unsafe {
        CryptProtectData(
            &get_blob(data)?,
            std::ptr::null(),
            &get_blob(account.as_bytes())?,
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut ret,
        )
    };

    take_blob(is_ok != 0, ret)
}

fn unprotect(account: &str, data: &[u8]) -> io::Result<Vec<u8>> {
    let mut ret = CRYPT_INTEGER_BLOB::default();
    let is_ok = unsafe {
        CryptUnprotectData(
            &get_blob(data)?,
            std::ptr::null_mut(),
            &get_blob(account.as_bytes())?,
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut ret,
        )
    };

    take_blob(is_ok != 0, ret)
}

fn get_blob(arg: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
    Ok(CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(arg.len()).map_err(io::Error::other)?,
        pbData: arg.as_ptr().cast_mut(),
    })
}

fn take_blob(is_ok: bool, arg: CRYPT_INTEGER_BLOB) -> io::Result<Vec<u8>> {
    if !is_ok {
        return Err(io::Error::last_os_error());
    }

    if arg.pbData.is_null() {
        return Ok(Vec::new());
    }

    unsafe {
        let ret = std::slice::from_raw_parts(arg.pbData, arg.cbData as usize).to_vec();
        std::ptr::write_bytes(arg.pbData, 0, arg.cbData as usize);
        LocalFree(arg.pbData.cast());

        Ok(ret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::{get_or_create_state_key, get_state_key, STATE_KEY_ACCOUNT};

    #[test]
    fn test_dpapi_secret_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = DpapiSecretStore::new(dir.path());

        assert_eq!(store.get("key").unwrap(), None);

        assert!(store.add("key", b"value").unwrap());
        assert!(!store.add("key", b"value-2").unwrap());
        assert_eq!(store.get("key").unwrap(), Some(b"value".to_vec()));

        let data = std::fs::read(dir.path().join("key")).unwrap();
        assert!(!data.windows(5).any(|itm| itm == b"value"));

        std::fs::copy(dir.path().join("key"), dir.path().join("key-2")).unwrap();
        assert!(store.get("key-2").is_err());

        store.delete("key").unwrap();
        assert_eq!(store.get("key").unwrap(), None);
    }

    #[test]
    fn test_state_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = DpapiSecretStore::new(dir.path());

        let key = get_or_create_state_key(&store, dir.path()).unwrap();
        assert_eq!(get_state_key(&store).unwrap(), key);

        std::fs::write(dir.path().join(STATE_KEY_ACCOUNT), &key).unwrap();
        assert!(get_or_create_state_key(&store, dir.path()).is_err());
    }
}

mod listener;
mod security;
mod user;

use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use octelium_client::secret::SecretStore;
use octelium_client::windows::dpapi::DpapiSecretStore;
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_MORE_DATA};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, WRITE_DAC,
};
use windows_sys::Win32::System::SystemInformation::{
    ComputerNamePhysicalDnsHostname, GetComputerNameExW,
};

use security::{from_wide, get_owner, set_dacl, to_wide, SecurityDescriptor};

pub use listener::Listener;
pub use user::User;

pub const DEFAULT_ADDRESS: &str = r"\\.\pipe\octelium-daemon";

const PRIVATE_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)";

pub fn get_default_home_dir() -> PathBuf {
    std::env::var_os("ProgramData")
        .filter(|itm| !itm.is_empty())
        .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from)
        .join("Octelium Desktop")
        .join("daemon-state")
}

pub fn create_private_dir(path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }

    let descriptor = SecurityDescriptor::new(PRIVATE_DIR_SDDL)?;
    let is_created = unsafe {
        CreateDirectoryW(
            to_wide(path.as_os_str()).as_ptr(),
            &descriptor.get_attributes(),
        )
    };
    if is_created != 0 {
        return Ok(());
    }

    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
        return Err(err);
    }

    let dir = std::fs::OpenOptions::new()
        .access_mode(FILE_GENERIC_READ | WRITE_DAC)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;

    let info = dir.metadata()?;
    if !info.is_dir() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("It is not a directory"));
    }

    let owner = get_owner(dir.as_raw_handle())?;
    if !owner.is_trusted(&User::current()?) {
        return Err(io::Error::other(format!(
            "It is owned by the untrusted OS user {}",
            owner.id()
        )));
    }

    set_dacl(dir.as_raw_handle(), &descriptor)
}

pub fn new_secret_store(dir: &Path) -> impl SecretStore {
    DpapiSecretStore::new(dir)
}

pub fn get_hostname() -> String {
    let mut len = 0;
    unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            std::ptr::null_mut(),
            &mut len,
        )
    };
    if io::Error::last_os_error().raw_os_error() != Some(ERROR_MORE_DATA as i32) {
        return String::new();
    }

    let mut ret = vec![0u16; len as usize];
    let is_ok =
        unsafe { GetComputerNameExW(ComputerNamePhysicalDnsHostname, ret.as_mut_ptr(), &mut len) };
    if is_ok == 0 {
        return String::new();
    }

    from_wide(&ret)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_private_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("users");

        let get_dacl = |path: &Path| {
            let dir = std::fs::OpenOptions::new()
                .access_mode(FILE_GENERIC_READ)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
                .unwrap();
            security::get_dacl(dir.as_raw_handle()).unwrap()
        };

        create_private_dir(&path).unwrap();
        let dacl = get_dacl(&path);
        assert!(dacl.starts_with("D:P"), "{dacl}");
        for itm in [";SY)", ";BA)", ";OW)"] {
            assert!(dacl.contains(itm), "{dacl}");
        }
        assert_eq!(dacl.matches("(A;").count(), 3, "{dacl}");

        std::fs::write(path.join("file"), b"data").unwrap();
        create_private_dir(&path).unwrap();
        assert_eq!(std::fs::read(path.join("file")).unwrap(), b"data");

        let path = dir.path().join("state");
        assert!(!get_dacl(&path).starts_with("D:P"));
        create_private_dir(&path).unwrap();
        assert!(get_dacl(&path).starts_with("D:P"));

        assert!(create_private_dir(&path.join("users").join("file")).is_err());
    }

    #[test]
    fn test_get_hostname() {
        assert!(!get_hostname().is_empty());
        assert!(!get_hostname().contains('\0'));
    }

    #[test]
    fn test_get_default_home_dir() {
        assert!(get_default_home_dir().is_absolute());
        assert!(get_default_home_dir().ends_with(r"Octelium Desktop\daemon-state"));
    }
}

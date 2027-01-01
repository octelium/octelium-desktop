use std::io;
use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_DATA, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegOpenCurrentUser, RegOpenKeyExW, RegOpenUserClassesRoot, RegQueryValueExW, HKEY,
    HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, HKEY_USERS, KEY_QUERY_VALUE,
    KEY_READ, KEY_WOW64_64KEY, REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ, REG_QWORD, REG_SZ,
};

use super::identity::Identity;
use super::to_wide;
use crate::api::authv1::device_probe::ReadRegistry;
use crate::api::authv1::device_probe_result::{List, Status, Value};
use crate::api::authv1::DeviceProbeResult;
use crate::device::probe::{new_status, new_value, DEFAULT_MAX_OUTPUT};

pub struct Hive {
    key: HKEY,
    is_owned: bool,
}

impl Hive {
    pub fn new(key: HKEY) -> Self {
        Self {
            key,
            is_owned: false,
        }
    }

    fn open(key: HKEY, identity: &Identity) -> io::Result<Self> {
        let Some(token) = identity.token() else {
            return Ok(Self::new(key));
        };

        let mut ret: HKEY = std::ptr::null_mut();
        match key {
            HKEY_CURRENT_USER => check_code(unsafe { RegOpenCurrentUser(KEY_READ, &mut ret) })?,
            HKEY_CLASSES_ROOT => check_code(unsafe {
                RegOpenUserClassesRoot(token.as_raw_handle(), 0, KEY_READ, &mut ret)
            })?,
            _ => return Ok(Self::new(key)),
        }

        Ok(Self {
            key: ret,
            is_owned: true,
        })
    }
}

impl Drop for Hive {
    fn drop(&mut self) {
        if self.is_owned {
            unsafe { RegCloseKey(self.key) };
        }
    }
}

pub struct Key {
    key: HKEY,
}

impl Key {
    pub fn open(hive: &Hive, path: &str) -> io::Result<Self> {
        let mut key: HKEY = std::ptr::null_mut();
        check_code(unsafe {
            RegOpenKeyExW(
                hive.key,
                to_wide(path).as_ptr(),
                0,
                KEY_QUERY_VALUE | KEY_WOW64_64KEY,
                &mut key,
            )
        })?;

        Ok(Self { key })
    }

    pub fn get_string(&self, name: &str) -> io::Result<String> {
        match self.get_value(name)? {
            (REG_SZ | REG_EXPAND_SZ, data) => Ok(get_string(&data)),
            _ => Err(get_invalid_data_error()),
        }
    }

    fn get_info(&self, name: &str) -> io::Result<(u32, u32)> {
        let mut typ = 0;
        let mut len = 0;
        check_code(unsafe {
            RegQueryValueExW(
                self.key,
                to_wide(name).as_ptr(),
                std::ptr::null(),
                &mut typ,
                std::ptr::null_mut(),
                &mut len,
            )
        })?;

        Ok((typ, len))
    }

    pub fn get_value(&self, name: &str) -> io::Result<(u32, Vec<u8>)> {
        let (_, mut len) = self.get_info(name)?;

        loop {
            let mut typ = 0;
            let mut ret = vec![0u8; len as usize];
            let code = unsafe {
                RegQueryValueExW(
                    self.key,
                    to_wide(name).as_ptr(),
                    std::ptr::null(),
                    &mut typ,
                    ret.as_mut_ptr(),
                    &mut len,
                )
            };
            if code == ERROR_MORE_DATA {
                continue;
            }
            check_code(code)?;

            ret.truncate(len as usize);
            return Ok((typ, ret));
        }
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.key) };
    }
}

pub fn read(arg: &ReadRegistry, identity: &Identity) -> io::Result<DeviceProbeResult> {
    let (hive, path) = match split_hive(&arg.key) {
        Ok(ret) => ret,
        Err(err) => return Ok(new_status(Status::Failed, &err)),
    };

    let key = Key::open(&Hive::open(hive, identity)?, &path)?;

    let (typ, len) = key.get_info(&arg.name)?;
    if !is_parsed(typ) && len as usize > DEFAULT_MAX_OUTPUT {
        return Ok(new_status(
            Status::Failed,
            &format!("registry value is too large: {len} bytes"),
        ));
    }

    let (typ, data) = key.get_value(&arg.name)?;
    let value = match typ {
        REG_SZ | REG_EXPAND_SZ => Value::Text(get_string(&data)),
        REG_MULTI_SZ => Value::List(List {
            items: get_strings(&data),
        }),
        REG_DWORD => Value::Text(
            u32::from_le_bytes(data.try_into().map_err(|_| get_invalid_data_error())?).to_string(),
        ),
        REG_QWORD => Value::Text(
            u64::from_le_bytes(data.try_into().map_err(|_| get_invalid_data_error())?).to_string(),
        ),
        _ => Value::Data(data),
    };

    Ok(new_value(value))
}

fn is_parsed(typ: u32) -> bool {
    matches!(
        typ,
        REG_SZ | REG_EXPAND_SZ | REG_MULTI_SZ | REG_DWORD | REG_QWORD
    )
}

fn split_hive(key: &str) -> Result<(HKEY, String), String> {
    let key = key.replace('/', r"\");
    let Some((hive, path)) = key.split_once('\\') else {
        return Err(format!("invalid registry key: {key}"));
    };

    let hive = match hive.to_uppercase().as_str() {
        "HKLM" | "HKEY_LOCAL_MACHINE" => HKEY_LOCAL_MACHINE,
        "HKCU" | "HKEY_CURRENT_USER" => HKEY_CURRENT_USER,
        "HKCR" | "HKEY_CLASSES_ROOT" => HKEY_CLASSES_ROOT,
        "HKU" | "HKEY_USERS" => HKEY_USERS,
        _ => return Err(format!("unsupported registry hive: {hive}")),
    };

    Ok((hive, path.to_string()))
}

fn get_wide(arg: &[u8]) -> Vec<u16> {
    arg.as_chunks()
        .0
        .iter()
        .map(|itm| u16::from_le_bytes(*itm))
        .collect()
}

pub fn get_string(arg: &[u8]) -> String {
    let ret = get_wide(arg);
    let len = ret.iter().position(|itm| *itm == 0).unwrap_or(ret.len());

    String::from_utf16_lossy(&ret[..len])
}

pub fn get_strings(arg: &[u8]) -> Vec<String> {
    let ret = get_wide(arg);
    let ret = ret.strip_suffix(&[0]).unwrap_or(&ret);
    let ret = ret.strip_suffix(&[0]).unwrap_or(ret);
    if ret.is_empty() {
        return Vec::new();
    }

    ret.split(|itm| *itm == 0)
        .map(String::from_utf16_lossy)
        .collect()
}

fn get_invalid_data_error() -> io::Error {
    io::Error::from_raw_os_error(ERROR_INVALID_DATA as i32)
}

fn check_code(code: WIN32_ERROR) -> io::Result<()> {
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code as i32));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn do_read(key: &str, name: &str) -> DeviceProbeResult {
        let arg = ReadRegistry {
            key: key.to_string(),
            name: name.to_string(),
        };

        match read(&arg, &Identity::new(None).unwrap()) {
            Ok(ret) => ret,
            Err(err) if err.kind() == io::ErrorKind::NotFound => new_status(Status::NotFound, ""),
            Err(err) => panic!("{err}"),
        }
    }

    #[test]
    fn test_split_hive() {
        for (arg, hive, path) in [
            (
                r"HKLM\SOFTWARE\Vendor",
                HKEY_LOCAL_MACHINE,
                r"SOFTWARE\Vendor",
            ),
            (
                "HKEY_CURRENT_USER/Software/Vendor",
                HKEY_CURRENT_USER,
                r"Software\Vendor",
            ),
            (r"hkcr\.txt", HKEY_CLASSES_ROOT, ".txt"),
            (r"HKU\.DEFAULT", HKEY_USERS, ".DEFAULT"),
        ] {
            assert_eq!(split_hive(arg).unwrap(), (hive, path.to_string()));
        }

        assert_eq!(
            split_hive("HKLM").unwrap_err(),
            "invalid registry key: HKLM"
        );
        assert_eq!(
            split_hive(r"HKXX\SOFTWARE").unwrap_err(),
            "unsupported registry hive: HKXX"
        );
    }

    #[test]
    fn test_get_strings() {
        let get_data = |arg: &str| {
            arg.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };

        assert_eq!(get_string(&get_data("abc\0def")), "abc");
        assert_eq!(get_string(&get_data("abc")), "abc");
        assert_eq!(get_strings(&get_data("abc\0def\0\0")), ["abc", "def"]);
        assert_eq!(get_strings(&get_data("abc\0")), ["abc"]);
        assert!(get_strings(&get_data("\0")).is_empty());
        assert!(get_strings(&[]).is_empty());
    }

    #[test]
    fn test_read() {
        let key = r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion";

        let ret = do_read(key, "ProductName");
        assert_eq!(ret.status(), Status::Ok);
        match ret.value {
            Some(Value::Text(itm)) => assert!(!itm.is_empty() && !itm.contains('\0')),
            itm => panic!("Unexpected value: {itm:?}"),
        }

        let ret = do_read(key, "CurrentMajorVersionNumber");
        assert_eq!(ret.status(), Status::Ok);
        match ret.value {
            Some(Value::Text(itm)) => assert!(itm.parse::<u64>().is_ok()),
            itm => panic!("Unexpected value: {itm:?}"),
        }

        assert_eq!(
            do_read(key, "OcteliumMissingValue").status(),
            Status::NotFound
        );
        assert_eq!(
            do_read(r"HKLM\SOFTWARE\OcteliumMissingKey", "Name").status(),
            Status::NotFound
        );
        assert_eq!(do_read("HKLM", "Name").status(), Status::Failed);
    }
}

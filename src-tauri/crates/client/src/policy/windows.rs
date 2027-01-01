use std::io;

use windows_sys::Win32::Foundation::ERROR_KEY_DELETED;
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ, REG_QWORD, REG_SZ,
};

use super::Value;
use crate::device::windows_registry::{get_string, get_strings, Hive, Key};

const POLICY_KEY: &str = r"SOFTWARE\Policies\Octelium\Desktop";

pub struct Store {
    key: io::Result<Key>,
}

impl Store {
    pub fn new() -> Self {
        Self {
            key: Key::open(&Hive::new(HKEY_LOCAL_MACHINE), POLICY_KEY),
        }
    }

    pub fn get(&self, name: &str) -> Option<Value> {
        let ret = match &self.key {
            Ok(key) => key.get_value(name),
            Err(err) if is_missing(err) => return None,
            Err(_) => return Some(Value::Invalid),
        };

        match ret {
            Ok((typ, data)) => Some(get_value(typ, data)),
            Err(err) if is_missing(&err) => None,
            Err(_) => Some(Value::Invalid),
        }
    }
}

fn is_missing(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(ERROR_KEY_DELETED as i32)
}

fn get_value(typ: u32, data: Vec<u8>) -> Value {
    match typ {
        REG_SZ | REG_EXPAND_SZ => Value::String(get_string(&data)),
        REG_MULTI_SZ => Value::List(get_strings(&data)),
        REG_DWORD => data.try_into().map_or(Value::Invalid, |itm| {
            Value::Integer(u32::from_le_bytes(itm).into())
        }),
        REG_QWORD => data
            .try_into()
            .ok()
            .and_then(|itm| u64::from_le_bytes(itm).try_into().ok())
            .map_or(Value::Invalid, Value::Integer),
        _ => Value::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::System::Registry::REG_BINARY;

    use super::*;

    #[test]
    fn test_get_value() {
        let get_data = |arg: &str| {
            arg.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };

        for (typ, data, expected) in [
            (
                REG_SZ,
                get_data("example.com\0"),
                Value::String("example.com".to_string()),
            ),
            (
                REG_MULTI_SZ,
                get_data("example.com\0example.org\0\0"),
                Value::List(vec!["example.com".to_string(), "example.org".to_string()]),
            ),
            (REG_DWORD, vec![1, 0, 0, 0], Value::Integer(1)),
            (REG_DWORD, vec![1], Value::Invalid),
            (REG_QWORD, vec![0; 8], Value::Integer(0)),
            (REG_QWORD, vec![0xff; 8], Value::Invalid),
            (REG_BINARY, vec![1], Value::Invalid),
        ] {
            assert_eq!(get_value(typ, data), expected);
        }
    }

    #[test]
    fn test_unmanaged_value() {
        assert_eq!(Store::new().get("OcteliumMissingValue"), None);
    }
}

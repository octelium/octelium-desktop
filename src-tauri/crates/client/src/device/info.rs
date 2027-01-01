use std::io;

use super::platform;
use crate::api::authv1::register_device_request::{info::OsType, Info};
use crate::session::get_digest;

const MIN_SERIAL_NUMBER_LEN: usize = 6;
const MAX_HOSTNAME_LEN: usize = 32;
const MAX_MAC_ADDRESSES: usize = 16;

const INVALID_SERIAL_NUMBERS: &[&str] = &[
    "default string",
    "to be filled by o.e.m.",
    "system serial number",
    "chassis serial number",
    "not specified",
    "not applicable",
    "0123456789",
    "123456789",
    "null",
    "none",
    "invalid",
    "unknown",
];

const VIRTUAL_INTERFACES: &[&str] = &[
    "veth",
    "docker",
    "virbr",
    "vmnet",
    "vboxnet",
    "tun",
    "tap",
    "wg",
    "container",
    "octelium",
    "bridge",
    "lo",
    "awdl",
    "llw",
    "utun",
    "virtual",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub id: String,
    pub serial_number: String,
    pub hostname: String,
    pub mac_addresses: Vec<String>,
}

impl DeviceInfo {
    pub fn to_pb(&self) -> Info {
        let os_type = if cfg!(target_os = "macos") {
            OsType::Mac
        } else if cfg!(target_os = "windows") {
            OsType::Windows
        } else {
            OsType::Linux
        };

        Info {
            os_type: os_type as i32,
            hostname: get_device_hostname(&self.hostname),
            id: self.id.clone(),
            serial_number: self.serial_number.clone(),
            mac_addresses: self
                .mac_addresses
                .iter()
                .take(MAX_MAC_ADDRESSES)
                .cloned()
                .collect(),
        }
    }
}

pub(super) struct Interface {
    pub name: String,
    pub is_loopback: bool,
    pub address: Vec<u8>,
}

pub fn get_device_info() -> io::Result<DeviceInfo> {
    Ok(DeviceInfo {
        id: get_digest(get_os_installation_id()?.as_bytes()),
        serial_number: get_serial_number()?,
        hostname: platform::get_hostname()?,
        mac_addresses: get_mac_addresses()?,
    })
}

pub fn get_serial_number() -> io::Result<String> {
    let ret = platform::get_serial_number()?;
    let ret = ret.trim();
    if is_invalid_serial_number(ret) {
        return Ok(String::new());
    }

    Ok(ret.to_string())
}

pub fn get_hardware_uuid() -> io::Result<String> {
    Ok(platform::get_hardware_uuid()?.trim().to_lowercase())
}

pub fn get_os_installation_id() -> io::Result<String> {
    let ret = platform::get_os_installation_id()?;
    if ret.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "The machine ID is empty",
        ));
    }

    Ok(ret)
}

pub fn get_mac_addresses() -> io::Result<Vec<String>> {
    Ok(platform::get_interfaces()?
        .into_iter()
        .filter(|itm| {
            !itm.is_loopback
                && !is_virtual_interface(&itm.name)
                && is_usable_mac_address(&itm.address)
        })
        .map(|itm| get_mac_address(&itm.address))
        .collect())
}

pub(super) fn is_invalid_serial_number(arg: &str) -> bool {
    let arg = arg.trim().to_lowercase();

    arg.len() < MIN_SERIAL_NUMBER_LEN
        || INVALID_SERIAL_NUMBERS.contains(&arg.as_str())
        || arg.chars().all(|c| c == '0')
        || arg.chars().all(|c| c == 'f')
}

fn is_virtual_interface(name: &str) -> bool {
    let name = name.to_lowercase();

    VIRTUAL_INTERFACES.iter().any(|itm| name.contains(itm))
}

fn is_usable_mac_address(arg: &[u8]) -> bool {
    arg.len() == 6 && arg[0] & 0x03 == 0 && arg.iter().any(|itm| *itm != 0)
}

fn get_mac_address(arg: &[u8]) -> String {
    arg.iter()
        .map(|itm| format!("{itm:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn get_device_hostname(arg: &str) -> String {
    let arg = arg.trim();
    if arg.len() <= MAX_HOSTNAME_LEN {
        return arg.to_string();
    }

    let end = arg
        .char_indices()
        .map(|(idx, c)| idx + c.len_utf8())
        .take_while(|end| *end <= MAX_HOSTNAME_LEN)
        .last()
        .unwrap_or_default();

    arg[..end].trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_invalid_serial_number() {
        for (arg, expected) in [
            ("", true),
            ("   ", true),
            ("12345", true),
            ("0", true),
            ("000000000000", true),
            ("FFFFFFFF", true),
            ("Default string", true),
            ("To Be Filled By O.E.M.", true),
            ("System Serial Number", true),
            ("Chassis Serial Number", true),
            ("Not Specified", true),
            ("0123456789", true),
            ("123456789", true),
            ("None", true),
            ("UNKNOWN", true),
            ("C02XK1ABJHD3", false),
            ("  PF2ABCDE ", false),
            ("VMware-56 4d 12 34", false),
            ("0000000001", false),
        ] {
            assert_eq!(is_invalid_serial_number(arg), expected, "{arg}");
        }
    }

    #[test]
    fn test_is_usable_mac_address() {
        for (arg, expected) in [
            (&[0x00, 0x1a, 0x2b, 0x3c, 0x4d, 0x5e][..], true),
            (&[0xa4, 0x83, 0xe7, 0x12, 0x34, 0x56], true),
            (&[0x02, 0x42, 0xac, 0x11, 0x00, 0x02], false),
            (&[0xda, 0xa1, 0x19, 0x12, 0x34, 0x56], false),
            (&[0x01, 0x00, 0x5e, 0x00, 0x00, 0x01], false),
            (&[0xff; 6], false),
            (&[0x00; 6], false),
            (&[0x04; 20], false),
            (&[], false),
        ] {
            assert_eq!(is_usable_mac_address(arg), expected, "{arg:?}");
        }
    }

    #[test]
    fn test_is_virtual_interface() {
        for (arg, expected) in [
            ("veth1234", true),
            ("docker0", true),
            ("br-octelium", true),
            ("utun4", true),
            ("vEthernet (Default Switch)", true),
            ("Local Area Connection", true),
            ("eth0", false),
            ("en0", false),
            ("wlp2s0", false),
            ("Wi-Fi", false),
        ] {
            assert_eq!(is_virtual_interface(arg), expected, "{arg}");
        }
    }

    #[test]
    fn test_get_mac_address() {
        assert_eq!(
            get_mac_address(&[0x00, 0x1a, 0x2b, 0x3c, 0x4d, 0x5e]),
            "00:1a:2b:3c:4d:5e"
        );
    }

    #[test]
    fn test_get_device_hostname() {
        assert_eq!(get_device_hostname(" mac "), "mac");
        assert_eq!(get_device_hostname(&"a".repeat(40)), "a".repeat(32));
        assert_eq!(get_device_hostname(&"é".repeat(20)), "é".repeat(16));
        assert_eq!(
            get_device_hostname(&format!("a{}", "é".repeat(20))),
            format!("a{}", "é".repeat(15))
        );
    }

    #[test]
    fn test_to_pb() {
        let info = DeviceInfo {
            id: get_digest(b"machine"),
            serial_number: "C02XK1ABJHD3".to_string(),
            hostname: "a".repeat(40),
            mac_addresses: (0..20)
                .map(|itm| format!("00:1a:2b:3c:4d:{itm:02x}"))
                .collect(),
        };

        let ret = info.to_pb();
        assert_eq!(ret.id, info.id);
        assert_eq!(ret.serial_number, "C02XK1ABJHD3");
        assert_eq!(ret.hostname, "a".repeat(32));
        assert_eq!(ret.mac_addresses, info.mac_addresses[..16]);
        assert_ne!(ret.os_type(), OsType::Unknown);
    }

    #[test]
    fn test_get_device_info() {
        let info = match get_device_info() {
            Ok(ret) => ret,
            Err(err) => {
                println!("Could not get the device info in this environment: {err}");
                return;
            }
        };

        assert_eq!(
            info.id,
            get_digest(get_os_installation_id().unwrap().as_bytes())
        );
        assert_eq!(info.id.len(), 64);
        assert!(!info.hostname.is_empty());
        assert!(info.serial_number.is_empty() || !is_invalid_serial_number(&info.serial_number));
        assert_eq!(info.mac_addresses, get_mac_addresses().unwrap());
    }
}

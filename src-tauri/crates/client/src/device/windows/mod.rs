pub mod command;
pub mod identity;
pub mod registry;
mod smbios;

use std::io;

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
    IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;
use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows_sys::Win32::System::SystemInformation::{
    ComputerNamePhysicalDnsHostname, GetComputerNameExW,
};

use self::registry::{Hive, Key};
use super::info::Interface;

const ADAPTERS_BUFFER_LEN: u32 = 16 * 1024;
const MAX_ADAPTERS_ATTEMPTS: usize = 5;

pub fn get_serial_number() -> io::Result<String> {
    Ok(smbios::get_system_info()?.serial_number)
}

pub fn get_hardware_uuid() -> io::Result<String> {
    Ok(smbios::get_system_info()?.uuid)
}

pub fn get_os_installation_id() -> io::Result<String> {
    Key::open(
        &Hive::new(HKEY_LOCAL_MACHINE),
        r"SOFTWARE\Microsoft\Cryptography",
    )?
    .get_string("MachineGuid")
}

pub fn get_hostname() -> io::Result<String> {
    let mut len = 0;
    unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            std::ptr::null_mut(),
            &mut len,
        );
    }

    let mut buf = vec![0u16; len as usize];
    check(unsafe {
        GetComputerNameExW(ComputerNamePhysicalDnsHostname, buf.as_mut_ptr(), &mut len)
    })?;

    Ok(String::from_utf16_lossy(&buf[..len as usize]))
}

pub fn get_interfaces() -> io::Result<Vec<Interface>> {
    let mut len = ADAPTERS_BUFFER_LEN;

    for _ in 0..MAX_ADAPTERS_ATTEMPTS {
        let mut buf = vec![0u64; (len as usize).div_ceil(size_of::<u64>())];
        let adapters = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();

        let code = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC),
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                std::ptr::null(),
                adapters,
                &mut len,
            )
        };

        match code {
            ERROR_SUCCESS => return Ok(unsafe { read_interfaces(adapters) }),
            ERROR_BUFFER_OVERFLOW => {}
            _ => return Err(io::Error::from_raw_os_error(code as i32)),
        }
    }

    Err(io::Error::from_raw_os_error(ERROR_BUFFER_OVERFLOW as i32))
}

unsafe fn read_interfaces(arg: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<Interface> {
    let mut ret = Vec::new();
    let mut cur = arg;

    while let Some(itm) = cur.as_ref() {
        let len = (itm.PhysicalAddressLength as usize).min(itm.PhysicalAddress.len());

        ret.push(Interface {
            name: get_string(itm.FriendlyName),
            is_loopback: itm.IfType == IF_TYPE_SOFTWARE_LOOPBACK,
            address: itm.PhysicalAddress[..len].to_vec(),
        });
        cur = itm.Next;
    }

    ret
}

pub unsafe fn get_string(arg: *const u16) -> String {
    if arg.is_null() {
        return String::new();
    }

    let mut len = 0;
    while *arg.add(len) != 0 {
        len += 1;
    }

    String::from_utf16_lossy(std::slice::from_raw_parts(arg, len))
}

pub fn to_wide(arg: &str) -> Vec<u16> {
    arg.encode_utf16().chain([0]).collect()
}

pub fn check(ret: BOOL) -> io::Result<()> {
    if ret == 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_windows_device() {
        assert_eq!(get_os_installation_id().unwrap().len(), 36);
        assert!(!get_hostname().unwrap().is_empty());
        assert!(!get_interfaces().unwrap().is_empty());
    }

    #[test]
    fn test_windows_hardware() {
        let get_property = |class: &str, name: &str| {
            let out = std::process::Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg(format!("(Get-CimInstance {class}).{name}"))
                .output()
                .unwrap();
            assert!(out.status.success());

            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };

        assert_eq!(
            get_serial_number().unwrap().trim(),
            get_property("Win32_BIOS", "SerialNumber")
        );
        assert_eq!(
            get_hardware_uuid().unwrap(),
            get_property("Win32_ComputerSystemProduct", "UUID")
        );
    }
}

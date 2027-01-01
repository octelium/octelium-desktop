use std::ffi::{c_char, c_void, CStr};
use std::io;

use core_foundation::base::{kCFAllocatorDefault, CFAllocatorRef, CFType, CFTypeRef, TCFType};
use core_foundation::dictionary::CFMutableDictionaryRef;
use core_foundation::string::{CFString, CFStringRef};

pub use super::unix::{command, get_hostname, get_interfaces, identity};

const PLATFORM_EXPERT: &CStr = c"IOPlatformExpertDevice";

type IoObject = u32;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFMutableDictionaryRef;
    fn IOServiceGetMatchingService(port: u32, matching: *const c_void) -> IoObject;
    fn IORegistryEntryCreateCFProperty(
        entry: IoObject,
        key: CFStringRef,
        allocator: CFAllocatorRef,
        options: u32,
    ) -> CFTypeRef;
    fn IOObjectRelease(object: IoObject) -> i32;
}

pub fn get_serial_number() -> io::Result<String> {
    get_platform_property("IOPlatformSerialNumber")
}

pub fn get_hardware_uuid() -> io::Result<String> {
    get_platform_property("IOPlatformUUID")
}

pub fn get_os_installation_id() -> io::Result<String> {
    Ok(get_platform_property("IOPlatformUUID")?.trim().to_string())
}

fn get_platform_property(name: &str) -> io::Result<String> {
    let key = CFString::new(name);

    let value = unsafe {
        let service = IOServiceGetMatchingService(
            0,
            IOServiceMatching(PLATFORM_EXPERT.as_ptr())
                .cast_const()
                .cast(),
        );
        if service == 0 {
            return Err(get_not_found_error(name));
        }

        let ret = IORegistryEntryCreateCFProperty(
            service,
            key.as_concrete_TypeRef(),
            kCFAllocatorDefault,
            0,
        );
        IOObjectRelease(service);

        if ret.is_null() {
            return Err(get_not_found_error(name));
        }

        CFType::wrap_under_create_rule(ret)
    };

    value
        .downcast::<CFString>()
        .map(|itm| itm.to_string())
        .ok_or_else(|| get_not_found_error(name))
}

fn get_not_found_error(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("Could not find {name} in the I/O Registry"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_platform_property() {
        let id = get_os_installation_id().unwrap();
        assert_eq!(id.len(), 36);

        let out = std::process::Command::new("/usr/sbin/ioreg")
            .args(["-rd1", "-c", "IOPlatformExpertDevice"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains(&id));

        assert_eq!(
            get_platform_property("OcteliumMissing").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
}

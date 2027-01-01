use std::ffi::{c_void, OsStr};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::RawHandle;

use windows_sys::core::PWSTR;
use windows_sys::Win32::Foundation::{LocalFree, NO_ERROR};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    ConvertStringSidToSidW, GetSecurityInfo, SetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorDacl, IsWellKnownSid, LookupAccountSidW, WinBuiltinAdministratorsSid,
    WinInteractiveSid, WinLocalSystemSid, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    WELL_KNOWN_SID_TYPE,
};

use super::User;

const TRUSTED_INSTALLER_SID: &str =
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

pub struct SecurityDescriptor {
    ptr: PSECURITY_DESCRIPTOR,
}

unsafe impl Send for SecurityDescriptor {}
unsafe impl Sync for SecurityDescriptor {}

impl SecurityDescriptor {
    pub fn new(sddl: &str) -> io::Result<Self> {
        let mut ptr = std::ptr::null_mut();
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                to_wide(OsStr::new(sddl)).as_ptr(),
                SDDL_REVISION_1,
                &mut ptr,
                std::ptr::null_mut(),
            )
        })?;

        Ok(Self { ptr })
    }

    pub fn get_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.ptr,
            bInheritHandle: 0,
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(self.ptr) };
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sid {
    id: String,
    is_system: bool,
    is_administrators: bool,
}

impl Sid {
    pub unsafe fn from_ptr(arg: PSID) -> io::Result<Self> {
        let is_well_known = |typ: WELL_KNOWN_SID_TYPE| IsWellKnownSid(arg, typ) != 0;

        let mut id: PWSTR = std::ptr::null_mut();
        check(ConvertSidToStringSidW(arg, &mut id))?;

        Ok(Self {
            id: take_wide(id),
            is_system: is_well_known(WinLocalSystemSid),
            is_administrators: is_well_known(WinBuiltinAdministratorsSid),
        })
    }

    pub fn parse(arg: &str) -> io::Result<Self> {
        Self::with_ptr(arg, |itm| unsafe { Self::from_ptr(itm) })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_system(&self) -> bool {
        self.is_system
    }

    pub fn is_trusted(&self, user: &User) -> bool {
        self.is_system || self.is_administrators || self.id == user.id()
    }

    pub fn is_trusted_installer(&self) -> bool {
        self.id == TRUSTED_INSTALLER_SID
    }

    pub fn get_name(&self) -> io::Result<String> {
        Self::with_ptr(&self.id, |itm| {
            let mut name = [0u16; 256];
            let mut name_len = name.len() as u32;
            let mut domain = [0u16; 256];
            let mut domain_len = domain.len() as u32;
            let mut typ = 0;

            check(unsafe {
                LookupAccountSidW(
                    std::ptr::null(),
                    itm,
                    name.as_mut_ptr(),
                    &mut name_len,
                    domain.as_mut_ptr(),
                    &mut domain_len,
                    &mut typ,
                )
            })?;

            let name = from_wide(&name);
            let domain = from_wide(&domain);
            if domain.is_empty() {
                return Ok(name);
            }

            Ok(format!(r"{domain}\{name}"))
        })
    }

    fn with_ptr<T>(id: &str, f: impl FnOnce(PSID) -> io::Result<T>) -> io::Result<T> {
        let mut sid: PSID = std::ptr::null_mut();
        check(unsafe { ConvertStringSidToSidW(to_wide(OsStr::new(id)).as_ptr(), &mut sid) })?;

        let ret = f(sid);
        unsafe { LocalFree(sid) };

        ret
    }
}

pub unsafe fn is_interactive_sid(arg: PSID) -> bool {
    IsWellKnownSid(arg, WinInteractiveSid) != 0
}

pub fn get_owner(handle: RawHandle) -> io::Result<Sid> {
    let mut sid: PSID = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    check_code(unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut sid,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    })?;

    let descriptor = SecurityDescriptor { ptr: descriptor };
    let ret = unsafe { Sid::from_ptr(sid) };
    drop(descriptor);

    ret
}

pub fn set_dacl(handle: RawHandle, descriptor: &SecurityDescriptor) -> io::Result<()> {
    let mut is_present = 0;
    let mut is_defaulted = 0;
    let mut dacl = std::ptr::null_mut();
    check(unsafe {
        GetSecurityDescriptorDacl(
            descriptor.ptr,
            &mut is_present,
            &mut dacl,
            &mut is_defaulted,
        )
    })?;
    if is_present == 0 || dacl.is_null() {
        return Err(io::Error::other("The security descriptor has no DACL"));
    }

    check_code(unsafe {
        SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null(),
        )
    })
}

#[cfg(test)]
pub fn get_dacl(handle: RawHandle) -> io::Result<String> {
    use windows_sys::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;

    let mut descriptor = std::ptr::null_mut();
    check_code(unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    })?;
    let descriptor = SecurityDescriptor { ptr: descriptor };

    let mut ret: PWSTR = std::ptr::null_mut();
    check(unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor.ptr,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut ret,
            std::ptr::null_mut(),
        )
    })?;

    Ok(unsafe { take_wide(ret) })
}

pub fn to_wide(arg: &OsStr) -> Vec<u16> {
    arg.encode_wide().chain([0]).collect()
}

pub fn from_wide(arg: &[u16]) -> String {
    let len = arg.iter().position(|itm| *itm == 0).unwrap_or(arg.len());

    String::from_utf16_lossy(&arg[..len])
}

unsafe fn take_wide(arg: PWSTR) -> String {
    let mut len = 0;
    while *arg.add(len) != 0 {
        len += 1;
    }

    let ret = String::from_utf16_lossy(std::slice::from_raw_parts(arg, len));
    LocalFree(arg.cast::<c_void>());

    ret
}

pub fn check(arg: i32) -> io::Result<()> {
    if arg == 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

fn check_code(arg: u32) -> io::Result<()> {
    if arg != NO_ERROR {
        return Err(io::Error::from_raw_os_error(arg as i32));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sid() {
        let sid = Sid::parse("S-1-5-18").unwrap();
        assert_eq!(sid.id(), "S-1-5-18");
        assert!(sid.is_system() && !sid.is_trusted_installer());
        assert!(!sid.get_name().unwrap().is_empty());
        assert!(sid.is_trusted(&User::current().unwrap()));

        for (id, expected) in [("S-1-5-4", true), ("S-1-5-18", false)] {
            let ret = Sid::with_ptr(id, |itm| Ok(unsafe { is_interactive_sid(itm) })).unwrap();
            assert_eq!(ret, expected, "{id}");
        }

        let sid = Sid::parse(TRUSTED_INSTALLER_SID).unwrap();
        assert!(sid.is_trusted_installer() && !sid.is_trusted(&User::current().unwrap()));

        let sid = Sid::parse("S-1-5-21-1-2-3-1001").unwrap();
        assert!(!sid.is_system() && !sid.is_trusted_installer());
        assert!(!sid.is_trusted(&User::current().unwrap()));
        assert!(sid.get_name().is_err());

        assert!(Sid::parse("1000").is_err());
    }

    #[test]
    fn test_security_descriptor() {
        assert!(SecurityDescriptor::new("D:P(A;;GA;;;SY)").is_ok());
        assert!(SecurityDescriptor::new("invalid").is_err());
    }
}

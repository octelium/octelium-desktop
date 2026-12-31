use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::str::FromStr;

use tonic::Extensions;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenGroups, TokenUser, SID_AND_ATTRIBUTES, TOKEN_GROUPS,
    TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
use windows_sys::Win32::System::SystemServices::SE_GROUP_ENABLED;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

use super::listener::PipeConnectInfo;
use super::security::{check, Sid};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    sid: Sid,
    is_interactive: bool,
}

impl User {
    pub fn current() -> io::Result<Self> {
        Self::from_process(unsafe { GetCurrentProcess() })
    }

    pub fn from_pipe(pipe: &impl AsRawHandle) -> io::Result<Self> {
        let mut pid = 0;
        check(unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) })?;

        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = unsafe { OwnedHandle::from_raw_handle(process) };

        Self::from_process(process.as_raw_handle())
    }

    pub fn from_extensions(arg: &Extensions) -> Option<Self> {
        arg.get::<PipeConnectInfo>()?.user.clone()
    }

    pub fn id(&self) -> String {
        self.sid.id().to_string()
    }

    pub fn name(&self) -> Option<String> {
        self.sid.get_name().ok()
    }

    pub fn is_superuser(&self) -> bool {
        self.sid.is_system()
    }

    pub async fn has_login_session(&self) -> io::Result<bool> {
        Ok(self.is_interactive)
    }

    fn from_process(process: HANDLE) -> io::Result<Self> {
        let mut token: HANDLE = std::ptr::null_mut();
        check(unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) })?;
        let token = unsafe { OwnedHandle::from_raw_handle(token) };

        let user = get_token_info(&token, TokenUser)?;
        let sid = unsafe { Sid::from_ptr((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid) }?;

        Ok(Self {
            sid,
            is_interactive: is_interactive(&token)?,
        })
    }
}

impl FromStr for User {
    type Err = String;

    fn from_str(arg: &str) -> Result<Self, String> {
        Sid::parse(arg)
            .map(|sid| Self {
                sid,
                is_interactive: false,
            })
            .map_err(|_| format!("Invalid SID: {arg}"))
    }
}

fn is_interactive(token: &OwnedHandle) -> io::Result<bool> {
    let info = get_token_info(token, TokenGroups)?;
    let groups = unsafe {
        let info = info.as_ptr().cast::<TOKEN_GROUPS>();
        std::slice::from_raw_parts(
            (&raw const (*info).Groups).cast::<SID_AND_ATTRIBUTES>(),
            (*info).GroupCount as usize,
        )
    };

    for itm in groups {
        if itm.Attributes & SE_GROUP_ENABLED as u32 != 0
            && unsafe { Sid::from_ptr(itm.Sid) }?.is_interactive()
        {
            return Ok(true);
        }
    }

    Ok(false)
}

fn get_token_info(token: &OwnedHandle, typ: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u64>> {
    let mut len = 0;
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            typ,
            std::ptr::null_mut(),
            0,
            &mut len,
        )
    };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }

    let mut ret = vec![0u64; (len as usize).div_ceil(size_of::<u64>())];
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            typ,
            ret.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    })?;

    Ok(ret)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_user() {
        let user = User::current().unwrap();
        assert!(user.id().starts_with("S-1-"));
        assert!(!user.name().unwrap().is_empty());
        assert_eq!(user.id().parse::<User>().unwrap().id(), user.id());

        assert!("S-1-5-18".parse::<User>().unwrap().is_superuser());
        assert!(!"S-1-5-21-1-2-3-1001"
            .parse::<User>()
            .unwrap()
            .is_superuser());

        for arg in ["", "1000", "root"] {
            assert!(arg.parse::<User>().is_err(), "{arg}");
        }
    }
}

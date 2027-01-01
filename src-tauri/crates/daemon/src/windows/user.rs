use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::str::FromStr;

use tonic::Extensions;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Security::{
    GetTokenInformation, RevertToSelf, TokenGroups, TokenUser, SID_AND_ATTRIBUTES, TOKEN_GROUPS,
    TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows_sys::Win32::System::SystemServices::SE_GROUP_ENABLED;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken,
};

use super::listener::PipeConnectInfo;
use super::security::{check, is_interactive_sid, Sid};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    sid: Sid,
    is_interactive: bool,
}

impl User {
    pub fn current() -> io::Result<Self> {
        let mut token: HANDLE = std::ptr::null_mut();
        check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;

        Self::from_token(&unsafe { OwnedHandle::from_raw_handle(token) })
    }

    pub fn from_pipe(pipe: &impl AsRawHandle) -> io::Result<Self> {
        Self::from_token(&get_client_token(pipe.as_raw_handle())?)
    }

    pub fn from_extensions(arg: &Extensions) -> Option<Self> {
        Some(arg.get::<PipeConnectInfo>()?.user.clone())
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

    fn from_token(token: &OwnedHandle) -> io::Result<Self> {
        let user = get_token_info(token, TokenUser)?;
        let sid = unsafe { Sid::from_ptr((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid) }?;

        Ok(Self {
            sid,
            is_interactive: is_interactive(token)?,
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

fn get_client_token(pipe: HANDLE) -> io::Result<OwnedHandle> {
    check(unsafe { ImpersonateNamedPipeClient(pipe) })?;

    let mut token: HANDLE = std::ptr::null_mut();
    let ret = check(unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) });

    if let Err(err) = check(unsafe { RevertToSelf() }) {
        log::error!("Could not stop impersonating a client: {err}");
        std::process::abort();
    }

    ret.map(|()| unsafe { OwnedHandle::from_raw_handle(token) })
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

    Ok(groups.iter().any(|itm| {
        itm.Attributes & SE_GROUP_ENABLED as u32 != 0 && unsafe { is_interactive_sid(itm.Sid) }
    }))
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

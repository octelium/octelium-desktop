use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows_sys::core::PWSTR;
use windows_sys::Win32::Foundation::{LocalFree, HANDLE};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, ImpersonateLoggedOnUser, TokenElevation, TokenUser, TOKEN_ELEVATION,
    TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::RemoteDesktop::{
    WTSEnumerateSessionsW, WTSFreeMemory, WTSQueryUserToken, WTS_CURRENT_SERVER_HANDLE,
    WTS_SESSION_INFOW,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use super::{check, get_string};

const COMMAND_ENV: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "windir",
    "PATH",
    "PATHEXT",
    "TEMP",
    "TMP",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "CommonProgramFiles",
];

pub struct Identity {
    token: Option<OwnedHandle>,
}

impl Identity {
    pub fn new(user_id: Option<&str>) -> io::Result<Self> {
        let Some(user_id) = user_id else {
            return Ok(Self { token: None });
        };

        if get_user_id(&get_process_token()?)? == user_id {
            return Ok(Self { token: None });
        }

        Ok(Self {
            token: Some(get_user_token(user_id)?),
        })
    }

    pub fn token(&self) -> Option<&OwnedHandle> {
        self.token.as_ref()
    }

    pub fn is_elevated(&self) -> bool {
        match &self.token {
            Some(itm) => is_token_elevated(itm).unwrap_or_default(),
            None => is_elevated(),
        }
    }

    pub fn run<T: Send>(&self, f: impl FnOnce() -> T + Send) -> io::Result<T> {
        let Some(token) = &self.token else {
            return Ok(f());
        };

        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    check(unsafe { ImpersonateLoggedOnUser(token.as_raw_handle()) })?;
                    Ok(f())
                })
                .join()
                .map_err(|_| io::Error::other("The thread panicked"))?
        })
    }

    pub fn get_env(&self) -> io::Result<Vec<(String, String)>> {
        let env = match &self.token {
            Some(itm) => get_token_env(itm)?,
            None => std::env::vars_os()
                .filter_map(|(key, value)| {
                    Some((key.into_string().ok()?, value.into_string().ok()?))
                })
                .collect(),
        };

        Ok(env
            .into_iter()
            .filter(|(key, _)| COMMAND_ENV.iter().any(|itm| itm.eq_ignore_ascii_case(key)))
            .collect())
    }
}

pub fn is_elevated() -> bool {
    get_process_token()
        .and_then(|itm| is_token_elevated(&itm))
        .unwrap_or_default()
}

fn get_process_token() -> io::Result<OwnedHandle> {
    let mut ret: HANDLE = std::ptr::null_mut();
    check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut ret) })?;

    Ok(unsafe { OwnedHandle::from_raw_handle(ret) })
}

fn get_user_token(user_id: &str) -> io::Result<OwnedHandle> {
    for session_id in get_session_ids()? {
        let mut token: HANDLE = std::ptr::null_mut();
        if unsafe { WTSQueryUserToken(session_id, &mut token) } == 0 {
            continue;
        }

        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        if get_user_id(&token).is_ok_and(|itm| itm == user_id) {
            return Ok(token);
        }
    }

    Err(io::Error::other("The user does not have a login session"))
}

fn get_session_ids() -> io::Result<Vec<u32>> {
    let mut sessions: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
    let mut len = 0;
    check(unsafe {
        WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut sessions, &mut len)
    })?;

    let ret = unsafe { std::slice::from_raw_parts(sessions, len as usize) }
        .iter()
        .map(|itm| itm.SessionId)
        .collect();
    unsafe { WTSFreeMemory(sessions.cast()) };

    Ok(ret)
}

fn get_user_id(token: &OwnedHandle) -> io::Result<String> {
    let mut len = 0;
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut len,
        )
    };

    let mut buf = vec![0u64; (len as usize).div_ceil(size_of::<u64>())];
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    })?;

    unsafe {
        let mut id: PWSTR = std::ptr::null_mut();
        check(ConvertSidToStringSidW(
            (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid,
            &mut id,
        ))?;

        let ret = get_string(id);
        LocalFree(id.cast());

        Ok(ret)
    }
}

fn is_token_elevated(token: &OwnedHandle) -> io::Result<bool> {
    let mut ret = TOKEN_ELEVATION::default();
    let mut len = 0;
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            (&raw mut ret).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    })?;

    Ok(ret.TokenIsElevated != 0)
}

fn get_token_env(token: &OwnedHandle) -> io::Result<Vec<(String, String)>> {
    let mut block: *mut c_void = std::ptr::null_mut();
    check(unsafe { CreateEnvironmentBlock(&mut block, token.as_raw_handle(), 0) })?;

    let mut ret = Vec::new();
    let mut cur = block.cast::<u16>().cast_const();
    loop {
        let itm = unsafe { get_string(cur) };
        if itm.is_empty() {
            break;
        }

        cur = unsafe { cur.add(itm.encode_utf16().count() + 1) };
        if let Some((key, value)) = itm.split_once('=') {
            ret.push((key.to_string(), value.to_string()));
        }
    }
    unsafe { DestroyEnvironmentBlock(block) };

    Ok(ret)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_identity() {
        let identity = Identity::new(None).unwrap();
        assert!(identity.token().is_none());
        assert_eq!(identity.is_elevated(), is_elevated());
        assert_eq!(identity.run(|| 1).unwrap(), 1);

        let user_id = get_user_id(&get_process_token().unwrap()).unwrap();
        assert!(user_id.starts_with("S-1-5-"));
        assert!(Identity::new(Some(&user_id)).unwrap().token().is_none());

        assert!(Identity::new(Some("S-1-5-21-1-2-3-1000")).is_err());
        assert!(!get_session_ids().unwrap().is_empty());
    }

    #[test]
    fn test_get_env() {
        let env = Identity::new(None).unwrap().get_env().unwrap();
        assert!(env
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("SystemRoot")));
        assert!(!env
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("USERPROFILE")));

        let env = get_token_env(&get_process_token_for_env()).unwrap();
        assert!(env
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("SystemRoot")));
    }

    fn get_process_token_for_env() -> OwnedHandle {
        use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_IMPERSONATE};

        let mut ret: HANDLE = std::ptr::null_mut();
        check(unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_IMPERSONATE,
                &mut ret,
            )
        })
        .unwrap();

        unsafe { OwnedHandle::from_raw_handle(ret) }
    }
}

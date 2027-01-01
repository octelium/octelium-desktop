use std::env;
use std::path::PathBuf;

pub const DEFAULT_UNIX_SOCKET: &str = "/var/run/octelium/daemon.sock";
pub const DEFAULT_WINDOWS_PIPE: &str = r"\\.\pipe\octelium-daemon";

#[cfg(windows)]
const PIPE_PREFIX: &str = r"\\.\pipe\";

pub fn get_default_address() -> String {
    if let Ok(ret) = env::var("OCTELIUM_DAEMON_SOCKET") {
        if !ret.is_empty() {
            return ret;
        }
    }

    if cfg!(windows) {
        DEFAULT_WINDOWS_PIPE.to_string()
    } else {
        DEFAULT_UNIX_SOCKET.to_string()
    }
}

pub fn get_unix_endpoint(address: &str) -> String {
    format!("unix:{}", PathBuf::from(address).display())
}

#[cfg(windows)]
pub async fn open_pipe(
    address: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::IntoRawHandle;
    use std::time::Duration;

    use tokio::net::windows::named_pipe::NamedPipeClient;
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_CREATE_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        SECURITY_IDENTIFICATION,
    };

    const BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(50);

    if !is_local_pipe(address) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("It is not the address of a local named pipe: {address}"),
        ));
    }

    loop {
        let ret = std::fs::OpenOptions::new()
            .access_mode((FILE_GENERIC_READ | FILE_GENERIC_WRITE) & !FILE_CREATE_PIPE_INSTANCE)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(address);

        match ret {
            Ok(ret) => {
                if !has_trusted_owner(&ret)? {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("{address} is owned by an untrusted OS user"),
                    ));
                }

                return unsafe { NamedPipeClient::from_raw_handle(ret.into_raw_handle()) };
            }
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                tokio::time::sleep(BUSY_RETRY_INTERVAL).await;
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(windows)]
fn is_local_pipe(address: &str) -> bool {
    address
        .get(..PIPE_PREFIX.len())
        .is_some_and(|itm| itm.eq_ignore_ascii_case(PIPE_PREFIX))
}

#[cfg(windows)]
fn has_trusted_owner(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{LocalFree, NO_ERROR};
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::OWNER_SECURITY_INFORMATION;

    let mut owner = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    let code = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if code != NO_ERROR {
        return Err(std::io::Error::from_raw_os_error(code as i32));
    }

    let ret = unsafe { is_trusted_sid(owner) };
    unsafe { LocalFree(descriptor) };

    ret
}

#[cfg(windows)]
unsafe fn is_trusted_sid(arg: windows_sys::Win32::Security::PSID) -> std::io::Result<bool> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::Security::{
        EqualSid, GetTokenInformation, IsWellKnownSid, TokenUser, WinBuiltinAdministratorsSid,
        WinLocalSystemSid, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const USER_LEN: usize =
        (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<u64>());

    if arg.is_null() {
        return Ok(false);
    }

    if IsWellKnownSid(arg, WinLocalSystemSid) != 0
        || IsWellKnownSid(arg, WinBuiltinAdministratorsSid) != 0
    {
        return Ok(true);
    }

    let mut token = std::ptr::null_mut();
    if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let token = OwnedHandle::from_raw_handle(token);

    let mut user = [0u64; USER_LEN];
    let mut len = 0;
    let is_ok = GetTokenInformation(
        token.as_raw_handle(),
        TokenUser,
        user.as_mut_ptr().cast(),
        size_of_val(&user) as u32,
        &mut len,
    );
    if is_ok == 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(EqualSid(arg, (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid) != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_unix_endpoint() {
        assert_eq!(
            get_unix_endpoint("/var/run/octelium/daemon.sock"),
            "unix:/var/run/octelium/daemon.sock"
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_is_local_pipe() {
        for (address, expected) in [
            (DEFAULT_WINDOWS_PIPE, true),
            (r"\\.\PIPE\octelium", true),
            (r"\\server\pipe\octelium-daemon", false),
            (r"C:\octelium-daemon", false),
            ("", false),
        ] {
            assert_eq!(is_local_pipe(address), expected, "{address}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_is_trusted_sid() {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;

        for (id, expected) in [
            ("S-1-5-18", true),
            ("S-1-5-32-544", true),
            ("S-1-5-32-545", false),
            ("S-1-5-21-1-2-3-1001", false),
        ] {
            let id: Vec<u16> = id.encode_utf16().chain([0]).collect();
            let mut sid = std::ptr::null_mut();
            unsafe {
                assert_ne!(ConvertStringSidToSidW(id.as_ptr(), &mut sid), 0);
                assert_eq!(is_trusted_sid(sid).unwrap(), expected);
                LocalFree(sid);
            }
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn test_open_pipe_invalid_address() {
        let path = std::env::current_exe().unwrap();
        let err = open_pipe(path.to_str().unwrap()).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn test_open_pipe() {
        use std::time::Duration;

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::ServerOptions;

        let address = format!(r"\\.\pipe\octelium-grpc-{}", std::process::id());
        assert!(open_pipe(&address).await.is_err());

        let mut server = ServerOptions::new().create(&address).unwrap();
        let mut client = open_pipe(&address).await.unwrap();
        server.connect().await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0; 4];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");

        let task = tokio::spawn({
            let address = address.clone();
            async move { open_pipe(&address).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!task.is_finished());

        let _server = ServerOptions::new().create(&address).unwrap();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

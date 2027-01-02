use std::fs::File;
use std::io::{self, Read};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    SetHandleInformation, GENERIC_READ, GENERIC_WRITE, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, ResumeThread, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use super::identity::Identity;
use super::{check, to_wide};
use crate::device::command::{CommandOutput, CommandStatus, Output, WAIT_DELAY};

const EXTENSIONS: &[&str] = &["com", "exe", "bat", "cmd"];

pub async fn run(
    command: &str,
    args: &[String],
    timeout: Duration,
    limit: usize,
    identity: Arc<Identity>,
) -> CommandOutput {
    let output = Arc::new(Mutex::new(Output::new(limit)));

    let status = {
        let command = command.to_string();
        let args = args.to_vec();
        let output = output.clone();

        tokio::task::spawn_blocking(move || do_run(&command, &args, timeout, &output, &identity))
            .await
            .unwrap_or_else(|err| Err(io::Error::other(err)))
            .unwrap_or_else(CommandStatus::Failed)
    };

    let output = output.lock().unwrap().clone();
    CommandOutput { output, status }
}

fn do_run(
    command: &str,
    args: &[String],
    timeout: Duration,
    output: &Arc<Mutex<Output>>,
    identity: &Identity,
) -> io::Result<CommandStatus> {
    let command = identity.run(|| get_command_path(Path::new(command)))??;

    let (stdout, child_stdout) = create_pipe()?;
    let null = open_null()?;
    let job = Job::new()?;
    let child = spawn(&command, args, &null, &child_stdout, &job, identity)?;
    drop(child_stdout);
    drop(null);

    let (done_tx, done_rx) = mpsc::channel::<()>();
    {
        let output = output.clone();
        std::thread::spawn(move || {
            let _done_tx = done_tx;
            read_output(File::from(stdout), &output);
        });
    }

    let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(INFINITE - 1);
    let is_timed_out = match unsafe { WaitForSingleObject(child.as_raw_handle(), timeout_ms) } {
        WAIT_OBJECT_0 => false,
        WAIT_TIMEOUT => {
            job.kill()?;
            unsafe { WaitForSingleObject(child.as_raw_handle(), WAIT_DELAY.as_millis() as u32) };
            true
        }
        _ => return Err(io::Error::last_os_error()),
    };

    let _ = done_rx.recv_timeout(WAIT_DELAY);

    if is_timed_out {
        return Ok(CommandStatus::TimedOut);
    }

    let mut code = 0;
    check(unsafe { GetExitCodeProcess(child.as_raw_handle(), &mut code) })?;

    Ok(match code {
        0 => CommandStatus::Success,
        _ => CommandStatus::Exited(code as i32),
    })
}

fn get_command_path(arg: &Path) -> io::Result<PathBuf> {
    let mut ret = Err(io::ErrorKind::NotFound.into());

    let has_extension = arg.extension().is_some();
    let paths = has_extension
        .then(|| arg.to_path_buf())
        .into_iter()
        .chain(EXTENSIONS.iter().map(|itm| {
            let mut ret = arg.as_os_str().to_os_string();
            ret.push(".");
            ret.push(itm);
            PathBuf::from(ret)
        }));

    for path in paths {
        match File::open(&path) {
            Ok(_) => return Ok(path),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => ret = Err(err),
        }
    }

    ret
}

fn spawn(
    command: &Path,
    args: &[String],
    stdin: &OwnedHandle,
    stdout: &OwnedHandle,
    job: &Job,
    identity: &Identity,
) -> io::Result<OwnedHandle> {
    let command = command
        .to_str()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut command_line = to_wide(&get_command_line(command, args));
    let env = get_env_block(&identity.get_env()?);
    let application = to_wide(command);

    let handles = [stdin.as_raw_handle(), stdout.as_raw_handle()];
    let mut attributes = AttributeList::new(&handles)?;

    let mut desktop = to_wide(r"winsta0\default");
    let mut info = STARTUPINFOEXW::default();
    info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    info.StartupInfo.hStdInput = stdin.as_raw_handle();
    info.StartupInfo.hStdOutput = stdout.as_raw_handle();
    info.StartupInfo.hStdError = stdin.as_raw_handle();
    info.lpAttributeList = attributes.as_mut_ptr();

    let flags = CREATE_SUSPENDED
        | CREATE_NO_WINDOW
        | CREATE_UNICODE_ENVIRONMENT
        | EXTENDED_STARTUPINFO_PRESENT;
    let mut process = PROCESS_INFORMATION::default();

    match identity.token() {
        Some(token) => {
            info.StartupInfo.lpDesktop = desktop.as_mut_ptr();
            check(unsafe {
                CreateProcessAsUserW(
                    token.as_raw_handle(),
                    application.as_ptr(),
                    command_line.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    1,
                    flags,
                    env.as_ptr().cast(),
                    std::ptr::null(),
                    &info.StartupInfo,
                    &mut process,
                )
            })?;
        }
        None => check(unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                flags,
                env.as_ptr().cast(),
                std::ptr::null(),
                &info.StartupInfo,
                &mut process,
            )
        })?,
    }

    let ret = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
    let thread = unsafe { OwnedHandle::from_raw_handle(process.hThread) };

    let resume = || {
        job.assign(&ret)?;
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }

        Ok(())
    };
    if let Err(err) = resume() {
        unsafe { TerminateProcess(ret.as_raw_handle(), 1) };
        return Err(err);
    }

    Ok(ret)
}

fn read_output(mut stdout: File, output: &Mutex<Output>) {
    let mut buf = [0; 8192];
    while let Ok(len) = stdout.read(&mut buf) {
        if len == 0 {
            return;
        }
        output.lock().unwrap().write(&buf[..len]);
    }
}

fn create_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut reader: HANDLE = std::ptr::null_mut();
    let mut writer: HANDLE = std::ptr::null_mut();
    check(unsafe { CreatePipe(&mut reader, &mut writer, &get_inheritable_attributes(), 0) })?;

    let reader = unsafe { OwnedHandle::from_raw_handle(reader) };
    let writer = unsafe { OwnedHandle::from_raw_handle(writer) };
    check(unsafe { SetHandleInformation(reader.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) })?;

    Ok((reader, writer))
}

fn open_null() -> io::Result<OwnedHandle> {
    let ret = unsafe {
        CreateFileW(
            to_wide("NUL").as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &get_inheritable_attributes(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if ret == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    Ok(unsafe { OwnedHandle::from_raw_handle(ret) })
}

fn get_inheritable_attributes() -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    }
}

struct Job {
    handle: OwnedHandle,
}

impl Job {
    fn new() -> io::Result<Self> {
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };

        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        check(unsafe {
            SetInformationJobObject(
                handle.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        })?;

        Ok(Self { handle })
    }

    fn assign(&self, process: &OwnedHandle) -> io::Result<()> {
        check(unsafe {
            AssignProcessToJobObject(self.handle.as_raw_handle(), process.as_raw_handle())
        })
    }

    fn kill(&self) -> io::Result<()> {
        check(unsafe { TerminateJobObject(self.handle.as_raw_handle(), 1) })
    }
}

struct AttributeList {
    buf: Vec<usize>,
}

impl AttributeList {
    fn new(handles: &[HANDLE]) -> io::Result<Self> {
        let mut len = 0;
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut len) };

        let mut buf = vec![0usize; len.div_ceil(size_of::<usize>())];
        check(unsafe {
            InitializeProcThreadAttributeList(buf.as_mut_ptr().cast(), 1, 0, &mut len)
        })?;

        let mut ret = Self { buf };
        check(unsafe {
            UpdateProcThreadAttribute(
                ret.as_mut_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        })?;

        Ok(ret)
    }

    fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buf.as_mut_ptr().cast()
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
    }
}

fn get_command_line(command: &str, args: &[String]) -> String {
    std::iter::once(command)
        .chain(args.iter().map(String::as_str))
        .map(quote_arg)
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote_arg(arg: &str) -> String {
    let is_quoted = arg.is_empty() || arg.contains([' ', '\t']);
    let mut ret = String::new();
    let mut backslashes = 0;

    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                ret.extend(std::iter::repeat_n('\\', backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        ret.push(c);
    }

    if !is_quoted {
        return ret;
    }

    ret.extend(std::iter::repeat_n('\\', backslashes));
    format!("\"{ret}\"")
}

fn get_env_block(env: &[(String, String)]) -> Vec<u16> {
    let mut ret: Vec<u16> = env
        .iter()
        .flat_map(|(key, value)| to_wide(&format!("{key}={value}")))
        .collect();
    if ret.is_empty() {
        ret.push(0);
    }
    ret.push(0);

    ret
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn get_cmd() -> String {
        format!(r"{}\System32\cmd", std::env::var("SystemRoot").unwrap())
    }

    async fn run_command(args: &[&str], timeout: Duration) -> (String, CommandStatus) {
        let args: Vec<_> = args.iter().map(|itm| itm.to_string()).collect();
        let ret = run(
            &get_cmd(),
            &args,
            timeout,
            1024,
            Arc::new(Identity::new(None).unwrap()),
        )
        .await;

        (String::from_utf8(ret.output.data).unwrap(), ret.status)
    }

    #[test]
    fn test_quote_arg() {
        for (arg, expected) in [
            ("", r#""""#),
            ("abc", "abc"),
            (r"C:\dir\file", r"C:\dir\file"),
            ("a b", r#""a b""#),
            (r"C:\a b\", r#""C:\a b\\""#),
            (r#"a"b"#, r#"a\"b"#),
            (r#"a\"b c"#, r#""a\\\"b c""#),
        ] {
            assert_eq!(quote_arg(arg), expected);
        }
    }

    #[test]
    fn test_get_env_block() {
        let get_block = |arg: &str| arg.encode_utf16().collect::<Vec<_>>();

        assert_eq!(get_env_block(&[]), get_block("\0\0"));
        assert_eq!(
            get_env_block(&[
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "2".to_string())
            ]),
            get_block("A=1\0B=2\0\0")
        );
    }

    #[tokio::test]
    async fn test_run() {
        let timeout = Duration::from_secs(20);

        let (output, status) = run_command(&["/c", "echo hello"], timeout).await;
        assert!(matches!(status, CommandStatus::Success));
        assert_eq!(output, "hello\r\n");

        let (output, status) = run_command(&["/c", "echo out& exit 3"], timeout).await;
        assert!(matches!(status, CommandStatus::Exited(3)));
        assert_eq!(output, "out\r\n");

        let (output, _) = run_command(&["/c", "set SystemRoot& set USERPROFILE"], timeout).await;
        assert!(output.to_lowercase().contains("systemroot="));
        assert!(!output.to_lowercase().contains("userprofile="));

        let started_at = Instant::now();
        let (output, status) = run_command(
            &["/c", "echo out& ping -n 30 127.0.0.1 >NUL"],
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(status, CommandStatus::TimedOut));
        assert_eq!(output, "out\r\n");
        assert!(started_at.elapsed() < Duration::from_secs(10));

        let ret = run(
            r"C:\nonexistent\octelium\cmd",
            &[],
            timeout,
            1024,
            Arc::new(Identity::new(None).unwrap()),
        )
        .await;
        assert!(
            matches!(ret.status, CommandStatus::Failed(err) if err.kind() == io::ErrorKind::NotFound)
        );
    }
}

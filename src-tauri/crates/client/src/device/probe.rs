use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use super::command::{self, CommandOutput, CommandStatus};
use super::platform::identity::{is_elevated, Identity};
use super::{elevated, info, registry};
use crate::api::authv1::device_probe::platform_identifier::Kind;
use crate::api::authv1::device_probe::{PlatformIdentifier, ReadFile, RunCommand, Type};
use crate::api::authv1::device_probe_result::{List, Status, Value};
use crate::api::authv1::{DeviceProbe, DeviceProbeResult};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) const DEFAULT_MAX_OUTPUT: usize = 1 << 14;
const MAX_OUTPUT: usize = 1 << 16;

const MAX_TOTAL_OUTPUT: usize = 128 * 1024;
const MAX_ATTEMPT_DURATION: Duration = Duration::from_secs(5 * 60);

const MAX_LIST_ITEMS: usize = 256;
const MAX_LIST_ITEM_LEN: usize = 1024;

const MAX_DETAIL_LEN: usize = 2048;

pub async fn run_probes(
    probes: Vec<DeviceProbe>,
    user_id: Option<String>,
) -> Vec<DeviceProbeResult> {
    run_probes_until(probes, user_id, Instant::now() + MAX_ATTEMPT_DURATION).await
}

async fn run_probes_until(
    probes: Vec<DeviceProbe>,
    user_id: Option<String>,
    deadline: Instant,
) -> Vec<DeviceProbeResult> {
    let identity = run_blocking(deadline, move || Identity::new(user_id.as_deref()))
        .await
        .map(Arc::new);

    let mut total = 0;
    let mut ret = Vec::with_capacity(probes.len());

    for probe in &probes {
        let mut itm = if Instant::now() >= deadline {
            new_status(Status::Timeout, "the probe attempt duration is exceeded")
        } else {
            execute(probe, &identity, deadline)
                .await
                .unwrap_or_else(|err| new_error(&err))
        };

        if !is_within_limits(probe, &itm) {
            itm = new_status(Status::Failed, "the probe output limit is exceeded");
        }

        let len = get_result_len(&itm);
        if total + len > MAX_TOTAL_OUTPUT {
            itm = new_status(Status::Failed, "the probe attempt output limit is exceeded");
        } else {
            total += len;
        }

        itm.probe_id = probe.probe_id.clone();
        ret.push(itm);
    }

    ret
}

async fn execute(
    probe: &DeviceProbe,
    identity: &io::Result<Arc<Identity>>,
    deadline: Instant,
) -> io::Result<DeviceProbeResult> {
    if probe.require_elevation && !is_elevated() {
        return Ok(new_status(
            Status::PermissionRequired,
            "probe requires elevated privileges",
        ));
    }

    let get_identity = || get_probe_identity(probe, identity);

    match probe.r#type.clone() {
        Some(Type::RunCommand(itm)) => Ok(run_command(itm, get_identity()?, deadline).await),
        Some(Type::ReadFile(itm)) => {
            let identity = get_identity()?;
            run_blocking(deadline, move || identity.run(|| read_file(&itm))?).await
        }
        Some(Type::ReadRegistry(itm)) => {
            let identity = get_identity()?;
            run_blocking(deadline, move || {
                identity.run(|| registry::read(&itm, &identity))?
            })
            .await
        }
        Some(Type::PlatformIdentifier(itm)) => {
            run_blocking(deadline, move || read_platform_identifier(itm)).await
        }
        None => Ok(new_status(Status::Unsupported, "unsupported probe type")),
    }
}

fn get_probe_identity(
    probe: &DeviceProbe,
    identity: &io::Result<Arc<Identity>>,
) -> io::Result<Arc<Identity>> {
    match identity {
        Ok(ret) if !probe.require_elevation || ret.is_elevated() => return Ok(ret.clone()),
        Err(err) if !probe.require_elevation => {
            return Err(io::Error::new(err.kind(), err.to_string()))
        }
        _ => {}
    }

    elevated::check_probe(probe)?;
    Identity::new(None).map(Arc::new)
}

async fn run_blocking<T: Send + 'static>(
    deadline: Instant,
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::time::timeout_at(deadline, tokio::task::spawn_blocking(f))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
        .map_err(io::Error::other)?
}

async fn run_command(
    arg: RunCommand,
    identity: Arc<Identity>,
    deadline: Instant,
) -> DeviceProbeResult {
    if !Path::new(&arg.command).is_absolute() {
        return new_status(Status::Failed, "probe command must be an absolute path");
    }

    let timeout = match arg.timeout_seconds {
        0 => DEFAULT_TIMEOUT,
        itm => Duration::from_secs(itm.into()).min(MAX_TIMEOUT),
    }
    .min(deadline.saturating_duration_since(Instant::now()));

    let CommandOutput { output, status } = command::run(
        &arg.command,
        &arg.args,
        timeout,
        get_limit(arg.max_output_bytes),
        identity,
    )
    .await;

    let mut ret = new_output(output.data, output.is_truncated);
    match status {
        CommandStatus::Success => {}
        CommandStatus::Exited(code) => {
            ret.set_status(Status::Failed);
            ret.exit_code = code;
            ret.detail = format!("exit status {code}");
        }
        CommandStatus::TimedOut => {
            ret.set_status(Status::Timeout);
            ret.detail = "the command timed out".to_string();
        }
        CommandStatus::Failed(err) => {
            ret.set_status(get_error_status(&err));
            ret.detail = get_detail(&err.to_string());
        }
    }

    ret
}

fn read_file(arg: &ReadFile) -> io::Result<DeviceProbeResult> {
    let path = Path::new(&arg.path);
    if !path.is_absolute() {
        return Ok(new_status(
            Status::Failed,
            "probe file path must be absolute",
        ));
    }

    let file = open_file(path)?;
    if !file.metadata()?.is_file() {
        return Ok(new_status(Status::Failed, "the path is not a regular file"));
    }

    let limit = get_limit(arg.max_bytes);

    let mut ret = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut ret)?;

    let is_truncated = ret.len() > limit;
    ret.truncate(limit);

    Ok(new_output(ret, is_truncated))
}

fn open_file(path: &Path) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        opts.custom_flags(nix::libc::O_NONBLOCK);
    }

    opts.open(path)
}

fn read_platform_identifier(arg: PlatformIdentifier) -> io::Result<DeviceProbeResult> {
    let ret = match Kind::try_from(arg.kind) {
        Ok(Kind::HardwareSerial) => info::get_serial_number()?,
        Ok(Kind::HardwareUuid) => info::get_hardware_uuid()?,
        Ok(Kind::OsInstallationId) => info::get_os_installation_id()?,
        Ok(Kind::MacAddress) => {
            let items = info::get_mac_addresses()?;
            if items.is_empty() {
                return Ok(new_status(Status::NotFound, ""));
            }

            return Ok(new_value(Value::List(List { items })));
        }
        _ => {
            return Ok(new_status(
                Status::Unsupported,
                "unsupported platform identifier",
            ))
        }
    };

    let ret = ret.trim();
    if ret.is_empty() {
        return Ok(new_status(Status::NotFound, ""));
    }

    Ok(new_value(Value::Text(ret.to_string())))
}

fn get_limit(arg: u32) -> usize {
    match arg {
        0 => DEFAULT_MAX_OUTPUT,
        itm => (itm as usize).min(MAX_OUTPUT),
    }
}

fn get_probe_limit(arg: &DeviceProbe) -> usize {
    match &arg.r#type {
        Some(Type::RunCommand(itm)) => get_limit(itm.max_output_bytes),
        Some(Type::ReadFile(itm)) => get_limit(itm.max_bytes),
        _ => get_limit(0),
    }
}

fn is_within_limits(probe: &DeviceProbe, arg: &DeviceProbeResult) -> bool {
    if get_result_len(arg) > get_probe_limit(probe) {
        return false;
    }

    match &arg.value {
        Some(Value::List(itm)) => {
            itm.items.len() <= MAX_LIST_ITEMS
                && itm.items.iter().all(|itm| itm.len() <= MAX_LIST_ITEM_LEN)
        }
        _ => true,
    }
}

fn get_result_len(arg: &DeviceProbeResult) -> usize {
    match &arg.value {
        Some(Value::Text(itm)) => itm.len(),
        Some(Value::Data(itm)) => itm.len(),
        Some(Value::List(itm)) => itm.items.iter().map(String::len).sum(),
        None => 0,
    }
}

fn get_error_status(arg: &io::Error) -> Status {
    match arg.kind() {
        io::ErrorKind::NotFound => Status::NotFound,
        io::ErrorKind::PermissionDenied => Status::PermissionRequired,
        io::ErrorKind::TimedOut => Status::Timeout,
        _ => Status::Failed,
    }
}

fn new_error(arg: &io::Error) -> DeviceProbeResult {
    new_status(get_error_status(arg), &arg.to_string())
}

pub(super) fn new_status(status: Status, detail: &str) -> DeviceProbeResult {
    DeviceProbeResult {
        status: status as i32,
        detail: get_detail(detail),
        ..Default::default()
    }
}

pub(super) fn new_value(value: Value) -> DeviceProbeResult {
    DeviceProbeResult {
        status: Status::Ok as i32,
        value: Some(value),
        ..Default::default()
    }
}

fn new_output(data: Vec<u8>, is_truncated: bool) -> DeviceProbeResult {
    let value = match String::from_utf8(data) {
        Ok(ret) => Value::Text(ret),
        Err(err) => Value::Data(err.into_bytes()),
    };

    DeviceProbeResult {
        is_truncated,
        ..new_value(value)
    }
}

fn get_detail(arg: &str) -> String {
    let end = (0..=arg.len().min(MAX_DETAIL_LEN))
        .rev()
        .find(|itm| arg.is_char_boundary(*itm))
        .unwrap_or_default();

    arg[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::authv1::device_probe::ReadRegistry;

    fn new_probe(probe_id: &str, typ: Type) -> DeviceProbe {
        DeviceProbe {
            probe_id: probe_id.to_string(),
            r#type: Some(typ),
            ..Default::default()
        }
    }

    fn get_read_file(path: &Path, max_bytes: u32) -> Type {
        Type::ReadFile(ReadFile {
            path: path.to_str().unwrap().to_string(),
            max_bytes,
        })
    }

    async fn run(typ: Type) -> DeviceProbeResult {
        let mut ret = run_probes(vec![new_probe("probe", typ)], None).await;
        assert_eq!(ret.len(), 1);
        assert_eq!(ret[0].probe_id, "probe");

        ret.remove(0)
    }

    fn get_text(arg: &DeviceProbeResult) -> &str {
        match &arg.value {
            Some(Value::Text(ret)) => ret,
            itm => panic!("Unexpected value: {itm:?}"),
        }
    }

    #[test]
    fn test_get_probe_limit() {
        assert_eq!(get_probe_limit(&DeviceProbe::default()), DEFAULT_MAX_OUTPUT);

        for (typ, expected) in [
            (Type::RunCommand(RunCommand::default()), DEFAULT_MAX_OUTPUT),
            (
                Type::RunCommand(RunCommand {
                    max_output_bytes: 100,
                    ..Default::default()
                }),
                100,
            ),
            (
                Type::ReadFile(ReadFile {
                    max_bytes: 1 << 20,
                    ..Default::default()
                }),
                MAX_OUTPUT,
            ),
            (
                Type::ReadRegistry(ReadRegistry::default()),
                DEFAULT_MAX_OUTPUT,
            ),
        ] {
            assert_eq!(get_probe_limit(&new_probe("probe", typ)), expected);
        }
    }

    #[test]
    fn test_get_probe_identity() {
        let get_probe = |require_elevation: bool, name: &str| DeviceProbe {
            require_elevation,
            ..new_probe(
                "probe",
                Type::ReadRegistry(ReadRegistry {
                    key: r"HKLM\SOFTWARE\SentinelOne\Monitor".to_string(),
                    name: name.to_string(),
                }),
            )
        };

        let identity = Err(io::Error::other("Could not find the user"));
        for (require_elevation, name, expected) in [
            (true, "AgentUuid", None),
            (true, "Name", Some(io::ErrorKind::PermissionDenied)),
            (false, "AgentUuid", Some(io::ErrorKind::Other)),
        ] {
            let ret = get_probe_identity(&get_probe(require_elevation, name), &identity);
            assert_eq!(ret.err().map(|err| err.kind()), expected, "{name}");
        }

        let identity = Ok(Arc::new(Identity::new(None).unwrap()));
        assert!(get_probe_identity(&get_probe(false, "Name"), &identity).is_ok());
        assert_eq!(
            get_probe_identity(&get_probe(true, "Name"), &identity).is_ok(),
            is_elevated()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_elevated_probes() {
        let Some(user) = nix::unistd::User::from_name("nobody")
            .unwrap()
            .filter(|_| is_elevated())
        else {
            return;
        };

        let probe = new_probe(
            "probe",
            Type::RunCommand(RunCommand {
                command: "/usr/bin/id".to_string(),
                args: vec!["-u".to_string()],
                ..Default::default()
            }),
        );
        let elevated = DeviceProbe {
            require_elevation: true,
            ..probe.clone()
        };

        let ret = run_probes(
            vec![probe.clone(), elevated.clone()],
            Some(user.uid.to_string()),
        )
        .await;
        assert_eq!(get_text(&ret[0]).trim(), user.uid.to_string());
        assert_eq!(ret[1].status(), Status::PermissionRequired);
        assert_eq!(ret[1].value, None);

        let ret = run_probes(vec![elevated], None).await;
        assert_eq!(get_text(&ret[0]).trim(), "0");
    }

    #[test]
    fn test_is_within_limits() {
        let probe = new_probe(
            "probe",
            Type::PlatformIdentifier(PlatformIdentifier {
                kind: Kind::MacAddress as i32,
            }),
        );
        let get_text = |len: usize| new_value(Value::Text("a".repeat(len)));
        let get_list = |count: usize, len: usize| {
            new_value(Value::List(List {
                items: vec!["a".repeat(len); count],
            }))
        };

        for (arg, expected) in [
            (new_status(Status::NotFound, ""), true),
            (get_text(DEFAULT_MAX_OUTPUT), true),
            (get_text(DEFAULT_MAX_OUTPUT + 1), false),
            (get_list(MAX_LIST_ITEMS, 17), true),
            (get_list(MAX_LIST_ITEMS + 1, 17), false),
            (get_list(1, MAX_LIST_ITEM_LEN), true),
            (get_list(1, MAX_LIST_ITEM_LEN + 1), false),
        ] {
            assert_eq!(is_within_limits(&probe, &arg), expected);
        }
    }

    #[test]
    fn test_get_detail() {
        assert_eq!(get_detail(""), "");
        assert_eq!(get_detail("error"), "error");
        assert_eq!(
            get_detail(&"a".repeat(MAX_DETAIL_LEN + 10)).len(),
            MAX_DETAIL_LEN
        );

        let prefix = "a".repeat(MAX_DETAIL_LEN - 1);
        assert_eq!(get_detail(&format!("{prefix}é")), prefix);
    }

    #[test]
    fn test_get_error_status() {
        for (kind, expected) in [
            (io::ErrorKind::NotFound, Status::NotFound),
            (io::ErrorKind::PermissionDenied, Status::PermissionRequired),
            (io::ErrorKind::TimedOut, Status::Timeout),
            (io::ErrorKind::Other, Status::Failed),
        ] {
            let ret = new_error(&io::Error::new(kind, "failure"));
            assert_eq!(ret.status(), expected);
            assert_eq!(ret.detail, "failure");
        }
    }

    #[test]
    fn test_new_output() {
        let ret = new_output(b"C02XK1ABJHD3".to_vec(), false);
        assert_eq!(ret.status(), Status::Ok);
        assert_eq!(get_text(&ret), "C02XK1ABJHD3");

        let ret = new_output(b"serial\xff".to_vec(), true);
        assert_eq!(ret.status(), Status::Ok);
        assert_eq!(ret.value, Some(Value::Data(b"serial\xff".to_vec())));
        assert!(ret.is_truncated);
    }

    #[tokio::test]
    async fn test_read_file() {
        let dir = tempfile::tempdir().unwrap();

        let path = dir.path().join("text");
        std::fs::write(&path, "content").unwrap();

        let ret = run(get_read_file(&path, 0)).await;
        assert_eq!(ret.status(), Status::Ok);
        assert_eq!(get_text(&ret), "content");
        assert!(!ret.is_truncated);

        let ret = run(get_read_file(&path, 3)).await;
        assert_eq!(ret.status(), Status::Ok);
        assert_eq!(get_text(&ret), "con");
        assert!(ret.is_truncated);

        let path = dir.path().join("large");
        std::fs::write(&path, "a".repeat(20 * 1024)).unwrap();
        let ret = run(get_read_file(&path, 0)).await;
        assert_eq!(ret.status(), Status::Ok);
        assert_eq!(get_text(&ret).len(), DEFAULT_MAX_OUTPUT);
        assert!(ret.is_truncated);

        let path = dir.path().join("bin");
        std::fs::write(&path, [0xff, 0xfe, 0x00, 0x01]).unwrap();
        let ret = run(get_read_file(&path, 0)).await;
        assert_eq!(ret.status(), Status::Ok);
        assert_eq!(ret.value, Some(Value::Data(vec![0xff, 0xfe, 0x00, 0x01])));

        let ret = run(get_read_file(&dir.path().join("missing"), 0)).await;
        assert_eq!(ret.status(), Status::NotFound);

        let ret = run(get_read_file(Path::new("relative/path"), 0)).await;
        assert_eq!(ret.status(), Status::Failed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_read_special_file() {
        let dir = tempfile::tempdir().unwrap();

        let ret = run(get_read_file(dir.path(), 0)).await;
        assert_eq!(ret.status(), Status::Failed);

        let file = dir.path().join("file");
        std::fs::write(&file, "content").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let ret = run(get_read_file(&link, 0)).await;
        assert_eq!(ret.status(), Status::Ok);
        assert_eq!(get_text(&ret), "content");

        let fifo = dir.path().join("fifo");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let started_at = Instant::now();
        let ret = run(get_read_file(&fifo, 0)).await;
        assert_eq!(ret.status(), Status::Failed);
        assert!(started_at.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn test_execute() {
        let ret = run_probes(
            vec![DeviceProbe {
                probe_id: "none".to_string(),
                ..Default::default()
            }],
            None,
        )
        .await;
        assert_eq!(ret[0].status(), Status::Unsupported);
        assert_eq!(ret[0].probe_id, "none");

        let ret = run(Type::PlatformIdentifier(PlatformIdentifier { kind: 100 })).await;
        assert_eq!(ret.status(), Status::Unsupported);

        let ret = run(Type::PlatformIdentifier(PlatformIdentifier {
            kind: Kind::MacAddress as i32,
        }))
        .await;
        match &ret.value {
            Some(Value::List(itm)) => assert!(!itm.items.is_empty()),
            itm => {
                assert_eq!(*itm, None);
                assert_eq!(ret.status(), Status::NotFound);
            }
        }

        #[cfg(not(windows))]
        {
            let ret = run(Type::ReadRegistry(ReadRegistry {
                key: r"HKLM\SOFTWARE\Vendor".to_string(),
                name: "Name".to_string(),
            }))
            .await;
            assert_eq!(ret.status(), Status::Unsupported);
        }

        if !is_elevated() {
            let ret = run_probes(
                vec![DeviceProbe {
                    require_elevation: true,
                    ..new_probe("elevated", get_read_file(Path::new("/etc/passwd"), 0))
                }],
                None,
            )
            .await;
            assert_eq!(ret[0].status(), Status::PermissionRequired);
        }
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use crate::device::unix::command::tests::get_path;

        fn get_command(
            command: &str,
            args: &[&str],
            timeout_seconds: u32,
            max_output_bytes: u32,
        ) -> Type {
            Type::RunCommand(RunCommand {
                command: command.to_string(),
                args: args.iter().map(|itm| itm.to_string()).collect(),
                timeout_seconds,
                max_output_bytes,
            })
        }

        #[tokio::test]
        async fn test_run_command() {
            let sh = get_path("sh");

            let ret = run(get_command(&get_path("echo"), &["hello", "args"], 0, 0)).await;
            assert_eq!(ret.status(), Status::Ok);
            assert_eq!(get_text(&ret), "hello args\n");
            assert!(!ret.is_truncated);

            let ret = run(get_command("echo", &["hello"], 0, 0)).await;
            assert_eq!(ret.status(), Status::Failed);

            let ret = run(get_command("/nonexistent/octelium/cmd", &[], 0, 0)).await;
            assert_eq!(ret.status(), Status::NotFound);

            let ret = run(get_command(&sh, &["-c", "echo out; exit 3"], 0, 0)).await;
            assert_eq!(ret.status(), Status::Failed);
            assert_eq!(ret.exit_code, 3);
            assert_eq!(get_text(&ret), "out\n");
            assert_eq!(ret.detail, "exit status 3");

            let started_at = Instant::now();
            let ret = run(get_command(&sh, &["-c", "echo out; sleep 5"], 1, 0)).await;
            assert_eq!(ret.status(), Status::Timeout);
            assert_eq!(get_text(&ret), "out\n");
            assert!(started_at.elapsed() < Duration::from_secs(4));

            let ret = run(get_command(
                &get_path("head"),
                &["-c", "100000", "/dev/zero"],
                0,
                1000,
            ))
            .await;
            assert_eq!(ret.status(), Status::Ok);
            assert_eq!(get_result_len(&ret), 1000);
            assert!(ret.is_truncated);
        }

        #[tokio::test]
        async fn test_run_probes() {
            let echo = get_path("echo");
            let head = get_path("head");

            let ret = run_probes(
                vec![
                    new_probe("p1", get_command("echo", &["relative"], 0, 0)),
                    new_probe("p2", get_command(&echo, &["first"], 0, 0)),
                    new_probe("p3", get_command(&echo, &["second"], 0, 0)),
                ],
                None,
            )
            .await;
            assert_eq!(ret.len(), 3);
            assert_eq!(ret[0].probe_id, "p1");
            assert_eq!(ret[0].status(), Status::Failed);
            assert_eq!(get_text(&ret[1]), "first\n");
            assert_eq!(get_text(&ret[2]), "second\n");

            let args = ["-c", "65536", "/dev/zero"];
            let ret = run_probes(
                vec![
                    new_probe("p1", get_command(&head, &args, 0, MAX_OUTPUT as u32)),
                    new_probe("p2", get_command(&head, &args, 0, MAX_OUTPUT as u32)),
                    new_probe("p3", get_command(&echo, &["first"], 0, 0)),
                ],
                None,
            )
            .await;
            assert_eq!(ret[0].status(), Status::Ok);
            assert_eq!(get_result_len(&ret[0]), MAX_OUTPUT);
            assert_eq!(ret[1].status(), Status::Ok);
            assert_eq!(ret[2].status(), Status::Failed);
            assert_eq!(ret[2].value, None);

            let ret = run_probes_until(
                vec![new_probe("p1", get_command(&echo, &["first"], 0, 0))],
                None,
                Instant::now(),
            )
            .await;
            assert_eq!(ret[0].status(), Status::Timeout);
        }
    }
}

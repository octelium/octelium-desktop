use std::io;

use crate::api::authv1::device_probe::{ReadRegistry, RunCommand, Type};
use crate::api::authv1::DeviceProbe;

const COMMANDS: &[(&str, &[&str])] = &[
    ("/opt/CrowdStrike/falconctl", &["-g", "--aid"]),
    (
        "/Applications/Falcon.app/Contents/Resources/falconctl",
        &["stats", "agent_info"],
    ),
    ("/opt/sentinelone/bin/sentinelctl", &["agent_id"]),
    ("/usr/local/bin/sentinelctl", &["agent_id"]),
    (
        "/Library/Sentinel/sentinel-agent.bundle/Contents/MacOS/sentinelctl",
        &["agent_id"],
    ),
];

const REGISTRY_VALUES: &[(&str, &str)] = &[
    (r"HKLM\SYSTEM\CurrentControlSet\Services\CSAgent\Sim", "AG"),
    (r"HKLM\SOFTWARE\SentinelOne\Monitor", "AgentUuid"),
];

pub fn check_probe(arg: &DeviceProbe) -> io::Result<()> {
    match &arg.r#type {
        Some(Type::RunCommand(itm)) if is_known_command(itm) => check_program(&itm.command),
        Some(Type::ReadRegistry(itm)) if is_known_registry_value(itm) => Ok(()),
        _ => Err(get_permission_error("probe requires elevated privileges")),
    }
}

fn is_known_command(arg: &RunCommand) -> bool {
    COMMANDS
        .iter()
        .any(|(command, args)| arg.command == *command && arg.args == *args)
}

fn is_known_registry_value(arg: &ReadRegistry) -> bool {
    REGISTRY_VALUES
        .iter()
        .any(|(key, name)| arg.key.eq_ignore_ascii_case(key) && arg.name.eq_ignore_ascii_case(name))
}

fn get_permission_error(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message.into())
}

#[cfg(not(unix))]
fn check_program(_: &str) -> io::Result<()> {
    Err(get_permission_error("probe requires elevated privileges"))
}

#[cfg(unix)]
fn check_program(path: &str) -> io::Result<()> {
    check_path(std::path::Path::new(path), 0)
}

#[cfg(unix)]
fn check_path(path: &std::path::Path, depth: usize) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    const MAX_DEPTH: usize = 16;

    if depth > MAX_DEPTH {
        return Err(get_permission_error("too many symbolic links"));
    }

    let mut items: Vec<_> = path.ancestors().collect();
    items.reverse();

    for itm in items {
        let info = std::fs::symlink_metadata(itm)?;
        let is_symlink = info.file_type().is_symlink();

        if info.uid() != 0 || (!is_symlink && is_writable(info.mode(), info.gid())) {
            return Err(get_permission_error(format!(
                "{} can be changed by an unprivileged user",
                itm.display()
            )));
        }

        if is_symlink {
            let target = std::fs::read_link(itm)?;
            let target = itm.parent().map_or(target.clone(), |dir| dir.join(target));
            check_path(&target, depth + 1)?;
        }
    }

    Ok(())
}

#[cfg(unix)]
fn is_writable(mode: u32, gid: u32) -> bool {
    const MACOS_ADMIN_GID: u32 = 80;

    let is_trusted_group = gid == 0 || (cfg!(target_os = "macos") && gid == MACOS_ADMIN_GID);

    mode & 0o002 != 0 || (mode & 0o020 != 0 && !is_trusted_group)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get_command(command: &str, args: &[&str]) -> DeviceProbe {
        DeviceProbe {
            r#type: Some(Type::RunCommand(RunCommand {
                command: command.to_string(),
                args: args.iter().map(|itm| itm.to_string()).collect(),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    fn get_registry(key: &str, name: &str) -> DeviceProbe {
        DeviceProbe {
            r#type: Some(Type::ReadRegistry(ReadRegistry {
                key: key.to_string(),
                name: name.to_string(),
            })),
            ..Default::default()
        }
    }

    #[test]
    fn test_known_probes() {
        for (command, args) in COMMANDS {
            let Some(Type::RunCommand(itm)) = get_command(command, args).r#type else {
                unreachable!();
            };
            assert!(is_known_command(&itm), "{command}");
        }

        for itm in [
            get_registry(r"hklm\system\currentcontrolset\services\csagent\sim", "ag"),
            get_registry(r"HKLM\SOFTWARE\SentinelOne\Monitor", "AgentUuid"),
        ] {
            check_probe(&itm).unwrap();
        }
    }

    #[test]
    fn test_unknown_probes() {
        for itm in [
            DeviceProbe::default(),
            get_command("/bin/sh", &["-c", "id"]),
            get_command("/opt/CrowdStrike/falconctl", &["-d", "--aid"]),
            get_command("/opt/CrowdStrike/falconctl", &["-g", "--aid", "--cid"]),
            get_command("/opt/CrowdStrike/../../bin/sh", &["-g", "--aid"]),
            get_registry(r"HKLM\SECURITY\Policy\Secrets", "Name"),
            get_registry(r"HKLM\SOFTWARE\SentinelOne\Monitor", "Name"),
        ] {
            assert_eq!(
                check_probe(&itm).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "{itm:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_check_program() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        check_program("/bin/sh").unwrap();
        assert_eq!(
            check_program("/octelium-missing/falconctl")
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );

        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let program = dir.path().join("falconctl");
        std::fs::write(&program, b"").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.path().join("link");
        symlink("/bin/sh", &link).unwrap();

        for itm in [&program, &link] {
            assert_eq!(
                check_program(itm.to_str().unwrap()).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_is_writable() {
        for (mode, gid, expected) in [
            (0o755, 1000, false),
            (0o775, 0, false),
            (0o775, 1000, true),
            (0o775, 80, !cfg!(target_os = "macos")),
            (0o757, 0, true),
            (0o1777, 0, true),
        ] {
            assert_eq!(is_writable(mode, gid), expected, "{mode:o} {gid}");
        }
    }
}

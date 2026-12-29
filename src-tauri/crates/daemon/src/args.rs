use std::path::PathBuf;

use octelium_daemon::OwnerPolicy;

pub const USAGE: &str = "Usage: octelium-desktop-daemon daemon [--listen PATH] [--state-dir DIR] [--owner UID] [--owner-policy login-session|first-caller] [--lib PATH] [--debug]";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Args {
    pub listen: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub owner: Option<u32>,
    pub owner_policy: OwnerPolicy,
    pub lib: Option<PathBuf>,
    pub is_debug: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Daemon(Args),
    Version,
    Help,
}

pub fn parse(args: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut args = args.peekable();

    match args.next().as_deref() {
        Some("daemon") => {}
        Some("version" | "--version") => return Ok(Command::Version),
        Some("help" | "--help" | "-h") => return Ok(Command::Help),
        Some(arg) => return Err(format!("Unknown command: {arg}")),
        None => return Err("The command is not set".to_string()),
    }

    let mut ret = Args::default();

    while let Some(arg) = args.next() {
        let (name, value) = match arg.split_once('=') {
            Some((name, value)) => (name.to_string(), Some(value.to_string())),
            None => (arg, None),
        };

        match name.as_str() {
            "--debug" if value.is_none() => {
                ret.is_debug = true;
                continue;
            }
            "--help" | "-h" => return Ok(Command::Help),
            "--listen" | "--state-dir" | "--owner" | "--owner-policy" | "--lib" => {}
            _ => return Err(format!("Unknown flag: {name}")),
        }

        let value = value
            .or_else(|| args.next())
            .filter(|itm| !itm.is_empty())
            .ok_or_else(|| format!("The value of the flag {name} is not set"))?;

        match name.as_str() {
            "--listen" => ret.listen = Some(value.into()),
            "--state-dir" => ret.state_dir = Some(value.into()),
            "--owner" => {
                ret.owner = Some(value.parse().map_err(|_| format!("Invalid UID: {value}"))?)
            }
            "--owner-policy" => ret.owner_policy = value.parse()?,
            _ => ret.lib = Some(value.into()),
        }
    }

    Ok(Command::Daemon(ret))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn do_parse(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(|itm| itm.to_string()))
    }

    #[test]
    fn test_parse() {
        assert_eq!(do_parse(&["daemon"]), Ok(Command::Daemon(Args::default())));
        assert_eq!(do_parse(&["version"]), Ok(Command::Version));
        assert_eq!(do_parse(&["daemon", "--help"]), Ok(Command::Help));

        assert_eq!(
            do_parse(&[
                "daemon",
                "--listen",
                "/tmp/daemon.sock",
                "--state-dir=/tmp/state",
                "--owner",
                "1000",
                "--owner-policy=first-caller",
                "--lib",
                "/tmp/liboctelium.so",
                "--debug",
            ]),
            Ok(Command::Daemon(Args {
                listen: Some("/tmp/daemon.sock".into()),
                state_dir: Some("/tmp/state".into()),
                owner: Some(1000),
                owner_policy: OwnerPolicy::FirstCaller,
                lib: Some("/tmp/liboctelium.so".into()),
                is_debug: true,
            }))
        );

        for args in [
            &[][..],
            &["connect"],
            &["daemon", "--unknown"],
            &["daemon", "extra"],
            &["daemon", "--listen"],
            &["daemon", "--listen="],
            &["daemon", "--owner", "root"],
            &["daemon", "--owner-policy", "any"],
        ] {
            assert!(do_parse(args).is_err(), "{args:?}");
        }
    }
}

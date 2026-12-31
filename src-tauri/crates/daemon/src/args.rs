use std::path::PathBuf;

use octelium_daemon::{OwnerPolicy, User};

pub const USAGE: &str = "Usage: octelium-desktop-daemon daemon [--listen PATH] [--homedir DIR] [--state-dir DIR] [--owner ID] [--owner-policy login-session|first-caller] [--lib PATH] [--debug]";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Args {
    pub listen: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub owner: Option<User>,
    pub owner_policy: OwnerPolicy,
    pub lib: Option<PathBuf>,
    pub is_debug: bool,
}

impl Args {
    pub fn get_state_dir(&self) -> PathBuf {
        self.state_dir
            .clone()
            .or_else(|| self.home_dir.as_deref().map(octelium_daemon::get_state_dir))
            .unwrap_or_else(octelium_daemon::get_default_state_dir)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Daemon(Args),
    Version,
    Help,
}

pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut ret = Args::default();
    let mut has_command = false;

    while let Some(arg) = args.next() {
        if !has_command && !arg.starts_with('-') {
            match arg.as_str() {
                "daemon" => has_command = true,
                "version" => return Ok(Command::Version),
                "help" => return Ok(Command::Help),
                _ => return Err(format!("Unknown command: {arg}")),
            }
            continue;
        }

        let (name, value) = match arg.split_once('=') {
            Some((name, value)) => (name.to_string(), Some(value.to_string())),
            None => (arg, None),
        };

        match name.as_str() {
            "--debug" if value.is_none() => {
                ret.is_debug = true;
                continue;
            }
            "--version" if !has_command => return Ok(Command::Version),
            "--help" | "-h" => return Ok(Command::Help),
            "--listen" | "--homedir" | "--state-dir" | "--owner" | "--owner-policy" | "--lib" => {}
            _ => return Err(format!("Unknown flag: {name}")),
        }

        let value = value
            .or_else(|| args.next())
            .filter(|itm| !itm.is_empty())
            .ok_or_else(|| format!("The value of the flag {name} is not set"))?;

        match name.as_str() {
            "--listen" => ret.listen = Some(value.into()),
            "--homedir" => ret.home_dir = Some(value.into()),
            "--state-dir" => ret.state_dir = Some(value.into()),
            "--owner" => ret.owner = Some(value.parse()?),
            "--owner-policy" => ret.owner_policy = value.parse()?,
            _ => ret.lib = Some(value.into()),
        }
    }

    if !has_command {
        return Err("The command is not set".to_string());
    }

    Ok(Command::Daemon(ret))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = if cfg!(windows) {
        "S-1-5-21-1-2-3-1001"
    } else {
        "1000"
    };

    fn do_parse(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(|itm| itm.to_string()))
    }

    #[test]
    fn test_parse() {
        assert_eq!(do_parse(&["daemon"]), Ok(Command::Daemon(Args::default())));
        assert_eq!(do_parse(&["version"]), Ok(Command::Version));
        assert_eq!(do_parse(&["--version"]), Ok(Command::Version));
        assert_eq!(do_parse(&["--help"]), Ok(Command::Help));
        assert_eq!(do_parse(&["daemon", "--help"]), Ok(Command::Help));

        assert_eq!(
            do_parse(&[
                "daemon",
                "--listen",
                "/tmp/daemon.sock",
                "--state-dir=/tmp/state",
                "--owner",
                OWNER,
                "--owner-policy=first-caller",
                "--lib",
                "/tmp/liboctelium.so",
                "--debug",
            ]),
            Ok(Command::Daemon(Args {
                listen: Some("/tmp/daemon.sock".into()),
                home_dir: None,
                state_dir: Some("/tmp/state".into()),
                owner: Some(OWNER.parse().unwrap()),
                owner_policy: OwnerPolicy::FirstCaller,
                lib: Some("/tmp/liboctelium.so".into()),
                is_debug: true,
            }))
        );

        for args in [
            &[][..],
            &["connect"],
            &["--homedir", "/tmp/home"],
            &["--homedir", "daemon"],
            &["daemon", "--version"],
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

    #[test]
    fn test_get_state_dir() {
        let get_state_dir = |args: &[&str]| match do_parse(args) {
            Ok(Command::Daemon(ret)) => ret.get_state_dir(),
            ret => panic!("{ret:?}"),
        };

        let home_dir = PathBuf::from("/tmp/home");
        for args in [
            &["--homedir", "/tmp/home", "daemon"][..],
            &["daemon", "--homedir=/tmp/home"],
        ] {
            assert_eq!(get_state_dir(args), home_dir.join("liboctelium"));
        }

        assert_eq!(
            get_state_dir(&["daemon", "--homedir=/tmp/home", "--state-dir=/tmp/state"]),
            PathBuf::from("/tmp/state")
        );
    }
}

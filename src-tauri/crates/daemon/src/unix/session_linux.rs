use std::io::{Error, Result};

use tokio::process::Command;

const MAX_SESSION_ID_LEN: usize = 64;

pub async fn has_login_session(id: u32) -> Result<bool> {
    let id = id.to_string();

    let out = match run_loginctl(&["--property=Sessions", "show-user", &id]).await {
        Ok(ret) => ret,
        Err(_) => {
            run_loginctl(&["--no-legend", "list-sessions"]).await?;
            return Ok(false);
        }
    };

    for itm in get_property(&out, "Sessions").split_whitespace() {
        if !is_valid_session_id(itm) {
            continue;
        }

        let Ok(out) = run_loginctl(&["--property=Class", "show-session", itm]).await else {
            continue;
        };
        if is_user_session_class(get_property(&out, "Class")) {
            return Ok(true);
        }
    }

    Ok(false)
}

async fn run_loginctl(args: &[&str]) -> Result<String> {
    let out = Command::new("loginctl")
        .arg("--no-pager")
        .args(args)
        .kill_on_drop(true)
        .output()
        .await?;
    if !out.status.success() {
        return Err(Error::other(format!("loginctl failed: {}", out.status)));
    }

    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn get_property<'a>(out: &'a str, name: &str) -> &'a str {
    out.lines()
        .filter_map(|itm| itm.trim().split_once('='))
        .find(|itm| itm.0 == name)
        .map(|itm| itm.1)
        .unwrap_or_default()
}

fn is_valid_session_id(arg: &str) -> bool {
    !arg.is_empty()
        && arg.len() <= MAX_SESSION_ID_LEN
        && arg.bytes().all(|itm| itm.is_ascii_alphanumeric())
}

fn is_user_session_class(arg: &str) -> bool {
    arg == "user" || arg.starts_with("user-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_property() {
        let out = "Sessions=2 c1\nClass=user\n";
        assert_eq!(get_property(out, "Sessions"), "2 c1");
        assert_eq!(get_property(out, "Class"), "user");
        assert_eq!(get_property(out, "State"), "");
    }

    #[test]
    fn test_is_valid_session_id() {
        for (arg, expected) in [
            ("2", true),
            ("c1", true),
            ("", false),
            ("--all", false),
            ("1;2", false),
        ] {
            assert_eq!(is_valid_session_id(arg), expected, "{arg}");
        }
        assert!(!is_valid_session_id(&"1".repeat(MAX_SESSION_ID_LEN + 1)));
    }

    #[test]
    fn test_is_user_session_class() {
        for (arg, expected) in [
            ("user", true),
            ("user-early", true),
            ("greeter", false),
            ("manager", false),
            ("", false),
        ] {
            assert_eq!(is_user_session_class(arg), expected, "{arg}");
        }
    }
}

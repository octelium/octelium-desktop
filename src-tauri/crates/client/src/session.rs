use std::time::{Duration, SystemTime};

use prost_types::Timestamp;
use ring::digest;

use crate::api::configv1::state::Domain;

const MAX_DEVICE_HOSTNAME_LEN: usize = 32;
const MAX_SHORT_EXPIRATION_GAP: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub installation_id: String,
    pub name: String,
}

pub fn get_device_id(installation_id: &str) -> String {
    get_digest(installation_id.as_bytes())
}

pub fn get_digest(arg: &[u8]) -> String {
    digest::digest(&digest::SHA256, arg)
        .as_ref()
        .iter()
        .map(|itm| format!("{itm:02x}"))
        .collect()
}

pub fn get_device_hostname(arg: &str) -> String {
    let arg = arg.trim();
    if arg.len() <= MAX_DEVICE_HOSTNAME_LEN {
        return arg.to_string();
    }

    let end = arg
        .char_indices()
        .map(|(idx, c)| idx + c.len_utf8())
        .take_while(|end| *end <= MAX_DEVICE_HOSTNAME_LEN)
        .last()
        .unwrap_or_default();

    arg[..end].trim().to_string()
}

pub fn get_time(arg: &Timestamp) -> Option<SystemTime> {
    SystemTime::try_from(*arg).ok()
}

fn get_expires_at(arg: Option<&Domain>, expires_in: i64) -> Option<SystemTime> {
    let expires_in = u64::try_from(expires_in).ok().filter(|itm| *itm > 0)?;
    let set_at = get_time(arg?.session_token_set_at.as_ref()?)?;

    set_at.checked_add(Duration::from_secs(expires_in))
}

pub fn get_access_token_expires_at(arg: Option<&Domain>) -> Option<SystemTime> {
    get_expires_at(arg, arg?.session_token.as_ref()?.expires_in)
}

pub fn get_refresh_token_expires_at(arg: Option<&Domain>) -> Option<SystemTime> {
    get_expires_at(arg, arg?.session_token.as_ref()?.refresh_token_expires_in)
}

pub fn get_access_token_renew_at(arg: Option<&Domain>) -> Option<SystemTime> {
    let expires_in = arg?.session_token.as_ref()?.expires_in;

    get_access_token_expires_at(arg)?.checked_sub(get_expiration_gap(expires_in))
}

pub fn has_valid_refresh_token(arg: Option<&Domain>) -> bool {
    get_refresh_token_expires_at(arg).is_some_and(|itm| SystemTime::now() < itm)
}

pub fn needs_new_access_token(arg: Option<&Domain>) -> bool {
    let Some(itm) = arg.filter(|itm| itm.session_token.is_some()) else {
        return true;
    };

    if itm.session_token_set_at.is_none() {
        return true;
    }

    get_access_token_renew_at(arg).is_some_and(|itm| SystemTime::now() > itm)
}

fn get_expiration_gap(expires_in: i64) -> Duration {
    let ret = Duration::from_secs(expires_in as u64) / 2;
    if expires_in < 3600 {
        return ret.min(MAX_SHORT_EXPIRATION_GAP);
    }

    ret
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::authv1::SessionToken;

    fn get_domain(age: u64, expires_in: i64, refresh_token_expires_in: i64) -> Domain {
        Domain {
            session_token: Some(SessionToken {
                access_token: "access".to_string(),
                refresh_token: "refresh".to_string(),
                expires_in,
                refresh_token_expires_in,
            }),
            session_token_set_at: Some((SystemTime::now() - Duration::from_secs(age)).into()),
            ..Default::default()
        }
    }

    #[test]
    fn test_get_device_id() {
        assert_eq!(
            get_device_id(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn test_get_device_hostname() {
        assert_eq!(get_device_hostname(" mac "), "mac");
        assert_eq!(get_device_hostname(&"a".repeat(40)), "a".repeat(32));
        assert_eq!(get_device_hostname(&"é".repeat(20)), "é".repeat(16));
        assert_eq!(
            get_device_hostname(&format!("a{}", "é".repeat(20))),
            format!("a{}", "é".repeat(15))
        );
    }

    #[test]
    fn test_has_valid_refresh_token() {
        assert!(!has_valid_refresh_token(None));
        assert!(!has_valid_refresh_token(Some(&Domain::default())));
        assert!(has_valid_refresh_token(Some(&get_domain(0, 3600, 7200))));
        assert!(!has_valid_refresh_token(Some(&get_domain(
            7201, 3600, 7200
        ))));
        assert!(!has_valid_refresh_token(Some(&get_domain(0, 3600, 0))));
    }

    #[test]
    fn test_needs_new_access_token() {
        assert!(needs_new_access_token(None));
        assert!(needs_new_access_token(Some(&Domain::default())));
        assert!(!needs_new_access_token(Some(&get_domain(0, 0, 7200))));

        assert!(!needs_new_access_token(Some(&get_domain(1000, 3600, 7200))));
        assert!(needs_new_access_token(Some(&get_domain(1900, 3600, 7200))));

        assert!(!needs_new_access_token(Some(&get_domain(500, 1800, 7200))));
        assert!(needs_new_access_token(Some(&get_domain(1300, 1800, 7200))));

        for expires_in in [60, 300, 600, 601] {
            let age = expires_in / 2;
            assert!(!needs_new_access_token(Some(&get_domain(
                age - 10,
                expires_in as i64,
                7200
            ))));
            assert!(needs_new_access_token(Some(&get_domain(
                age + 10,
                expires_in as i64,
                7200
            ))));
        }
    }
}

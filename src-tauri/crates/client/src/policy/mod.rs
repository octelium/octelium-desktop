#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

use std::sync::Arc;

use tonic::Code;

use crate::api::daemonv1::connection_options::{dns, Dns, L3Mode, TunnelMode};
use crate::api::daemonv1::ConnectionOptions;
use crate::error::{Error, Result};
use crate::options::canonicalize_domain;

pub type PolicySource = Arc<dyn Fn() -> Policy + Send + Sync>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    pub organization_name: Option<String>,
    pub cluster_domains: Option<Vec<String>>,
    pub require_browser_sign_in: bool,
    pub auto_connect: Option<bool>,
    pub tunnel_mode: Option<TunnelMode>,
    pub l3_mode: Option<L3Mode>,
    pub dns_mode: Option<dns::Mode>,
    pub launch_at_login: Option<bool>,
    pub check_for_updates: Option<bool>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Bool(bool),
    Integer(i64),
    String(String),
    List(Vec<String>),
    Invalid,
}

pub fn get_host_policy() -> Policy {
    #[cfg(any(target_os = "macos", windows))]
    {
        let store = platform::Store::new();
        Policy::new(|key| store.get(key))
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    Policy::default()
}

impl Policy {
    pub fn new(get: impl Fn(&str) -> Option<Value>) -> Self {
        let mut r = Reader {
            get,
            errors: Vec::new(),
        };

        let ret = Self {
            organization_name: r.read("OrganizationName", None, Value::to_text),
            cluster_domains: r.read_cluster_domains(),
            require_browser_sign_in: r
                .read("RequireBrowserSignIn", Some(true), Value::to_bool)
                .unwrap_or_default(),
            auto_connect: r.read("AutoConnect", None, Value::to_bool),
            tunnel_mode: r.read("TunnelMode", None, |itm| {
                TunnelMode::from_str_name(&itm.to_name()?)
                    .filter(|itm| *itm != TunnelMode::Unspecified)
            }),
            l3_mode: r.read("L3Mode", None, |itm| {
                L3Mode::from_str_name(&itm.to_name()?).filter(|itm| *itm != L3Mode::Unspecified)
            }),
            dns_mode: r.read("DNSMode", None, |itm| {
                dns::Mode::from_str_name(&itm.to_name()?)
                    .filter(|itm| *itm != dns::Mode::Unspecified)
            }),
            launch_at_login: r.read("LaunchAtLogin", None, Value::to_bool),
            check_for_updates: r.read("CheckForUpdates", None, Value::to_bool),
            errors: Vec::new(),
        };

        Self {
            errors: r.errors,
            ..ret
        }
    }

    pub fn is_managed(&self) -> bool {
        *self != Self::default()
    }

    pub fn is_domain_allowed(&self, domain: &str) -> bool {
        self.cluster_domains
            .as_ref()
            .is_none_or(|itm| itm.iter().any(|itm| itm == domain))
    }

    pub fn check_domain(&self, domain: &str) -> Result<()> {
        if !self.is_domain_allowed(domain) {
            return Err(Error::status(
                Code::PermissionDenied,
                format!("Your organization does not allow the domain {domain} on this device"),
            ));
        }

        Ok(())
    }

    pub fn get_auto_connect(&self, arg: bool) -> bool {
        self.auto_connect.unwrap_or(arg)
    }

    pub fn apply(&self, opts: &mut ConnectionOptions) {
        if let Some(itm) = self.tunnel_mode {
            opts.set_tunnel_mode(itm);
        }
        if let Some(itm) = self.l3_mode {
            opts.set_l3_mode(itm);
        }
        if let Some(itm) = self.dns_mode {
            opts.dns.get_or_insert_with(Dns::default).set_mode(itm);
        }
    }
}

struct Reader<F> {
    get: F,
    errors: Vec<String>,
}

impl<F: Fn(&str) -> Option<Value>> Reader<F> {
    fn read<T>(
        &mut self,
        key: &str,
        fallback: Option<T>,
        parse: impl FnOnce(&Value) -> Option<T>,
    ) -> Option<T> {
        let value = (self.get)(key).filter(|itm| !itm.is_empty())?;

        parse(&value).or_else(|| {
            self.errors.push(format!("The value of {key} is invalid"));
            fallback
        })
    }

    fn read_cluster_domains(&mut self) -> Option<Vec<String>> {
        let domains = self.read("ClusterDomains", Some(Vec::new()), Value::to_list)?;
        let mut ret = Vec::new();

        for itm in domains {
            match canonicalize_domain(&itm) {
                Ok(itm) if ret.contains(&itm) => {}
                Ok(itm) => ret.push(itm),
                Err(_) => self
                    .errors
                    .push(format!("ClusterDomains has an invalid domain: {itm}")),
            }
        }

        Some(ret)
    }
}

impl Value {
    fn is_empty(&self) -> bool {
        match self {
            Self::String(itm) => itm.trim().is_empty(),
            Self::List(itm) => itm.iter().all(|itm| itm.trim().is_empty()),
            _ => false,
        }
    }

    fn to_text(&self) -> Option<String> {
        match self {
            Self::String(itm) => Some(itm.trim().to_string()),
            _ => None,
        }
    }

    fn to_name(&self) -> Option<String> {
        self.to_text().map(|itm| itm.to_ascii_uppercase())
    }

    fn to_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(itm) => Some(*itm),
            Self::Integer(0) => Some(false),
            Self::Integer(1) => Some(true),
            Self::String(_) => match self.to_name()?.as_str() {
                "FALSE" | "0" => Some(false),
                "TRUE" | "1" => Some(true),
                _ => None,
            },
            _ => None,
        }
    }

    fn to_list(&self) -> Option<Vec<String>> {
        let items = match self {
            Self::String(itm) => std::slice::from_ref(itm),
            Self::List(itm) => itm,
            _ => return None,
        };

        let ret: Vec<String> = items
            .iter()
            .flat_map(|itm| itm.split(','))
            .map(str::trim)
            .filter(|itm| !itm.is_empty())
            .map(str::to_string)
            .collect();

        (!ret.is_empty()).then_some(ret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: &[&str] = &[
        "OrganizationName",
        "ClusterDomains",
        "RequireBrowserSignIn",
        "AutoConnect",
        "TunnelMode",
        "L3Mode",
        "DNSMode",
        "LaunchAtLogin",
        "CheckForUpdates",
    ];

    fn get_policy(values: &[(&str, Value)]) -> Policy {
        Policy::new(|key| {
            assert!(KEYS.contains(&key), "{key}");
            values
                .iter()
                .find(|(itm, _)| *itm == key)
                .map(|(_, value)| value.clone())
        })
    }

    fn get_string(arg: &str) -> Value {
        Value::String(arg.to_string())
    }

    fn get_list(arg: &[&str]) -> Value {
        Value::List(arg.iter().map(|itm| itm.to_string()).collect())
    }

    #[test]
    fn test_policy() {
        let ret = get_policy(&[]);
        assert_eq!(ret, Policy::default());
        assert!(!ret.is_managed());

        let ret = get_policy(&[
            ("OrganizationName", get_string(" Example, Inc. ")),
            ("ClusterDomains", get_string("example.com")),
            ("RequireBrowserSignIn", Value::Integer(1)),
            ("AutoConnect", Value::Bool(true)),
            ("TunnelMode", get_string("quicv0")),
            ("L3Mode", get_string("BOTH")),
            ("DNSMode", get_string("Disabled")),
            ("LaunchAtLogin", get_string("true")),
            ("CheckForUpdates", Value::Integer(0)),
        ]);
        assert_eq!(
            ret,
            Policy {
                organization_name: Some("Example, Inc.".to_string()),
                cluster_domains: Some(vec!["example.com".to_string()]),
                require_browser_sign_in: true,
                auto_connect: Some(true),
                tunnel_mode: Some(TunnelMode::Quicv0),
                l3_mode: Some(L3Mode::Both),
                dns_mode: Some(dns::Mode::Disabled),
                launch_at_login: Some(true),
                check_for_updates: Some(false),
                errors: Vec::new(),
            }
        );
        assert!(ret.is_managed());

        let values: Vec<_> = KEYS
            .iter()
            .flat_map(|key| [(*key, get_string(" ")), (*key, get_list(&[""]))])
            .collect();
        for itm in values {
            assert_eq!(
                get_policy(std::slice::from_ref(&itm)),
                Policy::default(),
                "{itm:?}"
            );
        }
    }

    #[test]
    fn test_cluster_domains() {
        for (value, expected, errors) in [
            (get_string("Example.com."), vec!["example.com"], 0),
            (
                get_string("example.com, example.org,,example.com"),
                vec!["example.com", "example.org"],
                0,
            ),
            (
                get_list(&["example.com", " example.org "]),
                vec!["example.com", "example.org"],
                0,
            ),
            (
                get_list(&["example.com", "https://example.org"]),
                vec!["example.com"],
                1,
            ),
            (get_string("localhost"), vec![], 1),
            (get_string("*.example.com"), vec![], 1),
            (get_string(","), vec![], 1),
            (Value::Integer(1), vec![], 1),
            (Value::Invalid, vec![], 1),
        ] {
            let ret = get_policy(&[("ClusterDomains", value.clone())]);
            assert_eq!(ret.cluster_domains.as_deref().unwrap(), expected);
            assert_eq!(ret.errors.len(), errors, "{value:?}");

            assert_eq!(
                ret.is_domain_allowed("example.com"),
                expected.contains(&"example.com")
            );
            assert_eq!(
                ret.check_domain("example.net").unwrap_err().code(),
                Some(Code::PermissionDenied)
            );
        }

        assert!(Policy::default().check_domain("example.net").is_ok());
    }

    #[test]
    fn test_invalid_values() {
        for key in KEYS.iter().filter(|itm| **itm != "ClusterDomains") {
            let expected = Policy {
                require_browser_sign_in: *key == "RequireBrowserSignIn",
                errors: vec![format!("The value of {key} is invalid")],
                ..Default::default()
            };

            assert_eq!(get_policy(&[(key, Value::Invalid)]), expected);
            assert_eq!(get_policy(&[(key, get_list(&["true"]))]), expected);
            if *key != "OrganizationName" {
                for itm in ["unknown", "TUNNEL_MODE_UNSPECIFIED", "MODE_UNSPECIFIED"] {
                    assert_eq!(get_policy(&[(key, get_string(itm))]), expected);
                }
                assert_eq!(get_policy(&[(key, Value::Integer(2))]), expected);
            }
        }
    }

    #[test]
    fn test_apply() {
        let user_opts = ConnectionOptions {
            tunnel_mode: TunnelMode::Quicv0 as i32,
            l3_mode: L3Mode::V6 as i32,
            mtu: 1300,
            ..Default::default()
        };

        let mut opts = user_opts.clone();
        Policy::default().apply(&mut opts);
        assert_eq!(opts, user_opts);
        assert!(Policy::default().get_auto_connect(true));
        assert!(!Policy::default().get_auto_connect(false));

        let policy = Policy {
            auto_connect: Some(false),
            tunnel_mode: Some(TunnelMode::Wireguard),
            l3_mode: Some(L3Mode::V4),
            dns_mode: Some(dns::Mode::Full),
            ..Default::default()
        };
        policy.apply(&mut opts);
        assert_eq!(opts.tunnel_mode(), TunnelMode::Wireguard);
        assert_eq!(opts.l3_mode(), L3Mode::V4);
        assert_eq!(opts.dns.unwrap().mode(), dns::Mode::Full);
        assert_eq!(opts.mtu, 1300);
        assert!(!policy.get_auto_connect(true));
    }

    #[test]
    fn test_templates() {
        let admx = include_str!("../../../../../mdm/windows/OcteliumDesktop.admx");
        let adml = include_str!("../../../../../mdm/windows/en-US/OcteliumDesktop.adml");
        let schema = include_str!("../../../../../mdm/macos/com.octelium.desktop.json");

        for key in KEYS {
            assert!(admx.contains(&format!("valueName=\"{key}\"")), "{key}");
            assert!(admx.contains(&format!("<policy name=\"{key}\"")), "{key}");
            assert!(adml.contains(&format!("<string id=\"{key}\">")), "{key}");
            assert!(schema.contains(&format!("\"{key}\": {{")), "{key}");
        }
        assert_eq!(admx.matches("<policy name=").count(), KEYS.len());
        for (prefix, element) in [("$(string.", "string"), ("$(presentation.", "presentation")] {
            for itm in admx.split(prefix).skip(1) {
                let id = itm.split(')').next().unwrap();
                assert!(adml.contains(&format!("<{element} id=\"{id}\">")), "{id}");
            }
        }
        assert_eq!(schema.matches("\"property_order\"").count(), KEYS.len());
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    #[ignore = "Requires the policy templates to be installed on this host"]
    fn test_host_policy() {
        assert_eq!(
            get_host_policy(),
            Policy {
                organization_name: Some("Example".to_string()),
                cluster_domains: Some(vec!["example.com".to_string()]),
                require_browser_sign_in: true,
                auto_connect: Some(true),
                launch_at_login: Some(true),
                check_for_updates: Some(false),
                ..Default::default()
            }
        );
    }
}

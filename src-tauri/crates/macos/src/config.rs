use std::path::PathBuf;

use objc2_foundation::{NSBundle, NSFileManager, NSString};
use octelium_client::error::{Error, Result};
use octelium_client::macos::keychain::KeychainSecretStore;

const APP_GROUP_KEY: &str = "OcteliumAppGroup";
const KEYCHAIN_GROUP_KEY: &str = "OcteliumKeychainGroup";
const TUNNEL_BUNDLE_ID_KEY: &str = "OcteliumTunnelBundleID";
const KEYCHAIN_SERVICE: &str = "com.octelium.desktop";
const TUNNEL_EXTENSION_NAME: &str = "OcteliumTunnel.appex";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub app_group: String,
    pub keychain_group: String,
    pub tunnel_bundle_id: String,
}

impl Config {
    pub fn load() -> Result<Self> {
        Ok(Self {
            app_group: get_info_string(APP_GROUP_KEY)?,
            keychain_group: get_info_string(KEYCHAIN_GROUP_KEY)?,
            tunnel_bundle_id: get_info_string(TUNNEL_BUNDLE_ID_KEY)?,
        })
    }

    pub fn get_state_dir(&self) -> Result<PathBuf> {
        let ret = NSFileManager::defaultManager()
            .containerURLForSecurityApplicationGroupIdentifier(&NSString::from_str(&self.app_group))
            .and_then(|itm| itm.path())
            .map(|itm| PathBuf::from(itm.to_string()).join("octelium"))
            .ok_or_else(|| {
                Error::failed_precondition(format!(
                    "The App Group {} is not available",
                    self.app_group
                ))
            })?;

        std::fs::create_dir_all(&ret).map_err(|err| {
            Error::internal(format!("Could not create the state directory: {err}"))
        })?;

        Ok(ret)
    }

    pub fn get_secret_store(&self) -> KeychainSecretStore {
        KeychainSecretStore {
            service: KEYCHAIN_SERVICE.to_string(),
            access_group: Some(self.keychain_group.clone()),
        }
    }

    pub fn get_status_notification(&self) -> String {
        format!("{}.tunnel.status", self.app_group)
    }
}

pub fn has_tunnel_bundle_id() -> bool {
    get_info_string(TUNNEL_BUNDLE_ID_KEY).is_ok()
}

pub fn has_tunnel_extension() -> bool {
    NSBundle::mainBundle()
        .builtInPlugInsPath()
        .is_some_and(|itm| {
            PathBuf::from(itm.to_string())
                .join(TUNNEL_EXTENSION_NAME)
                .is_dir()
        })
}

fn get_info_string(key: &str) -> Result<String> {
    NSBundle::mainBundle()
        .objectForInfoDictionaryKey(&NSString::from_str(key))
        .and_then(|itm| itm.downcast::<NSString>().ok())
        .map(|itm| itm.to_string())
        .filter(|itm| !itm.trim().is_empty())
        .ok_or_else(|| Error::internal(format!("The application bundle does not define {key}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config() {
        assert!(Config::load().is_err());
        assert!(!has_tunnel_bundle_id());
        assert!(!has_tunnel_extension());

        let cfg = Config {
            app_group: "TEAMID.com.octelium.desktop".to_string(),
            keychain_group: String::new(),
            tunnel_bundle_id: String::new(),
        };
        assert_eq!(
            cfg.get_status_notification(),
            "TEAMID.com.octelium.desktop.tunnel.status"
        );
    }
}

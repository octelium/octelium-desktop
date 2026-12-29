use core_foundation::base::{CFType, CFTypeRef, OSStatus, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::data::CFData;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::{CFString, CFStringRef};
use security_framework_sys::access_control::kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly;
use security_framework_sys::base::{errSecItemNotFound, errSecSuccess, SecCopyErrorMessageString};
use security_framework_sys::item::{
    kSecAttrAccessGroup, kSecAttrAccount, kSecAttrService, kSecClass, kSecClassGenericPassword,
    kSecMatchLimit, kSecReturnData, kSecUseDataProtectionKeychain, kSecValueData,
};
use security_framework_sys::keychain_item::{
    SecItemAdd, SecItemCopyMatching, SecItemDelete, SecItemUpdate,
};

use crate::error::{Error, Result};
use crate::secret::SecretStore;

const ERR_SEC_INTERACTION_NOT_ALLOWED: OSStatus = -25308;

#[link(name = "Security", kind = "framework")]
extern "C" {
    static kSecAttrAccessible: CFStringRef;
    static kSecMatchLimitOne: CFStringRef;
}

pub struct KeychainSecretStore {
    pub service: String,
    pub access_group: Option<String>,
}

type Item = (CFString, CFType);

impl KeychainSecretStore {
    fn get_query(&self, account: &str) -> Vec<Item> {
        let mut ret = unsafe {
            vec![
                (
                    get_str(kSecClass),
                    get_str(kSecClassGenericPassword).as_CFType(),
                ),
                (
                    get_str(kSecAttrService),
                    CFString::new(&self.service).as_CFType(),
                ),
                (get_str(kSecAttrAccount), CFString::new(account).as_CFType()),
                (
                    get_str(kSecUseDataProtectionKeychain),
                    CFBoolean::true_value().as_CFType(),
                ),
            ]
        };

        if let Some(itm) = &self.access_group {
            ret.push((
                get_str(unsafe { kSecAttrAccessGroup }),
                CFString::new(itm).as_CFType(),
            ));
        }

        ret
    }
}

impl SecretStore for KeychainSecretStore {
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>> {
        let mut query = self.get_query(account);
        query.push((
            get_str(unsafe { kSecReturnData }),
            CFBoolean::true_value().as_CFType(),
        ));
        query.push((
            get_str(unsafe { kSecMatchLimit }),
            get_str(unsafe { kSecMatchLimitOne }).as_CFType(),
        ));

        let mut ret: CFTypeRef = std::ptr::null();
        let status =
            unsafe { SecItemCopyMatching(get_dict(&query).as_concrete_TypeRef(), &mut ret) };
        if status == errSecItemNotFound {
            return Ok(None);
        }
        check(status)?;

        if ret.is_null() {
            return Ok(None);
        }

        unsafe { CFType::wrap_under_create_rule(ret) }
            .downcast_into::<CFData>()
            .map(|itm| Some(itm.bytes().to_vec()))
            .ok_or_else(|| Error::internal("Invalid Keychain item"))
    }

    fn set(&self, account: &str, data: &[u8]) -> Result<()> {
        let mut query = self.get_query(account);
        let attrs = unsafe {
            vec![
                (
                    get_str(kSecValueData),
                    CFData::from_buffer(data).as_CFType(),
                ),
                (
                    get_str(kSecAttrAccessible),
                    get_str(kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly).as_CFType(),
                ),
            ]
        };

        let status = unsafe {
            SecItemUpdate(
                get_dict(&query).as_concrete_TypeRef(),
                get_dict(&attrs).as_concrete_TypeRef(),
            )
        };
        if status != errSecItemNotFound {
            return check(status);
        }

        query.extend(attrs);
        check(unsafe { SecItemAdd(get_dict(&query).as_concrete_TypeRef(), std::ptr::null_mut()) })
    }

    fn delete(&self, account: &str) -> Result<()> {
        let query = get_dict(&self.get_query(account));

        match unsafe { SecItemDelete(query.as_concrete_TypeRef()) } {
            status if status == errSecItemNotFound => Ok(()),
            status => check(status),
        }
    }
}

fn get_str(arg: CFStringRef) -> CFString {
    unsafe { CFString::wrap_under_get_rule(arg) }
}

fn get_dict(arg: &[Item]) -> CFDictionary<CFString, CFType> {
    CFDictionary::from_CFType_pairs(arg)
}

fn check(status: OSStatus) -> Result<()> {
    if status == errSecSuccess {
        return Ok(());
    }

    if status == ERR_SEC_INTERACTION_NOT_ALLOWED {
        return Err(Error::status(
            tonic::Code::Unavailable,
            "The Keychain is locked. Unlock this Mac first",
        ));
    }

    let message = unsafe {
        let ret = SecCopyErrorMessageString(status, std::ptr::null_mut());
        if ret.is_null() {
            "Unknown Keychain error".to_string()
        } else {
            CFString::wrap_under_create_rule(ret).to_string()
        }
    };

    Err(Error::internal(format!(
        "Could not access the Keychain: {message} ({status})"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_check() {
        assert!(check(errSecSuccess).is_ok());
        assert_eq!(
            check(ERR_SEC_INTERACTION_NOT_ALLOWED).unwrap_err().code(),
            Some(tonic::Code::Unavailable)
        );
        assert!(check(-34018).unwrap_err().to_string().contains("-34018"));
    }

    #[test]
    fn test_unentitled_access() {
        let store = KeychainSecretStore {
            service: "com.octelium.desktop.tests".to_string(),
            access_group: Some("com.octelium.desktop.tests".to_string()),
        };

        assert!(store.set("test", b"value").is_err());
    }
}

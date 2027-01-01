use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_foundation_sys::preferences::{
    CFPreferencesAppSynchronize, CFPreferencesAppValueIsForced, CFPreferencesCopyAppValue,
};

use super::Value;

const PREFERENCE_DOMAIN: &str = "com.octelium.desktop";

pub struct Store {
    domain: CFString,
}

impl Store {
    pub fn new() -> Self {
        let domain = CFString::from_static_string(PREFERENCE_DOMAIN);
        unsafe { CFPreferencesAppSynchronize(domain.as_concrete_TypeRef()) };

        Self { domain }
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        let key = CFString::new(key);

        let ret = unsafe {
            if CFPreferencesAppValueIsForced(
                key.as_concrete_TypeRef(),
                self.domain.as_concrete_TypeRef(),
            ) == 0
            {
                return None;
            }

            CFPreferencesCopyAppValue(key.as_concrete_TypeRef(), self.domain.as_concrete_TypeRef())
        };
        if ret.is_null() {
            return None;
        }

        Some(get_value(&unsafe { CFType::wrap_under_create_rule(ret) }))
    }
}

fn get_value(arg: &CFType) -> Value {
    if let Some(itm) = arg.downcast::<CFBoolean>() {
        return Value::Bool(itm.into());
    }
    if let Some(itm) = arg.downcast::<CFNumber>() {
        return itm.to_i64().map_or(Value::Invalid, Value::Integer);
    }
    if let Some(itm) = arg.downcast::<CFString>() {
        return Value::String(itm.to_string());
    }
    if let Some(itm) = arg.downcast::<CFArray>() {
        return itm
            .iter()
            .map(|itm| {
                unsafe { CFType::wrap_under_get_rule(*itm) }
                    .downcast::<CFString>()
                    .map(|itm| itm.to_string())
            })
            .collect::<Option<Vec<_>>>()
            .map_or(Value::Invalid, Value::List);
    }

    Value::Invalid
}

#[cfg(test)]
mod tests {
    use core_foundation::data::CFData;

    use super::*;

    #[test]
    fn test_get_value() {
        for (arg, expected) in [
            (CFBoolean::true_value().as_CFType(), Value::Bool(true)),
            (CFNumber::from(1i64).as_CFType(), Value::Integer(1)),
            (
                CFString::new("example.com").as_CFType(),
                Value::String("example.com".to_string()),
            ),
            (
                CFArray::from_CFTypes(&[CFString::new("example.com")]).as_CFType(),
                Value::List(vec!["example.com".to_string()]),
            ),
            (
                CFArray::from_CFTypes(&[CFNumber::from(1i64)]).as_CFType(),
                Value::Invalid,
            ),
            (CFData::from_buffer(b"data").as_CFType(), Value::Invalid),
        ] {
            assert_eq!(get_value(&arg), expected);
        }
    }

    #[test]
    fn test_unmanaged_key() {
        assert_eq!(Store::new().get("OcteliumMissingKey"), None);
    }
}

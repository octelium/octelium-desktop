use objc2_service_management::{SMAppService, SMAppServiceStatus};
use octelium_client::error::{Error, Result};

use crate::get_error_message;

pub fn is_enabled() -> bool {
    unsafe { SMAppService::mainAppService().status() == SMAppServiceStatus::Enabled }
}

pub fn set_enabled(arg: bool) -> Result<()> {
    if is_enabled() == arg {
        return Ok(());
    }

    let ret = unsafe {
        let svc = SMAppService::mainAppService();
        if arg {
            svc.registerAndReturnError()
        } else {
            svc.unregisterAndReturnError()
        }
    };

    ret.map_err(|err| {
        Error::internal(format!(
            "Could not update the login item: {}",
            get_error_message(&err)
        ))
    })
}

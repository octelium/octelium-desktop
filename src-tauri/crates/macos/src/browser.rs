use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSString, NSURL};
use octelium_client::error::{Error, Result};

pub fn open_url(url: &str) -> Result<()> {
    let url = NSURL::URLWithString(&NSString::from_str(url))
        .ok_or_else(|| Error::invalid_argument("The URL is invalid"))?;

    if !NSWorkspace::sharedWorkspace().openURL(&url) {
        return Err(Error::internal("Could not open the browser"));
    }

    Ok(())
}

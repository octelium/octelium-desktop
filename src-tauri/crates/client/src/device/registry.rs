#[cfg(windows)]
pub use super::windows::registry::read;

#[cfg(not(windows))]
pub fn read(
    _: &crate::api::authv1::device_probe::ReadRegistry,
    _: &super::platform::identity::Identity,
) -> std::io::Result<crate::api::authv1::DeviceProbeResult> {
    use crate::api::authv1::device_probe_result::Status;

    Ok(super::probe::new_status(
        Status::Unsupported,
        "registry probe not supported on this platform",
    ))
}

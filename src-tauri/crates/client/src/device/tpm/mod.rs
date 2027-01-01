#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(target_os = "linux", windows))]
mod util;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::{activate_credential, create_attestation_key, is_available};
#[cfg(windows)]
pub use windows::{activate_credential, create_attestation_key, is_available};

#[cfg(not(any(target_os = "linux", windows)))]
pub use unsupported::{activate_credential, create_attestation_key, is_available};

#[cfg(not(any(target_os = "linux", windows)))]
mod unsupported {
    use std::io;

    use crate::api::authv1::register_authenticator_begin_request::pre_challenge;

    pub fn is_available() -> bool {
        false
    }

    pub fn create_attestation_key() -> io::Result<pre_challenge::Tpm> {
        Err(get_error())
    }

    pub fn activate_credential(_: &[u8], _: &[u8], _: &[u8]) -> io::Result<Vec<u8>> {
        Err(get_error())
    }

    fn get_error() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "TPM Authenticator is not supported on this platform",
        )
    }
}

use std::io;

use windows_sys::Win32::Foundation::CRYPT_E_NOT_FOUND;
use windows_sys::Win32::Security::Cryptography::{
    CertCloseStore, CertEnumCertificatesInStore, NCryptCreatePersistedKey, NCryptFinalizeKey,
    NCryptFreeObject, NCryptGetProperty, NCryptOpenKey, NCryptOpenStorageProvider,
    NCryptSetProperty, CERT_CONTEXT, HCERTSTORE, NCRYPT_HANDLE, NCRYPT_KEY_HANDLE,
    NCRYPT_PROV_HANDLE,
};
use windows_sys::Win32::System::TpmBaseServices::{Tbsi_GetDeviceInfo, TPM_DEVICE_INFO};

use super::util::{
    get_certificate, get_invalid_data_error, get_rsa_public_key, AttestationKey, KeyEncoding,
};
use crate::api::authv1::register_authenticator_begin_request::pre_challenge::{self, tpm::EkType};
use crate::device::windows::to_wide;

const PROVIDER_NAME: &str = "Microsoft Platform Crypto Provider";

const TPM_VERSION_20: u32 = 2;

const RSA_KEY_BITS: u32 = 2048;
const RSA_PUBLIC_MAGIC: u32 = 0x3141_5352;
const RSA_BLOB_HEADER_LEN: usize = 24;
const RSA_MAX_EXPONENT_LEN: usize = 8;

const KEY_USAGE_POLICY_IDENTITY: u32 = 0x8;

const TPM12_BINDING_HEADER: [u8; 4] = [1, 1, 0, 0];

pub fn is_available() -> bool {
    Provider::open().is_ok()
}

pub fn create_attestation_key() -> io::Result<pre_challenge::Tpm> {
    let provider = Provider::open()?;

    let ek_type = match provider.get_ek_certificate()? {
        Some(ret) => EkType::EkCertificateDer(ret),
        None => EkType::EkPublicKey(provider.get_ek_public_key()?),
    };
    let key = provider.create_key()?;

    Ok(pre_challenge::Tpm {
        ak_bytes: key.to_bytes()?,
        attestation_parameters: Some(key.get_attestation_parameters()),
        ek_certificate_intermediates_der: Vec::new(),
        ek_type: Some(ek_type),
    })
}

pub fn activate_credential(
    ak_bytes: &[u8],
    credential: &[u8],
    secret: &[u8],
) -> io::Result<Vec<u8>> {
    let key = AttestationKey::parse(ak_bytes, KeyEncoding::OsManaged)?;

    Provider::open()?
        .open_key(&key.name)?
        .activate_credential(&[credential, secret].concat())
}

struct Object {
    handle: NCRYPT_HANDLE,
}

impl Object {
    fn get_property(&self, name: &str) -> io::Result<Vec<u8>> {
        let name = to_wide(name);
        let mut len = 0;
        check(unsafe {
            NCryptGetProperty(
                self.handle,
                name.as_ptr(),
                std::ptr::null_mut(),
                0,
                &mut len,
                0,
            )
        })?;

        let mut ret = vec![0; len as usize];
        check(unsafe {
            NCryptGetProperty(
                self.handle,
                name.as_ptr(),
                ret.as_mut_ptr(),
                len,
                &mut len,
                0,
            )
        })?;
        ret.truncate(len as usize);

        Ok(ret)
    }

    fn set_property(&self, name: &str, data: &[u8]) -> io::Result<()> {
        check(unsafe {
            NCryptSetProperty(
                self.handle,
                to_wide(name).as_ptr(),
                data.as_ptr(),
                data.len() as u32,
                0,
            )
        })
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        unsafe { NCryptFreeObject(self.handle) };
    }
}

struct Provider {
    object: Object,
}

impl Provider {
    fn open() -> io::Result<Self> {
        check_version()?;

        let mut handle: NCRYPT_PROV_HANDLE = 0;
        check(unsafe {
            NCryptOpenStorageProvider(&mut handle, to_wide(PROVIDER_NAME).as_ptr(), 0)
        })?;

        Ok(Self {
            object: Object { handle },
        })
    }

    fn get_ek_certificate(&self) -> io::Result<Option<Vec<u8>>> {
        let mut ret = self.get_certificates("PCP_RSA_EKNVCERT")?;
        if let Ok(certs) = self.get_certificates("PCP_ECC_EKNVCERT") {
            ret.extend(certs);
        }
        if ret.is_empty() {
            ret = self.get_certificates("PCP_EKNVCERT")?;
        }

        ret.first().map(|itm| get_certificate(itm)).transpose()
    }

    fn get_certificates(&self, name: &str) -> io::Result<Vec<Vec<u8>>> {
        let mut store = CertificateStore {
            handle: std::ptr::null_mut(),
        };
        let mut len = 0;
        check(unsafe {
            NCryptGetProperty(
                self.object.handle,
                to_wide(name).as_ptr(),
                (&raw mut store.handle).cast(),
                size_of::<HCERTSTORE>() as u32,
                &mut len,
                0,
            )
        })?;

        store.get_certificates()
    }

    fn get_ek_public_key(&self) -> io::Result<Vec<u8>> {
        decode_rsa_public_key(&self.object.get_property("PCP_EKPUB")?)
    }

    fn create_key(&self) -> io::Result<AttestationKey> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let name = format!("ak-{}", &id[..10]);

        let mut handle: NCRYPT_KEY_HANDLE = 0;
        check(unsafe {
            NCryptCreatePersistedKey(
                self.object.handle,
                &mut handle,
                to_wide("RSA").as_ptr(),
                to_wide(&name).as_ptr(),
                0,
                0,
            )
        })?;
        let key = Object { handle };

        key.set_property("Length", &RSA_KEY_BITS.to_le_bytes())?;
        key.set_property(
            "PCP_KEY_USAGE_POLICY",
            &KEY_USAGE_POLICY_IDENTITY.to_le_bytes(),
        )?;
        check(unsafe { NCryptFinalizeKey(key.handle, 0) })?;

        decode_key(&name, &key.get_property("PCP_TPM12_IDBINDING")?)
    }

    fn open_key(&self, name: &str) -> io::Result<Key> {
        let mut handle: NCRYPT_KEY_HANDLE = 0;
        check(unsafe {
            NCryptOpenKey(
                self.object.handle,
                &mut handle,
                to_wide(name).as_ptr(),
                0,
                0,
            )
        })?;

        Ok(Key {
            object: Object { handle },
        })
    }
}

struct Key {
    object: Object,
}

impl Key {
    fn activate_credential(&self, blob: &[u8]) -> io::Result<Vec<u8>> {
        self.object.set_property("PCP_TPM12_IDACTIVATION", blob)?;
        self.object.get_property("PCP_TPM12_IDACTIVATION")
    }
}

struct CertificateStore {
    handle: HCERTSTORE,
}

impl CertificateStore {
    fn get_certificates(&self) -> io::Result<Vec<Vec<u8>>> {
        let mut ret = Vec::new();
        let mut cur: *const CERT_CONTEXT = std::ptr::null();

        loop {
            cur = unsafe { CertEnumCertificatesInStore(self.handle, cur) };
            let Some(itm) = (unsafe { cur.as_ref() }) else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(CRYPT_E_NOT_FOUND) {
                    return Ok(ret);
                }
                return Err(err);
            };

            ret.push(
                unsafe {
                    std::slice::from_raw_parts(itm.pbCertEncoded, itm.cbCertEncoded as usize)
                }
                .to_vec(),
            );
        }
    }
}

impl Drop for CertificateStore {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { CertCloseStore(self.handle, 0) };
        }
    }
}

fn check_version() -> io::Result<()> {
    let mut info = TPM_DEVICE_INFO::default();
    let code =
        unsafe { Tbsi_GetDeviceInfo(size_of::<TPM_DEVICE_INFO>() as u32, (&raw mut info).cast()) };
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code as i32));
    }

    if info.tpmVersion != TPM_VERSION_20 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("Unsupported TPM version: {}", info.tpmVersion),
        ));
    }

    Ok(())
}

fn decode_key(name: &str, blob: &[u8]) -> io::Result<AttestationKey> {
    if blob.starts_with(&TPM12_BINDING_HEADER) {
        return Err(get_invalid_data_error("The TPM 1.2 keys are not supported"));
    }

    let mut ret = AttestationKey::new(KeyEncoding::OsManaged, name, Vec::new());
    let mut rest = blob;
    for itm in [
        &mut ret.public,
        &mut ret.create_data,
        &mut ret.create_attestation,
    ] {
        *itm = take_sized_data(&mut rest)
            .ok_or_else(|| get_invalid_data_error("The identity binding is truncated"))?
            .to_vec();
    }
    ret.create_signature = rest.to_vec();

    Ok(ret)
}

fn take_sized_data<'a>(arg: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (len, rest) = arg.split_first_chunk()?;
    let (ret, rest) = rest.split_at_checked(u16::from_be_bytes(*len).into())?;
    *arg = rest;

    Some(ret)
}

fn decode_rsa_public_key(blob: &[u8]) -> io::Result<Vec<u8>> {
    let get_invalid_error = || get_invalid_data_error("The EK public key is invalid");

    let (header, rest) = blob
        .split_at_checked(RSA_BLOB_HEADER_LEN)
        .ok_or_else(get_invalid_error)?;
    let header = header.as_chunks().0;
    let get_field = |idx: usize| u32::from_le_bytes(header[idx]) as usize;

    let exponent_len = get_field(2);
    if get_field(0) != RSA_PUBLIC_MAGIC as usize || exponent_len > RSA_MAX_EXPONENT_LEN {
        return Err(get_invalid_error());
    }

    let (exponent, rest) = rest
        .split_at_checked(exponent_len)
        .ok_or_else(get_invalid_error)?;
    let modulus = rest.get(..get_field(3)).ok_or_else(get_invalid_error)?;

    Ok(get_rsa_public_key(modulus, exponent))
}

fn check(code: i32) -> io::Result<()> {
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_key() {
        let blob = [0, 2, 1, 2, 0, 1, 3, 0, 3, 4, 5, 6, 7, 8];
        let ret = decode_key("ak-1", &blob).unwrap();
        assert_eq!(ret.name, "ak-1");
        assert_eq!(ret.public, [1, 2]);
        assert_eq!(ret.create_data, [3]);
        assert_eq!(ret.create_attestation, [4, 5, 6]);
        assert_eq!(ret.create_signature, [7, 8]);
        assert!(ret.key_blob.is_empty());

        assert!(decode_key("ak-1", &blob[..8]).is_err());
        assert!(decode_key("ak-1", &[]).is_err());
        assert!(decode_key("ak-1", &[1, 1, 0, 0, 0, 0]).is_err());
    }

    #[test]
    fn test_decode_rsa_public_key() {
        let get_blob = |magic: u32, exponent: &[u8], modulus: &[u8]| {
            [
                magic,
                2048,
                exponent.len() as u32,
                modulus.len() as u32,
                0,
                0,
            ]
            .iter()
            .flat_map(|itm| itm.to_le_bytes())
            .chain(exponent.iter().copied())
            .chain(modulus.iter().copied())
            .collect::<Vec<_>>()
        };

        let blob = get_blob(RSA_PUBLIC_MAGIC, &[1, 0, 1], &[0x80; 256]);
        assert_eq!(
            decode_rsa_public_key(&blob).unwrap(),
            get_rsa_public_key(&[0x80; 256], &[1, 0, 1])
        );

        assert!(decode_rsa_public_key(&blob[..blob.len() - 1]).is_err());
        assert!(decode_rsa_public_key(&blob[..10]).is_err());
        assert!(decode_rsa_public_key(&get_blob(1, &[1, 0, 1], &[0x80; 256])).is_err());
        assert!(decode_rsa_public_key(&get_blob(RSA_PUBLIC_MAGIC, &[1; 9], &[0x80; 256])).is_err());
    }

    #[test]
    fn test_provider() {
        let Ok(provider) = Provider::open() else {
            assert!(!is_available());
            return;
        };
        assert!(is_available());
        assert!(provider.open_key("octelium-missing").is_err());
    }
}

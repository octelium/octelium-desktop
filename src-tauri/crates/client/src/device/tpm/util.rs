use std::io;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::api::authv1::register_authenticator_begin_request::pre_challenge::tpm::AttestationParameters;

const TPM_VERSION: u8 = 2;

const CERTIFICATE_HEADER: [u8; 3] = [0x10, 0x01, 0x00];

const DER_INTEGER: u8 = 0x02;
const DER_BIT_STRING: u8 = 0x03;
const DER_SEQUENCE: u8 = 0x30;

const RSA_ALGORITHM: [u8; 15] = [
    0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum KeyEncoding {
    OsManaged = 1,
    Encrypted = 2,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct AttestationKey {
    key_encoding: u8,
    #[serde(rename = "TPMVersion")]
    tpm_version: u8,
    #[serde(with = "bytes")]
    pub public: Vec<u8>,
    #[serde(with = "bytes")]
    pub create_data: Vec<u8>,
    #[serde(with = "bytes")]
    pub create_attestation: Vec<u8>,
    #[serde(with = "bytes")]
    pub create_signature: Vec<u8>,
    pub name: String,
    #[serde(with = "bytes")]
    pub key_blob: Vec<u8>,
}

impl AttestationKey {
    pub fn new(encoding: KeyEncoding, name: &str, key_blob: Vec<u8>) -> Self {
        Self {
            key_encoding: encoding as u8,
            tpm_version: TPM_VERSION,
            name: name.to_string(),
            key_blob,
            ..Default::default()
        }
    }

    pub fn parse(arg: &[u8], encoding: KeyEncoding) -> io::Result<Self> {
        let ret: Self = serde_json::from_slice(arg)?;
        if ret.tpm_version != TPM_VERSION {
            return Err(get_invalid_data_error(format!(
                "The attestation key has a different TPM version: {}",
                ret.tpm_version
            )));
        }
        if ret.key_encoding != encoding as u8 {
            return Err(get_invalid_data_error(format!(
                "The attestation key has an unsupported encoding: {}",
                ret.key_encoding
            )));
        }

        Ok(ret)
    }

    pub fn to_bytes(&self) -> io::Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    pub fn get_attestation_parameters(&self) -> AttestationParameters {
        AttestationParameters {
            public: self.public.clone(),
            create_data: self.create_data.clone(),
            create_attestation: self.create_attestation.clone(),
            create_signature: self.create_signature.clone(),
        }
    }
}

mod bytes {
    use super::*;

    pub fn serialize<S: Serializer>(arg: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        if arg.is_empty() {
            return serializer.serialize_none();
        }

        serializer.serialize_str(&STANDARD.encode(arg))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let ret = Option::<String>::deserialize(deserializer)?.unwrap_or_default();

        STANDARD.decode(ret).map_err(serde::de::Error::custom)
    }
}

pub fn get_certificate(arg: &[u8]) -> io::Result<Vec<u8>> {
    let mut cert = arg;

    if cert.len() > 5 && cert.starts_with(&CERTIFICATE_HEADER) {
        let len = usize::from(u16::from_be_bytes([cert[3], cert[4]]));
        cert = cert
            .get(5..5 + len)
            .ok_or_else(|| get_invalid_data_error("The EK certificate is truncated"))?;
    }

    Ok(get_der_sequence(cert)
        .ok_or_else(|| get_invalid_data_error("The EK certificate is invalid"))?
        .to_vec())
}

fn get_der_sequence(arg: &[u8]) -> Option<&[u8]> {
    if *arg.first()? != DER_SEQUENCE {
        return None;
    }

    let first = usize::from(*arg.get(1)?);
    let (header_len, len) = match first {
        0..=0x7f => (2, first),
        0x81..=0x84 => {
            let end = 2 + first - 0x80;
            (
                end,
                arg.get(2..end)?
                    .iter()
                    .fold(0, |ret, itm| (ret << 8) | usize::from(*itm)),
            )
        }
        _ => return None,
    };
    if len == 0 {
        return None;
    }

    arg.get(..header_len.checked_add(len)?)
}

pub fn get_rsa_public_key(modulus: &[u8], exponent: &[u8]) -> Vec<u8> {
    let key = get_der(
        DER_SEQUENCE,
        &[get_der_integer(modulus), get_der_integer(exponent)].concat(),
    );

    get_der(
        DER_SEQUENCE,
        &[
            RSA_ALGORITHM.to_vec(),
            get_der(DER_BIT_STRING, &[vec![0], key].concat()),
        ]
        .concat(),
    )
}

fn get_der_integer(arg: &[u8]) -> Vec<u8> {
    let start = arg
        .iter()
        .position(|itm| *itm != 0)
        .unwrap_or(arg.len().saturating_sub(1));
    let mut ret = arg[start..].to_vec();
    if ret.first().is_none_or(|itm| itm & 0x80 != 0) {
        ret.insert(0, 0);
    }

    get_der(DER_INTEGER, &ret)
}

fn get_der(tag: u8, arg: &[u8]) -> Vec<u8> {
    let mut ret = vec![tag];

    if arg.len() < 0x80 {
        ret.push(arg.len() as u8);
    } else {
        let len: Vec<_> = arg
            .len()
            .to_be_bytes()
            .into_iter()
            .skip_while(|itm| *itm == 0)
            .collect();
        ret.push(0x80 | len.len() as u8);
        ret.extend(len);
    }
    ret.extend(arg);

    ret
}

pub fn get_invalid_data_error(arg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, arg.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_attestation_key() {
        let key = AttestationKey {
            public: vec![1],
            create_data: vec![2],
            create_attestation: vec![3],
            create_signature: vec![4],
            ..AttestationKey::new(KeyEncoding::Encrypted, "", vec![5])
        };

        let data = key.to_bytes().unwrap();
        assert_eq!(
            String::from_utf8(data.clone()).unwrap(),
            concat!(
                r#"{"KeyEncoding":2,"TPMVersion":2,"Public":"AQ==","CreateData":"Ag==","#,
                r#""CreateAttestation":"Aw==","CreateSignature":"BA==","Name":"","KeyBlob":"BQ=="}"#
            )
        );
        assert_eq!(
            AttestationKey::parse(&data, KeyEncoding::Encrypted).unwrap(),
            key
        );
        assert!(AttestationKey::parse(&data, KeyEncoding::OsManaged).is_err());

        let data =
            br#"{"KeyEncoding":1,"TPMVersion":2,"Public":"AQ==","Name":"ak-1","KeyBlob":null}"#;
        let key = AttestationKey::parse(data, KeyEncoding::OsManaged).unwrap();
        assert_eq!(key.name, "ak-1");
        assert!(key.key_blob.is_empty());
        assert!(key.create_data.is_empty());
        assert!(String::from_utf8(key.to_bytes().unwrap())
            .unwrap()
            .contains(r#""KeyBlob":null"#));

        for data in [
            &br#"{"KeyEncoding":1,"TPMVersion":1}"#[..],
            br#"{"KeyEncoding":1,"TPMVersion":2,"Public":"%"}"#,
            b"{}",
            b"",
        ] {
            assert!(AttestationKey::parse(data, KeyEncoding::OsManaged).is_err());
        }
    }

    #[test]
    fn test_get_certificate() {
        let cert = get_der(DER_SEQUENCE, &[1; 300]);
        assert_eq!(cert.len(), 304);

        assert_eq!(get_certificate(&cert).unwrap(), cert);
        assert_eq!(
            get_certificate(&[cert.clone(), vec![0; 20]].concat()).unwrap(),
            cert
        );

        let mut wrapped = CERTIFICATE_HEADER.to_vec();
        wrapped.extend((cert.len() as u16).to_be_bytes());
        wrapped.extend(&cert);
        assert_eq!(get_certificate(&wrapped).unwrap(), cert);
        wrapped.extend([0xff; 20]);
        assert_eq!(get_certificate(&wrapped).unwrap(), cert);

        for itm in [
            &[][..],
            &[0xff; 40],
            &[0x30],
            &[0x30, 0],
            &[0x30, 0x80, 1, 0],
            &cert[..100],
            &wrapped[..100],
        ] {
            assert!(get_certificate(itm).is_err());
        }
    }

    #[test]
    fn test_get_rsa_public_key() {
        assert_eq!(get_der_integer(&[0]), [2, 1, 0]);
        assert_eq!(get_der_integer(&[]), [2, 1, 0]);
        assert_eq!(get_der_integer(&[0, 1, 0, 1]), [2, 3, 1, 0, 1]);
        assert_eq!(get_der_integer(&[0x80]), [2, 2, 0, 0x80]);

        let ret = get_rsa_public_key(&[0x80; 256], &[1, 0, 1]);
        assert_eq!(ret.len(), 294);
        assert_eq!(get_der_sequence(&ret), Some(&ret[..]));
        assert_eq!(ret[..4], [0x30, 0x82, 0x01, 0x22]);
        assert_eq!(ret[4..19], RSA_ALGORITHM);
        assert_eq!(ret[289..], [0x02, 0x03, 1, 0, 1]);
    }
}

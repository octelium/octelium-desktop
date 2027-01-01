use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use tpm2_protocol::basic::{TpmBuffer, TpmHandle, TpmInt32, TpmUint16, TpmUint32};
use tpm2_protocol::constant::TPM_MAX_COMMAND_SIZE;
use tpm2_protocol::data::{
    Tpm2bPrivate, Tpm2bPublic, TpmAlgId, TpmRh, TpmSe, TpmSt, TpmaObject, TpmaSession,
    TpmsAuthCommand, TpmsRsaParms, TpmsSchemeHash, TpmtPublic, TpmtRsaScheme, TpmtSigScheme,
    TpmtSymDefObject, TpmuAsymScheme, TpmuPublicId, TpmuPublicParms, TpmuSigScheme, TpmuSymKeyBits,
    TpmuSymMode,
};
use tpm2_protocol::frame::{
    tpm_marshal_command, TpmActivateCredentialCommand, TpmActivateCredentialResponse,
    TpmCertifyCreationCommand, TpmCertifyCreationResponse, TpmCreateCommand,
    TpmCreatePrimaryCommand, TpmCreatePrimaryResponse, TpmCreateResponse, TpmEvictControlCommand,
    TpmEvictControlResponse, TpmFlushContextCommand, TpmFlushContextResponse, TpmFrame,
    TpmLoadCommand, TpmLoadResponse, TpmNvReadCommand, TpmNvReadPublicCommand,
    TpmNvReadPublicResponse, TpmNvReadResponse, TpmPolicySecretCommand, TpmPolicySecretResponse,
    TpmReadPublicCommand, TpmReadPublicResponse, TpmResponse, TpmStartAuthSessionCommand,
    TpmStartAuthSessionResponse, TpmUnmarshalBody,
};
use tpm2_protocol::{TpmError, TpmMarshal, TpmUnmarshal, TpmWriter};

use super::util::{
    get_certificate, get_invalid_data_error, get_rsa_public_key, AttestationKey, KeyEncoding,
};
use crate::api::authv1::register_authenticator_begin_request::pre_challenge::{self, tpm::EkType};

const SYSFS_DIR: &str = "/sys/class/tpm";
const DEVICE_DIR: &str = "/dev";

const RESPONSE_HEADER_LEN: usize = 10;
const NV_BLOCK_LEN: u16 = 512;

const SRK_HANDLE: u32 = 0x8100_0001;
const EK_HANDLE: u32 = 0x8101_0001;

const EK_CERTIFICATE_INDEX: u32 = 0x01c0_0002;
const EK_NONCE_INDEX: u32 = 0x01c0_0003;

const RSA_KEY_BITS: u16 = 2048;
const RSA_KEY_LEN: usize = 256;
const RSA_DEFAULT_EXPONENT: [u8; 3] = [1, 0, 1];

const EK_POLICY: [u8; 32] = [
    0x83, 0x71, 0x97, 0x67, 0x44, 0x84, 0xb3, 0xf8, 0x1a, 0x90, 0xcc, 0x8d, 0x46, 0xa5, 0xd7, 0x24,
    0xfd, 0x52, 0xd7, 0x6e, 0x06, 0x52, 0x0b, 0x64, 0xf2, 0xa1, 0xda, 0x1b, 0x33, 0x14, 0x69, 0xaa,
];

pub fn is_available() -> bool {
    get_device_path(Path::new(SYSFS_DIR)).is_ok()
}

pub fn create_attestation_key() -> io::Result<pre_challenge::Tpm> {
    Tpm::open()?.create_attestation_key()
}

pub fn activate_credential(
    ak_bytes: &[u8],
    credential: &[u8],
    secret: &[u8],
) -> io::Result<Vec<u8>> {
    Tpm::open()?.activate_credential(ak_bytes, credential, secret)
}

fn get_device_path(sysfs_dir: &Path) -> io::Result<PathBuf> {
    let get_not_found_error =
        || io::Error::new(io::ErrorKind::NotFound, "Could not find a TPM 2.0 device");

    let mut devices = match std::fs::read_dir(sysfs_dir) {
        Ok(ret) => ret.collect::<io::Result<Vec<_>>>()?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(get_not_found_error()),
        Err(err) => return Err(err),
    };
    devices.sort_by_key(|itm| itm.file_name());

    for itm in devices {
        if !itm.file_name().to_string_lossy().starts_with("tpm")
            || itm.path().join("caps").try_exists()?
        {
            continue;
        }

        let name = match std::fs::read_dir(itm.path().join("device").join("tpmrm")) {
            Ok(mut ret) => ret.next().transpose()?.map(|itm| itm.file_name()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };

        return Ok(Path::new(DEVICE_DIR).join(name.unwrap_or(itm.file_name())));
    }

    Err(get_not_found_error())
}

struct Tpm<T> {
    device: T,
}

impl Tpm<File> {
    fn open() -> io::Result<Self> {
        Ok(Self {
            device: OpenOptions::new()
                .read(true)
                .write(true)
                .open(get_device_path(Path::new(SYSFS_DIR))?)?,
        })
    }
}

impl<T: Read + Write> Tpm<T> {
    fn create_attestation_key(&mut self) -> io::Result<pre_challenge::Tpm> {
        let ek_type = match self.get_ek_certificate() {
            Ok(ret) => EkType::EkCertificateDer(ret),
            Err(err) => {
                log::debug!("Could not get the EK certificate: {err}");
                EkType::EkPublicKey(self.get_ek_public_key()?)
            }
        };

        let key = self.create_key()?;

        Ok(pre_challenge::Tpm {
            ak_bytes: key.to_bytes()?,
            attestation_parameters: Some(key.get_attestation_parameters()),
            ek_certificate_intermediates_der: Vec::new(),
            ek_type: Some(ek_type),
        })
    }

    fn activate_credential(
        &mut self,
        ak_bytes: &[u8],
        credential: &[u8],
        secret: &[u8],
    ) -> io::Result<Vec<u8>> {
        let key = AttestationKey::parse(ak_bytes, KeyEncoding::Encrypted)?;
        let credential_blob = get_buffer(get_sized_data(credential)?)?;
        let secret = get_buffer(get_sized_data(secret)?)?;

        let ek = self.get_or_create_key(EK_HANDLE, Self::get_ek_template)?;
        let srk = self.get_or_create_key(SRK_HANDLE, |_| get_srk_template())?;
        let ak = self.load(
            srk,
            Tpm2bPrivate::try_from(&key.key_blob[..]).map_err(get_error)?,
            Tpm2bPublic {
                inner: unmarshal(&key.public)?,
            },
        )?;

        let ret = self
            .create_ek_session()
            .and_then(|session| {
                let ret = self.execute::<TpmActivateCredentialResponse>(
                    &TpmActivateCredentialCommand {
                        handles: [ak, ek],
                        credential_blob,
                        secret,
                    },
                    &[
                        get_password_auth(),
                        TpmsAuthCommand {
                            session_handle: session,
                            session_attributes: TpmaSession::CONTINUE_SESSION,
                            ..Default::default()
                        },
                    ],
                );
                self.flush(session);

                ret
            })
            .map(|itm| itm.cert_info.to_vec());
        self.flush(ak);

        ret
    }

    fn get_ek_certificate(&mut self) -> io::Result<Vec<u8>> {
        get_certificate(&self.read_nv(EK_CERTIFICATE_INDEX, get_handle(EK_CERTIFICATE_INDEX))?)
    }

    fn get_ek_public_key(&mut self) -> io::Result<Vec<u8>> {
        let template = self.get_ek_template()?;
        let ek = self.create_primary(template)?;
        let [handle] = ek.handles;
        self.flush(handle);

        let public = ek.out_public.inner;
        let (TpmuPublicParms::Rsa(parameters), TpmuPublicId::Rsa(modulus)) =
            (&public.parameters, &public.unique)
        else {
            return Err(get_invalid_data_error("The EK is not an RSA key"));
        };

        let exponent = match parameters.exponent.to_be_bytes() {
            [0, 0, 0, 0] => RSA_DEFAULT_EXPONENT.to_vec(),
            itm => itm.to_vec(),
        };

        Ok(get_rsa_public_key(modulus, &exponent))
    }

    fn get_ek_template(&mut self) -> io::Result<TpmtPublic> {
        let mut modulus = [0; RSA_KEY_LEN];
        if let Ok(nonce) = self.read_nv(EK_NONCE_INDEX, get_hierarchy(TpmRh::Owner)) {
            let len = nonce.len().min(RSA_KEY_LEN);
            modulus[..len].copy_from_slice(&nonce[..len]);
        }

        Ok(TpmtPublic {
            auth_policy: get_buffer(&EK_POLICY)?,
            ..get_storage_template(
                TpmaObject::FIXED_TPM
                    | TpmaObject::FIXED_PARENT
                    | TpmaObject::SENSITIVE_DATA_ORIGIN
                    | TpmaObject::ADMIN_WITH_POLICY
                    | TpmaObject::RESTRICTED
                    | TpmaObject::DECRYPT,
                &modulus,
            )?
        })
    }

    fn create_key(&mut self) -> io::Result<AttestationKey> {
        let srk = self.get_or_create_key(SRK_HANDLE, |_| get_srk_template())?;
        let scheme = TpmsSchemeHash {
            hash_alg: TpmAlgId::Sha256,
        };

        let ret: TpmCreateResponse = self.execute(
            &TpmCreateCommand {
                handles: [srk],
                in_sensitive: Default::default(),
                in_public: Tpm2bPublic {
                    inner: get_public(
                        TpmaObject::FIXED_TPM
                            | TpmaObject::FIXED_PARENT
                            | TpmaObject::SENSITIVE_DATA_ORIGIN
                            | TpmaObject::USER_WITH_AUTH
                            | TpmaObject::NO_DA
                            | TpmaObject::RESTRICTED
                            | TpmaObject::SIGN_ENCRYPT,
                        TpmsRsaParms {
                            scheme: TpmtRsaScheme {
                                scheme: TpmAlgId::Rsassa,
                                details: TpmuAsymScheme::Hash(scheme),
                            },
                            key_bits: TpmUint16::new(RSA_KEY_BITS),
                            ..Default::default()
                        },
                        &[],
                    )?,
                },
                outside_info: Default::default(),
                creation_pcr: Default::default(),
            },
            &[get_password_auth()],
        )?;

        let mut key = AttestationKey::new(KeyEncoding::Encrypted, "", ret.out_private.to_vec());
        key.public = marshal(&ret.out_public.inner)?;
        key.create_data = marshal(&ret.creation_data.inner)?;

        let ak = self.load(srk, ret.out_private, ret.out_public)?;
        let certification = self.execute::<TpmCertifyCreationResponse>(
            &TpmCertifyCreationCommand {
                handles: [ak, ak],
                qualifying_data: Default::default(),
                creation_hash: ret.creation_hash,
                in_scheme: TpmtSigScheme {
                    scheme: TpmAlgId::Rsassa,
                    details: TpmuSigScheme::Hash(scheme),
                },
                creation_ticket: ret.creation_ticket,
            },
            &[get_password_auth()],
        );
        self.flush(ak);

        let certification = certification?;
        key.create_attestation = marshal(&certification.certify_info.inner)?;
        key.create_signature = marshal(&certification.signature)?;

        Ok(key)
    }

    fn create_ek_session(&mut self) -> io::Result<TpmHandle> {
        let ret: TpmStartAuthSessionResponse = self.execute(
            &TpmStartAuthSessionCommand {
                handles: [get_hierarchy(TpmRh::Null); 2],
                nonce_caller: get_buffer(&[0; 16])?,
                encrypted_salt: Default::default(),
                session_type: TpmSe::Policy,
                symmetric: Default::default(),
                auth_hash: TpmAlgId::Sha256,
            },
            &[],
        )?;
        let [session] = ret.handles;

        let ret = self.execute::<TpmPolicySecretResponse>(
            &TpmPolicySecretCommand {
                handles: [get_hierarchy(TpmRh::Endorsement), session],
                nonce_tpm: Default::default(),
                cp_hash_a: Default::default(),
                policy_ref: Default::default(),
                expiration: TpmInt32::new(0),
            },
            &[get_password_auth()],
        );
        if let Err(err) = ret {
            self.flush(session);
            return Err(err);
        }

        Ok(session)
    }

    fn get_or_create_key(
        &mut self,
        handle: u32,
        get_template: impl FnOnce(&mut Self) -> io::Result<TpmtPublic>,
    ) -> io::Result<TpmHandle> {
        let handle = get_handle(handle);
        let ret =
            self.execute::<TpmReadPublicResponse>(&TpmReadPublicCommand { handles: [handle] }, &[]);
        if ret.is_ok() {
            return Ok(handle);
        }

        let template = get_template(self)?;
        let [object] = self.create_primary(template)?.handles;
        let ret = self.execute::<TpmEvictControlResponse>(
            &TpmEvictControlCommand {
                handles: [get_hierarchy(TpmRh::Owner), object],
                persistent_handle: handle,
            },
            &[get_password_auth()],
        );
        self.flush(object);

        ret.map(|_| handle)
    }

    fn create_primary(&mut self, template: TpmtPublic) -> io::Result<TpmCreatePrimaryResponse> {
        self.execute(
            &TpmCreatePrimaryCommand {
                handles: [get_hierarchy(TpmRh::Endorsement)],
                in_public: Tpm2bPublic { inner: template },
                ..Default::default()
            },
            &[get_password_auth()],
        )
    }

    fn load(
        &mut self,
        parent: TpmHandle,
        in_private: Tpm2bPrivate,
        in_public: Tpm2bPublic,
    ) -> io::Result<TpmHandle> {
        let ret: TpmLoadResponse = self.execute(
            &TpmLoadCommand {
                handles: [parent],
                in_private,
                in_public,
            },
            &[get_password_auth()],
        )?;

        Ok(ret.handles[0])
    }

    fn read_nv(&mut self, index: u32, auth_handle: TpmHandle) -> io::Result<Vec<u8>> {
        let index = get_handle(index);
        let public: TpmNvReadPublicResponse =
            self.execute(&TpmNvReadPublicCommand { handles: [index] }, &[])?;
        let len = public.nv_public.inner.data_size.value();

        let mut ret = Vec::with_capacity(len.into());
        while ret.len() < usize::from(len) {
            let offset = ret.len() as u16;
            let itm: TpmNvReadResponse = self.execute(
                &TpmNvReadCommand {
                    handles: [auth_handle, index],
                    size: TpmUint16::new((len - offset).min(NV_BLOCK_LEN)),
                    offset: TpmUint16::new(offset),
                },
                &[get_password_auth()],
            )?;
            if itm.data.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            ret.extend_from_slice(&itm.data);
        }

        Ok(ret)
    }

    fn flush(&mut self, handle: TpmHandle) {
        let ret = self.execute::<TpmFlushContextResponse>(
            &TpmFlushContextCommand {
                handles: [],
                flush_handle: handle,
            },
            &[],
        );
        if let Err(err) = ret {
            log::debug!("Could not flush the TPM handle: {err}");
        }
    }

    fn execute<R: TpmUnmarshalBody>(
        &mut self,
        cmd: &impl TpmFrame,
        auths: &[TpmsAuthCommand],
    ) -> io::Result<R> {
        let tag = if auths.is_empty() {
            TpmSt::NoSessions
        } else {
            TpmSt::Sessions
        };

        let mut buf = [0; TPM_MAX_COMMAND_SIZE];
        let mut writer = TpmWriter::new(&mut buf);
        tpm_marshal_command(cmd, tag, auths, &mut writer).map_err(get_error)?;

        self.device.write_all(writer.as_bytes())?;
        let ret = self.read_response()?;

        let ret = TpmResponse::cast(&ret).map_err(get_error)?;
        ret.validate(cmd.cc()).map_err(get_error)?;

        let rc = ret.rc().map_err(get_error)?;
        if rc.value() != 0 {
            return Err(io::Error::other(format!("{} failed: {rc}", cmd.cc())));
        }

        ret.unmarshal().map_err(get_error)
    }

    fn read_response(&mut self) -> io::Result<Vec<u8>> {
        let mut ret = vec![0; TPM_MAX_COMMAND_SIZE];
        let mut len = 0;

        loop {
            let n = self.device.read(&mut ret[len..])?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            len += n;

            if len < RESPONSE_HEADER_LEN {
                continue;
            }
            let size = u32::from_be_bytes([ret[2], ret[3], ret[4], ret[5]]) as usize;
            if len >= size {
                ret.truncate(size);
                return Ok(ret);
            }
        }
    }
}

fn get_srk_template() -> io::Result<TpmtPublic> {
    get_storage_template(
        TpmaObject::FIXED_TPM
            | TpmaObject::FIXED_PARENT
            | TpmaObject::SENSITIVE_DATA_ORIGIN
            | TpmaObject::USER_WITH_AUTH
            | TpmaObject::NO_DA
            | TpmaObject::RESTRICTED
            | TpmaObject::DECRYPT,
        &[0; RSA_KEY_LEN],
    )
}

fn get_storage_template(attributes: TpmaObject, modulus: &[u8]) -> io::Result<TpmtPublic> {
    get_public(
        attributes,
        TpmsRsaParms {
            symmetric: TpmtSymDefObject {
                algorithm: TpmAlgId::Aes,
                key_bits: TpmuSymKeyBits::Aes(TpmUint16::new(128)),
                mode: TpmuSymMode::Aes(TpmAlgId::Cfb),
            },
            key_bits: TpmUint16::new(RSA_KEY_BITS),
            ..Default::default()
        },
        modulus,
    )
}

fn get_public(
    attributes: TpmaObject,
    parameters: TpmsRsaParms,
    modulus: &[u8],
) -> io::Result<TpmtPublic> {
    Ok(TpmtPublic {
        object_type: TpmAlgId::Rsa,
        name_alg: TpmAlgId::Sha256,
        object_attributes: attributes,
        auth_policy: Default::default(),
        parameters: TpmuPublicParms::Rsa(parameters),
        unique: TpmuPublicId::Rsa(get_buffer(modulus)?),
    })
}

fn get_password_auth() -> TpmsAuthCommand {
    TpmsAuthCommand {
        session_handle: get_hierarchy(TpmRh::Pw),
        session_attributes: TpmaSession::CONTINUE_SESSION,
        ..Default::default()
    }
}

fn get_handle(arg: u32) -> TpmHandle {
    TpmUint32::new(arg)
}

fn get_hierarchy(arg: TpmRh) -> TpmHandle {
    get_handle(arg as u32)
}

fn get_buffer<const N: usize>(arg: &[u8]) -> io::Result<TpmBuffer<N>> {
    TpmBuffer::try_from(arg).map_err(get_error)
}

fn get_sized_data(arg: &[u8]) -> io::Result<&[u8]> {
    arg.get(2..)
        .ok_or_else(|| get_invalid_data_error("The encrypted credential is too short"))
}

fn marshal(arg: &impl TpmMarshal) -> io::Result<Vec<u8>> {
    let mut buf = [0; TPM_MAX_COMMAND_SIZE];
    let mut writer = TpmWriter::new(&mut buf);
    arg.marshal(&mut writer).map_err(get_error)?;

    Ok(writer.as_bytes().to_vec())
}

fn unmarshal<T: TpmUnmarshal>(arg: &[u8]) -> io::Result<T> {
    match T::unmarshal(arg).map_err(get_error)? {
        (ret, []) => Ok(ret),
        _ => Err(get_invalid_data_error(
            "The TPM structure has trailing data",
        )),
    }
}

fn get_error(err: TpmError) -> io::Error {
    get_invalid_data_error(format!("Invalid TPM data: {err}"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    use tpm2_protocol::data::{Tpm2bNvPublic, TpmaNv, TpmsNvPublic};
    use tpm2_protocol::frame::{
        TpmMakeCredentialCommand, TpmMakeCredentialResponse, TpmNvDefineSpaceCommand,
        TpmNvDefineSpaceResponse, TpmNvWriteCommand, TpmNvWriteResponse,
    };

    use super::*;

    struct Simulator {
        child: Child,
        dir: tempfile::TempDir,
    }

    impl Simulator {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let child = Command::new("swtpm")
                .args(["socket", "--tpm2", "--flags", "not-need-init,startup-clear"])
                .arg("--tpmstate")
                .arg(format!("dir={}", dir.path().display()))
                .arg("--server")
                .arg(format!(
                    "type=unixio,path={}",
                    dir.path().join("socket").display()
                ))
                .stdin(Stdio::null())
                .spawn()
                .unwrap();

            Self { child, dir }
        }

        fn open(&self) -> Tpm<UnixStream> {
            for _ in 0..500 {
                if let Ok(device) = UnixStream::connect(self.dir.path().join("socket")) {
                    return Tpm { device };
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("Could not connect to swtpm");
        }
    }

    impl Drop for Simulator {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Tpm<UnixStream> {
        fn define_nv(&mut self, index: u32, data: &[u8]) {
            let index = get_handle(index);
            let owner = get_hierarchy(TpmRh::Owner);

            self.execute::<TpmNvDefineSpaceResponse>(
                &TpmNvDefineSpaceCommand {
                    handles: [owner],
                    auth: Default::default(),
                    public_info: get_nv_public(index, data.len()),
                },
                &[get_password_auth()],
            )
            .unwrap();

            for (idx, itm) in data.chunks(NV_BLOCK_LEN.into()).enumerate() {
                self.execute::<TpmNvWriteResponse>(
                    &TpmNvWriteCommand {
                        handles: [owner, index],
                        data: get_buffer(itm).unwrap(),
                        offset: TpmUint16::new(idx as u16 * NV_BLOCK_LEN),
                    },
                    &[get_password_auth()],
                )
                .unwrap();
            }
        }

        fn make_credential(&mut self, key: &AttestationKey, secret: &[u8]) -> (Vec<u8>, Vec<u8>) {
            let template = self.get_ek_template().unwrap();
            let [ek] = self.create_primary(template).unwrap().handles;
            let srk = get_handle(SRK_HANDLE);
            let ak = self
                .load(
                    srk,
                    get_sensitive_buffer(&key.key_blob),
                    Tpm2bPublic {
                        inner: unmarshal(&key.public).unwrap(),
                    },
                )
                .unwrap();
            let name = self
                .execute::<TpmReadPublicResponse>(&TpmReadPublicCommand { handles: [ak] }, &[])
                .unwrap()
                .name;
            self.flush(ak);

            let ret: TpmMakeCredentialResponse = self
                .execute(
                    &TpmMakeCredentialCommand {
                        handles: [ek],
                        credential: get_buffer(secret).unwrap(),
                        object_name: name,
                    },
                    &[],
                )
                .unwrap();
            self.flush(ek);

            (
                marshal(&ret.credential_blob).unwrap(),
                marshal(&ret.secret).unwrap(),
            )
        }
    }

    fn get_nv_public(index: TpmHandle, len: usize) -> Tpm2bNvPublic {
        Tpm2bNvPublic {
            inner: TpmsNvPublic {
                nv_index: index,
                name_alg: TpmAlgId::Sha256,
                attributes: TpmaNv::OWNERWRITE
                    | TpmaNv::OWNERREAD
                    | TpmaNv::AUTHREAD
                    | TpmaNv::NO_DA,
                auth_policy: Default::default(),
                data_size: TpmUint16::new(len as u16),
            },
        }
    }

    fn get_sensitive_buffer(arg: &[u8]) -> Tpm2bPrivate {
        Tpm2bPrivate::try_from(arg).unwrap()
    }

    #[test]
    fn test_get_device_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tpm");

        assert_eq!(
            get_device_path(&root).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        std::fs::create_dir_all(root.join("tpm0")).unwrap();
        std::fs::write(root.join("tpm0").join("caps"), "").unwrap();
        assert_eq!(
            get_device_path(&root).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        std::fs::create_dir_all(root.join("tpm1")).unwrap();
        assert_eq!(get_device_path(&root).unwrap(), Path::new("/dev/tpm1"));

        std::fs::create_dir_all(root.join("tpm1/device/tpmrm/tpmrm1")).unwrap();
        assert_eq!(get_device_path(&root).unwrap(), Path::new("/dev/tpmrm1"));
    }

    #[test]
    fn test_get_sized_data() {
        assert_eq!(get_sized_data(&[0, 1, 2]).unwrap(), [2]);
        assert!(get_sized_data(&[0, 0]).unwrap().is_empty());
        assert!(get_sized_data(&[0]).is_err());
    }

    #[test]
    #[ignore = "requires swtpm"]
    fn test_tpm() {
        let simulator = Simulator::new();
        let mut tpm = simulator.open();

        let ret = tpm.create_attestation_key().unwrap();
        let parameters = ret.attestation_parameters.unwrap();
        assert!(ret.ak_bytes.len() < 3000);

        let key = AttestationKey::parse(&ret.ak_bytes, KeyEncoding::Encrypted).unwrap();
        assert_eq!(parameters, key.get_attestation_parameters());
        for itm in [
            &key.public,
            &key.create_data,
            &key.create_attestation,
            &key.create_signature,
            &key.key_blob,
        ] {
            assert!(!itm.is_empty());
        }

        let Some(EkType::EkPublicKey(public_key)) = ret.ek_type else {
            panic!("Unexpected EK: {:?}", ret.ek_type);
        };
        assert_eq!(public_key.len(), 294);
        assert_eq!(tpm.get_ek_public_key().unwrap(), public_key);

        let secret = [7; 32];
        let (credential, encrypted_secret) = tpm.make_credential(&key, &secret);
        for _ in 0..5 {
            assert_eq!(
                tpm.activate_credential(&ret.ak_bytes, &credential, &encrypted_secret)
                    .unwrap(),
                secret
            );
        }

        drop(tpm);
        let mut tpm = simulator.open();

        let other = tpm.create_attestation_key().unwrap();
        assert!(tpm
            .activate_credential(&other.ak_bytes, &credential, &encrypted_secret)
            .is_err());
        assert!(tpm
            .activate_credential(&ret.ak_bytes, &credential[..1], &encrypted_secret)
            .is_err());
        assert!(tpm
            .activate_credential(b"{}", &credential, &encrypted_secret)
            .is_err());

        assert_eq!(
            tpm.activate_credential(&ret.ak_bytes, &credential, &encrypted_secret)
                .unwrap(),
            secret
        );
    }

    #[test]
    #[ignore = "requires swtpm"]
    fn test_tpm_certificate() {
        let simulator = Simulator::new();
        let mut tpm = simulator.open();
        assert!(tpm.get_ek_certificate().is_err());

        let cert = [&[0x30, 0x82, 0x04, 0xb0][..], &[5; 1200]].concat();
        let data = [&cert[..], &[0xff; 100]].concat();
        tpm.define_nv(EK_CERTIFICATE_INDEX, &data);

        assert_eq!(tpm.get_ek_certificate().unwrap(), cert);
        assert_eq!(
            tpm.create_attestation_key().unwrap().ek_type,
            Some(EkType::EkCertificateDer(cert))
        );
    }
}

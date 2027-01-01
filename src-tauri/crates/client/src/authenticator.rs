use std::future::Future;
use std::time::Duration;

use tonic::Code;

use crate::api::authv1::authenticate_authenticator_begin_response::challenge_request::Type as ChallengeType;
use crate::api::authv1::authenticator::status::Type as AuthenticatorType;
use crate::api::authv1::register_authenticator_begin_request::{
    pre_challenge::Type as PreChallengeType, PreChallenge,
};
use crate::api::authv1::register_authenticator_begin_response::challenge_request::Type as RegisterChallengeType;
use crate::api::authv1::{self, challenge_response, Authenticator, ChallengeResponse};
use crate::api::daemonv1::{
    authenticate_with_authenticator_request, register_authenticator_begin_response,
    register_authenticator_finish_request, AuthenticateWithAuthenticatorRequest,
    CreateAuthenticatorRequest, DeleteAuthenticatorRequest, ListAuthenticatorResponse,
    RegisterAuthenticatorBeginRequest, RegisterAuthenticatorBeginResponse,
    RegisterAuthenticatorFinishRequest, UpdateAuthenticatorRequest,
};
use crate::api::metav1::{DeleteOptions, GetOptions, ObjectReference};
use crate::api::userv1::get_status_response::user::spec::Type as UserType;
use crate::client::Client;
use crate::error::{Error, Result};
use crate::options::canonicalize_domain;

const MAX_ATTEMPTS: u32 = 5;
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

const ITEMS_PER_PAGE: u32 = 100;
const MAX_PAGES: u32 = 100;

impl Client {
    pub(crate) async fn do_post_auth(&self, domain: &str) -> Result<()> {
        let st = retry(|| async {
            let (_, token) = self.get_valid_session(domain)?;
            self.cluster().get_status(domain, &token.access_token).await
        })
        .await?;

        let is_human = st
            .user
            .and_then(|itm| itm.spec)
            .is_some_and(|itm| itm.r#type() == UserType::Human);
        if !is_human || self.device().is_workload_host() {
            return Ok(());
        }

        if let Err(err) = self.register_device(domain).await {
            log::debug!("Could not register the Device to {domain}: {err}");
        }

        let is_authenticated = {
            let c = self.clone();
            let domain = domain.to_string();
            run_detached(async move { c.authenticate_with_main_authenticator(&domain).await })
                .await?
        };

        if is_authenticated {
            self.run_device_probes(domain).await;
        }

        Ok(())
    }

    async fn register_device(&self, domain: &str) -> Result<()> {
        let info = self
            .device()
            .get_info()
            .await
            .map_err(|err| Error::internal(format!("Could not get the Device info: {err}")))?
            .to_pb();

        let ret = retry(|| async {
            let (_guard, token) = self.lock_credential(domain).await?;
            self.cluster()
                .register_device(domain, info.clone(), &token.refresh_token)
                .await
        })
        .await;

        match ret {
            Err(err) if err.code() == Some(Code::Unimplemented) => {
                let (_guard, token) = self.lock_credential(domain).await?;
                let ret = self
                    .cluster()
                    .register_device_legacy(domain, info, &token.refresh_token)
                    .await;

                return match ret {
                    Err(err) if err.code() == Some(Code::AlreadyExists) => Ok(()),
                    ret => ret,
                };
            }
            Err(err) if err.code() == Some(Code::AlreadyExists) => {
                log::debug!("The Device is already registered to {domain}");
            }
            ret => ret?,
        }

        self.run_device_probes(domain).await;

        Ok(())
    }

    async fn run_device_probes(&self, domain: &str) {
        if let Err(err) = self.do_run_device_probes(domain).await {
            log::warn!("Could not run the Device probes of {domain}: {err}");
        }
    }

    async fn do_run_device_probes(&self, domain: &str) -> Result<()> {
        let ret = retry(|| async {
            let (_guard, token) = self.lock_credential(domain).await?;
            self.cluster()
                .run_device_probe_begin(
                    domain,
                    authv1::RunDeviceProbeBeginRequest {},
                    &token.refresh_token,
                )
                .await
        })
        .await;

        let resp = match ret {
            Err(err) if err.code() == Some(Code::Unimplemented) => return Ok(()),
            ret => ret?,
        };
        if resp.attempt_uid.is_empty() || resp.probes.is_empty() {
            return Ok(());
        }

        let req = authv1::RunDeviceProbeFinishRequest {
            attempt_uid: resp.attempt_uid,
            results: self.device().run_probes(resp.probes).await,
        };

        let ret = retry(|| async {
            let (_guard, token) = self.lock_credential(domain).await?;
            self.cluster()
                .run_device_probe_finish(domain, req.clone(), &token.refresh_token)
                .await
        })
        .await;

        match ret {
            Err(err) if err.code() == Some(Code::Unimplemented) => Ok(()),
            ret => ret.map(|_| ()),
        }
    }

    async fn authenticate_with_main_authenticator(&self, domain: &str) -> Result<bool> {
        let main_authenticator = {
            let (_guard, token) = self.lock_credential(domain).await?;
            self.get_main_authenticator(domain, &token.refresh_token)
                .await?
        };
        let Some(authenticator_ref) = main_authenticator else {
            return Ok(false);
        };

        let (_lock, token) = self.lock_session(domain).await?;

        let ret = self
            .do_authenticate_with_authenticator(
                domain,
                authenticator_ref,
                None,
                &token.refresh_token,
            )
            .await;
        match ret {
            Err(err) if err.code() == Some(Code::AlreadyExists) => {}
            ret => {
                self.renew_session(domain, &token.refresh_token, ret?)?;
            }
        }

        Ok(true)
    }

    pub(crate) async fn get_main_authenticator(
        &self,
        domain: &str,
        refresh_token: &str,
    ) -> Result<Option<ObjectReference>> {
        let ret = self
            .cluster()
            .get_available_authenticator(
                domain,
                authv1::GetAvailableAuthenticatorRequest {},
                refresh_token,
            )
            .await;

        let itm = match ret {
            Ok(ret) => ret.main_authenticator,
            Err(err) => {
                if matches!(err.code(), Some(Code::Unavailable | Code::DeadlineExceeded)) {
                    return Err(err);
                }

                log::debug!("Could not get the main Authenticator of {domain}: {err}");
                None
            }
        };

        let Some(itm) = itm else {
            return Ok(None);
        };
        if get_type(&itm) != AuthenticatorType::Tpm {
            log::debug!("The main Authenticator of {domain} cannot be used by this client");
            return Ok(None);
        }

        Ok(Some(get_object_reference(&itm)))
    }

    pub(crate) async fn do_authenticate_with_authenticator(
        &self,
        domain: &str,
        authenticator_ref: ObjectReference,
        totp: Option<String>,
        refresh_token: &str,
    ) -> Result<authv1::SessionToken> {
        let itm = self
            .do_get_authenticator(domain, &authenticator_ref, refresh_token)
            .await?;
        if !itm.status.as_ref().is_some_and(|itm| itm.is_registered) {
            return Err(Error::failed_precondition(
                "The Authenticator is not registered",
            ));
        }

        let authenticator_ref = Some(get_object_reference(&itm));

        let challenge = self
            .cluster()
            .authenticate_authenticator_begin(
                domain,
                authv1::AuthenticateAuthenticatorBeginRequest {
                    authenticator_ref: authenticator_ref.clone(),
                },
                refresh_token,
            )
            .await?
            .challenge_request
            .and_then(|itm| itm.r#type);

        let response = match challenge {
            Some(ChallengeType::Tpm(itm)) => {
                let cred = itm.encrypted_credential.unwrap_or_default();
                self.solve_tpm_challenge(itm.ak_bytes, cred.credential, cred.secret)
                    .await?
            }
            Some(ChallengeType::Totp(_)) => get_totp_response(totp)?,
            _ => return Err(get_unsupported_error()),
        };

        self.cluster()
            .authenticate_with_authenticator(
                domain,
                authv1::AuthenticateWithAuthenticatorRequest {
                    authenticator_ref,
                    challenge_response: Some(response),
                },
                refresh_token,
            )
            .await
    }

    pub async fn list_authenticator(&self, domain: &str) -> Result<ListAuthenticatorResponse> {
        let domain = canonicalize_domain(domain)?;
        let (_guard, token) = self.get_credential(&domain).await?;

        let mut items = Vec::new();
        for page in 0..MAX_PAGES {
            let ret = self
                .cluster()
                .list_authenticator(
                    &domain,
                    authv1::ListAuthenticatorOptions {
                        page,
                        items_per_page: ITEMS_PER_PAGE,
                    },
                    &token.refresh_token,
                )
                .await?;

            items.extend(ret.items);
            if !ret.list_response_meta.is_some_and(|itm| itm.has_more) {
                break;
            }
        }

        let main_authenticator_ref = self
            .cluster()
            .get_available_authenticator(
                &domain,
                authv1::GetAvailableAuthenticatorRequest {},
                &token.refresh_token,
            )
            .await
            .unwrap_or_else(|err| {
                log::debug!("Could not get the main Authenticator of {domain}: {err}");
                Default::default()
            })
            .main_authenticator
            .as_ref()
            .map(get_object_reference);

        let mut supported_types = vec![AuthenticatorType::Totp as i32];
        if self.device().has_tpm().await {
            supported_types.push(AuthenticatorType::Tpm as i32);
        }

        Ok(ListAuthenticatorResponse {
            items,
            main_authenticator_ref,
            supported_types,
        })
    }

    pub async fn create_authenticator(
        &self,
        req: CreateAuthenticatorRequest,
    ) -> Result<Authenticator> {
        let domain = canonicalize_domain(&req.domain)?;

        match req.r#type() {
            AuthenticatorType::Totp => {}
            AuthenticatorType::Tpm => {
                if !self.device().has_tpm().await {
                    return Err(Error::failed_precondition(
                        "This device does not have a usable TPM 2.0",
                    ));
                }
            }
            _ => return Err(get_unsupported_error()),
        }

        let (_guard, token) = self.get_credential(&domain).await?;
        self.cluster()
            .create_authenticator(
                &domain,
                authv1::CreateAuthenticatorRequest {
                    r#type: req.r#type,
                    display_name: req.display_name,
                },
                &token.refresh_token,
            )
            .await
    }

    pub async fn update_authenticator(
        &self,
        req: UpdateAuthenticatorRequest,
    ) -> Result<Authenticator> {
        let domain = canonicalize_domain(&req.domain)?;
        let authenticator_ref = check_object_reference(req.authenticator_ref)?;

        let (_guard, token) = self.get_credential(&domain).await?;
        let mut itm = self
            .do_get_authenticator(&domain, &authenticator_ref, &token.refresh_token)
            .await?;
        itm.spec.get_or_insert_default().display_name = req.display_name;

        self.cluster()
            .update_authenticator(&domain, itm, &token.refresh_token)
            .await
    }

    pub async fn delete_authenticator(&self, req: DeleteAuthenticatorRequest) -> Result<()> {
        let domain = canonicalize_domain(&req.domain)?;
        let authenticator_ref = check_object_reference(req.authenticator_ref)?;

        let (_guard, token) = self.get_credential(&domain).await?;
        self.cluster()
            .delete_authenticator(
                &domain,
                DeleteOptions {
                    uid: authenticator_ref.uid,
                    name: authenticator_ref.name,
                },
                &token.refresh_token,
            )
            .await
            .map(|_| ())
    }

    pub async fn register_authenticator_begin(
        &self,
        req: RegisterAuthenticatorBeginRequest,
    ) -> Result<RegisterAuthenticatorBeginResponse> {
        let domain = canonicalize_domain(&req.domain)?;
        let authenticator_ref = check_object_reference(req.authenticator_ref)?;

        let itm = {
            let (_guard, token) = self.get_credential(&domain).await?;
            self.do_get_authenticator(&domain, &authenticator_ref, &token.refresh_token)
                .await?
        };
        let authenticator_ref = get_object_reference(&itm);

        let c = self.clone();
        let typ = match get_type(&itm) {
            AuthenticatorType::Totp => Some(register_authenticator_begin_response::Type::Totp(
                c.register_totp_begin(&domain, authenticator_ref).await?,
            )),
            AuthenticatorType::Tpm => {
                run_detached(async move { c.register_tpm(&domain, authenticator_ref).await })
                    .await?;
                None
            }
            _ => return Err(get_unsupported_error()),
        };

        Ok(RegisterAuthenticatorBeginResponse { r#type: typ })
    }

    pub async fn register_authenticator_finish(
        &self,
        req: RegisterAuthenticatorFinishRequest,
    ) -> Result<Authenticator> {
        let domain = canonicalize_domain(&req.domain)?;
        let authenticator_ref = check_object_reference(req.authenticator_ref)?;
        let Some(register_authenticator_finish_request::Type::Totp(itm)) = req.r#type else {
            return Err(get_unsupported_error());
        };
        let response = get_totp_response(Some(itm.code))?;

        let (_guard, token) = self.get_credential(&domain).await?;
        self.cluster()
            .register_authenticator_finish(
                &domain,
                authv1::RegisterAuthenticatorFinishRequest {
                    authenticator_ref: Some(authenticator_ref.clone()),
                    challenge_response: Some(response),
                },
                &token.refresh_token,
            )
            .await?;

        self.do_get_authenticator(&domain, &authenticator_ref, &token.refresh_token)
            .await
    }

    pub async fn authenticate_with_authenticator(
        &self,
        req: AuthenticateWithAuthenticatorRequest,
    ) -> Result<()> {
        let domain = canonicalize_domain(&req.domain)?;
        let authenticator_ref = check_object_reference(req.authenticator_ref)?;
        let totp = req.r#type.map(|itm| match itm {
            authenticate_with_authenticator_request::Type::Totp(itm) => itm.code,
        });

        drop(self.get_credential(&domain).await?);

        let c = self.clone();
        run_detached(async move {
            let (_lock, token) = c.lock_session(&domain).await?;
            let ret = c
                .do_authenticate_with_authenticator(
                    &domain,
                    authenticator_ref,
                    totp,
                    &token.refresh_token,
                )
                .await;

            match ret {
                Err(err) if err.code() == Some(Code::AlreadyExists) => Ok(()),
                ret => c
                    .renew_session(&domain, &token.refresh_token, ret?)
                    .map(|_| ()),
            }
        })
        .await?;
        self.reconcile();

        Ok(())
    }

    async fn register_totp_begin(
        &self,
        domain: &str,
        authenticator_ref: ObjectReference,
    ) -> Result<register_authenticator_begin_response::Totp> {
        let (_guard, token) = self.get_credential(domain).await?;
        let challenge = self
            .cluster()
            .register_authenticator_begin(
                domain,
                authv1::RegisterAuthenticatorBeginRequest {
                    authenticator_ref: Some(authenticator_ref),
                    pre_challenge: None,
                },
                &token.refresh_token,
            )
            .await?
            .challenge_request
            .and_then(|itm| itm.r#type);

        match challenge {
            Some(RegisterChallengeType::Totp(itm)) => {
                Ok(register_authenticator_begin_response::Totp { url: itm.url })
            }
            _ => Err(get_unsupported_error()),
        }
    }

    async fn register_tpm(&self, domain: &str, authenticator_ref: ObjectReference) -> Result<()> {
        let pre_challenge = self
            .device()
            .create_attestation_key()
            .await
            .map_err(get_tpm_error)?;

        let challenge = {
            let (_guard, token) = self.get_credential(domain).await?;
            self.cluster()
                .register_authenticator_begin(
                    domain,
                    authv1::RegisterAuthenticatorBeginRequest {
                        authenticator_ref: Some(authenticator_ref.clone()),
                        pre_challenge: Some(PreChallenge {
                            r#type: Some(PreChallengeType::Tpm(pre_challenge)),
                        }),
                    },
                    &token.refresh_token,
                )
                .await?
                .challenge_request
                .and_then(|itm| itm.r#type)
        };
        let Some(RegisterChallengeType::Tpm(itm)) = challenge else {
            return Err(get_unsupported_error());
        };

        let cred = itm.encrypted_credential.unwrap_or_default();
        let response = self
            .solve_tpm_challenge(itm.ak_bytes, cred.credential, cred.secret)
            .await?;

        let (_guard, token) = self.get_credential(domain).await?;
        self.cluster()
            .register_authenticator_finish(
                domain,
                authv1::RegisterAuthenticatorFinishRequest {
                    authenticator_ref: Some(authenticator_ref),
                    challenge_response: Some(response),
                },
                &token.refresh_token,
            )
            .await
            .map(|_| ())
    }

    async fn solve_tpm_challenge(
        &self,
        ak_bytes: Vec<u8>,
        credential: Vec<u8>,
        secret: Vec<u8>,
    ) -> Result<ChallengeResponse> {
        let response = self
            .device()
            .activate_credential(ak_bytes, credential, secret)
            .await
            .map_err(get_tpm_error)?;

        Ok(ChallengeResponse {
            r#type: Some(challenge_response::Type::Tpm(challenge_response::Tpm {
                response,
            })),
        })
    }

    async fn do_get_authenticator(
        &self,
        domain: &str,
        authenticator_ref: &ObjectReference,
        refresh_token: &str,
    ) -> Result<Authenticator> {
        self.cluster()
            .get_authenticator(
                domain,
                GetOptions {
                    uid: authenticator_ref.uid.clone(),
                    name: authenticator_ref.name.clone(),
                },
                refresh_token,
            )
            .await
    }
}

fn get_totp_response(code: Option<String>) -> Result<ChallengeResponse> {
    let response = code.unwrap_or_default().trim().to_string();
    if response.is_empty() {
        return Err(Error::invalid_argument("The TOTP code is not set"));
    }

    Ok(ChallengeResponse {
        r#type: Some(challenge_response::Type::Totp(challenge_response::Totp {
            response,
        })),
    })
}

fn get_type(arg: &Authenticator) -> AuthenticatorType {
    arg.status
        .as_ref()
        .map(|itm| itm.r#type())
        .unwrap_or_default()
}

fn get_object_reference(arg: &Authenticator) -> ObjectReference {
    let metadata = arg.metadata.clone().unwrap_or_default();

    ObjectReference {
        api_version: arg.api_version.clone(),
        kind: arg.kind.clone(),
        uid: metadata.uid,
        name: metadata.name,
        resource_version: metadata.resource_version,
    }
}

fn check_object_reference(arg: Option<ObjectReference>) -> Result<ObjectReference> {
    arg.filter(|itm| !itm.uid.is_empty() || !itm.name.is_empty())
        .ok_or_else(|| Error::invalid_argument("The Authenticator is not set"))
}

fn get_tpm_error(err: std::io::Error) -> Error {
    Error::failed_precondition(format!("Could not use the TPM of this device: {err}"))
}

fn get_unsupported_error() -> Error {
    Error::failed_precondition("This Authenticator type is not supported by this client")
}

async fn run_detached<T: Send + 'static>(
    fut: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    tokio::spawn(fut)
        .await
        .map_err(|err| Error::internal(format!("The task has failed: {err}")))?
}

async fn retry<T, F>(mut f: impl FnMut() -> F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    let mut attempt = 1;

    loop {
        match f().await {
            Err(err) if attempt < MAX_ATTEMPTS && is_retryable(&err) => {
                log::debug!("Retrying a Cluster API call: {err}");
                tokio::time::sleep(RETRY_INTERVAL * attempt).await;
                attempt += 1;
            }
            ret => return ret,
        }
    }
}

fn is_retryable(err: &Error) -> bool {
    matches!(
        err.code(),
        Some(
            Code::Unavailable
                | Code::ResourceExhausted
                | Code::Unknown
                | Code::Aborted
                | Code::DataLoss
                | Code::Internal
                | Code::DeadlineExceeded
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_totp_response() {
        assert_eq!(
            get_totp_response(Some(" 123456 ".to_string())).unwrap(),
            ChallengeResponse {
                r#type: Some(challenge_response::Type::Totp(challenge_response::Totp {
                    response: "123456".to_string(),
                })),
            }
        );

        for itm in [None, Some(" ".to_string())] {
            assert_eq!(
                get_totp_response(itm).unwrap_err().code(),
                Some(Code::InvalidArgument)
            );
        }
    }

    #[test]
    fn test_check_object_reference() {
        assert!(check_object_reference(None).is_err());
        assert!(check_object_reference(Some(ObjectReference::default())).is_err());
        assert!(check_object_reference(Some(ObjectReference {
            name: "authn".to_string(),
            ..Default::default()
        }))
        .is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_retry() {
        let run = |code: Code, failures: u32| async move {
            let mut count = 0;
            let ret = retry(|| {
                count += 1;
                let ret = if count > failures {
                    Ok(count)
                } else {
                    Err(Error::status(code, "failed"))
                };
                async move { ret }
            })
            .await;

            (ret.is_ok(), count)
        };

        assert_eq!(run(Code::Unavailable, 0).await, (true, 1));
        assert_eq!(run(Code::Unavailable, 2).await, (true, 3));
        assert_eq!(run(Code::Unavailable, 10).await, (false, MAX_ATTEMPTS));
        assert_eq!(run(Code::PermissionDenied, 1).await, (false, 1));
    }
}

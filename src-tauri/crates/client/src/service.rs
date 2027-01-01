use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use http::{Extensions, Uri};
use hyper_util::rt::TokioIo;
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::Stream;
use tokio_util::sync::CancellationToken;
use tonic::transport::{Channel, Endpoint, Server};
use tonic::{Request, Response, Status};
use tower::service_fn;

use crate::api::authv1::Authenticator;
use crate::api::daemonv1::main_service_server::{MainService, MainServiceServer};
use crate::api::daemonv1::{
    AuthenticateRequest, AuthenticateWithAuthenticatorRequest,
    AuthenticateWithAuthenticatorResponse, CancelOperationRequest, ConnectRequest,
    CreateAuthenticatorRequest, DeleteAuthenticatorRequest, DeleteAuthenticatorResponse,
    DeleteDomainRequest, DisconnectRequest, DomainSettings, GetApiCredentialRequest,
    GetApiCredentialResponse, GetInfoRequest, GetInfoResponse, GetOperationRequest,
    GetStatusRequest, GetStatusResponse, ListAuthenticatorRequest, ListAuthenticatorResponse,
    LogoutRequest, Operation, Principal, RegisterAuthenticatorBeginRequest,
    RegisterAuthenticatorBeginResponse, RegisterAuthenticatorFinishRequest,
    UpdateAuthenticatorRequest, UpdateDomainSettingsRequest, WatchStatusRequest,
};
use crate::client::Client;

pub const API_MAJOR_VERSION: u32 = 1;
pub const API_MINOR_VERSION: u32 = 2;

const IN_PROCESS_BUFFER_LEN: usize = 256 * 1024;

type StatusStream =
    Pin<Box<dyn Stream<Item = std::result::Result<GetStatusResponse, Status>> + Send>>;

type Result<T> = std::result::Result<Response<T>, Status>;

#[async_trait]
pub trait ClientProvider: Send + Sync + 'static {
    async fn get_client(
        &self,
        ext: &Extensions,
    ) -> std::result::Result<(Client, Principal), Status>;
}

pub struct ClientService<P> {
    provider: P,
    version: String,
}

impl<P: ClientProvider> ClientService<P> {
    pub fn new(provider: P, version: impl Into<String>) -> Self {
        Self {
            provider,
            version: version.into(),
        }
    }

    async fn get_client<T>(&self, req: &Request<T>) -> std::result::Result<Client, Status> {
        Ok(self.provider.get_client(req.extensions()).await?.0)
    }
}

pub fn get_in_process_channel<P: ClientProvider>(svc: ClientService<P>) -> Channel {
    let svc = Arc::new(svc);

    Endpoint::from_static("http://localhost").connect_with_connector_lazy(service_fn(
        move |_: Uri| {
            let (client, server) = tokio::io::duplex(IN_PROCESS_BUFFER_LEN);

            tokio::spawn(
                Server::builder()
                    .add_service(MainServiceServer::from_arc(svc.clone()))
                    .serve_with_incoming(tokio_stream::once(Ok::<_, std::io::Error>(server))),
            );

            async move { Ok::<_, std::io::Error>(TokioIo::new(client)) }
        },
    ))
}

fn get_status_stream(
    mut rx: watch::Receiver<GetStatusResponse>,
    closed: CancellationToken,
) -> StatusStream {
    let (tx, ret) = mpsc::channel(1);

    tokio::spawn(async move {
        loop {
            let status = rx.borrow_and_update().clone();
            if tx.send(Ok(status)).await.is_err() {
                return;
            }

            tokio::select! {
                _ = tx.closed() => return,
                _ = closed.cancelled() => break,
                ret = rx.changed() => if ret.is_err() {
                    break;
                },
            }
        }

        let _ = tx
            .send(Err(Status::unavailable("The client is shutting down")))
            .await;
    });

    Box::pin(ReceiverStream::new(ret))
}

#[tonic::async_trait]
impl<P: ClientProvider> MainService for ClientService<P> {
    async fn get_info(&self, req: Request<GetInfoRequest>) -> Result<GetInfoResponse> {
        let (client, principal) = self.provider.get_client(req.extensions()).await?;

        Ok(Response::new(GetInfoResponse {
            version: self.version.clone(),
            api_major_version: API_MAJOR_VERSION,
            api_minor_version: API_MINOR_VERSION,
            instance_id: client.instance_id().to_string(),
            principal: Some(principal),
        }))
    }

    async fn get_status(&self, req: Request<GetStatusRequest>) -> Result<GetStatusResponse> {
        let c = self.get_client(&req).await?;
        Ok(Response::new(c.get_status()))
    }

    async fn watch_status(&self, req: Request<WatchStatusRequest>) -> Result<StatusStream> {
        let c = self.get_client(&req).await?;
        c.get_status();

        Ok(Response::new(get_status_stream(c.subscribe(), c.closed())))
    }

    async fn authenticate(&self, req: Request<AuthenticateRequest>) -> Result<Operation> {
        let c = self.get_client(&req).await?;
        Ok(Response::new(c.authenticate(req.into_inner()).await?))
    }

    async fn connect(&self, req: Request<ConnectRequest>) -> Result<Operation> {
        let c = self.get_client(&req).await?;
        let req = req.into_inner();
        Ok(Response::new(c.connect(&req.domain, req.options)?))
    }

    async fn disconnect(&self, req: Request<DisconnectRequest>) -> Result<Operation> {
        let c = self.get_client(&req).await?;
        Ok(Response::new(c.disconnect(&req.into_inner().domain)?))
    }

    async fn logout(&self, req: Request<LogoutRequest>) -> Result<Operation> {
        let c = self.get_client(&req).await?;
        Ok(Response::new(c.logout(&req.into_inner().domain)?))
    }

    async fn get_operation(&self, req: Request<GetOperationRequest>) -> Result<Operation> {
        let c = self.get_client(&req).await?;
        Ok(Response::new(c.get_operation(&req.into_inner().id)?))
    }

    async fn cancel_operation(&self, req: Request<CancelOperationRequest>) -> Result<Operation> {
        let c = self.get_client(&req).await?;
        Ok(Response::new(c.cancel_operation(&req.into_inner().id)?))
    }

    async fn get_api_credential(
        &self,
        req: Request<GetApiCredentialRequest>,
    ) -> Result<GetApiCredentialResponse> {
        let c = self.get_client(&req).await?;
        let req = req.into_inner();
        Ok(Response::new(
            c.get_api_credential(&req.domain, req.renew).await?,
        ))
    }

    async fn update_domain_settings(
        &self,
        req: Request<UpdateDomainSettingsRequest>,
    ) -> Result<DomainSettings> {
        let c = self.get_client(&req).await?;
        let req = req.into_inner();
        Ok(Response::new(
            c.update_domain_settings(&req.domain, req.settings).await?,
        ))
    }

    async fn delete_domain(&self, req: Request<DeleteDomainRequest>) -> Result<Operation> {
        let c = self.get_client(&req).await?;
        Ok(Response::new(c.delete_domain(&req.into_inner().domain)?))
    }

    async fn list_authenticator(
        &self,
        req: Request<ListAuthenticatorRequest>,
    ) -> Result<ListAuthenticatorResponse> {
        let c = self.get_client(&req).await?;
        Ok(Response::new(
            c.list_authenticator(&req.into_inner().domain).await?,
        ))
    }

    async fn create_authenticator(
        &self,
        req: Request<CreateAuthenticatorRequest>,
    ) -> Result<Authenticator> {
        let c = self.get_client(&req).await?;
        Ok(Response::new(
            c.create_authenticator(req.into_inner()).await?,
        ))
    }

    async fn update_authenticator(
        &self,
        req: Request<UpdateAuthenticatorRequest>,
    ) -> Result<Authenticator> {
        let c = self.get_client(&req).await?;
        Ok(Response::new(
            c.update_authenticator(req.into_inner()).await?,
        ))
    }

    async fn delete_authenticator(
        &self,
        req: Request<DeleteAuthenticatorRequest>,
    ) -> Result<DeleteAuthenticatorResponse> {
        let c = self.get_client(&req).await?;
        c.delete_authenticator(req.into_inner()).await?;
        Ok(Response::new(DeleteAuthenticatorResponse {}))
    }

    async fn register_authenticator_begin(
        &self,
        req: Request<RegisterAuthenticatorBeginRequest>,
    ) -> Result<RegisterAuthenticatorBeginResponse> {
        let c = self.get_client(&req).await?;
        Ok(Response::new(
            c.register_authenticator_begin(req.into_inner()).await?,
        ))
    }

    async fn register_authenticator_finish(
        &self,
        req: Request<RegisterAuthenticatorFinishRequest>,
    ) -> Result<Authenticator> {
        let c = self.get_client(&req).await?;
        Ok(Response::new(
            c.register_authenticator_finish(req.into_inner()).await?,
        ))
    }

    async fn authenticate_with_authenticator(
        &self,
        req: Request<AuthenticateWithAuthenticatorRequest>,
    ) -> Result<AuthenticateWithAuthenticatorResponse> {
        let c = self.get_client(&req).await?;
        c.authenticate_with_authenticator(req.into_inner()).await?;
        Ok(Response::new(AuthenticateWithAuthenticatorResponse {}))
    }
}

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use common::*;
use http::Extensions;
use octelium_client::api::daemonv1::{
    GetInfoRequest, GetInfoResponse, GetStatusResponse, ListAuthenticatorRequest, Principal,
    WatchStatusRequest,
};
use octelium_client::auth::Callback;
use octelium_client::connector::TunnelConnector;
use octelium_client::db::Db;
use octelium_client::policy::Policy;
use octelium_client::service::{
    get_in_process_channel, ClientProvider, ClientService, API_MAJOR_VERSION,
};
use octelium_client::{Client, ClientOpts};
use octelium_grpc::Target;
use prost::Message;
use tonic::{Code, Status};

const SERVICE: &str = "/octelium.api.client.daemon.v1.MainService";

struct Provider {
    client: Client,
    is_failing: AtomicBool,
}

#[tonic::async_trait]
impl ClientProvider for Provider {
    async fn get_client(&self, _: &Extensions) -> Result<(Client, Principal), Status> {
        if self.is_failing.swap(false, Ordering::SeqCst) {
            return Err(Status::unavailable("The local state is not available"));
        }

        Ok((
            self.client.clone(),
            Principal {
                id: "501".to_string(),
                name: "user".to_string(),
            },
        ))
    }
}

#[tokio::test]
async fn test_in_process_channel() {
    let cluster = Cluster::new().await;
    let dir = tempfile::tempdir().unwrap();
    let client = Client::new(ClientOpts {
        db: Db::open(dir.path(), &[1; 32]).unwrap(),
        device: Arc::new(FakeDevice::default()),
        channels: cluster.channels(),
        callback: Callback::App,
        connector: Arc::new(TunnelConnector {
            tunnels: FakeTunnels::new(true),
            host: None,
        }),
        policy: Arc::new(Policy::default),
    })
    .unwrap();

    let channel = get_in_process_channel(ClientService::new(
        Provider {
            client: client.clone(),
            is_failing: AtomicBool::new(true),
        },
        "1.2.3",
    ));
    let c = octelium_grpc::Client::with_channel(channel, "octelium-desktop/1.2.3");
    assert_eq!(c.address(), None);

    let get_info = format!("{SERVICE}/GetInfo");
    let req = GetInfoRequest::default().encode_to_vec();

    let err = c
        .unary(Target::Daemon, None, &get_info, req.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Unavailable as i32);
    assert_eq!(err.message, "The local state is not available");

    let ret = c.unary(Target::Daemon, None, &get_info, req).await.unwrap();
    let ret = GetInfoResponse::decode(ret.as_slice()).unwrap();
    assert_eq!(ret.version, "1.2.3");
    assert_eq!(ret.api_major_version, API_MAJOR_VERSION);
    assert_eq!(ret.instance_id, client.instance_id());
    assert_eq!(ret.principal.unwrap().id, "501");

    let err = c
        .unary(
            Target::Daemon,
            None,
            &format!("{SERVICE}/ListAuthenticator"),
            ListAuthenticatorRequest {
                domain: DOMAIN.to_string(),
            }
            .encode_to_vec(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::NotFound as i32);

    let mut stream = c
        .server_streaming(
            Target::Daemon,
            None,
            &format!("{SERVICE}/WatchStatus"),
            WatchStatusRequest::default().encode_to_vec(),
        )
        .await
        .unwrap();
    let ret = stream.message().await.unwrap().unwrap();
    assert!(GetStatusResponse::decode(ret.as_slice())
        .unwrap()
        .domains
        .is_empty());

    client.close().await;
}

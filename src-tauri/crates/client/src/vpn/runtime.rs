use std::time::Duration;

use prost::Message;
use tokio_util::sync::CancellationToken;

use super::{VpnError, VpnErrorCode, VPN_MESSAGE_GET_STATUS};
use crate::api::daemonv1::connection_status::State as ConnState;
use crate::api::daemonv1::operation::State as OperationState;
use crate::api::daemonv1::{ConnectionOptions, DomainState, GetStatusResponse};
use crate::client::Client;

const START_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

pub trait Provider: Send + Sync {
    fn on_started(&self, ret: Result<(), VpnError>);

    fn on_status(&self);

    fn set_reasserting(&self, arg: bool);

    fn cancel(&self, err: VpnError);
}

pub async fn run_tunnel(
    client: &Client,
    domain: &str,
    opts: Option<ConnectionOptions>,
    provider: &dyn Provider,
    cancel: CancellationToken,
) {
    let ret = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(VpnError::new(
            VpnErrorCode::ConnectionFailed,
            "The VPN was stopped before the Connection was established",
        )),
        ret = start(client, domain, opts, provider) => ret,
    };

    let is_started = ret.is_ok();
    provider.on_started(ret);

    if is_started {
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = watch(client, domain, provider) => {}
        }
    }

    stop(client, domain).await;
}

pub fn handle_message(client: &Client, data: &[u8]) -> Option<Vec<u8>> {
    match data {
        [VPN_MESSAGE_GET_STATUS] => Some(client.subscribe().borrow().encode_to_vec()),
        _ => None,
    }
}

async fn start(
    client: &Client,
    domain: &str,
    opts: Option<ConnectionOptions>,
    provider: &dyn Provider,
) -> Result<(), VpnError> {
    let op = client
        .connect(domain, opts)
        .map_err(|err| VpnError::from(&err))?;

    tokio::time::timeout(
        START_TIMEOUT,
        wait_connected(client, domain, &op.id, provider),
    )
    .await
    .unwrap_or_else(|_| {
        Err(get_domain(&client.get_status(), domain)
            .and_then(|itm| itm.last_error.as_ref())
            .map(VpnError::from)
            .unwrap_or_else(|| {
                VpnError::new(
                    VpnErrorCode::StartTimeout,
                    "Timed out waiting for the Connection to be established",
                )
            }))
    })
}

async fn wait_connected(
    client: &Client,
    domain: &str,
    op_id: &str,
    provider: &dyn Provider,
) -> Result<(), VpnError> {
    let mut rx = client.subscribe();

    loop {
        {
            let st = rx.borrow_and_update();
            let state = get_domain(&st, domain);

            if get_conn_state(state) == ConnState::Connected {
                provider.on_status();
                return Ok(());
            }

            let op = state
                .and_then(|itm| itm.last_operation.as_ref())
                .filter(|itm| {
                    itm.id == op_id
                        && matches!(
                            itm.state(),
                            OperationState::Failed | OperationState::Canceled
                        )
                });
            if let Some(op) = op {
                return Err(op.error.as_ref().map(VpnError::from).unwrap_or_else(|| {
                    VpnError::new(
                        VpnErrorCode::Internal,
                        "The Connection could not be established",
                    )
                }));
            }
        }

        provider.on_status();

        if rx.changed().await.is_err() {
            return Err(VpnError::new(
                VpnErrorCode::Internal,
                "The client is closed",
            ));
        }
    }
}

async fn watch(client: &Client, domain: &str, provider: &dyn Provider) {
    let mut rx = client.subscribe();
    let mut is_reasserting = false;

    loop {
        let (state, err) = {
            let st = rx.borrow_and_update();
            let state = get_domain(&st, domain);
            (
                get_conn_state(state),
                state.and_then(|itm| itm.last_error.clone()),
            )
        };

        provider.on_status();

        match state {
            ConnState::Connected | ConnState::Connecting | ConnState::Reconnecting => {
                let arg = state != ConnState::Connected;
                if is_reasserting != arg {
                    is_reasserting = arg;
                    provider.set_reasserting(arg);
                }
            }
            ConnState::Disconnecting => {}
            _ => {
                let err = err.as_ref().map(VpnError::from).unwrap_or_else(|| {
                    VpnError::new(VpnErrorCode::ConnectionFailed, "The Connection was closed")
                });
                log::info!("The Connection to {domain} was closed: {err}");
                provider.cancel(err);
                return;
            }
        }

        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn stop(client: &Client, domain: &str) {
    match client.disconnect(domain) {
        Err(err) => log::debug!("Could not disconnect from {domain}: {err}"),
        Ok(op) => {
            let mut rx = client.subscribe();
            let ret = tokio::time::timeout(
                STOP_TIMEOUT,
                rx.wait_for(|itm| {
                    get_domain(itm, domain)
                        .and_then(|itm| itm.last_operation.as_ref())
                        .is_none_or(|itm| itm.id != op.id || itm.completed_at.is_some())
                }),
            )
            .await;
            if ret.is_err() {
                log::warn!("Timed out waiting for the Connection to {domain} to be closed");
            }
        }
    }

    client.close().await;
}

fn get_domain<'a>(st: &'a GetStatusResponse, domain: &str) -> Option<&'a DomainState> {
    st.domains.iter().find(|itm| itm.domain == domain)
}

fn get_conn_state(arg: Option<&DomainState>) -> ConnState {
    match arg.and_then(|itm| itm.connection.as_ref()) {
        Some(itm) if itm.state() != ConnState::Unspecified => itm.state(),
        _ => ConnState::Disconnected,
    }
}

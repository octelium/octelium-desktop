use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;

use super::{Vpn, VpnState, VpnStatus};
use crate::api::daemonv1::connection_status::State as ConnState;
use crate::api::daemonv1::error::Code as ErrorCode;
use crate::api::daemonv1::ConnectionStatus;
use crate::client::Client;
use crate::connector::{Connect, ConnectEvent, Connector};
use crate::error::{Error, Result};

const START_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(12);
const CONNECTING_POLL_INTERVAL: Duration = Duration::from_secs(1);
const CONNECTED_POLL_INTERVAL: Duration = Duration::from_secs(10);
const MONITOR_INTERVAL: Duration = Duration::from_secs(10);

pub struct VpnConnector {
    vpn: Arc<dyn Vpn>,
}

impl VpnConnector {
    pub fn new(vpn: Arc<dyn Vpn>) -> Self {
        Self { vpn }
    }

    fn get_status(&self) -> VpnStatus {
        self.vpn.subscribe().borrow().clone()
    }

    async fn watch(&self, conn: &Connect) -> Result<()> {
        let mut rx = self.vpn.subscribe();
        let start_deadline = Instant::now() + START_TIMEOUT;
        let mut was_active = false;
        let mut last = None;

        loop {
            let st = rx.borrow_and_update().clone();

            if st.is_active() && !st.has_domain(&conn.domain) {
                return Err(Error::failed_precondition(
                    "The VPN is used by another Cluster",
                ));
            }

            if !st.is_active() {
                if was_active {
                    let Some(err) = self.vpn.get_last_error().await else {
                        return Ok(());
                    };

                    if err.code() == ErrorCode::AuthenticationRequired {
                        if let Err(err) = self.set_auto_connect(&conn.domain, false).await {
                            log::warn!("Could not disable auto connect: {err}");
                        }
                    }

                    return Err(Error::Daemon(err));
                }

                if Instant::now() >= start_deadline {
                    return Err(Error::internal("The VPN could not be started"));
                }
            } else {
                was_active = true;

                if let Some(event) = self.get_event(conn, &st, last.as_ref()).await {
                    if last.as_ref() != Some(&event) {
                        conn.notify(event.clone());
                        last = Some(event);
                    }
                }
            }

            let interval = if matches!(last, Some(ConnectEvent::Connected(..))) {
                CONNECTED_POLL_INTERVAL
            } else {
                CONNECTING_POLL_INTERVAL
            };

            tokio::select! {
                ret = rx.changed() => if ret.is_err() {
                    return Err(Error::internal("The VPN is no longer available"));
                },
                _ = tokio::time::sleep(interval) => {}
            }
        }
    }

    async fn get_event(
        &self,
        conn: &Connect,
        st: &VpnStatus,
        last: Option<&ConnectEvent>,
    ) -> Option<ConnectEvent> {
        if st.state == VpnState::Disconnecting {
            return None;
        }

        let state = self
            .vpn
            .get_status()
            .await
            .and_then(|itm| itm.domains.into_iter().find(|d| d.domain == conn.domain));

        let has_state = state.is_some();
        if let Some(state) = state {
            let err = state.last_error.map(Error::Daemon);
            let connection = state.connection.unwrap_or_default();

            match connection.state() {
                ConnState::Connected => return Some(ConnectEvent::Connected(connection, err)),
                ConnState::Connecting => return Some(ConnectEvent::Connecting(err)),
                ConnState::Reconnecting => {
                    return Some(ConnectEvent::Reconnecting(err, Some(connection)))
                }
                _ => {}
            }
        }

        match (st.state, last) {
            (VpnState::Connected, _) if has_state => None,
            (VpnState::Connected, Some(ConnectEvent::Connected(..))) => None,
            (VpnState::Connected, _) => {
                Some(ConnectEvent::Connected(ConnectionStatus::default(), None))
            }
            (VpnState::Reasserting, Some(ConnectEvent::Reconnecting(..))) => None,
            (VpnState::Reasserting, _) => Some(ConnectEvent::Reconnecting(None, None)),
            _ => Some(ConnectEvent::Connecting(None)),
        }
    }

    async fn stop(&self, domain: &str) -> Result<()> {
        if !self.get_status().has_domain(domain) {
            return Ok(());
        }

        let mut rx = self.vpn.subscribe();

        tokio::time::timeout(STOP_TIMEOUT, async {
            self.vpn.stop().await?;

            rx.wait_for(|itm| !itm.is_active() || !itm.has_domain(domain))
                .await
                .map(|_| ())
                .map_err(|_| Error::internal("The VPN is no longer available"))
        })
        .await
        .map_err(|_| {
            Error::internal(format!(
                "Timed out waiting for the VPN of {domain} to disconnect"
            ))
        })?
    }

    async fn run(&self, conn: &Connect, needs_start: bool) -> Result<()> {
        if needs_start {
            self.vpn
                .start(&conn.domain, &conn.opts, conn.auto_connect)
                .await?;
        }

        self.watch(conn).await
    }
}

#[async_trait]
impl Connector for VpnConnector {
    async fn connect(&self, conn: &Connect) -> Result<()> {
        conn.notify(ConnectEvent::Connecting(None));

        let st = self.get_status();
        if st.is_active() && !st.has_domain(&conn.domain) {
            return Err(Error::failed_precondition(format!(
                "The VPN is already connected to {}",
                st.domain.unwrap_or_default()
            )));
        }

        let needs_start = !st.is_active() || st.state == VpnState::Disconnecting;
        let ret = conn.job.run(self.run(conn, needs_start)).await;

        if conn.job.is_canceled() {
            if let Err(err) = self.stop(&conn.domain).await {
                log::warn!("Could not stop the VPN of {}: {err}", conn.domain);
            }
        }

        ret
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn get_domain(&self) -> Option<String> {
        self.get_status().domain
    }

    async fn set_auto_connect(&self, domain: &str, arg: bool) -> Result<()> {
        let st = self.get_status();
        if !st.has_domain(domain) || st.is_on_demand == arg {
            return Ok(());
        }

        self.vpn.set_on_demand(arg).await
    }

    async fn disconnect(&self, domain: &str) -> Result<()> {
        self.stop(domain).await
    }
}

async fn reconcile_auto_connect(client: &Client, vpn: &dyn Vpn) {
    let st = vpn.subscribe().borrow().clone();

    let can_auto_connect = st
        .domain
        .as_ref()
        .is_some_and(|itm| client.can_auto_connect(itm));
    if st.is_on_demand && !can_auto_connect {
        disable_auto_connect(vpn).await;
    }

    if !st.is_active() {
        client.auto_connect();
    }
}

async fn disable_auto_connect(vpn: &dyn Vpn) {
    if let Err(err) = vpn.set_on_demand(false).await {
        log::warn!("Could not disable auto connect: {err}");
    }
}

pub async fn run_vpn_monitor(client: Client, vpn: Arc<dyn Vpn>) {
    reconcile_auto_connect(&client, vpn.as_ref()).await;

    let mut rx = vpn.subscribe();

    loop {
        let st = rx.borrow_and_update().clone();

        let is_auto_connect = st
            .domain
            .as_ref()
            .is_some_and(|itm| client.is_auto_connect(itm));
        if st.is_on_demand && !is_auto_connect {
            disable_auto_connect(vpn.as_ref()).await;
        }

        if let Some(domain) = st
            .domain
            .filter(|_| !matches!(st.state, VpnState::Disconnected | VpnState::Disconnecting))
        {
            if client.is_disconnected(&domain) {
                log::debug!("Found an already active VPN of {domain}");
                if let Err(err) = client.connect(&domain, None) {
                    log::debug!("Could not use the active VPN of {domain}: {err}");
                }
            }
        }

        tokio::select! {
            ret = rx.changed() => if ret.is_err() {
                return;
            },
            _ = tokio::time::sleep(MONITOR_INTERVAL) => {}
        }
    }
}

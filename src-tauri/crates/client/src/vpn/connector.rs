use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;

use super::{Vpn, VpnState, VpnStatus};
use crate::api::daemonv1::connection_status::State as ConnState;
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
                    return self
                        .vpn
                        .get_last_error()
                        .await
                        .map_or(Ok(()), |err| Err(Error::Daemon(err)));
                }

                if Instant::now() >= start_deadline {
                    return Err(Error::internal("The VPN could not be started"));
                }
            } else {
                was_active = true;

                if let Some(event) = self.get_event(conn, &st).await {
                    if last.as_ref() != Some(&event) {
                        conn.notify(event.clone());
                        last = Some(event);
                    }
                }
            }

            let interval = if matches!(last, Some(ConnectEvent::Connected(_))) {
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

    async fn get_event(&self, conn: &Connect, st: &VpnStatus) -> Option<ConnectEvent> {
        if st.state == VpnState::Disconnecting {
            return None;
        }

        let state = self
            .vpn
            .get_status()
            .await
            .and_then(|itm| itm.domains.into_iter().find(|d| d.domain == conn.domain));

        if let Some(state) = state {
            let err = state.last_error.map(Error::Daemon);
            let connection = state.connection.unwrap_or_default();

            match connection.state() {
                ConnState::Connected => return Some(ConnectEvent::Connected(connection)),
                ConnState::Connecting => return Some(ConnectEvent::Connecting(err)),
                ConnState::Reconnecting => {
                    return Some(ConnectEvent::Reconnecting(err, Some(connection)))
                }
                _ => {}
            }
        }

        Some(match st.state {
            VpnState::Connected => ConnectEvent::Connected(ConnectionStatus::default()),
            VpnState::Reasserting => ConnectEvent::Reconnecting(None, None),
            _ => ConnectEvent::Connecting(None),
        })
    }

    async fn stop(&self, domain: &str) -> Result<()> {
        if !self.get_status().has_domain(domain) {
            return Ok(());
        }

        self.vpn.stop().await?;

        let mut rx = self.vpn.subscribe();
        let ret = tokio::time::timeout(
            STOP_TIMEOUT,
            rx.wait_for(|itm| !itm.is_active() || !itm.has_domain(domain)),
        )
        .await;
        if ret.is_err() {
            return Err(Error::internal(format!(
                "Timed out waiting for the VPN of {domain} to disconnect"
            )));
        }

        Ok(())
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

        if !st.is_active() || st.state == VpnState::Disconnecting {
            self.vpn
                .start(&conn.domain, &conn.opts, conn.auto_connect)
                .await?;
        }

        let ret = conn.job.run(self.watch(conn)).await;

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

    async fn set_auto_connect(&self, domain: &str, arg: bool) -> Result<()> {
        let st = self.get_status();
        if !st.has_domain(domain) || st.is_on_demand == arg {
            return Ok(());
        }

        self.vpn.set_on_demand(arg).await
    }
}

pub async fn run_vpn_monitor(client: Client, vpn: Arc<dyn Vpn>) {
    let mut rx = vpn.subscribe();

    loop {
        let st = rx.borrow_and_update().clone();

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

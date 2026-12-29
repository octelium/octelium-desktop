use std::cell::Cell;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSError, NSMutableDictionary, NSNotification,
    NSNotificationCenter, NSString,
};
use objc2_network_extension::{
    NEOnDemandRule, NEOnDemandRuleConnect, NETunnelProviderManager, NETunnelProviderProtocol,
    NETunnelProviderSession, NEVPNConfigurationChangeNotification, NEVPNError, NEVPNErrorDomain,
    NEVPNStatus, NEVPNStatusDidChangeNotification,
};
use octelium_client::api::daemonv1::{self, ConnectionOptions, GetStatusResponse};
use octelium_client::error::{get_error, Error, Result};
use octelium_client::vpn::{
    Vpn, VpnError, VpnErrorCode, VpnState, VpnStatus, CONNECTION_OPTIONS_KEY, DOMAIN_KEY,
    VPN_ERROR_DOMAIN, VPN_MESSAGE_GET_STATUS,
};
use prost::Message;
use tokio::sync::{oneshot, watch};
use tonic::Code;

use crate::config::Config;
use crate::get_error_message;
use crate::notify::Observer;

const DESCRIPTION: &str = "Octelium";
const OWNER_KEY: &str = "owner";
const OWNER: &str = "app";
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(5);
const LAST_ERROR_TIMEOUT: Duration = Duration::from_secs(5);

type Reply<T> = Cell<Option<oneshot::Sender<T>>>;

struct Manager(Retained<NETunnelProviderManager>);

unsafe impl Send for Manager {}

struct NotificationObserver(Retained<ProtocolObject<dyn NSObjectProtocol>>);

unsafe impl Send for NotificationObserver {}
unsafe impl Sync for NotificationObserver {}

pub struct VpnManager {
    inner: Arc<Inner>,
    lock: tokio::sync::Mutex<()>,
    _status_observer: Option<Observer>,
    observers: Vec<NotificationObserver>,
}

struct Inner {
    bundle_id: String,
    state: Mutex<State>,
    status: watch::Sender<VpnStatus>,
}

#[derive(Default)]
struct State {
    managers: Vec<Manager>,
    revision: u64,
    is_saving: bool,
}

impl State {
    fn get_managers(&self) -> Vec<Retained<NETunnelProviderManager>> {
        self.managers.iter().map(|itm| itm.0.clone()).collect()
    }

    fn set_managers(&mut self, managers: Vec<Retained<NETunnelProviderManager>>) {
        let domain = self.managers.first().and_then(|itm| get_domain(&itm.0));

        self.managers = managers.into_iter().map(Manager).collect();
        self.select(|itm| domain.is_some() && get_domain(itm) == domain);
        self.select(is_active);
    }

    fn select(&mut self, f: impl Fn(&NETunnelProviderManager) -> bool) {
        if let Some(index) = self.managers.iter().position(|itm| f(&itm.0)) {
            self.managers.swap(0, index);
        }
    }
}

impl Inner {
    fn get_manager(&self) -> Option<Retained<NETunnelProviderManager>> {
        self.state
            .lock()
            .unwrap()
            .managers
            .first()
            .map(|itm| itm.0.clone())
    }

    fn set_manager(&self, manager: &Retained<NETunnelProviderManager>) {
        {
            let mut state = self.state.lock().unwrap();
            if !state.managers.iter().any(|itm| itm.0 == *manager) {
                state.managers.push(Manager(manager.clone()));
            }
            state.select(|itm| *itm == **manager);
        }

        self.refresh();
    }

    fn refresh(&self) {
        let manager = {
            let mut state = self.state.lock().unwrap();
            if !state.managers.first().is_some_and(|itm| is_active(&itm.0)) {
                state.select(is_active);
            }
            state.managers.first().map(|itm| itm.0.clone())
        };

        let (domain, state, is_on_demand) = match manager {
            Some(itm) => unsafe {
                (
                    get_domain(&itm),
                    get_vpn_state(itm.connection().status()),
                    itm.isOnDemandEnabled(),
                )
            },
            None => (None, VpnState::Disconnected, false),
        };

        self.status.send_modify(|itm| {
            itm.domain = domain;
            itm.state = state;
            itm.is_on_demand = is_on_demand;
            itm.revision += 1;
        });
    }

    fn load(self: &Arc<Self>, reply: Option<oneshot::Sender<Result<()>>>) {
        let revision = {
            let mut state = self.state.lock().unwrap();
            if state.is_saving {
                return;
            }
            state.revision += 1;
            state.revision
        };

        let inner = self.clone();
        let reply = Cell::new(reply);

        let handler = RcBlock::new(
            move |managers: *mut NSArray<NETunnelProviderManager>, err: *mut NSError| {
                let ret = match unsafe { err.as_ref() } {
                    Some(err) => Err(Error::internal(format!(
                        "Could not load the VPN configuration: {}",
                        get_error_message(err)
                    ))),
                    None => {
                        inner.set_managers(revision, unsafe { managers.as_ref() });
                        Ok(())
                    }
                };

                if let Some(tx) = reply.take() {
                    let _ = tx.send(ret);
                }
            },
        );

        unsafe { NETunnelProviderManager::loadAllFromPreferencesWithCompletionHandler(&handler) };
    }

    fn set_managers(&self, revision: u64, managers: Option<&NSArray<NETunnelProviderManager>>) {
        let managers = managers
            .iter()
            .flat_map(|itm| itm.iter())
            .filter(|itm| {
                get_protocol(itm)
                    .and_then(|itm| unsafe { itm.providerBundleIdentifier() })
                    .is_some_and(|itm| itm.to_string() == self.bundle_id)
            })
            .collect();

        {
            let mut state = self.state.lock().unwrap();
            if state.revision != revision {
                return;
            }
            state.set_managers(managers);
        }

        self.refresh();
    }

    fn configure(
        self: &Arc<Self>,
        domain: &str,
        on_demand: bool,
        reply: oneshot::Sender<Result<()>>,
    ) {
        if reply.is_closed() {
            return;
        }

        let managers = self.state.lock().unwrap().get_managers();

        let managed = managers
            .iter()
            .find(|itm| !is_owned(itm) && get_domain(itm).as_deref() == Some(domain));
        if let Some(manager) = managed {
            self.set_manager(manager);

            if unsafe { manager.isEnabled() } {
                let _ = reply.send(Ok(()));
                return;
            }

            unsafe { manager.setEnabled(true) };
            self.save(manager.clone(), reply);
            return;
        }

        let manager = managers
            .iter()
            .find(|itm| is_owned(itm))
            .cloned()
            .unwrap_or_else(|| unsafe { NETunnelProviderManager::new() });

        unsafe {
            let proto = get_protocol(&manager).unwrap_or_else(|| NETunnelProviderProtocol::new());
            set_protocol(&proto, &self.bundle_id, domain);

            manager.setProtocolConfiguration(Some(&proto));
            manager.setLocalizedDescription(Some(&NSString::from_str(DESCRIPTION)));
            manager.setEnabled(true);

            let rule: Retained<NEOnDemandRule> = Retained::into_super(NEOnDemandRuleConnect::new());
            manager.setOnDemandRules(Some(&NSArray::from_retained_slice(&[rule])));
            manager.setOnDemandEnabled(on_demand);
        }

        self.set_manager(&manager);
        self.save(manager, reply);
    }

    fn save(
        self: &Arc<Self>,
        manager: Retained<NETunnelProviderManager>,
        reply: oneshot::Sender<Result<()>>,
    ) {
        {
            let mut state = self.state.lock().unwrap();
            state.is_saving = true;
            state.revision += 1;
        }

        let inner = self.clone();
        let itm = manager.clone();
        let reply: Reply<Result<()>> = Cell::new(Some(reply));

        let handler = RcBlock::new(move |err: *mut NSError| {
            let Some(reply) = reply.take() else {
                return;
            };

            if let Some(err) = unsafe { err.as_ref() } {
                inner.finish_save();
                let _ = reply.send(Err(get_save_error(err)));
                return;
            }

            let inner = inner.clone();
            let manager = itm.clone();
            let reply: Reply<Result<()>> = Cell::new(Some(reply));
            let handler = RcBlock::new(move |err: *mut NSError| {
                let ret = match unsafe { err.as_ref() } {
                    Some(err) => Err(Error::internal(format!(
                        "Could not load the VPN configuration: {}",
                        get_error_message(err)
                    ))),
                    None => {
                        inner.set_manager(&manager);
                        Ok(())
                    }
                };
                inner.finish_save();

                if let Some(tx) = reply.take() {
                    let _ = tx.send(ret);
                }
            });
            unsafe { itm.loadFromPreferencesWithCompletionHandler(&handler) };
        });

        unsafe { manager.saveToPreferencesWithCompletionHandler(Some(&handler)) };
    }

    fn finish_save(self: &Arc<Self>) {
        self.state.lock().unwrap().is_saving = false;
        self.load(None);
    }

    fn start(&self, domain: &str, opts: &ConnectionOptions) -> Result<()> {
        let session = self
            .get_session()
            .ok_or_else(|| Error::internal("The VPN session is not available"))?;

        let domain = NSString::from_str(domain);
        let opts = NSData::with_bytes(&opts.encode_to_vec());
        let options = NSDictionary::<NSString, AnyObject>::from_slices(
            &[
                &*NSString::from_str(DOMAIN_KEY),
                &*NSString::from_str(CONNECTION_OPTIONS_KEY),
            ],
            &[domain.as_ref() as &AnyObject, opts.as_ref() as &AnyObject],
        );

        unsafe { session.startTunnelWithOptions_andReturnError(Some(&options)) }.map_err(|err| {
            Error::status(
                Code::Unavailable,
                format!("Could not start the VPN: {}", get_error_message(&err)),
            )
        })
    }

    fn get_session(&self) -> Option<Retained<NETunnelProviderSession>> {
        unsafe { self.get_manager()?.connection() }
            .downcast::<NETunnelProviderSession>()
            .ok()
    }
}

impl VpnManager {
    pub async fn new(cfg: &Config) -> Result<Arc<Self>> {
        let inner = Arc::new(Inner {
            bundle_id: cfg.tunnel_bundle_id.clone(),
            state: Mutex::default(),
            status: watch::Sender::default(),
        });

        on_main(&inner, |inner, tx| inner.load(Some(tx))).await?;

        let status_observer = Observer::new(&cfg.get_status_notification(), {
            let inner = inner.clone();
            move || inner.refresh()
        });

        let observers = unsafe {
            vec![
                observe(NEVPNStatusDidChangeNotification, {
                    let inner = inner.clone();
                    move || inner.refresh()
                }),
                observe(NEVPNConfigurationChangeNotification, {
                    let inner = inner.clone();
                    move || inner.load(None)
                }),
            ]
        };

        Ok(Arc::new(Self {
            inner,
            lock: tokio::sync::Mutex::new(()),
            _status_observer: status_observer,
            observers,
        }))
    }
}

impl Drop for VpnManager {
    fn drop(&mut self) {
        for itm in &self.observers {
            unsafe {
                NSNotificationCenter::defaultCenter().removeObserver(itm.0.as_ref());
            }
        }
    }
}

#[async_trait]
impl Vpn for VpnManager {
    fn subscribe(&self) -> watch::Receiver<VpnStatus> {
        self.inner.status.subscribe()
    }

    async fn start(&self, domain: &str, opts: &ConnectionOptions, on_demand: bool) -> Result<()> {
        let _guard = self.lock.lock().await;

        let arg = domain.to_string();
        on_main(&self.inner, move |inner, tx| {
            inner.configure(&arg, on_demand, tx)
        })
        .await?;

        let domain = domain.to_string();
        let opts = opts.clone();
        on_main(&self.inner, move |inner, tx| {
            if !tx.is_closed() {
                let _ = tx.send(inner.start(&domain, &opts));
            }
        })
        .await
    }

    async fn stop(&self) -> Result<()> {
        let _guard = self.lock.lock().await;

        let ret = set_on_demand(&self.inner, false).await;

        on_main(&self.inner, |inner, tx| {
            if let Some(itm) = inner.get_manager() {
                unsafe { itm.connection().stopVPNTunnel() };
            }
            let _ = tx.send(Ok(()));
        })
        .await?;

        ret
    }

    async fn set_on_demand(&self, arg: bool) -> Result<()> {
        let _guard = self.lock.lock().await;
        set_on_demand(&self.inner, arg).await
    }

    async fn get_status(&self) -> Option<GetStatusResponse> {
        let fut = on_main(&self.inner, |inner, tx| {
            let Some(session) = inner.get_session() else {
                return;
            };

            let tx: Reply<Result<Vec<u8>>> = Cell::new(Some(tx));
            let handler = RcBlock::new(move |data: *mut NSData| {
                if let (Some(tx), Some(data)) = (tx.take(), unsafe { data.as_ref() }) {
                    let _ = tx.send(Ok(data.to_vec()));
                }
            });

            let data = NSData::with_bytes(&[VPN_MESSAGE_GET_STATUS]);
            unsafe {
                session.sendProviderMessage_returnError_responseHandler(
                    &data,
                    None,
                    Some(&handler),
                );
            }
        });

        let ret = tokio::time::timeout(MESSAGE_TIMEOUT, fut)
            .await
            .ok()?
            .ok()?;
        if ret.is_empty() {
            return None;
        }

        GetStatusResponse::decode(ret.as_slice()).ok()
    }

    async fn get_last_error(&self) -> Option<daemonv1::Error> {
        let fut = on_main(&self.inner, |inner, tx| {
            let Some(manager) = inner.get_manager() else {
                return;
            };

            let tx: Reply<Result<Option<daemonv1::Error>>> = Cell::new(Some(tx));
            let handler = RcBlock::new(move |err: *mut NSError| {
                if let Some(tx) = tx.take() {
                    let _ = tx.send(Ok(unsafe { err.as_ref() }.map(get_disconnect_error)));
                }
            });

            unsafe {
                manager
                    .connection()
                    .fetchLastDisconnectErrorWithCompletionHandler(&handler)
            };
        });

        tokio::time::timeout(LAST_ERROR_TIMEOUT, fut)
            .await
            .ok()?
            .ok()?
    }
}

async fn set_on_demand(inner: &Arc<Inner>, arg: bool) -> Result<()> {
    on_main(inner, move |inner, tx| {
        match inner.get_manager() {
            Some(itm) if is_owned(&itm) && unsafe { itm.isOnDemandEnabled() } != arg => {
                unsafe { itm.setOnDemandEnabled(arg) };
                inner.save(itm, tx);
            }
            _ => {
                let _ = tx.send(Ok(()));
            }
        };
    })
    .await
}

async fn on_main<T: Send + 'static>(
    inner: &Arc<Inner>,
    f: impl FnOnce(&Arc<Inner>, oneshot::Sender<Result<T>>) + Send + 'static,
) -> Result<T> {
    let (tx, rx) = oneshot::channel();
    let inner = inner.clone();

    DispatchQueue::main().exec_async(move || f(&inner, tx));

    rx.await
        .map_err(|_| Error::internal("The VPN did not respond"))?
}

unsafe fn observe(name: &NSString, f: impl Fn() + Send + 'static) -> NotificationObserver {
    let handler = RcBlock::new(move |_: NonNull<NSNotification>| f());

    NotificationObserver(
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(name),
            None,
            Some(&objc2_foundation::NSOperationQueue::mainQueue()),
            &handler,
        ),
    )
}

fn get_protocol(arg: &NETunnelProviderManager) -> Option<Retained<NETunnelProviderProtocol>> {
    unsafe { arg.protocolConfiguration() }?
        .downcast::<NETunnelProviderProtocol>()
        .ok()
}

fn set_protocol(proto: &NETunnelProviderProtocol, bundle_id: &str, domain: &str) {
    let domain = NSString::from_str(domain);

    let cfg = NSMutableDictionary::<NSString, AnyObject>::new();
    unsafe {
        if let Some(itm) = proto.providerConfiguration() {
            cfg.addEntriesFromDictionary(&itm);
        }
        cfg.setObject_forKey(
            domain.as_ref(),
            ProtocolObject::from_ref(&*NSString::from_str(DOMAIN_KEY)),
        );
        cfg.setObject_forKey(
            NSString::from_str(OWNER).as_ref(),
            ProtocolObject::from_ref(&*NSString::from_str(OWNER_KEY)),
        );

        proto.setProviderBundleIdentifier(Some(&NSString::from_str(bundle_id)));
        proto.setServerAddress(Some(&domain));
        proto.setProviderConfiguration(Some(&cfg));
        proto.setIncludeAllNetworks(false);
        proto.setEnforceRoutes(true);
        proto.setDisconnectOnSleep(false);
    }
}

fn get_provider_string(arg: &NETunnelProviderProtocol, key: &str) -> Option<String> {
    unsafe { arg.providerConfiguration() }?
        .objectForKey(&NSString::from_str(key))?
        .downcast::<NSString>()
        .ok()
        .map(|itm| itm.to_string())
}

fn get_domain(arg: &NETunnelProviderManager) -> Option<String> {
    get_provider_string(&*get_protocol(arg)?, DOMAIN_KEY)
}

fn is_owned(arg: &NETunnelProviderManager) -> bool {
    get_protocol(arg)
        .is_some_and(|itm| get_provider_string(&itm, OWNER_KEY).as_deref() == Some(OWNER))
}

fn is_active(arg: &NETunnelProviderManager) -> bool {
    get_vpn_state(unsafe { arg.connection().status() }) != VpnState::Disconnected
}

fn get_vpn_state(arg: NEVPNStatus) -> VpnState {
    match arg {
        NEVPNStatus::Connecting => VpnState::Connecting,
        NEVPNStatus::Connected => VpnState::Connected,
        NEVPNStatus::Reasserting => VpnState::Reasserting,
        NEVPNStatus::Disconnecting => VpnState::Disconnecting,
        _ => VpnState::Disconnected,
    }
}

fn get_save_error(err: &NSError) -> Error {
    if *err.domain() == *unsafe { NEVPNErrorDomain }
        && err.code() == NEVPNError::ConfigurationReadWriteFailed.0
    {
        return Error::status(
            Code::PermissionDenied,
            "Octelium needs your permission to add a VPN configuration in order to route the Cluster traffic of this Mac",
        );
    }

    Error::internal(format!(
        "Could not save the VPN configuration: {}",
        get_error_message(err)
    ))
}

fn get_disconnect_error(err: &NSError) -> daemonv1::Error {
    let message = get_error_message(err);

    if err.domain().to_string() == VPN_ERROR_DOMAIN {
        if let Ok(code) = VpnErrorCode::try_from(err.code() as i64) {
            return VpnError::new(code, message).into();
        }
    }

    get_error(
        &Error::internal(message),
        daemonv1::error::Code::ConnectionFailed,
    )
}

#[cfg(test)]
mod tests {
    use objc2::AnyThread;

    use super::*;

    fn get_ns_error(domain: &NSString, code: isize) -> Retained<NSError> {
        unsafe { NSError::initWithDomain_code_userInfo(NSError::alloc(), domain, code, None) }
    }

    #[test]
    fn test_get_vpn_state() {
        for (arg, expected) in [
            (NEVPNStatus::Invalid, VpnState::Disconnected),
            (NEVPNStatus::Disconnected, VpnState::Disconnected),
            (NEVPNStatus::Connecting, VpnState::Connecting),
            (NEVPNStatus::Connected, VpnState::Connected),
            (NEVPNStatus::Reasserting, VpnState::Reasserting),
            (NEVPNStatus::Disconnecting, VpnState::Disconnecting),
        ] {
            assert_eq!(get_vpn_state(arg), expected);
        }
    }

    #[test]
    fn test_set_protocol() {
        let proto = unsafe { NETunnelProviderProtocol::new() };
        let value = NSString::from_str("value");
        unsafe {
            proto.setProviderConfiguration(Some(&NSDictionary::from_slices(
                &[
                    &*NSString::from_str("key"),
                    &*NSString::from_str(DOMAIN_KEY),
                ],
                &[value.as_ref() as &AnyObject, value.as_ref()],
            )));
        }
        assert_eq!(get_provider_string(&proto, OWNER_KEY), None);

        set_protocol(&proto, "com.octelium.desktop.tunnel", "example.com");
        for (key, expected) in [
            ("key", "value"),
            (DOMAIN_KEY, "example.com"),
            (OWNER_KEY, OWNER),
        ] {
            assert_eq!(get_provider_string(&proto, key).as_deref(), Some(expected));
        }
        assert_eq!(
            unsafe { proto.serverAddress() }.unwrap().to_string(),
            "example.com"
        );
    }

    #[test]
    fn test_get_save_error() {
        let domain = unsafe { NEVPNErrorDomain };
        let err = get_ns_error(domain, NEVPNError::ConfigurationReadWriteFailed.0);
        assert_eq!(get_save_error(&err).code(), Some(Code::PermissionDenied));

        let err = get_ns_error(domain, NEVPNError::ConfigurationInvalid.0);
        assert_eq!(get_save_error(&err).code(), None);
    }

    #[test]
    fn test_get_disconnect_error() {
        for (domain, code, expected) in [
            (
                VPN_ERROR_DOMAIN,
                3,
                daemonv1::error::Code::AuthenticationRequired,
            ),
            (
                VPN_ERROR_DOMAIN,
                100,
                daemonv1::error::Code::ConnectionFailed,
            ),
            ("other", 3, daemonv1::error::Code::ConnectionFailed),
        ] {
            let err = get_ns_error(&NSString::from_str(domain), code);
            assert_eq!(get_disconnect_error(&err).code(), expected);
        }
    }
}

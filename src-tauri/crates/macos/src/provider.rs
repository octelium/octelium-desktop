use std::ffi::{c_char, c_int};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use block2::{DynBlock, RcBlock};
use objc2::rc::{autoreleasepool, Allocated, Retained};
use objc2::runtime::{AnyObject, NSObject};
use objc2::{define_class, msg_send, AnyThread, ClassType, DefinedClass, Message as _};
use objc2_foundation::{
    ns_string, NSArray, NSData, NSDictionary, NSError, NSLocalizedDescriptionKey, NSNumber,
    NSString,
};
use objc2_network_extension::{
    NEPacketTunnelProvider, NEProvider, NEProviderStopReason, NETunnelProvider,
    NETunnelProviderProtocol,
};
use octelium_client::api::daemonv1::ConnectionOptions;
use octelium_client::auth::Callback;
use octelium_client::cluster::get_channel_factory;
use octelium_client::connector::TunnelConnector;
use octelium_client::db::Db;
use octelium_client::error::{Error, Result};
use octelium_client::liboctelium::{get_library_path, LibOctelium, Library, Platform};
use octelium_client::network::run_network_monitor;
use octelium_client::secret::{get_installation_id, get_state_key};
use octelium_client::session::DeviceInfo;
use octelium_client::spec::TunnelSpec;
use octelium_client::tunnel::{PacketHandler, TunnelHost};
use octelium_client::vpn::{
    handle_message, run_tunnel, Provider, VpnError, VpnErrorCode, CONNECTION_OPTIONS_KEY,
    DOMAIN_KEY, VPN_ERROR_DOMAIN,
};
use octelium_client::{Client, ClientOpts};
use prost::Message as _;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::settings::get_network_settings;
use crate::{app, get_error_message, notify};

extern "C" {
    fn NSExtensionMain(argc: c_int, argv: *const *const c_char) -> c_int;
}

const WORKER_THREADS: usize = 2;

const AF_INET: i32 = 2;
const AF_INET6: i32 = 30;

type StartHandler = RcBlock<dyn Fn(*mut NSError)>;

struct Shared<T>(T);

unsafe impl<T> Send for Shared<T> {}
unsafe impl<T> Sync for Shared<T> {}

#[derive(Default)]
struct Ivars {
    active: Mutex<Option<Active>>,
}

struct Active {
    client: Arc<Mutex<Option<Client>>>,
    cancel: CancellationToken,
    done: CancellationToken,
}

impl Active {
    fn stop(&self) -> CancellationToken {
        self.cancel.cancel();
        self.done.clone()
    }
}

define_class!(
    #[unsafe(super(NEPacketTunnelProvider, NETunnelProvider, NEProvider, NSObject))]
    #[name = "OcteliumPacketTunnelProvider"]
    #[ivars = Ivars]
    struct PacketTunnelProvider;

    impl PacketTunnelProvider {
        #[unsafe(method_id(init))]
        fn init(this: Allocated<Self>) -> Retained<Self> {
            let this = this.set_ivars(Ivars::default());
            unsafe { msg_send![super(this), init] }
        }

        #[unsafe(method(startTunnelWithOptions:completionHandler:))]
        fn start_tunnel(
            &self,
            options: Option<&NSDictionary<NSString, NSObject>>,
            handler: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            self.do_start_tunnel(options, handler.copy());
        }

        #[unsafe(method(stopTunnelWithReason:completionHandler:))]
        fn stop_tunnel(&self, reason: NEProviderStopReason, handler: &DynBlock<dyn Fn()>) {
            log::info!("Stopping the tunnel: {}", reason.0);

            let done = self.ivars().active.lock().unwrap().as_ref().map(Active::stop);
            let Some(done) = done else {
                handler.call(());
                return;
            };

            let handler = Shared(handler.copy());
            get_runtime().spawn(async move {
                done.cancelled().await;
                let handler = handler;
                handler.0.call(());
            });
        }

        #[unsafe(method(handleAppMessage:completionHandler:))]
        fn handle_app_message(
            &self,
            data: &NSData,
            handler: Option<&DynBlock<dyn Fn(*mut NSData)>>,
        ) {
            let Some(handler) = handler else {
                return;
            };

            let client = self
                .ivars()
                .active
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|itm| itm.client.lock().unwrap().clone());

            match client.and_then(|itm| handle_message(&itm, &data.to_vec())) {
                Some(ret) => handler.call((Retained::as_ptr(&NSData::with_bytes(&ret)).cast_mut(),)),
                None => handler.call((std::ptr::null_mut(),)),
            }
        }

        #[unsafe(method(sleepWithCompletionHandler:))]
        fn sleep(&self, handler: &DynBlock<dyn Fn()>) {
            handler.call(());
        }

        #[unsafe(method(wake))]
        fn wake(&self) {
            let active = self.ivars().active.lock().unwrap();
            let client = active
                .as_ref()
                .and_then(|itm| itm.client.lock().unwrap().clone());
            if let Some(client) = client {
                client.network().verify();
            }
        }
    }
);

impl PacketTunnelProvider {
    fn do_start_tunnel(
        &self,
        options: Option<&NSDictionary<NSString, NSObject>>,
        handler: StartHandler,
    ) {
        let active = Active {
            client: Arc::default(),
            cancel: CancellationToken::new(),
            done: CancellationToken::new(),
        };

        let provider = Arc::new(TunnelProvider {
            provider: Shared(self.retain()),
            handler: Mutex::new(Some(Shared(handler))),
            status_notification: Config::load()
                .map(|itm| itm.get_status_notification())
                .unwrap_or_default(),
        });

        let (domain, opts) = match get_start_options(options, self.get_configured_domain()) {
            Ok(ret) => ret,
            Err(err) => {
                provider.on_started(Err(err));
                return;
            }
        };

        log::info!("Starting the tunnel of {domain}");

        let cur = active.client.clone();
        let cancel = active.cancel.clone();
        let done = active.done.clone().drop_guard();
        let previous = self.ivars().active.lock().unwrap().replace(active);
        let previous = previous.as_ref().map(Active::stop);

        get_runtime().spawn(async move {
            let _done = done;

            if let Some(previous) = previous {
                previous.cancelled().await;
            }

            let client = match new_client(provider.clone()) {
                Ok(ret) => ret,
                Err(err) => {
                    provider.on_started(Err(err));
                    return;
                }
            };
            *cur.lock().unwrap() = Some(client.clone());

            let monitor_client = client.clone();
            let monitor = tokio::spawn(async move {
                tokio::select! {
                    _ = run_network_monitor(monitor_client.network()) => {}
                    _ = monitor_client.network().run_wake_monitor() => {}
                }
            });

            run_tunnel(&client, &domain, opts, provider.as_ref(), cancel).await;

            monitor.abort();
            cur.lock().unwrap().take();
        });
    }

    fn get_configured_domain(&self) -> Option<String> {
        unsafe {
            self.protocolConfiguration()
                .downcast::<NETunnelProviderProtocol>()
                .ok()?
                .providerConfiguration()?
                .objectForKey(&NSString::from_str(DOMAIN_KEY))?
                .downcast::<NSString>()
                .ok()
                .map(|itm| itm.to_string())
                .filter(|itm| !itm.is_empty())
        }
    }
}

struct TunnelProvider {
    provider: Shared<Retained<PacketTunnelProvider>>,
    handler: Mutex<Option<Shared<StartHandler>>>,
    status_notification: String,
}

impl Provider for TunnelProvider {
    fn on_started(&self, ret: std::result::Result<(), VpnError>) {
        let Some(handler) = self.handler.lock().unwrap().take() else {
            return;
        };

        autoreleasepool(|_| match ret {
            Ok(()) => {
                log::info!("The tunnel is established");
                handler.0.call((std::ptr::null_mut(),));
            }
            Err(err) => {
                log::error!("Could not start the tunnel: {err}");
                let err = get_ns_error(&err);
                handler.0.call((Retained::as_ptr(&err).cast_mut(),));
            }
        });
    }

    fn on_status(&self) {
        notify::post(&self.status_notification);
    }

    fn set_reasserting(&self, arg: bool) {
        autoreleasepool(|_| unsafe { self.provider.0.setReasserting(arg) });
    }

    fn cancel(&self, err: VpnError) {
        autoreleasepool(|_| unsafe {
            self.provider
                .0
                .cancelTunnelWithError(Some(&get_ns_error(&err)))
        });
    }
}

#[async_trait]
impl TunnelHost for TunnelProvider {
    async fn apply(&self, _domain: &str, spec: &TunnelSpec) -> Result<()> {
        let (tx, rx) = oneshot::channel();

        autoreleasepool(|_| {
            let tx = std::cell::Cell::new(Some(tx));
            let handler = RcBlock::new(move |err: *mut NSError| {
                let ret = match unsafe { err.as_ref() } {
                    Some(err) => Err(Error::internal(format!(
                        "Could not apply the tunnel network settings: {}",
                        get_error_message(err)
                    ))),
                    None => Ok(()),
                };
                if let Some(tx) = tx.take() {
                    let _ = tx.send(ret);
                }
            });

            let settings = get_network_settings(spec);
            unsafe {
                self.provider
                    .0
                    .setTunnelNetworkSettings_completionHandler(Some(&settings), Some(&handler));
            }
        });

        rx.await
            .map_err(|_| Error::internal("The packet tunnel provider did not respond"))?
    }

    fn read_packets(&self, handler: PacketHandler) {
        autoreleasepool(|_| {
            let handler = std::cell::Cell::new(Some(handler));
            let handler = RcBlock::new(
                move |packets: NonNull<NSArray<NSData>>, _: NonNull<NSArray<NSNumber>>| {
                    let Some(handler) = handler.take() else {
                        return;
                    };

                    autoreleasepool(|_| {
                        let packets = unsafe { packets.as_ref() }.to_vec();
                        handler(&get_slices(&packets));
                    });
                },
            );

            unsafe {
                self.provider
                    .0
                    .packetFlow()
                    .readPacketsWithCompletionHandler(&handler);
            }
        });
    }

    fn write_packets(&self, packets: &[&[u8]]) {
        autoreleasepool(|_| {
            let (packets, protocols) = get_flow_packets(packets);

            let is_written = unsafe {
                self.provider
                    .0
                    .packetFlow()
                    .writePackets_withProtocols(&packets, &protocols)
            };
            if !is_written {
                log::debug!("Could not write the packets to the packet flow");
            }
        });
    }
}

fn get_slices(arg: &[Retained<NSData>]) -> Vec<&[u8]> {
    arg.iter()
        .map(|itm| unsafe { itm.as_bytes_unchecked() })
        .collect()
}

fn get_flow_packets(arg: &[&[u8]]) -> (Retained<NSArray<NSData>>, Retained<NSArray<NSNumber>>) {
    let packets: Vec<_> = arg.iter().map(|itm| NSData::with_bytes(itm)).collect();
    let protocols: Vec<_> = arg
        .iter()
        .map(|itm| {
            NSNumber::new_i32(match itm.first().map(|itm| itm >> 4) {
                Some(6) => AF_INET6,
                _ => AF_INET,
            })
        })
        .collect();

    (
        NSArray::from_retained_slice(&packets),
        NSArray::from_retained_slice(&protocols),
    )
}

fn new_client(host: Arc<dyn TunnelHost>) -> std::result::Result<Client, VpnError> {
    let get_state_err = |err: Error| VpnError::new(VpnErrorCode::StateUnavailable, err.to_string());
    let get_lib_err = |err: Error| VpnError::new(VpnErrorCode::LibraryUnavailable, err.to_string());

    let cfg = Config::load().map_err(get_state_err)?;
    let state_dir = cfg.get_state_dir().map_err(get_state_err)?;
    let store = cfg.get_secret_store();

    let key = get_state_key(&store).map_err(get_state_err)?;
    let installation_id = get_installation_id(&store)
        .map_err(get_state_err)?
        .ok_or_else(|| {
            VpnError::new(
                VpnErrorCode::StateUnavailable,
                "The installation ID of this Mac does not exist. Open Octelium in order to set it up",
            )
        })?;

    let lib_path = std::env::current_exe()
        .ok()
        .and_then(|itm| get_library_path(&itm))
        .ok_or_else(|| {
            VpnError::new(
                VpnErrorCode::LibraryUnavailable,
                "Could not find liboctelium",
            )
        })?;
    let lib = Library::open(&lib_path).map_err(get_lib_err)?;
    log::info!("Using liboctelium {}", lib.version());

    Client::new(ClientOpts {
        db: Db::open(&state_dir, &key).map_err(get_state_err)?,
        device: DeviceInfo {
            installation_id,
            name: app::get_device_name(),
        },
        channels: get_channel_factory(format!(
            "octelium-desktop-tunnel/{}",
            option_env!("OCTELIUM_DESKTOP_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
        )),
        callback: Callback::App,
        connector: Arc::new(TunnelConnector {
            tunnels: Arc::new(LibOctelium {
                lib,
                platform: Platform::Host,
            }),
            host: Some(host),
        }),
    })
    .map_err(get_state_err)
}

fn get_start_options(
    arg: Option<&NSDictionary<NSString, NSObject>>,
    configured_domain: Option<String>,
) -> std::result::Result<(String, Option<ConnectionOptions>), VpnError> {
    let (domain, opts) = match arg {
        Some(arg) => (get_domain(arg)?, get_connection_options(arg)?),
        None => (None, None),
    };

    if let (Some(domain), Some(configured)) = (&domain, &configured_domain) {
        if domain != configured {
            return Err(VpnError::new(
                VpnErrorCode::InvalidConfiguration,
                format!("This VPN is configured for {configured} instead of {domain}"),
            ));
        }
    }

    let domain = domain.or(configured_domain).ok_or_else(|| {
        VpnError::new(
            VpnErrorCode::MissingDomain,
            "No Cluster domain is configured for this VPN",
        )
    })?;

    Ok((domain, opts))
}

fn get_domain(
    arg: &NSDictionary<NSString, NSObject>,
) -> std::result::Result<Option<String>, VpnError> {
    Ok(get_option::<NSString>(arg, DOMAIN_KEY)?
        .map(|itm| itm.to_string())
        .filter(|itm| !itm.is_empty()))
}

fn get_connection_options(
    arg: &NSDictionary<NSString, NSObject>,
) -> std::result::Result<Option<ConnectionOptions>, VpnError> {
    get_option::<NSData>(arg, CONNECTION_OPTIONS_KEY)?
        .map(|itm| {
            ConnectionOptions::decode(itm.to_vec().as_slice())
                .map_err(|_| get_option_error(CONNECTION_OPTIONS_KEY))
        })
        .transpose()
}

fn get_option<T: objc2::DowncastTarget>(
    arg: &NSDictionary<NSString, NSObject>,
    key: &str,
) -> std::result::Result<Option<Retained<T>>, VpnError> {
    let Some(ret) = arg.objectForKey(&NSString::from_str(key)) else {
        return Ok(None);
    };

    let ret: Retained<AnyObject> = ret.into();
    ret.downcast::<T>()
        .map(Some)
        .map_err(|_| get_option_error(key))
}

fn get_option_error(key: &str) -> VpnError {
    VpnError::new(
        VpnErrorCode::InvalidConfiguration,
        format!("The {key} start option of the VPN is invalid"),
    )
}

fn get_ns_error(err: &VpnError) -> Retained<NSError> {
    let message = NSString::from_str(&err.message);
    let info = NSDictionary::<NSString, AnyObject>::from_slices(
        &[unsafe { NSLocalizedDescriptionKey }],
        &[message.as_ref() as &AnyObject],
    );

    unsafe {
        NSError::initWithDomain_code_userInfo(
            NSError::alloc(),
            &NSString::from_str(VPN_ERROR_DOMAIN),
            err.code as isize,
            Some(&info),
        )
    }
}

fn get_runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();

    RUNTIME.get_or_init(|| {
        Builder::new_multi_thread()
            .worker_threads(WORKER_THREADS)
            .enable_all()
            .build()
            .expect("Could not create the runtime")
    })
}

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        extern "C" {
            fn NSLog(format: &NSString, ...);
        }

        let message = NSString::from_str(&format!(
            "[{}] {}: {}",
            record.level(),
            record.target(),
            record.args()
        ));
        unsafe { NSLog(ns_string!("%@"), Retained::as_ptr(&message)) };
    }

    fn flush(&self) {}
}

pub fn run() {
    static LOGGER: Logger = Logger;

    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }

    let _ = PacketTunnelProvider::class();

    let args: Vec<std::ffi::CString> = std::env::args()
        .filter_map(|itm| std::ffi::CString::new(itm).ok())
        .collect();
    let mut argv: Vec<*const c_char> = args.iter().map(|itm| itm.as_ptr()).collect();
    argv.push(std::ptr::null());

    let ret = unsafe { NSExtensionMain(args.len() as c_int, argv.as_ptr()) };
    std::process::exit(ret);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_ns_error() {
        let ret = get_ns_error(&VpnError::new(
            VpnErrorCode::StartTimeout,
            "Timed out waiting for the Connection",
        ));

        assert_eq!(ret.domain().to_string(), VPN_ERROR_DOMAIN);
        assert_eq!(ret.code(), VpnErrorCode::StartTimeout as isize);
        assert_eq!(
            get_error_message(&ret),
            "Timed out waiting for the Connection"
        );
    }

    #[test]
    fn test_get_flow_packets() {
        let (packets, protocols) = get_flow_packets(&[&[0x45, 1], &[0x60, 2, 3], &[]]);

        assert_eq!(
            get_slices(&packets.to_vec()),
            [&[0x45, 1][..], &[0x60, 2, 3], &[]]
        );
        assert_eq!(
            protocols
                .to_vec()
                .iter()
                .map(|itm| itm.as_i32())
                .collect::<Vec<_>>(),
            [AF_INET, AF_INET6, AF_INET]
        );
    }

    #[test]
    fn test_get_start_options() {
        let get_code = |arg: Option<&NSDictionary<NSString, NSObject>>,
                        configured: Option<&str>| {
            get_start_options(arg, configured.map(str::to_string))
                .unwrap_err()
                .code
        };

        let domain = NSString::from_str("example.com");
        let opts = NSData::with_bytes(
            &ConnectionOptions {
                mtu: 1300,
                ..Default::default()
            }
            .encode_to_vec(),
        );
        let options = NSDictionary::<NSString, NSObject>::from_slices(
            &[
                &*NSString::from_str(DOMAIN_KEY),
                &*NSString::from_str(CONNECTION_OPTIONS_KEY),
            ],
            &[domain.as_ref() as &NSObject, opts.as_ref() as &NSObject],
        );

        for configured in [None, Some("example.com")] {
            let (domain, opts) =
                get_start_options(Some(&options), configured.map(str::to_string)).unwrap();
            assert_eq!(domain, "example.com");
            assert_eq!(opts.unwrap().mtu, 1300);
        }
        assert_eq!(
            get_code(Some(&options), Some("example.org")),
            VpnErrorCode::InvalidConfiguration
        );

        assert_eq!(
            get_start_options(None, Some("example.com".to_string())),
            Ok(("example.com".to_string(), None))
        );
        assert_eq!(get_code(None, None), VpnErrorCode::MissingDomain);

        let invalid = NSData::with_bytes(&[0xff]);
        for (key, value) in [
            (DOMAIN_KEY, opts.as_ref() as &NSObject),
            (CONNECTION_OPTIONS_KEY, domain.as_ref() as &NSObject),
            (CONNECTION_OPTIONS_KEY, invalid.as_ref() as &NSObject),
        ] {
            let options = NSDictionary::<NSString, NSObject>::from_slices(
                &[&*NSString::from_str(key)],
                &[value],
            );
            assert_eq!(
                get_code(Some(&options), Some("example.com")),
                VpnErrorCode::InvalidConfiguration
            );
        }
    }

    #[test]
    fn test_provider_class() {
        assert_eq!(
            PacketTunnelProvider::class().name().to_str().unwrap(),
            "OcteliumPacketTunnelProvider"
        );
    }
}

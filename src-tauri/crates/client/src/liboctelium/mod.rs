#[allow(dead_code)]
#[rustfmt::skip]
mod abi;

use std::ffi::{c_char, c_void, CStr, CString};
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use abi::*;

use crate::api::metav1::DualStackNetwork;
use crate::api::userv1::Gateway;
use crate::error::{Error, Result};
use crate::network::NetworkState;
use crate::tunnel::{
    DnsConfig, DnsMode, ImplementationMode, NetworkConfig, NetworkInfo, Tunnel, TunnelConfig,
    TunnelError, TunnelErrorCode, TunnelFactory, TunnelHandler, TunnelMode, TunnelRequest,
    TunnelResponse, TunnelState, TunnelStatus,
};

#[cfg(target_os = "macos")]
pub const LIBRARY_NAME: &str = "liboctelium.dylib";
#[cfg(target_os = "windows")]
pub const LIBRARY_NAME: &str = "octelium.dll";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub const LIBRARY_NAME: &str = "liboctelium.so";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Host,
    Native,
}

pub struct Library {
    version: String,
    last_error: octelium_last_error_fn,
    tunnel_new: octelium_tunnel_new_fn,
    tunnel_set_config: octelium_tunnel_set_config_fn,
    tunnel_set_network_state: octelium_tunnel_set_network_state_fn,
    tunnel_complete_request: octelium_tunnel_complete_request_fn,
    tunnel_send_packets: octelium_tunnel_send_packets_fn,
    tunnel_free: octelium_tunnel_free_fn,
    cleanup: octelium_cleanup_fn,
    needs_cleanup: AtomicBool,
    _lib: ManuallyDrop<libloading::Library>,
}

impl Library {
    pub fn open(path: &Path) -> Result<Arc<Self>> {
        let get_err = |err: libloading::Error| {
            Error::internal(format!(
                "Could not load liboctelium at {}: {err}",
                path.display()
            ))
        };

        unsafe {
            let lib = libloading::Library::new(path).map_err(get_err)?;

            let abi_version: octelium_abi_version_fn =
                *lib.get(b"octelium_abi_version\0").map_err(get_err)?;
            check_abi_version(abi_version())?;

            let version: octelium_version_fn = *lib.get(b"octelium_version\0").map_err(get_err)?;

            Ok(Arc::new(Self {
                version: get_string(version()),
                last_error: *lib.get(b"octelium_last_error\0").map_err(get_err)?,
                tunnel_new: *lib.get(b"octelium_tunnel_new\0").map_err(get_err)?,
                tunnel_set_config: *lib.get(b"octelium_tunnel_set_config\0").map_err(get_err)?,
                tunnel_set_network_state: *lib
                    .get(b"octelium_tunnel_set_network_state\0")
                    .map_err(get_err)?,
                tunnel_complete_request: *lib
                    .get(b"octelium_tunnel_complete_request\0")
                    .map_err(get_err)?,
                tunnel_send_packets: *lib
                    .get(b"octelium_tunnel_send_packets\0")
                    .map_err(get_err)?,
                tunnel_free: *lib.get(b"octelium_tunnel_free\0").map_err(get_err)?,
                cleanup: *lib.get(b"octelium_cleanup\0").map_err(get_err)?,
                needs_cleanup: AtomicBool::new(false),
                _lib: ManuallyDrop::new(lib),
            }))
        }
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn cleanup(&self) -> std::result::Result<(), TunnelError> {
        let ret = self.check(unsafe { (self.cleanup)() });
        self.needs_cleanup.store(ret.is_err(), Ordering::Release);

        ret
    }

    pub fn needs_cleanup(&self) -> bool {
        self.needs_cleanup.load(Ordering::Acquire)
    }

    fn check(&self, code: i32) -> std::result::Result<(), TunnelError> {
        if code == OCTELIUM_OK {
            return Ok(());
        }

        Err(TunnelError::new(code.into(), unsafe {
            get_string((self.last_error)())
        }))
    }
}

pub fn get_library_path(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;

    let mut paths = vec![dir.join(LIBRARY_NAME)];
    if cfg!(target_os = "macos") {
        paths = vec![
            dir.join("../Frameworks").join(LIBRARY_NAME),
            dir.join("../../../../Frameworks").join(LIBRARY_NAME),
            dir.join(LIBRARY_NAME),
        ];
    } else if cfg!(target_os = "linux") {
        paths.push(dir.join("../lib/octelium-desktop").join(LIBRARY_NAME));
    }

    paths.into_iter().find(|itm| itm.is_file())
}

fn check_abi_version(arg: u32) -> Result<()> {
    let (major, minor) = (arg >> 16, arg & 0xffff);

    if major != OCTELIUM_ABI_VERSION_MAJOR || arg < OCTELIUM_ABI_VERSION {
        return Err(Error::internal(format!(
            "liboctelium implements the C ABI version {major}.{minor} while this application requires the version {OCTELIUM_ABI_VERSION_MAJOR}.{OCTELIUM_ABI_VERSION_MINOR}"
        )));
    }

    Ok(())
}

pub struct LibOctelium {
    pub lib: Arc<Library>,
    pub platform: Platform,
}

impl TunnelFactory for LibOctelium {
    fn create(&self, domain: &str, handler: Arc<dyn TunnelHandler>) -> Result<Arc<dyn Tunnel>> {
        let device_name = get_device_name(domain).map(get_cstring);
        let has_flow = self.platform == Platform::Host && handler.has_flow();

        let ctx = Box::new(Context {
            lib: self.lib.clone(),
            handler,
            tunnel: AtomicU64::new(0),
        });

        let log_level = match log::max_level() {
            log::LevelFilter::Debug | log::LevelFilter::Trace => OCTELIUM_LOG_LEVEL_DEBUG,
            log::LevelFilter::Info => OCTELIUM_LOG_LEVEL_INFO,
            log::LevelFilter::Warn => OCTELIUM_LOG_LEVEL_WARN,
            _ => OCTELIUM_LOG_LEVEL_ERROR,
        };

        let opts = octelium_tunnel_opts_t {
            ctx: &*ctx as *const Context as *mut c_void,
            on_event: Some(on_event),
            on_request: Some(on_request),
            protect_socket: None,
            read_packets: has_flow.then_some(read_packets as octelium_read_packets_fn),
            write_packets: has_flow.then_some(write_packets as octelium_write_packets_fn),
            platform: match self.platform {
                Platform::Host => OCTELIUM_PLATFORM_HOST,
                Platform::Native => OCTELIUM_PLATFORM_NATIVE,
            },
            log_level,
            device_name: device_name
                .as_ref()
                .filter(|_| self.platform == Platform::Native)
                .map_or(std::ptr::null(), |itm| itm.as_ptr()),
            root_certs: std::ptr::null(),
            insecure_tls: 0,
        };

        let mut tunnel = 0;
        self.lib
            .check(unsafe { (self.lib.tunnel_new)(OCTELIUM_ABI_VERSION, &opts, &mut tunnel) })?;
        ctx.tunnel.store(tunnel, Ordering::Release);

        Ok(Arc::new(LibTunnel {
            lib: self.lib.clone(),
            tunnel,
            is_native: self.platform == Platform::Native,
            is_closed: AtomicBool::new(false),
            ctx: Mutex::new(Some(ctx)),
        }))
    }

    fn has_ipv6(&self) -> bool {
        self.platform != Platform::Native
            || !cfg!(target_os = "linux")
            || is_ipv6_enabled(Path::new("/proc/sys/net"))
    }
}

fn is_ipv6_enabled(path: &Path) -> bool {
    match std::fs::read_to_string(path.join("ipv6/conf/default/disable_ipv6")) {
        Ok(ret) => ret.trim() != "1",
        Err(_) => !path.exists() || path.join("ipv6").exists(),
    }
}

fn get_device_name(domain: &str) -> Option<String> {
    if cfg!(target_os = "macos") {
        return None;
    }

    let id = crate::session::get_digest(domain.as_bytes());
    Some(format!("octelium-{}", &id[..6]))
}

struct Context {
    lib: Arc<Library>,
    handler: Arc<dyn TunnelHandler>,
    tunnel: AtomicU64,
}

struct LibTunnel {
    lib: Arc<Library>,
    tunnel: u64,
    is_native: bool,
    is_closed: AtomicBool,
    ctx: Mutex<Option<Box<Context>>>,
}

impl Tunnel for LibTunnel {
    fn set_config(&self, config: &TunnelConfig) -> std::result::Result<u64, TunnelError> {
        check_config(config)?;

        let mut revision = 0;
        with_config(config, |cfg| {
            self.lib
                .check(unsafe { (self.lib.tunnel_set_config)(self.tunnel, cfg, &mut revision) })
        })?;

        Ok(revision)
    }

    fn set_network_state(&self, state: &NetworkState) {
        let id = get_cstring(state.id.as_str());
        let arg = octelium_network_state_t {
            is_available: u8::from(state.is_available),
            id: id.as_ptr(),
        };

        let ret = self
            .lib
            .check(unsafe { (self.lib.tunnel_set_network_state)(self.tunnel, &arg) });
        if let Err(err) = ret {
            log::warn!("Could not set the network state of the tunnel: {err}");
        }
    }

    fn complete(&self, request_id: u64, response: TunnelResponse) {
        complete_request(&self.lib, self.tunnel, request_id, response);
    }

    fn send_packets(&self, packets: &[&[u8]]) {
        let packets: Vec<octelium_packet_t> = packets
            .iter()
            .map(|itm| octelium_packet_t {
                data: itm.as_ptr(),
                len: itm.len(),
            })
            .collect();

        let ret = self.lib.check(unsafe {
            (self.lib.tunnel_send_packets)(self.tunnel, packets.as_ptr(), packets.len())
        });
        if let Err(err) = ret {
            log::debug!("Could not send the packets to the tunnel: {err}");
        }
    }

    fn close(&self) {
        if self.is_closed.swap(true, Ordering::AcqRel) {
            return;
        }

        unsafe { (self.lib.tunnel_free)(self.tunnel) };
        self.ctx.lock().unwrap().take();

        if self.is_native {
            if let Err(err) = self.lib.cleanup() {
                log::warn!("Could not clean up after the tunnel: {err}");
            }
        }
    }
}

impl Drop for LibTunnel {
    fn drop(&mut self) {
        self.close();
    }
}

fn check_response(arg: TunnelResponse) -> TunnelResponse {
    match arg {
        TunnelResponse::GetAccessToken(token) if token.contains('\0') => TunnelResponse::Error(
            TunnelError::new(TunnelErrorCode::Internal, "The access token is invalid"),
        ),
        ret => ret,
    }
}

fn complete_request(lib: &Library, tunnel: u64, request_id: u64, response: TunnelResponse) {
    let mut resp = octelium_response_t {
        result: OCTELIUM_OK,
        message: std::ptr::null(),
        tun_fd: -1,
        access_token: std::ptr::null(),
    };

    let arg;
    match check_response(response) {
        TunnelResponse::ApplyNetworkConfig => {}
        TunnelResponse::GetAccessToken(token) => {
            arg = get_cstring(token);
            resp.access_token = arg.as_ptr();
        }
        TunnelResponse::Error(err) => {
            arg = get_cstring(err.message);
            resp.result = err.code as i32;
            resp.message = arg.as_ptr();
        }
    }

    match lib.check(unsafe { (lib.tunnel_complete_request)(tunnel, request_id, &resp) }) {
        Ok(()) => {}
        Err(err) if err.code == TunnelErrorCode::NotFound => {
            log::debug!("The tunnel request {request_id} has already expired");
        }
        Err(err) => log::warn!("Could not complete the tunnel request {request_id}: {err}"),
    }
}

unsafe extern "C" fn on_event(ctx: *mut c_void, event: *const octelium_event_t) {
    let (Some(ctx), Some(ev)) = ((ctx as *const Context).as_ref(), event.as_ref()) else {
        return;
    };

    match ev.typ {
        OCTELIUM_EVENT_STATE => ctx.handler.on_status(TunnelStatus {
            state: match ev.state {
                OCTELIUM_STATE_IDLE => TunnelState::Idle,
                OCTELIUM_STATE_CONNECTING => TunnelState::Connecting,
                OCTELIUM_STATE_CONNECTED => TunnelState::Connected,
                OCTELIUM_STATE_RECONNECTING => TunnelState::Reconnecting,
                _ => TunnelState::Failed,
            },
            error: (ev.error != OCTELIUM_OK)
                .then(|| TunnelError::new(ev.error.into(), get_string(ev.message))),
            revision: ev.revision,
        }),
        OCTELIUM_EVENT_LOG => {
            let level = match ev.log_level {
                OCTELIUM_LOG_LEVEL_ERROR => log::Level::Error,
                OCTELIUM_LOG_LEVEL_WARN => log::Level::Warn,
                OCTELIUM_LOG_LEVEL_DEBUG => log::Level::Debug,
                _ => log::Level::Info,
            };
            log::log!(target: "liboctelium", level, "{}", get_string(ev.message));
        }
        OCTELIUM_EVENT_NETWORK => {
            let info = ev.network_info.as_ref().map(|itm| NetworkInfo {
                device_name: get_string(itm.device_name),
                implementation_mode: match itm.implementation_mode {
                    OCTELIUM_IMPLEMENTATION_MODE_KERNEL => ImplementationMode::Kernel,
                    OCTELIUM_IMPLEMENTATION_MODE_TUN => ImplementationMode::Tun,
                    _ => ImplementationMode::Default,
                },
                mtu: itm.mtu,
                is_dns_configured: itm.is_dns_configured != 0,
            });
            ctx.handler.on_network(info.unwrap_or_default());
        }
        _ => {}
    }
}

unsafe extern "C" fn on_request(
    ctx: *mut c_void,
    request_id: u64,
    request: *const octelium_request_t,
) {
    let (Some(ctx), Some(req)) = ((ctx as *const Context).as_ref(), request.as_ref()) else {
        return;
    };

    match (req.typ, req.network_config.as_ref()) {
        (OCTELIUM_REQUEST_APPLY_NETWORK_CONFIG, Some(cfg)) => ctx.handler.on_request(
            request_id,
            TunnelRequest::ApplyNetworkConfig(get_network_config(cfg)),
        ),
        (OCTELIUM_REQUEST_GET_ACCESS_TOKEN, _) => ctx
            .handler
            .on_request(request_id, TunnelRequest::GetAccessToken),
        (typ, _) => complete_request(
            &ctx.lib,
            ctx.tunnel.load(Ordering::Acquire),
            request_id,
            TunnelResponse::Error(TunnelError::new(
                TunnelErrorCode::Unsupported,
                format!("Unsupported request: {typ}"),
            )),
        ),
    }
}

unsafe extern "C" fn read_packets(ctx: *mut c_void) {
    if let Some(ctx) = (ctx as *const Context).as_ref() {
        ctx.handler.read_packets();
    }
}

unsafe extern "C" fn write_packets(
    ctx: *mut c_void,
    packets: *const octelium_packet_t,
    packets_len: usize,
) {
    let Some(ctx) = (ctx as *const Context).as_ref() else {
        return;
    };

    let packets: Vec<&[u8]> = get_slice(packets, packets_len)
        .iter()
        .map(|itm| get_slice(itm.data, itm.len))
        .collect();
    ctx.handler.write_packets(&packets);
}

unsafe fn get_string(arg: *const c_char) -> String {
    if arg.is_null() {
        return String::new();
    }

    CStr::from_ptr(arg).to_string_lossy().into_owned()
}

unsafe fn get_slice<'a, T>(arg: *const T, len: usize) -> &'a [T] {
    if arg.is_null() || len == 0 {
        return &[];
    }

    std::slice::from_raw_parts(arg, len)
}

unsafe fn get_strings(arg: *const *const c_char, len: usize) -> Vec<String> {
    get_slice(arg, len)
        .iter()
        .map(|itm| get_string(*itm))
        .collect()
}

unsafe fn get_prefixes(arg: *const octelium_prefix_t, len: usize) -> Vec<String> {
    get_slice(arg, len)
        .iter()
        .map(|itm| format!("{}/{}", get_string(itm.address), itm.prefix_len))
        .collect()
}

unsafe fn get_network_config(arg: &octelium_network_config_t) -> NetworkConfig {
    NetworkConfig {
        generation: arg.generation,
        addresses: get_prefixes(arg.addresses, arg.addresses_len),
        routes: get_prefixes(arg.routes, arg.routes_len),
        dns: arg.dns.as_ref().map(|itm| DnsConfig {
            servers: get_strings(itm.servers, itm.servers_len),
            search_domains: get_strings(itm.search_domains, itm.search_domains_len),
            match_domains: get_strings(itm.match_domains, itm.match_domains_len),
            match_all_domains: itm.match_all_domains != 0,
        }),
        mtu: arg.mtu,
    }
}

fn get_cstring(arg: impl Into<Vec<u8>>) -> CString {
    let mut arg: Vec<u8> = arg.into();
    arg.retain(|itm| *itm != 0);

    CString::new(arg).unwrap_or_default()
}

struct CStrings {
    ptrs: Vec<*const c_char>,
    _strs: Vec<CString>,
}

impl CStrings {
    fn new(arg: &[String]) -> Self {
        let strs: Vec<CString> = arg.iter().map(|itm| get_cstring(itm.as_str())).collect();

        Self {
            ptrs: strs.iter().map(|itm| itm.as_ptr()).collect(),
            _strs: strs,
        }
    }
}

struct CNetwork {
    v4: CString,
    v6: CString,
}

impl CNetwork {
    fn new(arg: &DualStackNetwork) -> Self {
        Self {
            v4: get_cstring(arg.v4.as_str()),
            v6: get_cstring(arg.v6.as_str()),
        }
    }

    fn get(&self) -> octelium_dual_stack_network_t {
        octelium_dual_stack_network_t {
            v4: self.v4.as_ptr(),
            v6: self.v6.as_ptr(),
        }
    }
}

struct CGateway {
    id: CString,
    hostname: CString,
    addresses: CStrings,
    cidrs: CStrings,
    _public_key: CString,
    wireguard: Option<Box<octelium_gateway_wireguard_t>>,
    quicv0: Option<Box<octelium_gateway_quicv0_t>>,
}

impl CGateway {
    fn new(arg: &Gateway) -> Self {
        let public_key = arg
            .wireguard
            .as_ref()
            .map(|itm| get_cstring(itm.public_key.as_str()))
            .unwrap_or_default();

        Self {
            id: get_cstring(arg.id.as_str()),
            hostname: get_cstring(arg.hostname.as_str()),
            addresses: CStrings::new(&arg.addresses),
            cidrs: CStrings::new(&arg.cid_rs),
            wireguard: arg.wireguard.as_ref().map(|itm| {
                Box::new(octelium_gateway_wireguard_t {
                    public_key: public_key.as_ptr(),
                    port: itm.port,
                    keepalive_seconds: itm.keep_alive_seconds,
                    use_preshared_key: u8::from(itm.use_preshared_key),
                })
            }),
            quicv0: arg.quicv0.as_ref().map(|itm| {
                Box::new(octelium_gateway_quicv0_t {
                    port: itm.port,
                    keepalive_seconds: itm.keep_alive_seconds,
                })
            }),
            _public_key: public_key,
        }
    }

    fn get(&self) -> octelium_gateway_t {
        octelium_gateway_t {
            id: self.id.as_ptr(),
            hostname: self.hostname.as_ptr(),
            addresses: self.addresses.ptrs.as_ptr(),
            addresses_len: self.addresses.ptrs.len(),
            cidrs: self.cidrs.ptrs.as_ptr(),
            cidrs_len: self.cidrs.ptrs.len(),
            wireguard: self
                .wireguard
                .as_ref()
                .map_or(std::ptr::null(), |itm| &**itm),
            quicv0: self.quicv0.as_ref().map_or(std::ptr::null(), |itm| &**itm),
        }
    }
}

fn check_config(arg: &TunnelConfig) -> std::result::Result<(), TunnelError> {
    let networks = arg.state.addresses.iter().chain(&arg.state.cidr);
    let gateways = arg.state.gateways.iter().flat_map(|itm| {
        itm.addresses
            .iter()
            .chain(&itm.cid_rs)
            .chain([&itm.id, &itm.hostname])
            .chain(itm.wireguard.as_ref().map(|itm| &itm.public_key))
    });

    let is_invalid = std::iter::once(&arg.domain)
        .chain(networks.flat_map(|itm| [&itm.v4, &itm.v6]))
        .chain(gateways)
        .chain(arg.state.dns.iter().flat_map(|itm| &itm.servers))
        .any(|itm| itm.contains('\0'));
    if is_invalid {
        return Err(TunnelError::new(
            TunnelErrorCode::InvalidArgument,
            "The tunnel configuration has an invalid string",
        ));
    }

    Ok(())
}

fn with_config<T>(arg: &TunnelConfig, f: impl FnOnce(&octelium_config_t) -> T) -> T {
    let state = &arg.state;

    let domain = get_cstring(arg.domain.as_str());
    let networks: Vec<CNetwork> = state.addresses.iter().map(CNetwork::new).collect();
    let addresses: Vec<_> = networks.iter().map(CNetwork::get).collect();
    let itms: Vec<CGateway> = state.gateways.iter().map(CGateway::new).collect();
    let gateways: Vec<_> = itms.iter().map(CGateway::get).collect();
    let dns_servers = CStrings::new(
        state
            .dns
            .as_ref()
            .map(|itm| itm.servers.as_slice())
            .unwrap_or_default(),
    );
    let cidr = CNetwork::new(&state.cidr.clone().unwrap_or_default());

    let cs = octelium_connection_state_t {
        mtu: state.mtu,
        l3_mode: state.l3_mode as u32,
        x25519_key: state.x25519_key.as_ptr(),
        x25519_key_len: state.x25519_key.len(),
        wireguard_preshared_key_root: state.wireguard_preshared_key_root.as_ptr(),
        wireguard_preshared_key_root_len: state.wireguard_preshared_key_root.len(),
        addresses: addresses.as_ptr(),
        addresses_len: addresses.len(),
        gateways: gateways.as_ptr(),
        gateways_len: gateways.len(),
        dns_servers: dns_servers.ptrs.as_ptr(),
        dns_servers_len: dns_servers.ptrs.len(),
        cidr: cidr.get(),
    };

    let prefs = octelium_preferences_t {
        tunnel_mode: match arg.tunnel_mode {
            TunnelMode::Wireguard => OCTELIUM_TUNNEL_MODE_WIREGUARD,
            TunnelMode::Quicv0 => OCTELIUM_TUNNEL_MODE_QUICV0,
        },
        implementation_mode: match arg.implementation_mode {
            ImplementationMode::Default => OCTELIUM_IMPLEMENTATION_MODE_DEFAULT,
            ImplementationMode::Kernel => OCTELIUM_IMPLEMENTATION_MODE_KERNEL,
            ImplementationMode::Tun => OCTELIUM_IMPLEMENTATION_MODE_TUN,
        },
        dns_mode: match arg.dns_mode {
            DnsMode::Default => OCTELIUM_DNS_MODE_DEFAULT,
            DnsMode::Disabled => OCTELIUM_DNS_MODE_DISABLED,
            DnsMode::Full => OCTELIUM_DNS_MODE_FULL,
        },
        mtu: arg.mtu,
        keepalive_seconds: 0,
    };

    f(&octelium_config_t {
        domain: domain.as_ptr(),
        state: &cs,
        preferences: &prefs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::userv1::{gateway, ConnectionState, Dns};

    #[test]
    fn test_check_abi_version() {
        assert!(check_abi_version(OCTELIUM_ABI_VERSION).is_ok());
        assert!(check_abi_version(OCTELIUM_ABI_VERSION + 1).is_ok());
        assert!(check_abi_version((OCTELIUM_ABI_VERSION_MAJOR + 1) << 16).is_err());
        assert!(check_abi_version((OCTELIUM_ABI_VERSION_MAJOR - 1) << 16).is_err());
    }

    #[test]
    fn test_is_ipv6_enabled() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_ipv6_enabled(&dir.path().join("net")));
        assert!(!is_ipv6_enabled(dir.path()));

        let path = dir.path().join("ipv6/conf/default");
        std::fs::create_dir_all(&path).unwrap();
        assert!(is_ipv6_enabled(dir.path()));

        for (val, expected) in [("0\n", true), ("1\n", false)] {
            std::fs::write(path.join("disable_ipv6"), val).unwrap();
            assert_eq!(is_ipv6_enabled(dir.path()), expected);
        }
    }

    #[test]
    fn test_get_cstring() {
        assert_eq!(get_cstring("a\0b").to_str().unwrap(), "ab");
        assert_eq!(get_cstring("").to_str().unwrap(), "");
    }

    #[test]
    fn test_check_response() {
        let ret = check_response(TunnelResponse::GetAccessToken("a\0b".to_string()));
        assert!(matches!(
            ret,
            TunnelResponse::Error(err) if err.code == TunnelErrorCode::Internal
        ));

        for arg in [
            TunnelResponse::GetAccessToken("token".to_string()),
            TunnelResponse::ApplyNetworkConfig,
        ] {
            assert_eq!(check_response(arg.clone()), arg);
        }
    }

    fn get_config() -> TunnelConfig {
        TunnelConfig {
            domain: "example.com".to_string(),
            state: ConnectionState {
                mtu: 1280,
                l3_mode: 2,
                x25519_key: vec![1; 32],
                addresses: vec![DualStackNetwork {
                    v4: "10.0.0.1/32".to_string(),
                    v6: String::new(),
                }],
                gateways: vec![Gateway {
                    id: "gw".to_string(),
                    addresses: vec!["1.2.3.4".to_string(), "5.6.7.8".to_string()],
                    cid_rs: vec!["10.1.0.0/16".to_string()],
                    hostname: "gw.example.com".to_string(),
                    wireguard: Some(gateway::WireGuard {
                        port: 53820,
                        public_key: "key".to_string(),
                        keep_alive_seconds: 25,
                        use_preshared_key: true,
                    }),
                    quicv0: None,
                }],
                dns: Some(Dns {
                    servers: vec!["10.1.0.53".to_string()],
                }),
                ..Default::default()
            },
            tunnel_mode: TunnelMode::Quicv0,
            implementation_mode: ImplementationMode::Kernel,
            dns_mode: DnsMode::Full,
            mtu: 1300,
        }
    }

    #[test]
    fn test_check_config() {
        assert!(check_config(&get_config()).is_ok());

        let updates: [fn(&mut TunnelConfig); 7] = [
            |cfg| cfg.domain.push('\0'),
            |cfg| cfg.state.addresses[0].v6.push('\0'),
            |cfg| {
                cfg.state.cidr = Some(DualStackNetwork {
                    v4: "\0".to_string(),
                    v6: String::new(),
                })
            },
            |cfg| cfg.state.gateways[0].addresses[1].push('\0'),
            |cfg| cfg.state.gateways[0].hostname.push('\0'),
            |cfg| {
                let gw = &mut cfg.state.gateways[0];
                gw.wireguard.as_mut().unwrap().public_key.push('\0');
            },
            |cfg| cfg.state.dns.as_mut().unwrap().servers[0].push('\0'),
        ];
        for update in updates {
            let mut cfg = get_config();
            update(&mut cfg);
            assert_eq!(
                check_config(&cfg).unwrap_err().code,
                TunnelErrorCode::InvalidArgument
            );
        }
    }

    #[test]
    fn test_with_config() {
        with_config(&get_config(), |cfg| unsafe {
            assert_eq!(get_string(cfg.domain), "example.com");

            let prefs = &*cfg.preferences;
            assert_eq!(prefs.tunnel_mode, OCTELIUM_TUNNEL_MODE_QUICV0);
            assert_eq!(
                prefs.implementation_mode,
                OCTELIUM_IMPLEMENTATION_MODE_KERNEL
            );
            assert_eq!(prefs.dns_mode, OCTELIUM_DNS_MODE_FULL);
            assert_eq!(prefs.mtu, 1300);

            let cs = &*cfg.state;
            assert_eq!(cs.mtu, 1280);
            assert_eq!(cs.l3_mode, OCTELIUM_L3_MODE_V6);
            assert_eq!(get_slice(cs.x25519_key, cs.x25519_key_len), [1; 32]);
            assert_eq!(cs.wireguard_preshared_key_root_len, 0);
            assert_eq!(
                get_strings(cs.dns_servers, cs.dns_servers_len),
                ["10.1.0.53"]
            );

            let addresses = get_slice(cs.addresses, cs.addresses_len);
            assert_eq!(addresses.len(), 1);
            assert_eq!(get_string(addresses[0].v4), "10.0.0.1/32");
            assert_eq!(get_string(addresses[0].v6), "");

            let gws = get_slice(cs.gateways, cs.gateways_len);
            assert_eq!(gws.len(), 1);
            assert_eq!(get_string(gws[0].id), "gw");
            assert_eq!(get_string(gws[0].hostname), "gw.example.com");
            assert_eq!(
                get_strings(gws[0].addresses, gws[0].addresses_len),
                ["1.2.3.4", "5.6.7.8"]
            );
            assert_eq!(get_strings(gws[0].cidrs, gws[0].cidrs_len), ["10.1.0.0/16"]);
            assert!(gws[0].quicv0.is_null());

            let wg = &*gws[0].wireguard;
            assert_eq!(get_string(wg.public_key), "key");
            assert_eq!(wg.port, 53820);
            assert_eq!(wg.keepalive_seconds, 25);
            assert_eq!(wg.use_preshared_key, 1);
        });
    }

    #[test]
    fn test_get_device_name() {
        let ret = get_device_name("example.com");
        assert_eq!(ret.is_none(), cfg!(target_os = "macos"));

        if let Some(ret) = ret {
            assert_eq!(ret.len(), "octelium-".len() + 6);
            assert!(crate::network::is_tunnel(&ret));
            assert_ne!(get_device_name("example.org"), Some(ret));
        }
    }

    #[test]
    fn test_open_missing_library() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Library::open(&dir.path().join(LIBRARY_NAME)).is_err());
        assert_eq!(get_library_path(&dir.path().join("exe")), None);

        std::fs::write(dir.path().join(LIBRARY_NAME), b"").unwrap();
        assert_eq!(
            get_library_path(&dir.path().join("exe")),
            Some(dir.path().join(LIBRARY_NAME))
        );
        assert!(Library::open(&dir.path().join(LIBRARY_NAME)).is_err());
    }
}

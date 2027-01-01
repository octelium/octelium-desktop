use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::rc::Rc;

use block2::{Block, RcBlock};
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use tokio::sync::mpsc;

use crate::network::{NetworkPath, NetworkWatcher};

const PATH_STATUS_SATISFIED: c_int = 1;
const INTERFACE_TYPE_WIFI: c_int = 1;
const INTERFACE_TYPE_CELLULAR: c_int = 2;
const INTERFACE_TYPE_WIRED: c_int = 3;

type NwObject = *mut c_void;

#[link(name = "Network", kind = "framework")]
extern "C" {
    fn nw_path_monitor_create() -> NwObject;
    fn nw_path_monitor_set_queue(monitor: NwObject, queue: &DispatchQueue);
    fn nw_path_monitor_set_update_handler(monitor: NwObject, handler: &Block<dyn Fn(NwObject)>);
    fn nw_path_monitor_start(monitor: NwObject);
    fn nw_path_monitor_cancel(monitor: NwObject);
    fn nw_path_get_status(path: NwObject) -> c_int;
    fn nw_path_has_ipv4(path: NwObject) -> bool;
    fn nw_path_has_ipv6(path: NwObject) -> bool;
    fn nw_path_enumerate_interfaces(path: NwObject, block: &Block<dyn Fn(NwObject) -> u8>);
    fn nw_path_enumerate_gateways(path: NwObject, block: &Block<dyn Fn(NwObject) -> u8>);
    fn nw_interface_get_name(interface: NwObject) -> *const c_char;
    fn nw_interface_get_type(interface: NwObject) -> c_int;
    fn nw_endpoint_copy_address_string(endpoint: NwObject) -> *mut c_char;
    fn nw_release(obj: NwObject);
    fn free(ptr: *mut c_void);
}

pub struct PathMonitor {
    monitor: NwObject,
}

unsafe impl Send for PathMonitor {}
unsafe impl Sync for PathMonitor {}

impl PathMonitor {
    pub fn new(on_change: impl Fn(NetworkPath) + Send + 'static) -> Self {
        let queue = DispatchQueue::new("com.octelium.client.path", DispatchQueueAttr::SERIAL);
        let handler = RcBlock::new(move |path: NwObject| {
            on_change(unsafe { get_network_path(path) });
        });

        let monitor = unsafe {
            let ret = nw_path_monitor_create();
            nw_path_monitor_set_queue(ret, &queue);
            nw_path_monitor_set_update_handler(ret, &handler);
            nw_path_monitor_start(ret);
            ret
        };

        Self { monitor }
    }
}

impl Drop for PathMonitor {
    fn drop(&mut self) {
        unsafe {
            nw_path_monitor_cancel(self.monitor);
            nw_release(self.monitor);
        }
    }
}

unsafe fn get_network_path(path: NwObject) -> NetworkPath {
    let interfaces: Rc<RefCell<Vec<(String, bool)>>> = Rc::default();
    let gateways: Rc<RefCell<Vec<String>>> = Rc::default();

    let ret = interfaces.clone();
    let on_interface = RcBlock::new(move |itm: NwObject| {
        let name = CStr::from_ptr(nw_interface_get_name(itm))
            .to_string_lossy()
            .into_owned();
        let is_physical = matches!(
            nw_interface_get_type(itm),
            INTERFACE_TYPE_WIFI | INTERFACE_TYPE_CELLULAR | INTERFACE_TYPE_WIRED
        );
        ret.borrow_mut().push((name, is_physical));
        1
    });
    nw_path_enumerate_interfaces(path, &on_interface);

    let ret = gateways.clone();
    let on_gateway = RcBlock::new(move |itm: NwObject| {
        let address = nw_endpoint_copy_address_string(itm);
        if !address.is_null() {
            ret.borrow_mut()
                .push(CStr::from_ptr(address).to_string_lossy().into_owned());
            free(address.cast());
        }
        1
    });
    nw_path_enumerate_gateways(path, &on_gateway);

    let interfaces = interfaces.take();
    let interface_name = interfaces
        .iter()
        .find(|itm| itm.1)
        .or(interfaces.first())
        .map(|itm| itm.0.clone())
        .unwrap_or_default();

    NetworkPath {
        is_satisfied: nw_path_get_status(path) == PATH_STATUS_SATISFIED,
        interface_name,
        gateways: gateways.take(),
        addresses: Vec::new(),
        has_ipv4: nw_path_has_ipv4(path),
        has_ipv6: nw_path_has_ipv6(path),
    }
}

pub async fn run_network_monitor(watcher: &NetworkWatcher) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _monitor = PathMonitor::new(move |path| {
        let _ = tx.send(path);
    });

    while let Some(path) = rx.recv().await {
        watcher.set(path.into());
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::network::NetworkState;

    #[tokio::test]
    async fn test_path_monitor() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let monitor = PathMonitor::new(move |path| {
            let _ = tx.send(path);
        });

        let path = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            NetworkState::from(path.clone()).is_available,
            path.is_satisfied && (path.has_ipv4 || path.has_ipv6)
        );
        if path.is_satisfied {
            assert!(!path.interface_name.is_empty());
        }

        drop(monitor);
        tokio::time::timeout(Duration::from_secs(10), async {
            while rx.recv().await.is_some() {}
        })
        .await
        .unwrap();
    }
}

use std::ffi::{c_char, c_int, CString};

use block2::{Block, RcBlock};
use dispatch2::DispatchQueue;

const NOTIFY_STATUS_OK: u32 = 0;

extern "C" {
    fn notify_post(name: *const c_char) -> u32;
    fn notify_register_dispatch(
        name: *const c_char,
        out_token: *mut c_int,
        queue: &DispatchQueue,
        handler: &Block<dyn Fn(c_int)>,
    ) -> u32;
    fn notify_cancel(token: c_int) -> u32;
}

pub fn post(name: &str) {
    let Ok(name) = CString::new(name) else {
        return;
    };

    unsafe { notify_post(name.as_ptr()) };
}

pub struct Observer {
    token: c_int,
}

impl Observer {
    pub fn new(name: &str, on_notify: impl Fn() + Send + 'static) -> Option<Self> {
        let name = CString::new(name).ok()?;
        let handler = RcBlock::new(move |_: c_int| on_notify());
        let mut token = 0;

        let ret = unsafe {
            notify_register_dispatch(name.as_ptr(), &mut token, DispatchQueue::main(), &handler)
        };
        if ret != NOTIFY_STATUS_OK {
            log::warn!("Could not observe the tunnel notifications: {ret}");
            return None;
        }

        Some(Self { token })
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        unsafe { notify_cancel(self.token) };
    }
}

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSWindow};
use objc2_authentication_services::{
    ASPresentationAnchor, ASWebAuthenticationPresentationContextProviding,
    ASWebAuthenticationSession, ASWebAuthenticationSessionErrorCode,
    ASWebAuthenticationSessionErrorDomain,
};
use objc2_foundation::{NSError, NSString, NSURL};
use octelium_client::auth::{is_login_url_allowed, APP_CALLBACK_SCHEME};
use octelium_client::error::{Error, Result};
use tokio::sync::oneshot;

use crate::get_error_message;

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "OcteliumPresentationContext"]
    struct PresentationContext;

    unsafe impl NSObjectProtocol for PresentationContext {}

    unsafe impl ASWebAuthenticationPresentationContextProviding for PresentationContext {
        #[unsafe(method_id(presentationAnchorForWebAuthenticationSession:))]
        fn get_anchor(&self, _: &ASWebAuthenticationSession) -> Retained<ASPresentationAnchor> {
            let app = NSApplication::sharedApplication(self.mtm());

            app.keyWindow()
                .or_else(|| app.mainWindow())
                .or_else(|| app.windows().firstObject())
                .unwrap_or_else(|| unsafe { NSWindow::new(self.mtm()) })
                .into_super()
                .into_super()
        }
    }
);

type Reply = Rc<Cell<Option<oneshot::Sender<Result<Option<String>>>>>>;

struct Session {
    operation_id: String,
    session: Retained<ASWebAuthenticationSession>,
    reply: Reply,
    _context: Retained<PresentationContext>,
}

impl Session {
    fn cancel(self, ret: Result<Option<String>>) {
        reply(&self.reply, ret);
        unsafe { self.session.cancel() };
    }
}

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

pub async fn open_login_url(operation_id: &str, url: &str) -> Result<Option<String>> {
    if !is_login_url_allowed(url) {
        return Err(Error::invalid_argument("The login URL is invalid"));
    }

    let (tx, rx) = oneshot::channel();
    let operation_id = operation_id.to_string();
    let url = url.to_string();
    DispatchQueue::main().exec_async({
        let operation_id = operation_id.clone();
        move || start(&operation_id, &url, tx)
    });

    let ret = rx.await.map_err(|_| Error::Canceled)?;
    if !matches!(ret, Ok(None)) {
        cancel_login(&operation_id);
    }

    ret
}

pub fn cancel_login(operation_id: &str) {
    let operation_id = operation_id.to_string();
    DispatchQueue::main().exec_async(move || {
        let itm =
            SESSION.with_borrow_mut(|itm| itm.take_if(|itm| itm.operation_id == operation_id));
        if let Some(itm) = itm {
            itm.cancel(Ok(None));
        }
    });
}

fn get_displaced_reply(cur: &str, next: &str) -> Result<Option<String>> {
    if cur == next {
        return Ok(None);
    }

    Err(Error::Canceled)
}

fn reply(arg: &Reply, ret: Result<Option<String>>) {
    if let Some(tx) = arg.take() {
        let _ = tx.send(ret);
    }
}

fn start(operation_id: &str, url: &str, tx: oneshot::Sender<Result<Option<String>>>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };

    if let Some(itm) = SESSION.take() {
        let ret = get_displaced_reply(&itm.operation_id, operation_id);
        itm.cancel(ret);
    }

    let tx: Reply = Rc::new(Cell::new(Some(tx)));
    let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) else {
        reply(
            &tx,
            Err(Error::invalid_argument("The login URL is invalid")),
        );
        return;
    };

    let handler_tx = tx.clone();
    let handler = RcBlock::new(move |url: *mut NSURL, err: *mut NSError| {
        let ret = match unsafe { url.as_ref() }.and_then(|itm| itm.absoluteString()) {
            Some(url) => Ok(Some(url.to_string())),
            None => Err(unsafe { err.as_ref() }.map_or(Error::Canceled, get_session_error)),
        };
        reply(&handler_tx, ret);
    });

    unsafe {
        let context: Retained<PresentationContext> =
            msg_send![PresentationContext::alloc(mtm), init];

        #[allow(deprecated)]
        let session = ASWebAuthenticationSession::initWithURL_callbackURLScheme_completionHandler(
            ASWebAuthenticationSession::alloc(),
            &url,
            Some(&NSString::from_str(APP_CALLBACK_SCHEME)),
            RcBlock::as_ptr(&handler),
        );
        session.setPresentationContextProvider(Some(ProtocolObject::from_ref(&*context)));

        if !session.start() {
            reply(&tx, Err(Error::internal("Could not open the browser")));
            return;
        }

        SESSION.set(Some(Session {
            operation_id: operation_id.to_string(),
            session,
            reply: tx,
            _context: context,
        }));
    }
}

fn get_session_error(err: &NSError) -> Error {
    if *err.domain() == *unsafe { ASWebAuthenticationSessionErrorDomain }
        && err.code() == ASWebAuthenticationSessionErrorCode::CanceledLogin.0
    {
        return Error::Canceled;
    }

    Error::internal(format!(
        "Could not open the browser: {}",
        get_error_message(err)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_displaced_reply() {
        assert_eq!(get_displaced_reply("1", "1"), Ok(None));
        assert_eq!(get_displaced_reply("1", "2"), Err(Error::Canceled));
    }

    #[test]
    fn test_get_session_error() {
        for (code, expected) in [
            (ASWebAuthenticationSessionErrorCode::CanceledLogin, true),
            (
                ASWebAuthenticationSessionErrorCode::PresentationContextInvalid,
                false,
            ),
        ] {
            let err = unsafe {
                NSError::initWithDomain_code_userInfo(
                    NSError::alloc(),
                    ASWebAuthenticationSessionErrorDomain,
                    code.0,
                    None,
                )
            };
            assert_eq!(get_session_error(&err) == Error::Canceled, expected);
        }
    }
}

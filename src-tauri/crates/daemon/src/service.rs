use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{
    self, ServiceControlHandlerResult, ServiceStatusHandle,
};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::Foundation::ERROR_FAILED_SERVICE_CONTROLLER_CONNECT;

use crate::args::Args;
use crate::log_file::LogFile;
use crate::run::{init_logger, run as run_daemon};

const SERVICE_NAME: &str = "OcteliumDaemon";
const START_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_WAIT_HINT: Duration = Duration::from_secs(15);
const STOP_CHECK_INTERVAL: Duration = Duration::from_secs(5);

const LOG_FILE_NAME: &str = "daemon.log";
const MAX_LOG_FILE_LEN: u64 = 4 * 1024 * 1024;

static ARGS: Mutex<Option<Args>> = Mutex::new(None);

define_windows_service!(ffi_service_main, service_main);

pub fn run(args: Args) -> windows_service::Result<Option<Args>> {
    *ARGS.lock().unwrap() = Some(args);

    match service_dispatcher::start(SERVICE_NAME, ffi_service_main) {
        Ok(()) => Ok(None),
        Err(windows_service::Error::Winapi(err))
            if err.raw_os_error() == Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT as i32) =>
        {
            Ok(ARGS.lock().unwrap().take())
        }
        Err(err) => Err(err),
    }
}

fn service_main(_: Vec<OsString>) {
    let Some(args) = ARGS.lock().unwrap().take() else {
        return;
    };

    let cancel = CancellationToken::new();
    let status = Status::register(cancel.clone());

    let log_file = open_log_file(&args.get_state_dir());
    let log_err = log_file.as_ref().err().map(|err| err.to_string());
    init_logger(args.is_debug, log_file.ok().map(|itm| Box::new(itm) as _));
    if let Some(err) = log_err {
        log::warn!("Could not open the log file: {err}");
    }

    match status {
        Ok(status) => run_service(args, cancel, status),
        Err(err) => log::error!("Could not run the daemon service: {err}"),
    }
}

fn run_service(args: Args, cancel: CancellationToken, status: Arc<Status>) {
    let ready = {
        let status = status.clone();
        move || status.set(ServiceState::Running, ServiceExitCode::NO_ERROR)
    };

    let exit_code = match run_daemon(args, cancel, ready) {
        Ok(()) => ServiceExitCode::NO_ERROR,
        Err(err) => {
            log::error!("Could not run the daemon: {err}");
            ServiceExitCode::ServiceSpecific(1)
        }
    };

    status.set(ServiceState::Stopped, exit_code);
}

struct Status {
    handle: Mutex<Option<ServiceStatusHandle>>,
    current: Mutex<(ServiceState, u32)>,
}

impl Status {
    fn register(cancel: CancellationToken) -> windows_service::Result<Arc<Self>> {
        let ret = Arc::new(Self {
            handle: Mutex::new(None),
            current: Mutex::new((ServiceState::StartPending, 1)),
        });

        let handler = {
            let status = ret.clone();

            move |control| match control {
                ServiceControl::Stop | ServiceControl::Shutdown => {
                    status.set(ServiceState::StopPending, ServiceExitCode::NO_ERROR);
                    status.clone().watch_stop();
                    cancel.cancel();
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            }
        };

        let handle = service_control_handler::register(SERVICE_NAME, handler)?;
        handle.set_service_status(get_status(
            ServiceState::StartPending,
            ServiceExitCode::NO_ERROR,
            1,
        ))?;
        *ret.handle.lock().unwrap() = Some(handle);

        Ok(ret)
    }

    fn set(&self, state: ServiceState, exit_code: ServiceExitCode) {
        let mut current = self.current.lock().unwrap();
        let Some(next) = get_next(*current, state) else {
            return;
        };
        *current = next;

        let Some(handle) = *self.handle.lock().unwrap() else {
            return;
        };
        if let Err(err) = handle.set_service_status(get_status(next.0, exit_code, next.1)) {
            log::warn!("Could not set the status of the service: {err}");
        }
    }

    fn watch_stop(self: Arc<Self>) {
        let deadline = Instant::now() + STOP_TIMEOUT;

        let ret = std::thread::Builder::new()
            .name("service-stop".to_string())
            .spawn(move || {
                while Instant::now() < deadline {
                    std::thread::sleep(STOP_CHECK_INTERVAL);
                    self.set(ServiceState::StopPending, ServiceExitCode::NO_ERROR);
                }
            });
        if let Err(err) = ret {
            log::warn!("Could not watch the service while it stops: {err}");
        }
    }
}

fn get_next(
    (state, checkpoint): (ServiceState, u32),
    next: ServiceState,
) -> Option<(ServiceState, u32)> {
    match (state, next) {
        (ServiceState::Stopped, _) | (ServiceState::StopPending, ServiceState::Running) => None,
        (_, ServiceState::StopPending) if state == next => Some((next, checkpoint + 1)),
        (_, ServiceState::StartPending | ServiceState::StopPending) => Some((next, 1)),
        _ => Some((next, 0)),
    }
}

fn get_status(state: ServiceState, exit_code: ServiceExitCode, checkpoint: u32) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
        } else {
            ServiceControlAccept::empty()
        },
        exit_code,
        checkpoint,
        wait_hint: match state {
            ServiceState::StartPending => START_TIMEOUT,
            ServiceState::StopPending => STOP_WAIT_HINT,
            _ => Duration::ZERO,
        },
        process_id: None,
    }
}

fn open_log_file(state_dir: &Path) -> std::io::Result<LogFile> {
    octelium_daemon::create_private_dir(state_dir)?;

    LogFile::open(state_dir.join(LOG_FILE_NAME), MAX_LOG_FILE_LEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_open_log_file() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let path = state_dir.join(LOG_FILE_NAME);

        open_log_file(&state_dir).unwrap().write_all(b"1").unwrap();
        open_log_file(&state_dir).unwrap().write_all(b"2").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"12");

        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_LOG_FILE_LEN)
            .unwrap();
        open_log_file(&state_dir).unwrap().write_all(b"3").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"3");
        assert!(state_dir.join("daemon.log.old").exists());
    }

    #[test]
    fn test_get_status() {
        let ret = get_status(ServiceState::StartPending, ServiceExitCode::NO_ERROR, 1);
        assert!(ret.controls_accepted.is_empty());
        assert_eq!((ret.checkpoint, ret.wait_hint), (1, START_TIMEOUT));

        let ret = get_status(ServiceState::Running, ServiceExitCode::NO_ERROR, 0);
        assert!(ret.controls_accepted.contains(ServiceControlAccept::STOP));
        assert_eq!(ret.wait_hint, Duration::ZERO);

        let ret = get_status(ServiceState::StopPending, ServiceExitCode::NO_ERROR, 2);
        assert!(ret.controls_accepted.is_empty());
        assert_eq!((ret.checkpoint, ret.wait_hint), (2, STOP_WAIT_HINT));
    }

    #[test]
    fn test_get_next() {
        use ServiceState::{Running, StartPending, StopPending, Stopped};

        for (current, next, expected) in [
            ((StartPending, 1), Running, Some((Running, 0))),
            ((StartPending, 1), Stopped, Some((Stopped, 0))),
            ((Running, 0), StopPending, Some((StopPending, 1))),
            ((StopPending, 1), StopPending, Some((StopPending, 2))),
            ((StopPending, 2), Running, None),
            ((StopPending, 2), Stopped, Some((Stopped, 0))),
            ((Stopped, 0), StopPending, None),
            ((Stopped, 0), Running, None),
        ] {
            assert_eq!(get_next(current, next), expected, "{current:?} {next:?}");
        }
    }
}

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::Foundation::ERROR_FAILED_SERVICE_CONTROLLER_CONNECT;

use crate::args::Args;
use crate::run::{init_logger, run as run_daemon};

const SERVICE_NAME: &str = "OcteliumDaemon";
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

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

    let log_file = open_log_file(&args.get_state_dir());
    let log_err = log_file.as_ref().err().map(|err| err.to_string());
    init_logger(args.is_debug, log_file.ok());
    if let Some(err) = log_err {
        log::warn!("Could not open the log file: {err}");
    }

    if let Err(err) = run_service(args) {
        log::error!("Could not run the daemon service: {err}");
    }
}

fn run_service(args: Args) -> windows_service::Result<()> {
    let cancel = CancellationToken::new();
    let status = Arc::new(OnceLock::new());

    let handler = {
        let cancel = cancel.clone();
        let status = status.clone();

        move |control| match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                if let Some(status) = status.get() {
                    set_status(status, ServiceState::StopPending, ServiceExitCode::NO_ERROR);
                }
                cancel.cancel();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };

    let handle = service_control_handler::register(SERVICE_NAME, handler)?;
    handle.set_service_status(get_status(ServiceState::Running, ServiceExitCode::NO_ERROR))?;
    let _ = status.set(handle);

    let exit_code = match run_daemon(args, cancel) {
        Ok(()) => ServiceExitCode::NO_ERROR,
        Err(err) => {
            log::error!("Could not run the daemon: {err}");
            ServiceExitCode::ServiceSpecific(1)
        }
    };

    handle.set_service_status(get_status(ServiceState::Stopped, exit_code))
}

fn set_status(
    handle: &service_control_handler::ServiceStatusHandle,
    state: ServiceState,
    exit_code: ServiceExitCode,
) {
    if let Err(err) = handle.set_service_status(get_status(state, exit_code)) {
        log::warn!("Could not set the status of the service: {err}");
    }
}

fn get_status(state: ServiceState, exit_code: ServiceExitCode) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
        } else {
            ServiceControlAccept::empty()
        },
        exit_code,
        checkpoint: 0,
        wait_hint: if state == ServiceState::StopPending {
            STOP_TIMEOUT
        } else {
            Duration::ZERO
        },
        process_id: None,
    }
}

fn open_log_file(state_dir: &Path) -> std::io::Result<File> {
    octelium_daemon::create_private_dir(state_dir)?;

    let path = state_dir.join(LOG_FILE_NAME);
    if std::fs::metadata(&path).is_ok_and(|itm| itm.len() > MAX_LOG_FILE_LEN) {
        std::fs::rename(&path, path.with_extension("log.old"))?;
    }

    OpenOptions::new().create(true).append(true).open(path)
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

        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_LOG_FILE_LEN + 1)
            .unwrap();
        open_log_file(&state_dir).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        assert!(state_dir.join("daemon.log.old").exists());
    }

    #[test]
    fn test_get_status() {
        let ret = get_status(ServiceState::Running, ServiceExitCode::NO_ERROR);
        assert!(ret.controls_accepted.contains(ServiceControlAccept::STOP));

        let ret = get_status(ServiceState::StopPending, ServiceExitCode::NO_ERROR);
        assert!(ret.controls_accepted.is_empty());
        assert_eq!(ret.wait_hint, STOP_TIMEOUT);
    }
}

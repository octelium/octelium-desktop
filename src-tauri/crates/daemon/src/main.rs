#[cfg(any(unix, windows))]
mod args;
#[cfg(any(windows, test))]
mod log_file;
#[cfg(any(unix, windows))]
mod run;
#[cfg(windows)]
mod service;

#[cfg(any(unix, windows))]
const VERSION: &str = match option_env!("OCTELIUM_DESKTOP_VERSION") {
    Some(ret) => ret,
    None => env!("CARGO_PKG_VERSION"),
};

#[cfg(any(unix, windows))]
fn main() -> std::process::ExitCode {
    use std::process::ExitCode;

    use args::Command;

    let args = match args::parse(std::env::args().skip(1)) {
        Ok(Command::Daemon(ret)) => ret,
        Ok(Command::Version) => {
            println!("{VERSION}");
            return ExitCode::SUCCESS;
        }
        Ok(Command::Help) => {
            println!("{}", args::USAGE);
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("{err}\n\n{}", args::USAGE);
            return ExitCode::from(2);
        }
    };

    #[cfg(windows)]
    let args = match service::run(args) {
        Ok(None) => return ExitCode::SUCCESS,
        Ok(Some(ret)) => ret,
        Err(err) => {
            eprintln!("Could not run the daemon service: {err}");
            return ExitCode::FAILURE;
        }
    };

    run::init_logger(args.is_debug, None);

    if let Err(err) = run::run(args, Default::default(), || {}) {
        log::error!("Could not run the daemon: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

#[cfg(not(any(unix, windows)))]
fn main() {
    eprintln!("The Octelium desktop daemon is not supported by this platform");
    std::process::exit(1);
}

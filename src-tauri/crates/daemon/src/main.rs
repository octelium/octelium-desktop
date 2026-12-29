#[cfg(unix)]
mod args;

#[cfg(unix)]
const VERSION: &str = match option_env!("OCTELIUM_DESKTOP_VERSION") {
    Some(ret) => ret,
    None => env!("CARGO_PKG_VERSION"),
};

#[cfg(unix)]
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

    env_logger::Builder::new()
        .filter_level(if args.is_debug {
            log::LevelFilter::Debug
        } else {
            log::LevelFilter::Info
        })
        .filter_module("h2", log::LevelFilter::Warn)
        .filter_module("hyper", log::LevelFilter::Warn)
        .filter_module("tower", log::LevelFilter::Warn)
        .init();

    if let Err(err) = run(args) {
        log::error!("Could not run the daemon: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

#[cfg(unix)]
fn run(args: args::Args) -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;

    use octelium_client::cluster::get_channel_factory;
    use octelium_client::liboctelium::{get_library_path, LibOctelium, Library, Platform};
    use tokio::signal::unix::{signal, SignalKind};
    use tokio_util::sync::CancellationToken;

    let lib_path = match args.lib {
        Some(ret) => ret,
        None => get_library_path(&std::env::current_exe()?.canonicalize()?)
            .ok_or("Could not find liboctelium")?,
    };
    let lib = Library::open(&lib_path)?;
    log::info!("Using liboctelium {}", lib.version());

    let opts = octelium_daemon::Opts {
        listen_address: args
            .listen
            .unwrap_or_else(octelium_daemon::get_default_address),
        state_dir: args
            .state_dir
            .unwrap_or_else(octelium_daemon::get_default_state_dir),
        owner_id: args.owner,
        owner_policy: args.owner_policy,
        version: VERSION.to_string(),
        channels: get_channel_factory(format!("octelium-desktop-daemon/{VERSION}")),
        tunnels: Arc::new(LibOctelium {
            lib,
            platform: Platform::Native,
        }),
    };

    let runtime = tokio::runtime::Runtime::new()?;

    runtime.block_on(async move {
        let mut sigint = signal(SignalKind::interrupt())?;
        let mut sigterm = signal(SignalKind::terminate())?;

        let cancel = CancellationToken::new();
        let guard = cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = sigint.recv() => {}
                _ = sigterm.recv() => {}
            }
            guard.cancel();
        });

        octelium_daemon::run(opts, cancel).await?;

        Ok(())
    })
}

#[cfg(not(unix))]
fn main() {
    eprintln!("The Octelium desktop daemon is not supported by this platform");
    std::process::exit(1);
}

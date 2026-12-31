use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;

use octelium_client::cluster::get_channel_factory;
use octelium_client::liboctelium::{get_library_path, LibOctelium, Library, Platform};
use octelium_daemon::Opts;
use tokio_util::sync::CancellationToken;

use crate::args::Args;
use crate::VERSION;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn init_logger(is_debug: bool, file: Option<File>) {
    let mut ret = env_logger::Builder::new();
    if let Some(file) = file {
        ret.target(env_logger::Target::Pipe(Box::new(file)));
    }

    ret.filter_level(if is_debug {
        log::LevelFilter::Debug
    } else {
        log::LevelFilter::Info
    })
    .filter_module("h2", log::LevelFilter::Warn)
    .filter_module("hyper", log::LevelFilter::Warn)
    .filter_module("tower", log::LevelFilter::Warn)
    .init();
}

pub fn run(args: Args, cancel: CancellationToken) -> Result<()> {
    let state_dir = args.get_state_dir();

    let lib_path = match args.lib {
        Some(ret) => ret,
        None => get_library_path(&get_executable_path()?).ok_or("Could not find liboctelium")?,
    };
    let lib = Library::open(&lib_path)?;
    log::info!("Using liboctelium {}", lib.version());

    if let Err(err) = lib.cleanup() {
        log::warn!("Could not clean up after the previous daemon: {err}");
    }

    let opts = Opts {
        listen_address: args
            .listen
            .unwrap_or_else(octelium_daemon::get_default_address),
        state_dir,
        owner: args.owner,
        owner_policy: args.owner_policy,
        version: VERSION.to_string(),
        channels: get_channel_factory(format!("octelium-desktop-daemon/{VERSION}")),
        tunnels: Arc::new(LibOctelium {
            lib,
            platform: Platform::Native,
        }),
    };

    tokio::runtime::Runtime::new()?.block_on(async move {
        let guard = cancel.clone();
        let mut signals = Signals::new()?;
        tokio::spawn(async move {
            signals.recv().await;
            guard.cancel();
        });

        octelium_daemon::run(opts, cancel).await?;

        Ok(())
    })
}

fn get_executable_path() -> std::io::Result<PathBuf> {
    let ret = std::env::current_exe()?;
    if cfg!(windows) {
        return Ok(ret);
    }

    ret.canonicalize()
}

#[cfg(unix)]
struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};

        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }
}

#[cfg(windows)]
struct Signals {
    ctrl_c: tokio::signal::windows::CtrlC,
    ctrl_break: tokio::signal::windows::CtrlBreak,
    ctrl_close: tokio::signal::windows::CtrlClose,
}

#[cfg(windows)]
impl Signals {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};

        Ok(Self {
            ctrl_c: ctrl_c()?,
            ctrl_break: ctrl_break()?,
            ctrl_close: ctrl_close()?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.ctrl_c.recv() => {}
            _ = self.ctrl_break.recv() => {}
            _ = self.ctrl_close.recv() => {}
        }
    }
}

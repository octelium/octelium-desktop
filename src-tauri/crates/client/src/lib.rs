#[rustfmt::skip]
#[allow(clippy::all)]
mod pb;

pub mod auth;
mod authenticator;
pub mod client;
pub mod cluster;
pub mod connector;
pub mod db;
pub mod device;
mod domain;
pub mod error;
pub mod job;
pub mod liboctelium;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod network;
mod operation;
pub mod options;
pub mod policy;
mod resolver;
pub mod secret;
pub mod service;
pub mod session;
pub mod spec;
pub mod tunnel;
pub mod vpn;
#[cfg(windows)]
pub mod windows;

pub use client::{Client, ClientOpts};
pub use error::Error;

pub mod api {
    pub use crate::pb::octelium::api::client::config::v1 as configv1;
    pub use crate::pb::octelium::api::client::daemon::v1 as daemonv1;
    pub use crate::pb::octelium::api::main::auth::v1 as authv1;
    pub use crate::pb::octelium::api::main::meta::v1 as metav1;
    pub use crate::pb::octelium::api::main::user::v1 as userv1;
}

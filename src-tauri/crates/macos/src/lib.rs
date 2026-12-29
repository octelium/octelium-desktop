#![cfg(target_os = "macos")]

pub mod app;
pub mod browser;
mod config;
mod login;
pub mod login_item;
mod notify;
pub mod provider;
mod settings;
mod vpn;

use objc2_foundation::NSError;

fn get_error_message(err: &NSError) -> String {
    err.localizedDescription().to_string()
}

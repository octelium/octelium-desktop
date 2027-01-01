pub mod command;
pub mod identity;

use std::io;

use nix::ifaddrs::getifaddrs;
use nix::net::if_::InterfaceFlags;
use nix::sys::socket::LinkAddr;

use super::info::Interface;

pub fn get_hostname() -> io::Result<String> {
    Ok(nix::unistd::gethostname()?.to_string_lossy().into_owned())
}

pub fn get_interfaces() -> io::Result<Vec<Interface>> {
    Ok(getifaddrs()?
        .filter_map(|itm| {
            let address = get_address(itm.address.as_ref()?.as_link_addr()?)?;

            Some(Interface {
                name: itm.interface_name,
                is_loopback: itm.flags.contains(InterfaceFlags::IFF_LOOPBACK),
                address,
            })
        })
        .collect())
}

fn get_address(arg: &LinkAddr) -> Option<Vec<u8>> {
    #[cfg(target_os = "macos")]
    let len = arg.alen();
    #[cfg(not(target_os = "macos"))]
    let len = arg.halen();

    arg.addr().filter(|_| len == 6).map(|itm| itm.to_vec())
}

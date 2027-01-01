use std::io;

pub use super::unix::{command, get_hostname, get_interfaces, identity};

const MACHINE_ID_PATHS: &[&str] = &["/var/lib/dbus/machine-id", "/etc/machine-id"];

const SERIAL_NUMBER_PATHS: &[&[&str]] = &[
    &[
        "/sys/class/dmi/id/product_serial",
        "/proc/device-tree/serial-number",
    ],
    &["/sys/class/dmi/id/chassis_serial"],
];

const HARDWARE_UUID_PATH: &str = "/sys/class/dmi/id/product_uuid";

pub fn get_serial_number() -> io::Result<String> {
    Ok(SERIAL_NUMBER_PATHS
        .iter()
        .map(|itm| {
            itm.iter()
                .map(|itm| read_line(itm))
                .find(|itm| !itm.is_empty())
                .unwrap_or_default()
        })
        .find(|itm| !super::info::is_invalid_serial_number(itm))
        .unwrap_or_default())
}

pub fn get_hardware_uuid() -> io::Result<String> {
    std::fs::read_to_string(HARDWARE_UUID_PATH)
}

pub fn get_os_installation_id() -> io::Result<String> {
    get_machine_id(MACHINE_ID_PATHS)
}

fn get_machine_id(paths: &[&str]) -> io::Result<String> {
    let mut ret = Err(io::ErrorKind::NotFound.into());

    for itm in paths {
        ret = std::fs::read_to_string(itm).map(|itm| itm.trim().to_string());
        if ret.is_ok() {
            break;
        }
    }

    ret
}

fn read_line(path: &str) -> String {
    std::fs::read(path)
        .map(|itm| {
            String::from_utf8_lossy(&itm)
                .trim_matches([' ', '\r', '\n', '\t', '\0', '\u{ffff}'])
                .to_string()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_machine_id() {
        let dir = tempfile::tempdir().unwrap();
        let dbus = dir.path().join("dbus");
        let etc = dir.path().join("etc");
        let paths = [dbus.to_str().unwrap(), etc.to_str().unwrap()];

        assert_eq!(
            get_machine_id(&paths).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        std::fs::write(&etc, "b\n").unwrap();
        assert_eq!(get_machine_id(&paths).unwrap(), "b");

        std::fs::write(&dbus, " a\n").unwrap();
        assert_eq!(get_machine_id(&paths).unwrap(), "a");
    }

    #[test]
    fn test_read_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial");
        let path = path.to_str().unwrap();

        assert_eq!(read_line(path), "");

        std::fs::write(path, " PF2ABCDE\0\n").unwrap();
        assert_eq!(read_line(path), "PF2ABCDE");
    }
}

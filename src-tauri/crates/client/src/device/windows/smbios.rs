use std::io;

use windows_sys::Win32::System::SystemInformation::{GetSystemFirmwareTable, RSMB};

const TABLE_HEADER_LEN: usize = 8;
const STRUCTURE_HEADER_LEN: usize = 4;

const TYPE_SYSTEM_INFO: u8 = 1;
const TYPE_END: u8 = 127;

const SERIAL_NUMBER_OFFSET: usize = 0x07;
const UUID_OFFSET: usize = 0x08;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SystemInfo {
    pub serial_number: String,
    pub uuid: String,
}

pub fn get_system_info() -> io::Result<SystemInfo> {
    let len = unsafe { GetSystemFirmwareTable(RSMB, 0, std::ptr::null_mut(), 0) };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }

    let mut buf = vec![0u8; len as usize];
    let len = unsafe { GetSystemFirmwareTable(RSMB, 0, buf.as_mut_ptr(), len) } as usize;
    if len == 0 || len > buf.len() {
        return Err(io::Error::last_os_error());
    }

    buf.get(TABLE_HEADER_LEN..len)
        .and_then(parse_system_info)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Could not find the SMBIOS system information",
            )
        })
}

fn parse_system_info(arg: &[u8]) -> Option<SystemInfo> {
    let mut cur = arg;

    loop {
        let typ = *cur.first()?;
        let len = usize::from(*cur.get(1)?);
        if typ == TYPE_END || len < STRUCTURE_HEADER_LEN {
            return None;
        }

        let data = cur.get(..len)?;
        let rest = &cur[len..];
        let strings_len = rest.windows(2).position(|itm| itm == [0, 0])?;

        if typ == TYPE_SYSTEM_INFO {
            return Some(SystemInfo {
                serial_number: data
                    .get(SERIAL_NUMBER_OFFSET)
                    .map(|itm| get_string(&rest[..strings_len], *itm))
                    .unwrap_or_default(),
                uuid: data
                    .get(UUID_OFFSET..UUID_OFFSET + 16)
                    .map(get_uuid)
                    .unwrap_or_default(),
            });
        }

        cur = &rest[strings_len + 2..];
    }
}

fn get_string(arg: &[u8], index: u8) -> String {
    let Some(index) = usize::from(index).checked_sub(1) else {
        return String::new();
    };

    arg.split(|itm| *itm == 0)
        .nth(index)
        .map(|itm| String::from_utf8_lossy(itm).into_owned())
        .unwrap_or_default()
}

fn get_uuid(arg: &[u8]) -> String {
    let order = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];

    order
        .into_iter()
        .enumerate()
        .map(|(idx, itm)| {
            let separator = if matches!(idx, 4 | 6 | 8 | 10) {
                "-"
            } else {
                ""
            };
            format!("{separator}{:02X}", arg[itm])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get_structure(typ: u8, data: &[u8], strings: &[&str]) -> Vec<u8> {
        let mut ret = vec![typ, (STRUCTURE_HEADER_LEN + data.len()) as u8, 0, 0];
        ret.extend(data);
        for itm in strings {
            ret.extend(itm.as_bytes());
            ret.push(0);
        }
        if strings.is_empty() {
            ret.push(0);
        }
        ret.push(0);

        ret
    }

    #[test]
    fn test_parse_system_info() {
        let mut data = vec![1, 2, 0, 3];
        data.extend(0u8..16);
        data.push(6);

        let bios = get_structure(0, &[1, 2], &["Vendor", "1.0"]);
        let system = get_structure(1, &data, &["Vendor", "Product", "PF2ABCDE"]);
        let end = get_structure(TYPE_END, &[], &[]);

        assert_eq!(
            parse_system_info(&[bios.clone(), system.clone(), end.clone()].concat()),
            Some(SystemInfo {
                serial_number: "PF2ABCDE".to_string(),
                uuid: "03020100-0504-0706-0809-0A0B0C0D0E0F".to_string(),
            })
        );

        data[3] = 0;
        let system = get_structure(1, &data, &[]);
        let ret = parse_system_info(&[bios.clone(), system].concat()).unwrap();
        assert_eq!(ret.serial_number, "");

        let ret = parse_system_info(&get_structure(1, &[0, 0, 0, 0], &[])).unwrap();
        assert_eq!(ret, SystemInfo::default());

        assert_eq!(parse_system_info(&[bios.clone(), end].concat()), None);
        assert_eq!(parse_system_info(&bios[..5]), None);
        assert_eq!(parse_system_info(&[]), None);
    }
}

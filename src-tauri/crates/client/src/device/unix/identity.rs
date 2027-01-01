use std::ffi::CString;
use std::io;

use nix::libc::{self, c_int, gid_t, uid_t};
use nix::unistd::{geteuid, Uid, User};
use tokio::process::Command;

pub struct Identity {
    credentials: Option<Credentials>,
}

#[derive(Clone)]
struct Credentials {
    uid: uid_t,
    gid: gid_t,
    groups: Vec<gid_t>,
}

impl Identity {
    pub fn new(user_id: Option<&str>) -> io::Result<Self> {
        let Some(user_id) = user_id else {
            return Ok(Self { credentials: None });
        };

        let uid = Uid::from_raw(user_id.parse().map_err(io::Error::other)?);
        if uid == geteuid() {
            return Ok(Self { credentials: None });
        }

        let user = User::from_uid(uid)?
            .ok_or_else(|| io::Error::other(format!("Could not find the user: {uid}")))?;

        Ok(Self {
            credentials: Some(Credentials {
                uid: uid.as_raw(),
                gid: user.gid.as_raw(),
                groups: get_groups(&user)?,
            }),
        })
    }

    pub fn is_elevated(&self) -> bool {
        match &self.credentials {
            Some(itm) => itm.uid == 0,
            None => is_elevated(),
        }
    }

    pub fn run<T: Send>(&self, f: impl FnOnce() -> T + Send) -> io::Result<T> {
        let Some(credentials) = &self.credentials else {
            return Ok(f());
        };

        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    credentials.set_thread()?;
                    Ok(f())
                })
                .join()
                .map_err(|_| io::Error::other("The thread panicked"))?
        })
    }

    pub fn set_command(&self, cmd: &mut Command) {
        let Some(credentials) = self.credentials.clone() else {
            return;
        };

        unsafe { cmd.pre_exec(move || credentials.set_process()) };
    }
}

pub fn is_elevated() -> bool {
    geteuid().is_root()
}

impl Credentials {
    fn set_process(&self) -> io::Result<()> {
        check(unsafe { libc::setgroups(self.groups.len() as _, self.groups.as_ptr()) })?;
        check(unsafe { libc::setgid(self.gid) })?;
        check(unsafe { libc::setuid(self.uid) })
    }

    #[cfg(target_os = "linux")]
    fn set_thread(&self) -> io::Result<()> {
        let check = |ret: libc::c_long| check(ret as c_int);

        check(unsafe {
            libc::syscall(libc::SYS_setgroups, self.groups.len(), self.groups.as_ptr())
        })?;
        check(unsafe { libc::syscall(libc::SYS_setresgid, gid_t::MAX, self.gid, gid_t::MAX) })?;
        check(unsafe { libc::syscall(libc::SYS_setresuid, uid_t::MAX, self.uid, uid_t::MAX) })
    }

    #[cfg(target_os = "macos")]
    fn set_thread(&self) -> io::Result<()> {
        extern "C" {
            fn pthread_setugid_np(uid: uid_t, gid: gid_t) -> c_int;
        }

        check(unsafe { pthread_setugid_np(self.uid, self.gid) })
    }
}

fn check(ret: c_int) -> io::Result<()> {
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn get_groups(user: &User) -> io::Result<Vec<gid_t>> {
    let name = CString::new(user.name.as_str())?;

    Ok(nix::unistd::getgrouplist(&name, user.gid)?
        .into_iter()
        .map(|itm| itm.as_raw())
        .collect())
}

#[cfg(target_os = "macos")]
fn get_groups(user: &User) -> io::Result<Vec<gid_t>> {
    const MAX_GROUPS: usize = 16;

    let name = CString::new(user.name.as_str())?;
    let mut groups = [0 as c_int; MAX_GROUPS];
    let mut len = MAX_GROUPS as c_int;

    unsafe {
        libc::getgrouplist(
            name.as_ptr(),
            user.gid.as_raw() as c_int,
            groups.as_mut_ptr(),
            &mut len,
        );
    }

    Ok(groups
        .into_iter()
        .take(len as usize)
        .map(|itm| itm as gid_t)
        .collect())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::device::command::{run, CommandStatus};

    fn get_other_user() -> Option<User> {
        User::from_name("nobody").unwrap()
    }

    #[test]
    fn test_identity() {
        let identity = Identity::new(None).unwrap();
        assert_eq!(identity.is_elevated(), is_elevated());
        assert_eq!(identity.run(geteuid).unwrap(), geteuid());

        let identity = Identity::new(Some(&geteuid().to_string())).unwrap();
        assert!(identity.credentials.is_none());

        assert!(Identity::new(Some("invalid")).is_err());
        assert!(Identity::new(Some("4294967290")).is_err());
    }

    #[test]
    fn test_identity_without_privileges() {
        let Some(user) = get_other_user().filter(|_| !is_elevated()) else {
            return;
        };

        let identity = Identity::new(Some(&user.uid.to_string())).unwrap();
        assert!(!identity.is_elevated());
        assert_eq!(
            identity.run(|| ()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[tokio::test]
    async fn test_identity_with_privileges() {
        let Some(user) = get_other_user().filter(|_| is_elevated()) else {
            return;
        };

        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600)).unwrap();

        let identity = Arc::new(Identity::new(Some(&user.uid.to_string())).unwrap());
        assert!(!identity.is_elevated());

        let ret = identity
            .run(|| (geteuid(), std::fs::read(file.path())))
            .unwrap();
        assert_eq!(ret.0, user.uid);
        assert_eq!(ret.1.unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        assert!(is_elevated());
        std::fs::read(file.path()).unwrap();

        let ret = run(
            "/bin/sh",
            &["-c".to_string(), "id -u; id -g; id -G".to_string()],
            Duration::from_secs(10),
            1024,
            identity,
        )
        .await;
        assert!(matches!(ret.status, CommandStatus::Success));

        let groups = get_groups(&user)
            .unwrap()
            .iter()
            .map(|itm| itm.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            String::from_utf8(ret.output.data).unwrap(),
            format!("{}\n{}\n{groups}\n", user.uid, user.gid)
        );
    }
}

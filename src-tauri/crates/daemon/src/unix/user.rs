use std::io;
use std::str::FromStr;

use nix::unistd::Uid;
use tonic::transport::server::UdsConnectInfo;
use tonic::Extensions;

use super::session;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    uid: u32,
}

impl User {
    pub fn current() -> io::Result<Self> {
        Ok(Self {
            uid: nix::unistd::getuid().as_raw(),
        })
    }

    pub fn from_extensions(arg: &Extensions) -> Option<Self> {
        let cred = arg.get::<UdsConnectInfo>()?.peer_cred?;

        Some(Self { uid: cred.uid() })
    }

    pub fn id(&self) -> String {
        self.uid.to_string()
    }

    pub fn name(&self) -> Option<String> {
        nix::unistd::User::from_uid(Uid::from_raw(self.uid))
            .ok()
            .flatten()
            .map(|itm| itm.name)
    }

    pub fn is_superuser(&self) -> bool {
        self.uid == 0
    }

    pub async fn has_login_session(&self) -> io::Result<bool> {
        session::has_login_session(self.uid).await
    }
}

impl FromStr for User {
    type Err = String;

    fn from_str(arg: &str) -> Result<Self, String> {
        arg.parse()
            .map(|uid| Self { uid })
            .map_err(|_| format!("Invalid UID: {arg}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_user() {
        let user = User::current().unwrap();
        assert_eq!(user.id().parse::<User>().unwrap(), user);
        assert!("0".parse::<User>().unwrap().is_superuser());
        assert!(!"1000".parse::<User>().unwrap().is_superuser());

        for arg in ["", "root", "-1", "S-1-5-18"] {
            assert!(arg.parse::<User>().is_err(), "{arg}");
        }
    }
}

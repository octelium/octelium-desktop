use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use hyper_util::client::legacy::connect::dns::Name;
use tower::Service;

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Clone, Default)]
pub struct Resolver {
    addresses: Arc<Mutex<Vec<SocketAddr>>>,
}

impl Resolver {
    async fn resolve(
        &self,
        lookup: impl Future<Output = io::Result<Vec<SocketAddr>>>,
    ) -> io::Result<Vec<SocketAddr>> {
        let ret = tokio::time::timeout(RESOLVE_TIMEOUT, lookup)
            .await
            .unwrap_or_else(|err| Err(err.into()))
            .and_then(|itm| {
                if itm.is_empty() {
                    return Err(io::ErrorKind::NotFound.into());
                }
                Ok(itm)
            });

        let mut addresses = self.addresses.lock().unwrap();
        match ret {
            Ok(ret) => {
                addresses.clone_from(&ret);
                Ok(ret)
            }
            Err(err) if addresses.is_empty() => Err(err),
            Err(err) => {
                log::debug!(
                    "Using the last known addresses of the Cluster since they could not be resolved: {err}"
                );
                Ok(addresses.clone())
            }
        }
    }
}

impl Service<Name> for Resolver {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<Self::Response>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let resolver = self.clone();

        Box::pin(async move {
            let lookup = async {
                tokio::net::lookup_host((name.as_str(), 0))
                    .await
                    .map(|itm| itm.collect())
            };

            resolver.resolve(lookup).await.map(Vec::into_iter)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn test_resolver() {
        let resolver = Resolver::default();
        let addresses = |port| vec![SocketAddr::from(([192, 0, 2, 1], port))];
        let get_error = || Err(io::Error::other("Could not resolve"));

        assert!(resolver.resolve(async { get_error() }).await.is_err());
        assert!(resolver.resolve(async { Ok(vec![]) }).await.is_err());
        assert!(resolver.resolve(std::future::pending()).await.is_err());

        for port in [1, 2] {
            let ret = resolver.resolve(async { Ok(addresses(port)) }).await;
            assert_eq!(ret.unwrap(), addresses(port));
        }

        let ret = resolver.resolve(async { get_error() }).await;
        assert_eq!(ret.unwrap(), addresses(2));
        let ret = resolver.resolve(async { Ok(vec![]) }).await;
        assert_eq!(ret.unwrap(), addresses(2));
        let ret = resolver.resolve(std::future::pending()).await;
        assert_eq!(ret.unwrap(), addresses(2));
    }

    #[tokio::test]
    async fn test_resolver_localhost() {
        let ret = Resolver::default()
            .call("localhost".parse().unwrap())
            .await
            .unwrap();
        assert!(ret.len() > 0);
    }
}

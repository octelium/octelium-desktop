use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};

#[derive(Clone, Default)]
pub struct Job {
    cancel: CancellationToken,
    done: CancellationToken,
    cause: Arc<Mutex<Option<Error>>>,
}

impl Job {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn start(&self, fut: impl Future<Output = ()> + Send + 'static) {
        let guard = self.done.clone().drop_guard();

        tokio::spawn(async move {
            let _guard = guard;
            fut.await;
        });
    }

    pub fn cancel(&self, cause: Option<Error>) {
        if self.cancel.is_cancelled() {
            return;
        }

        *self.cause.lock().unwrap() = cause;
        self.cancel.cancel();
    }

    pub fn is_canceled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn cause(&self) -> Option<Error> {
        self.cause.lock().unwrap().clone()
    }

    pub async fn canceled(&self) {
        self.cancel.cancelled().await;
    }

    pub async fn run<T>(&self, fut: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            _ = self.canceled() => Err(self.cause().unwrap_or(Error::Canceled)),
            ret = fut => ret,
        }
    }

    pub async fn join(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, self.done.cancelled())
            .await
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_job() {
        let job = Job::new();
        let itm = job.clone();
        job.start(async move {
            itm.canceled().await;
        });

        assert!(!job.join(Duration::from_millis(10)).await);

        let ret = job.run(async { Ok(1) }).await;
        assert_eq!(ret, Ok(1));

        job.cancel(Some(Error::AuthenticationRequired));
        job.cancel(None);
        assert!(job.is_canceled());
        assert!(job.join(Duration::from_secs(5)).await);

        let ret = job.run(async { Ok(1) }).await;
        assert_eq!(ret, Err(Error::AuthenticationRequired));
    }

    #[tokio::test]
    async fn test_job_panic() {
        let job = Job::new();
        job.start(async {
            panic!("failed");
        });
        assert!(job.join(Duration::from_secs(5)).await);
    }
}

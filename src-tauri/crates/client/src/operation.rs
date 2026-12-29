use std::time::{Duration, SystemTime};

use crate::api::daemonv1;
use crate::api::daemonv1::error::Code;
use crate::api::daemonv1::operation::{State, Type};
use crate::job::Job;

const OPERATION_RETENTION: Duration = Duration::from_secs(10 * 60);

pub struct Operation {
    pub id: String,
    pub domain: String,
    pub typ: Type,
    pub action: Option<daemonv1::Action>,
    pub job: Option<Job>,
    is_committed: bool,
    state: State,
    created_at: SystemTime,
    updated_at: SystemTime,
    completed_at: Option<SystemTime>,
    err: Option<daemonv1::Error>,
}

impl Operation {
    pub fn new(domain: &str, typ: Type, job: Option<Job>) -> Self {
        let now = SystemTime::now();

        Self {
            id: uuid::Uuid::new_v4().to_string(),
            domain: domain.to_string(),
            typ,
            action: None,
            job,
            is_committed: false,
            state: State::Running,
            created_at: now,
            updated_at: now,
            completed_at: None,
            err: None,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn is_done(&self) -> bool {
        matches!(
            self.state,
            State::Succeeded | State::Failed | State::Canceled
        )
    }

    pub fn is_cancellable(&self) -> bool {
        self.job.is_some() && !self.is_committed && !self.is_done()
    }

    pub fn set_committed(&mut self) {
        self.is_committed = true;
        self.updated_at = SystemTime::now();
    }

    pub fn is_expired(&self) -> bool {
        self.completed_at
            .and_then(|itm| itm.elapsed().ok())
            .is_some_and(|itm| itm > OPERATION_RETENTION)
    }

    pub fn set_state(&mut self, state: State) {
        if self.is_done() {
            return;
        }

        self.state = state;
        self.updated_at = SystemTime::now();

        if self.is_done() {
            self.completed_at = Some(self.updated_at);
            self.action = None;
            self.job = None;
        }
    }

    pub fn set_failed(&mut self, err: daemonv1::Error) {
        if self.is_done() {
            return;
        }

        let state = if err.code() == Code::OperationCanceled {
            State::Canceled
        } else {
            State::Failed
        };

        self.err = Some(err);
        self.set_state(state);
    }

    pub fn set_canceled(&mut self, message: &str) {
        self.set_failed(daemonv1::Error {
            code: Code::OperationCanceled as i32,
            message: message.to_string(),
            retryable: false,
        });
    }

    pub fn to_pb(&self) -> daemonv1::Operation {
        daemonv1::Operation {
            id: self.id.clone(),
            domain: self.domain.clone(),
            r#type: self.typ as i32,
            state: self.state as i32,
            created_at: Some(self.created_at.into()),
            updated_at: Some(self.updated_at.into()),
            completed_at: self.completed_at.map(Into::into),
            action: self.action.clone(),
            error: self.err.clone(),
            cancellable: self.is_cancellable(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_operation() {
        {
            let mut op = Operation::new("example.com", Type::Connect, Some(Job::new()));
            let ret = op.to_pb();
            assert_eq!(ret.state(), State::Running);
            assert!(ret.cancellable);
            assert!(ret.completed_at.is_none());

            op.set_committed();
            assert!(!op.to_pb().cancellable);
            assert!(op.job.is_some());

            op.set_state(State::Succeeded);
            op.set_canceled("canceled");
            let ret = op.to_pb();
            assert_eq!(ret.state(), State::Succeeded);
            assert!(!ret.cancellable);
            assert!(ret.completed_at.is_some());
            assert!(ret.error.is_none());
            assert!(!op.is_expired());
        }
        {
            let mut op = Operation::new("example.com", Type::Connect, Some(Job::new()));
            op.set_canceled("canceled");
            assert_eq!(op.to_pb().state(), State::Canceled);
        }
        {
            let mut op = Operation::new("example.com", Type::Disconnect, None);
            assert!(!op.is_cancellable());
            op.set_failed(daemonv1::Error {
                code: Code::Internal as i32,
                ..Default::default()
            });
            assert_eq!(op.to_pb().state(), State::Failed);
        }
    }
}

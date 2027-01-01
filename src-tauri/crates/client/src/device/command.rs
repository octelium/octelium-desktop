use std::io;
use std::time::Duration;

pub use super::platform::command::run;

pub const WAIT_DELAY: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub data: Vec<u8>,
    pub is_truncated: bool,
    limit: usize,
}

impl Output {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            ..Default::default()
        }
    }

    pub fn write(&mut self, arg: &[u8]) {
        let len = arg.len().min(self.limit - self.data.len());
        self.data.extend_from_slice(&arg[..len]);
        self.is_truncated |= len < arg.len();
    }
}

#[derive(Debug)]
pub struct CommandOutput {
    pub output: Output,
    pub status: CommandStatus,
}

#[derive(Debug)]
pub enum CommandStatus {
    Success,
    Exited(i32),
    TimedOut,
    Failed(io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_output() {
        let mut ret = Output::new(5);

        ret.write(b"abc");
        assert!(!ret.is_truncated);

        ret.write(b"defg");
        assert!(ret.is_truncated);
        assert_eq!(ret.data, b"abcde");

        ret.write(b"h");
        assert_eq!(ret.data, b"abcde");
    }
}

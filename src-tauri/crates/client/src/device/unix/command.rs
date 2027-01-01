use std::io;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio_util::task::AbortOnDropHandle;

use super::identity::Identity;
use crate::device::command::{CommandOutput, CommandStatus, Output, WAIT_DELAY};

const COMMAND_ENV: [(&str, &str); 3] = [
    ("PATH", "/usr/sbin:/usr/bin:/sbin:/bin"),
    ("LANG", "C"),
    ("LC_ALL", "C"),
];

pub async fn run(
    command: &str,
    args: &[String],
    timeout: Duration,
    limit: usize,
    identity: Arc<Identity>,
) -> CommandOutput {
    let output = Arc::new(Mutex::new(Output::new(limit)));
    let status = do_run(command, args, timeout, &output, &identity)
        .await
        .unwrap_or_else(CommandStatus::Failed);

    let output = output.lock().unwrap().clone();
    CommandOutput { output, status }
}

async fn do_run(
    command: &str,
    args: &[String],
    timeout: Duration,
    output: &Arc<Mutex<Output>>,
    identity: &Identity,
) -> io::Result<CommandStatus> {
    let mut cmd = Command::new(command);
    cmd.args(args)
        .env_clear()
        .envs(COMMAND_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    identity.set_command(&mut cmd);

    let mut child = cmd.spawn()?;
    let group = ProcessGroup::new(&child);

    let mut reader = AbortOnDropHandle::new(tokio::spawn(read_output(
        child.stdout.take(),
        output.clone(),
    )));

    let ret = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(ret) => Some(ret?),
        Err(_) => {
            group.kill();
            child.wait().await?;
            None
        }
    };

    let _ = tokio::time::timeout(WAIT_DELAY, &mut reader).await;

    Ok(match ret {
        Some(ret) if ret.success() => CommandStatus::Success,
        Some(ret) => CommandStatus::Exited(ret.code().unwrap_or(-1)),
        None => CommandStatus::TimedOut,
    })
}

async fn read_output(stdout: Option<impl AsyncRead + Unpin>, output: Arc<Mutex<Output>>) {
    let Some(mut stdout) = stdout else {
        return;
    };

    let mut buf = [0; 8192];
    while let Ok(len) = stdout.read(&mut buf).await {
        if len == 0 {
            return;
        }
        output.lock().unwrap().write(&buf[..len]);
    }
}

struct ProcessGroup {
    pid: Option<Pid>,
}

impl ProcessGroup {
    fn new(child: &Child) -> Self {
        Self {
            pid: child
                .id()
                .and_then(|itm| i32::try_from(itm).ok())
                .filter(|itm| *itm > 1)
                .map(Pid::from_raw),
        }
    }

    fn kill(&self) {
        if let Some(pid) = self.pid {
            let _ = killpg(pid, Signal::SIGKILL);
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
pub mod tests {
    use std::time::Instant;

    use nix::sys::signal::kill;

    use super::*;

    pub fn get_path(name: &str) -> String {
        std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|itm| itm.join(name))
            .find(|itm| itm.is_absolute() && itm.is_file())
            .and_then(|itm| itm.to_str().map(str::to_string))
            .unwrap()
    }

    async fn run_command(command: &str, args: &[&str]) -> (String, CommandStatus) {
        let args: Vec<_> = args.iter().map(|itm| itm.to_string()).collect();
        let ret = run(
            &get_path(command),
            &args,
            Duration::from_secs(20),
            1024,
            Arc::new(Identity::new(None).unwrap()),
        )
        .await;

        (String::from_utf8(ret.output.data).unwrap(), ret.status)
    }

    fn is_running(pid: Pid) -> bool {
        kill(pid, None).is_ok()
            && !std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .is_ok_and(|itm| itm.stdout.starts_with(b"Z"))
    }

    #[tokio::test]
    async fn test_command_env() {
        let (output, status) = run_command("env", &[]).await;
        assert!(matches!(status, CommandStatus::Success));

        let mut env: Vec<_> = output.lines().collect();
        env.sort();
        assert_eq!(
            env,
            ["LANG=C", "LC_ALL=C", "PATH=/usr/sbin:/usr/bin:/sbin:/bin"]
        );
    }

    #[tokio::test]
    async fn test_command_descendant() {
        let started_at = Instant::now();
        let (output, status) = run_command("sh", &["-c", "sleep 30 & echo $!; echo hi"]).await;
        assert!(matches!(status, CommandStatus::Success));
        assert!(started_at.elapsed() < Duration::from_secs(10));

        let (pid, output) = output.split_once('\n').unwrap();
        assert_eq!(output, "hi\n");

        let pid = Pid::from_raw(pid.parse().unwrap());
        for _ in 0..200 {
            if !is_running(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("The descendant process is still running");
    }

    #[tokio::test]
    async fn test_command_signal() {
        let (_, status) = run_command("sh", &["-c", "kill -9 $$"]).await;
        assert!(matches!(status, CommandStatus::Exited(-1)));
    }
}

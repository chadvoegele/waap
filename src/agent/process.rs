use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::ExitStatus;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

#[derive(Clone, Copy)]
pub(super) enum ExitExpectation {
    Normal,
    Interrupted,
    /// The backend already reported its final result; the caller logs any abnormal exit.
    AfterResult,
}

pub(super) struct AgentProcess {
    child: Child,
    program: OsString,
    pid: Option<u32>,
    reaped: bool,
}

impl AgentProcess {
    pub(super) fn spawn(command: &mut Command) -> io::Result<Self> {
        let child = command.kill_on_drop(true).spawn().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "failed to start {}: {error}",
                    command.as_std().get_program().to_string_lossy()
                ),
            )
        })?;
        let program = command.as_std().get_program();
        Ok(Self {
            pid: child.id(),
            child,
            program: Path::new(program).file_name().unwrap_or(program).into(),
            reaped: false,
        })
    }
    pub(super) fn take_stdin(&mut self) -> io::Result<ChildStdin> {
        self.child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("agent process stdin is unavailable"))
    }
    pub(super) fn take_stdout(&mut self) -> io::Result<ChildStdout> {
        self.child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("agent process stdout is unavailable"))
    }
    #[cfg(test)]
    pub(super) fn pid(&self) -> Option<u32> {
        self.pid
    }
    pub(super) async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.wait_for(ExitExpectation::Normal).await
    }

    pub(super) async fn wait_for(
        &mut self,
        expectation: ExitExpectation,
    ) -> io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        let context = match expectation {
            ExitExpectation::Normal => None,
            ExitExpectation::Interrupted => Some("WAAP requested interruption"),
            ExitExpectation::AfterResult => Some("after the final result"),
        };
        self.record_exit(status, context);
        Ok(status)
    }

    pub(super) async fn terminate(&mut self) -> io::Result<()> {
        if self.reaped {
            return Ok(());
        }
        if let Some(status) = self.child.try_wait()? {
            self.record_exit(status, None);
        } else {
            self.child.start_kill()?;
            let status = self.child.wait().await?;
            self.record_exit(status, Some("WAAP requested termination during cleanup"));
        }
        Ok(())
    }

    fn record_exit(&mut self, status: ExitStatus, expected_reason: Option<&str>) {
        if self.reaped {
            return;
        }
        self.reaped = true;
        let level = if status.success() || expected_reason.is_some() {
            log::Level::Debug
        } else {
            log::Level::Error
        };
        let context = expected_reason.map_or_else(String::new, |reason| format!(" ({reason})"));
        log::log!(
            level,
            "agent process {:?} (pid {:?}) exited with {status}{context}",
            self.program,
            self.pid,
        );
    }
}

pub(super) fn collapse_errors<T>(
    run_result: io::Result<T>,
    cleanup_result: io::Result<()>,
) -> io::Result<T> {
    match (run_result, cleanup_result) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(cleanup_error)) => Err(cleanup_error),
        (Err(run_error), Ok(())) => Err(run_error),
        (Err(run_error), Err(cleanup_error)) => Err(io::Error::new(
            run_error.kind(),
            format!("{run_error}; cleanup also failed: {cleanup_error}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(flavor = "current_thread")]
    #[cfg(target_os = "linux")]
    async fn explicit_cleanup_kills_and_reaps_and_is_idempotent() {
        let mut command = Command::new("sh");
        command.args(["-c", "while :; do :; done"]);
        let mut process = AgentProcess::spawn(&mut command).unwrap();
        let pid = process.child.id().unwrap();
        process.terminate().await.unwrap();
        process.terminate().await.unwrap();
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }
    #[tokio::test(flavor = "current_thread")]
    #[cfg(target_os = "linux")]
    async fn cancellation_fallback_kills_and_tokio_reaps() {
        let mut command = Command::new("sh");
        command.args(["-c", "while :; do :; done"]);
        let process = AgentProcess::spawn(&mut command).unwrap();
        let path = std::path::PathBuf::from(format!("/proc/{}", process.child.id().unwrap()));
        drop(process);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while path.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    #[tokio::test(flavor = "current_thread")]
    async fn wait_preserves_exit_status_and_disarms_cleanup() {
        let mut command = Command::new("sh");
        command.args(["-c", "exit 7"]);
        let mut process = AgentProcess::spawn(&mut command).unwrap();
        assert_eq!(process.wait().await.unwrap().code(), Some(7));
        process.terminate().await.unwrap();
        assert!(process.reaped);
    }
    #[tokio::test(flavor = "current_thread")]
    async fn missing_pipes_leave_process_owned_for_cleanup() {
        let mut command = Command::new("sh");
        command.args(["-c", "while :; do :; done"]);
        let mut process = AgentProcess::spawn(&mut command).unwrap();
        assert!(process.take_stdin().is_err());
        assert!(process.take_stdout().is_err());
        process.terminate().await.unwrap();
    }

    #[test]
    fn collapse_errors_returns_cleanup_error_after_successful_run() {
        let error =
            collapse_errors(Ok(17), Err(std::io::Error::other("cleanup failed"))).unwrap_err();

        assert_eq!(error.to_string(), "cleanup failed");
    }

    #[test]
    fn collapse_errors_returns_run_value_when_both_succeed() {
        assert_eq!(collapse_errors(Ok(17), Ok(())).unwrap(), 17);
    }

    #[test]
    fn collapse_errors_returns_run_error_when_cleanup_succeeds() {
        let error = collapse_errors::<()>(
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "run failed",
            )),
            Ok(()),
        )
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
        assert_eq!(error.to_string(), "run failed");
    }

    #[test]
    fn collapse_errors_preserves_run_error_and_cleanup_diagnostics() {
        let error = collapse_errors(
            Err::<(), _>(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "run failed",
            )),
            Err(std::io::Error::other("cleanup failed")),
        )
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
        assert!(error.to_string().starts_with("run failed;"));
        assert!(error
            .to_string()
            .contains("cleanup also failed: cleanup failed"));
    }
}

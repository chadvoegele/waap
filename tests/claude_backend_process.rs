mod common;

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::{tempdir, TempDir};

struct Fixture {
    root: TempDir,
    runtime: TempDir,
}

const ID: &str = "aa-claude";
const PROMPT: &str = "--literal  雪\n\n'quote' `$HOME` \n";

impl Fixture {
    fn new() -> Self {
        let root = tempdir().unwrap();
        let runtime = tempdir().unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        common::init_repo(root.path());
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let script = bin.join("claude");
        fs::write(&script, include_str!("fixtures/fake-claude.py")).unwrap();
        fs::set_permissions(script, fs::Permissions::from_mode(0o700)).unwrap();
        let fixture = Self { root, runtime };
        success(fixture.command().arg("init").output().unwrap());
        success(
            fixture
                .command()
                .args([
                    "agent",
                    "new",
                    "--name",
                    "claude",
                    "--system",
                    "claude",
                    "--model",
                    "sonnet",
                    "--reasoning-effort",
                    "high",
                ])
                .output()
                .unwrap(),
        );
        fixture
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_waap"));
        common::isolate_git_config(&mut command);
        command
            .current_dir(self.root.path())
            .env("XDG_RUNTIME_DIR", self.runtime.path())
            .env("CLAUDECODE", "1")
            .env("CLAUDE_MODEL", "different-from-record")
            .env("FAKE_CLAUDE_MODE", "complete")
            .env(
                "PATH",
                std::env::join_paths(
                    [self.root.path().join("bin")]
                        .into_iter()
                        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
                )
                .unwrap(),
            )
            .arg("--waap-root")
            .arg(self.root.path().join(".state"));
        command
    }

    fn prompt(&self) -> Command {
        let mut command = self.command();
        command
            .args(["agent", "prompt", "--agent-id", ID])
            .arg(format!("--text={PROMPT}"));
        command
    }

    fn active(&self, mode: &str) -> Running {
        let mut cmd = self.prompt();
        let run = Running(Some(
            cmd.env("FAKE_CLAUDE_MODE", mode)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.root.path().join("active").exists() {
            assert!(Instant::now() < deadline, "Claude did not become active");
            std::thread::sleep(Duration::from_millis(10));
        }
        run
    }

    fn state(&self) -> Value {
        let output = self
            .command()
            .args(["--output-format", "json", "agent", "get", "--agent-id", ID])
            .output()
            .unwrap();
        success(output.clone());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["metadata"].clone()
    }

    fn input(&self) -> Vec<Value> {
        fs::read_to_string(self.root.path().join("transcript.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn stop(&self) -> Output {
        self.command()
            .args(["agent", "stop", "--agent-id", ID])
            .output()
            .unwrap()
    }
}

struct Running(Option<Child>);
impl Running {
    fn finish(mut self) -> Output {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.0.as_mut().unwrap().try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "WAAP did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn success(output: Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn claude_starts_and_reloads_the_same_session_with_stored_options() {
    let fixture = Fixture::new();
    let output = fixture.prompt().output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(r#""result":"done""#), "{stdout}");
    assert!(!stdout.contains(r#""type":"system""#), "{stdout}");
    success(output);
    let first = fixture.state();
    success(fixture.prompt().output().unwrap());
    let second = fixture.state();
    assert_eq!(first["status"], "completed");
    assert_eq!(second, first);
    let id = first["session_id"].as_str().unwrap();
    uuid::Uuid::parse_str(id).unwrap();
    let inputs = fixture.input();
    assert_eq!(inputs.len(), 2);
    for (input, selector) in inputs.iter().zip(["--session-id", "--resume"]) {
        assert_eq!(input["args"][1], selector);
        assert_eq!(input["args"][2], id);
        assert_eq!(input["input"]["message"]["content"], PROMPT);
        assert_eq!(
            input["cwd"],
            fixture
                .root
                .path()
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
        );
        assert!(input["args"].as_array().unwrap().ends_with(&[
            "--model".into(),
            "sonnet".into(),
            "--effort".into(),
            "high".into()
        ]));
    }
    assert_ne!(inputs[0]["input"]["uuid"], inputs[1]["input"]["uuid"]);
}

#[test]
fn live_stop_uses_native_interrupt_then_owner_settles_and_can_resume() {
    let fixture = Fixture::new();
    let run = fixture.active("stop");
    let before = fixture.state();
    let steer = fixture.prompt().arg("--delivery=steer").output().unwrap();
    assert!(!steer.status.success());
    assert!(String::from_utf8_lossy(&steer.stderr)
        .contains("steering not implemented for backend claude"));
    assert_eq!(fixture.state(), before);
    let stop = fixture.stop();
    assert!(
        String::from_utf8_lossy(&stop.stdout).contains("Stop accepted"),
        "{stop:?}"
    );
    success(stop);
    success(run.finish());
    let after = fixture.state();
    assert_eq!(after["status"], "aborted");
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("interrupt.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    success(fixture.prompt().output().unwrap());
    assert_eq!(fixture.state()["status"], "completed");
    assert_eq!(fixture.input()[1]["args"][2], before["session_id"]);
}

#[test]
fn rejected_interrupt_does_not_settle_the_owner() {
    let fixture = Fixture::new();
    let run = fixture.active("reject");
    let stop = fixture.stop();
    assert!(!stop.status.success());
    assert!(String::from_utf8_lossy(&stop.stderr).contains("Claude rejected the interrupt"));
    assert_eq!(fixture.state()["status"], "running");
    fs::write(fixture.root.path().join("release"), "").unwrap();
    success(run.finish());
    assert_eq!(fixture.state()["status"], "completed");
}

#[test]
fn sigterm_uses_native_interrupt() {
    let fixture = Fixture::new();
    let run = fixture.active("signal");
    let pid = run.0.as_ref().unwrap().id() as i32;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    success(run.finish());
    assert_eq!(fixture.state()["status"], "aborted");
}

#[test]
fn unsuccessful_missing_and_malformed_results_fail_the_turn() {
    for (mode, diagnostic) in [
        ("result-error", "Claude reported an unsuccessful result"),
        ("no-result", "Claude exited without a result"),
        ("malformed", "Claude sent invalid JSONL"),
        (
            "wrong-session",
            "Claude result does not match the requested session",
        ),
    ] {
        let fixture = Fixture::new();
        let output = fixture
            .prompt()
            .env("FAKE_CLAUDE_MODE", mode)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(diagnostic),
            "{output:?}"
        );
        assert_eq!(fixture.state()["status"], "failed");
    }
}

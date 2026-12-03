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
const STEERING: &str = "Redirect to 雪\n\n`$HOME` and quotes: '\n";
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
        assert_success(&fixture.command().arg("init").output().unwrap());
        assert_success(
            &fixture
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
            .env("WAAP_LOG_LEVEL", "error")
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
        self.wait_for("active");
        run
    }

    fn wait_for(&self, name: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.root.path().join(name).exists() {
            assert!(Instant::now() < deadline, "Claude did not create {name}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn steer(&self, explicit: bool) -> Command {
        let mut command = self.command();
        command.args(["agent", "prompt", "--agent-id", ID, "--text", STEERING]);
        if explicit {
            command.arg("--delivery=steer");
        }
        command
    }

    fn steering_frames(&self) -> Vec<Value> {
        self.read_frames("steering.jsonl")
    }

    fn state(&self) -> Value {
        let output = self
            .command()
            .args(["--output-format", "json", "agent", "get", "--agent-id", ID])
            .output()
            .unwrap();
        assert_success(&output);
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["metadata"].clone()
    }

    fn input(&self) -> Vec<Value> {
        self.read_frames("transcript.jsonl")
    }

    fn read_frames(&self, filename: &str) -> Vec<Value> {
        fs::read_to_string(self.root.path().join(filename))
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

fn assert_success(output: &Output) {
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
    assert_success(&output);
    let first = fixture.state();
    assert_success(&fixture.prompt().output().unwrap());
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
    // The fake records end_session and exits without acknowledging it.
    let ends = fixture.read_frames("end_session.jsonl");
    assert_eq!(ends.len(), 2);
    assert_ne!(ends[0]["request_id"], ends[1]["request_id"]);
}

#[test]
fn successful_result_completes_when_claude_already_closed_its_input() {
    let fixture = Fixture::new();
    let output = fixture
        .prompt()
        .env("FAKE_CLAUDE_MODE", "closed-input")
        .output()
        .unwrap();
    assert_success(&output);
    assert_eq!(fixture.state()["status"], "completed");
}

#[test]
fn successful_result_completes_when_claude_lingers_after_stdin_closes() {
    let fixture = Fixture::new();
    let output = fixture
        .prompt()
        .env("FAKE_CLAUDE_MODE", "linger")
        .env("WAAP_LOG_LEVEL", "warn")
        .output()
        .unwrap();
    assert_success(&output);
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("terminating it after its successful result"),
        "{output:?}"
    );
    let pid = fs::read_to_string(fixture.root.path().join("linger.pid")).unwrap();
    assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    let first = fixture.state();
    assert_eq!(first["status"], "completed");
    assert_success(&fixture.prompt().output().unwrap());
    assert_eq!(fixture.state(), first);
    let inputs = fixture.input();
    assert_eq!(inputs[1]["args"][1], "--resume");
    assert_eq!(inputs[1]["args"][2], first["session_id"]);
}

#[test]
fn acknowledged_end_session_with_interrupted_background_turn_completes() {
    let fixture = Fixture::new();
    let output = fixture
        .prompt()
        .env("FAKE_CLAUDE_MODE", "monitor-exit1")
        .env("WAAP_LOG_LEVEL", "warn")
        .output()
        .unwrap();
    assert_success(&output);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("keeping the successful result"),
        "{output:?}"
    );
    assert_eq!(fixture.state()["status"], "completed");
    assert_eq!(fixture.read_frames("end_session.jsonl").len(), 1);
}

#[test]
fn nonzero_exit_after_success_fails_without_the_end_session_signature() {
    // Without Claude's acknowledgement, or with no aborted background turn,
    // a nonzero exit stays a visible failure.
    for mode in ["success-exit1", "monitor-exit1-unacknowledged"] {
        let fixture = Fixture::new();
        let output = fixture
            .prompt()
            .env("FAKE_CLAUDE_MODE", mode)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{mode}: {output:?}");
        assert_eq!(fixture.state()["status"], "failed", "{mode}");
    }
}

#[test]
fn background_notification_result_does_not_settle_the_prompt() {
    let fixture = Fixture::new();
    let output = fixture
        .prompt()
        .env("FAKE_CLAUDE_MODE", "stale-notification")
        .output()
        .unwrap();
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(r#""result":"done""#), "{stdout}");
    assert!(!stdout.contains(r#""result":"""#), "{stdout}");
    assert_eq!(fixture.state()["status"], "completed");
}

#[test]
fn resume_failed_continues_the_same_agent_and_session() {
    let fixture = Fixture::new();
    let failed = fixture
        .prompt()
        .env("FAKE_CLAUDE_MODE", "success-exit1")
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    let before = fixture.state();
    assert_eq!(before["status"], "failed");

    // A plain prompt keeps the failure and names the explicit recovery flag.
    let plain = fixture.prompt().output().unwrap();
    assert!(!plain.status.success());
    let stderr = String::from_utf8_lossy(&plain.stderr);
    assert!(stderr.contains("failed -> running"), "{stderr}");
    assert!(stderr.contains("--resume-failed"), "{stderr}");
    assert_eq!(fixture.state(), before);
    assert_eq!(fixture.input().len(), 1);

    let steer = fixture
        .prompt()
        .args(["--resume-failed", "--delivery=steer"])
        .output()
        .unwrap();
    assert!(!steer.status.success());
    assert_eq!(fixture.state(), before);

    let recovered = fixture
        .command()
        .args(["agent", "prompt", "--agent-id", ID, "--resume-failed"])
        .args(["--text", "Continue from the saved session."])
        .output()
        .unwrap();
    assert_success(&recovered);
    let after = fixture.state();
    assert_eq!(after["status"], "completed");
    assert_eq!(after["session_id"], before["session_id"]);
    let inputs = fixture.input();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1]["args"][1], "--resume");
    assert_eq!(inputs[1]["args"][2], before["session_id"]);
    // Only the new prompt is sent; the failed prompt is not replayed.
    assert_eq!(
        inputs[1]["input"]["message"]["content"],
        "Continue from the saved session."
    );
}

fn seed_failed_record(fixture: &Fixture, id: &str, extra: &str) -> std::path::PathBuf {
    let path = fixture
        .root
        .path()
        .join(format!(".state/agents/{id}/agent.md"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let name = id.trim_start_matches("aa-");
    fs::write(
        &path,
        format!(
            "+++\nname = \"{name}\"\ncreation_date = 2026-06-18T15:00:34Z\nstatus = \"failed\"\n{extra}+++\n"
        ),
    )
    .unwrap();
    path
}

#[test]
fn resume_failed_recovers_a_preexisting_failed_record() {
    const SESSION: &str = "11111111-2222-4333-8444-555555555555";
    let fixture = Fixture::new();
    seed_failed_record(
        &fixture,
        "aa-legacy",
        &format!("session_id = \"{SESSION}\"\nsystem = \"claude\"\nmodel = \"opus\"\n"),
    );
    let output = fixture
        .command()
        .args([
            "agent",
            "prompt",
            "--agent-id",
            "aa-legacy",
            "--resume-failed",
        ])
        .args(["--text", "Next step."])
        .output()
        .unwrap();
    assert_success(&output);
    let input = &fixture.input()[0];
    assert_eq!(input["args"][1], "--resume");
    assert_eq!(input["args"][2], SESSION);
    assert!(input["args"]
        .as_array()
        .unwrap()
        .ends_with(&["--model".into(), "opus".into()]));
    let record = fixture
        .command()
        .args([
            "--output-format",
            "json",
            "agent",
            "get",
            "--agent-id",
            "aa-legacy",
        ])
        .output()
        .unwrap();
    let record: Value = serde_json::from_slice(&record.stdout).unwrap();
    assert_eq!(record["metadata"]["status"], "completed");
    assert_eq!(record["metadata"]["session_id"], SESSION);
}

#[test]
fn resume_failed_rejects_unrecoverable_records_and_keeps_real_errors() {
    const SESSION: &str = "11111111-2222-4333-8444-555555555555";
    let fixture = Fixture::new();
    for (id, extra, diagnostic) in [
        (
            "aa-nosession",
            "system = \"claude\"\n".to_owned(),
            "no saved session",
        ),
        (
            "aa-badsession",
            "session_id = \"not-a-uuid\"\nsystem = \"claude\"\n".to_owned(),
            "invalid saved Claude session",
        ),
        (
            "aa-pi",
            format!("session_id = \"{SESSION}\"\nsystem = \"pi\"\n"),
            "only Claude",
        ),
    ] {
        let path = seed_failed_record(&fixture, id, &extra);
        let before = fs::read(&path).unwrap();
        let output = fixture
            .command()
            .args([
                "agent",
                "prompt",
                "--agent-id",
                id,
                "--resume-failed",
                "--text",
                "x",
            ])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{id}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(diagnostic),
            "{id}: {output:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), before, "{id}");
    }
    assert!(!fixture.root.path().join("transcript.jsonl").exists());

    // A resumed turn that fails again is reported and recorded as failed.
    seed_failed_record(
        &fixture,
        "aa-again",
        &format!("session_id = \"{SESSION}\"\nsystem = \"claude\"\n"),
    );
    let output = fixture
        .command()
        .args([
            "agent",
            "prompt",
            "--agent-id",
            "aa-again",
            "--resume-failed",
            "--text",
            "x",
        ])
        .env("FAKE_CLAUDE_MODE", "result-error")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Claude reported an unsuccessful result")
    );
    let record = fixture
        .command()
        .args([
            "--output-format",
            "json",
            "agent",
            "get",
            "--agent-id",
            "aa-again",
        ])
        .output()
        .unwrap();
    let record: Value = serde_json::from_slice(&record.stdout).unwrap();
    assert_eq!(record["metadata"]["status"], "failed");
    assert_eq!(fixture.input()[0]["args"][2], SESSION);
}

#[test]
fn live_stop_uses_native_interrupt_then_owner_settles_and_can_resume() {
    let fixture = Fixture::new();
    let run = fixture.active("stop");
    let before = fixture.state();
    let steer = fixture.prompt().arg("--delivery=steer").output().unwrap();
    assert!(!steer.status.success());
    assert!(String::from_utf8_lossy(&steer.stderr)
        .contains("Claude has not reported an active command"));
    assert_eq!(fixture.state(), before);
    let stop = fixture.stop();
    assert!(
        String::from_utf8_lossy(&stop.stdout).contains("Stop accepted"),
        "{stop:?}"
    );
    assert_success(&stop);
    assert_success(&run.finish());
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
    assert_success(&fixture.prompt().output().unwrap());
    assert_eq!(fixture.state()["status"], "completed");
    assert_eq!(fixture.input()[1]["args"][2], before["session_id"]);
}

#[test]
fn steering_waits_for_correlated_acceptance_and_settles_on_the_latest_result() {
    let fixture = Fixture::new();
    let owner = fixture.active("steer-replace");
    let before = fixture.state();
    let mut steer = Running(Some(
        fixture
            .steer(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    fixture.wait_for("waiting-for-ack");
    assert!(steer.0.as_mut().unwrap().try_wait().unwrap().is_none());
    assert_eq!(fixture.state(), before);
    fs::write(fixture.root.path().join("acknowledge-steer"), "").unwrap();
    let output = steer.finish();
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Steering accepted"),
        "{output:?}"
    );
    assert_success(&output);
    assert_eq!(fixture.state(), before);

    // Omitted delivery uses the same active-run path as explicit steering.
    assert_success(&fixture.steer(false).output().unwrap());
    let output = owner.finish();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(r#""result":"steered""#), "{stdout}");
    assert!(!stdout.contains("superseded"), "{stdout}");
    assert_success(&output);
    let after = fixture.state();
    assert_eq!(after["status"], "completed");
    assert_eq!(after["session_id"], before["session_id"]);
    let steering = fixture.steering_frames();
    assert_eq!(steering.len(), 2);
    assert_ne!(steering[0]["uuid"], steering[1]["uuid"]);
    for message in steering {
        assert_eq!(message["message"]["content"], STEERING);
        assert_eq!(message["session_id"], before["session_id"]);
    }
    assert!(!fixture.steer(true).output().unwrap().status.success());
    assert_eq!(fixture.input().len(), 1, "must not start another process");
}

#[test]
fn steering_can_share_a_result_with_the_original_prompt() {
    let fixture = Fixture::new();
    let owner = fixture.active("steer-fold");
    assert_success(&fixture.steer(true).output().unwrap());
    let output = owner.finish();
    assert!(String::from_utf8_lossy(&output.stdout).contains(r#""result":"steered""#));
    assert_success(&output);
    assert_eq!(fixture.state()["status"], "completed");
}

#[test]
fn steering_is_uncertain_if_the_child_exits_before_acknowledgement() {
    let fixture = Fixture::new();
    let owner = fixture.active("steer-eof");
    let output = fixture.steer(true).output().unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("acceptance is unknown"),
        "{output:?}"
    );
    assert!(!owner.finish().status.success());
    assert_eq!(fixture.state()["status"], "failed");
    assert_eq!(fixture.steering_frames().len(), 1);
    assert_eq!(fixture.input().len(), 1);
}

#[test]
fn steering_results_require_correlation_and_the_same_session() {
    for (mode, diagnostic) in [
        (
            "steer-missing-result-id",
            "Claude result is missing user message IDs",
        ),
        (
            "steer-wrong-result-session",
            "Claude result does not match the requested session",
        ),
    ] {
        let fixture = Fixture::new();
        let owner = fixture.active(mode);
        assert_success(&fixture.steer(true).output().unwrap());
        let output = owner.finish();
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(diagnostic),
            "{output:?}"
        );
        assert_eq!(fixture.state()["status"], "failed");
    }
}

#[test]
fn native_stop_still_settles_with_a_steering_message_queued() {
    let fixture = Fixture::new();
    let owner = fixture.active("steer-stop");
    assert_success(&fixture.steer(true).output().unwrap());
    assert_success(&fixture.stop());
    let output = owner.finish();
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_success(&output);
    assert_eq!(fixture.state()["status"], "aborted");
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
    assert_success(&run.finish());
    assert_eq!(fixture.state()["status"], "completed");
}

#[test]
fn sigterm_uses_native_interrupt() {
    let fixture = Fixture::new();
    let run = fixture.active("signal");
    let pid = run.0.as_ref().unwrap().id() as i32;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    assert_success(&run.finish());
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

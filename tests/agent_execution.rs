//! Exercise the real CLI lifecycle with a local protocol double, without an external agent.
#![cfg(target_os = "linux")]
mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use common::{git, init_repo, isolate_git_config};

const TASK: &str = "  # Test 雪\n\n'quoted' `$HOME`\n";

fn waap(root: &Path, args: &[&str], mode: &str) -> Output {
    let runtime = tempfile::tempdir().unwrap();
    fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
    waap_command(root, mode, runtime.path())
        .args(args)
        .output()
        .unwrap()
}

fn waap_command(root: &Path, mode: &str, runtime: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_waap"));
    isolate_git_config(&mut command);
    command
        .current_dir(root)
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.join("bin").display(),
                std::env::var("PATH").unwrap()
            ),
        )
        .env("WAAP_TEST_MODE", mode)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("WAAP_TEST_PID_FILE", root.join("backend.pid"))
        .env_remove("CODEX_MODEL")
        .env_remove("CODEX_REASONING_EFFORT")
        .args(["--waap-root", root.join(".state").to_str().unwrap()])
        .stdin(Stdio::null());
    command
}

fn seed_backend(root: &Path) {
    fs::create_dir(root.join("bin")).unwrap();
    let path = root.join("bin/codex");
    fs::write(
        &path,
        r#"#!/usr/bin/python3
import json, os, sys, time
from pathlib import Path
with open(os.environ['WAAP_TEST_PID_FILE'], 'w') as file:
    file.write(str(os.getpid()))
mode = os.environ['WAAP_TEST_MODE']
if mode == 'startup-held':
    with open(os.environ['WAAP_TEST_PID_FILE'] + '.launches', 'a') as file:
        file.write(f'{os.getpid()}\n')
    time.sleep(60)
root = os.path.dirname(os.environ['WAAP_TEST_PID_FILE'])
if mode == 'check-lifecycle':
    assert os.getcwd() == root
    record_path = Path(root) / '.state/agents/aa-test/agent.md'
    record = record_path.read_text()
    assert 'status = "running"' in record
    assert 'system = "codex"' in record
    assert 'session_id =' not in record
steers = 0
def emit(value):
    print(json.dumps(value), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    method = request['method']
    if mode.startswith('steering'):
        with open(os.path.join(root, 'requests.ndjson'), 'a') as log:
            log.write(json.dumps(request) + '\n')
    if 'id' not in request:
        continue
    if mode == 'malformed':
        print('malformed JSON', flush=True)
        time.sleep(60)
    result = {}
    if method == 'thread/start':
        if mode == 'publication-failed':
            record_path = Path(root) / '.state/agents/aa-test/agent.md'
            record_path.write_text(record_path.read_text().replace(
                'status = "running"', 'status = "running"\nsession_id = "existing"'))
        if mode == 'check-lifecycle':
            assert request['params']['cwd'] == root
        result = {'thread': {'id': 'th_test'}}
    if method == 'turn/start':
        if mode == 'check-lifecycle':
            assert request['params']['input'][0]['text'] == "  # Test 雪\n\n'quoted' `$HOME`\n"
            record = record_path.read_text()
            assert '# Test' not in record and 'tu_test' not in record
            assert 'status = "running"' in record
            assert 'session_id = "th_test"' in record
        if mode == 'steering-startup':
            while not os.path.exists(os.path.join(root, 'release-start')):
                time.sleep(0.005)
        result = {'turn': {'id': 'tu_test'}}
    if method == 'turn/steer':
        steers += 1
        if mode == 'steering-pending':
            continue
        if mode == 'steering-held':
            while not os.path.exists(os.path.join(root, 'release-steer')):
                if os.path.exists(os.path.join(root, 'complete')):
                    emit({'method': 'turn/completed', 'params': {
                        'threadId': 'th_test', 'turn': {'id': 'tu_test', 'status': 'completed'}}})
                    time.sleep(60)
                emit({'method': 'item/agentMessage/delta', 'params': {
                    'threadId': 'th_test', 'turnId': 'tu_test', 'delta': 'waiting for acknowledgement\n'}})
                time.sleep(0.01)
        if mode == 'steering-invalid-error':
            emit({'id': request['id'], 'error': None})
            continue
        if mode == 'steering-eof':
            sys.exit(0)
        if mode in ('steering-rejected', 'steering-missing'):
            code = -32601 if mode == 'steering-missing' else -32000
            emit({'id': request['id'], 'error': {'code': code, 'message': request['params']['input'][0]['text']}})
            continue
        result = {'turnId': 'tu_test'}
        emit({'method': 'item/agentMessage/delta', 'params': {
            'threadId': 'th_test', 'turnId': 'tu_test', 'delta': 'steered output\n'}})
    if method == 'turn/interrupt' and mode == 'steering-stop-rejected':
        emit({'id': request['id'], 'error': {'code': -32000, 'message': 'interrupt rejected'}})
        time.sleep(60)
    if method == 'turn/interrupt' and mode == 'steering-stop-eof':
        sys.exit(0)
    if method == 'turn/interrupt' and mode == 'steering-stop-malformed':
        emit({'id': request['id'], 'result': None})
        time.sleep(60)
    if method == 'turn/interrupt' and mode == 'steering-stop-complete-first':
        emit({'method': 'turn/completed', 'params': {
            'threadId': 'th_test', 'turn': {'id': 'tu_test', 'status': 'interrupted'}}})
        while not os.path.exists(os.path.join(root, 'release-interrupt')):
            time.sleep(0.005)
    emit({'id': request['id'], 'result': result})
    if method == 'turn/interrupt':
        emit({'method': 'turn/completed', 'params': {
            'threadId': 'th_test', 'turn': {'id': 'tu_test', 'status': 'completed' if mode == 'steering-stop-natural' else 'interrupted'}}})
        time.sleep(60)
    if method == 'turn/steer' and steers == 2:
        while not os.path.exists(os.path.join(root, 'release')):
            time.sleep(0.005)
        emit({'method': 'turn/completed', 'params': {
            'threadId': 'th_test', 'turn': {'id': 'tu_test', 'status': 'completed'}}})
        time.sleep(60)
    if method == 'thread/start' and mode == 'publication-failed':
        time.sleep(60)
    if method == 'turn/start' and mode.startswith('steering'):
        emit({'method': 'item/agentMessage/delta', 'params': {
            'threadId': 'th_test', 'turnId': 'tu_test', 'delta': 'native turn active\n'}})
        continue
    if method == 'turn/start':
        emit({'method': 'turn/completed', 'params': {
            'threadId': 'th_test', 'turn': {'id': 'tu_test',
            'status': 'failed' if mode == 'failed' else 'completed'}}})
        time.sleep(60)
"#,
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    let pkill = root.join("bin/pkill");
    fs::write(
        &pkill,
        r#"#!/bin/sh
touch "$(dirname "$0")/../pkill-used"
exit 99
"#,
    )
    .unwrap();
    fs::set_permissions(pkill, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn agent_run_uses_application_checkout_and_leaves_git_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init_repo(root);
    seed_backend(root);
    let existing = root.join("worktrees/aa-test");
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "aa-test",
            existing.to_str().unwrap(),
        ],
    );
    fs::write(existing.join("uncommitted.txt"), "preserve me").unwrap();
    let worktrees = git(root, &["worktree", "list", "--porcelain"]);
    let branches = git(root, &["branch", "--list"]);
    let state = root.join(".state");
    fs::create_dir(&state).unwrap();
    init_repo(&state);
    let head = git(&state, &["rev-parse", "HEAD"]);
    let index = fs::read(state.join(".git/index")).unwrap();
    fs::File::create(state.join(".git/index.lock")).unwrap();
    assert!(waap(root, &["init"], "completed").status.success());
    assert!(waap(
        root,
        &["agent", "new", "--system=codex", "--name", "Test"],
        "completed"
    )
    .status
    .success());
    let args = [
        "agent",
        "prompt",
        "--delivery=start",
        "--agent-id",
        "aa-test",
        "--text",
        TASK,
    ];
    let output = waap(root, &args, "check-lifecycle");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Completed agent aa-test"));
    assert!(!stdout.contains("asap") && !stdout.contains("Delivery:"));
    let record = fs::read_to_string(state.join("agents/aa-test/agent.md")).unwrap();
    assert!(record.contains("status = \"completed\""));
    assert!(record.contains("session_id = \"th_test\""));
    fs::remove_file(root.join("backend.pid")).unwrap();
    let followup = waap(root, &args, "check-lifecycle");
    assert!(!followup.status.success(), "{followup:?}");
    assert!(
        String::from_utf8_lossy(&followup.stderr).contains("codex does not support session resume")
    );
    assert!(!root.join("backend.pid").exists());
    assert_eq!(
        fs::read_to_string(state.join("agents/aa-test/agent.md")).unwrap(),
        record
    );
    assert_eq!(git(&state, &["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read(state.join(".git/index")).unwrap(), index);
    assert!(state.join(".git/index.lock").is_file());
    assert_eq!(git(root, &["worktree", "list", "--porcelain"]), worktrees);
    assert_eq!(git(root, &["branch", "--list"]), branches);
    assert_eq!(
        fs::read_to_string(existing.join("uncommitted.txt")).unwrap(),
        "preserve me"
    );
    assert!(waap(root, &["check"], "completed").status.success());
}

#[test]
fn codex_success_failure_and_malformed_startup_reap_process() {
    for (mode, status, success) in [
        ("completed", "completed", true),
        ("failed", "failed", false),
        ("malformed", "failed", false),
        ("publication-failed", "failed", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        init_repo(root);
        seed_backend(root);
        assert!(waap(root, &["init"], mode).status.success());
        assert!(waap(
            root,
            &["agent", "new", "--system=codex", "--name", "Test"],
            mode
        )
        .status
        .success());
        let output = waap(
            root,
            &[
                "agent",
                "prompt",
                "--delivery=start",
                "--agent-id",
                "aa-test",
                "--text",
                TASK,
            ],
            mode,
        );
        assert_eq!(
            output.status.success(),
            success,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let record = fs::read_to_string(root.join(".state/agents/aa-test/agent.md")).unwrap();
        assert!(record.contains(&format!("status = \"{status}\"")));
        if mode == "publication-failed" {
            assert!(record.contains("session_id = \"existing\""));
            assert!(String::from_utf8_lossy(&output.stderr).contains("already has session id"));
        } else if mode != "malformed" {
            assert!(record.contains("session_id = \"th_test\""));
        } else {
            assert!(String::from_utf8_lossy(&output.stderr).contains("malformed JSON"));
        }
        let pid = fs::read_to_string(root.join("backend.pid")).unwrap();
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "backend was not reaped"
        );
        assert!(waap(root, &["check"], mode).status.success());
    }
}

#[test]
fn concurrent_starts_claim_once_and_sigterm_during_startup_reaps_the_child() {
    let repo = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let root = repo.path();
    init_repo(root);
    seed_backend(root);
    fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(waap(root, &["init"], "startup-held").status.success());
    assert!(waap(
        root,
        &["agent", "new", "--system=codex", "--name", "Test"],
        "startup-held"
    )
    .status
    .success());
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(root.join(".state/.waap-runtime/state.lock"))
        .unwrap();
    lock.lock().unwrap();
    let spawn = || {
        RunningChild(Some(
            waap_command(root, "startup-held", runtime.path())
                .args([
                    "agent",
                    "prompt",
                    "--delivery=start",
                    "--agent-id",
                    "aa-test",
                    "--text",
                    TASK,
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ))
    };
    let (mut a, mut b) = (spawn(), spawn());
    drop(lock);

    let mut a_rejected = false;
    wait_until(|| {
        a_rejected = a.0.as_mut().unwrap().try_wait().unwrap().is_some();
        a_rejected || b.0.as_mut().unwrap().try_wait().unwrap().is_some()
    });
    let (mut rejected, mut child) = if a_rejected { (a, b) } else { (b, a) };
    let output = rejected.0.take().unwrap().wait_with_output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("running -> running"));

    let launches = root.join("backend.pid.launches");
    wait_until(|| fs::read_to_string(&launches).is_ok_and(|text| text.ends_with('\n')));
    let pid = fs::read_to_string(root.join("backend.pid")).unwrap();
    assert_eq!(fs::read_to_string(&launches).unwrap(), format!("{pid}\n"));
    assert!(child.0.as_mut().unwrap().try_wait().unwrap().is_none());
    assert!(Command::new("kill")
        .args(["-TERM", &child.0.as_ref().unwrap().id().to_string()])
        .status()
        .unwrap()
        .success());
    wait_until(|| child.0.as_mut().unwrap().try_wait().unwrap().is_some());
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("startup interrupted"));
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
    assert_eq!(fs::read_to_string(launches).unwrap(), format!("{pid}\n"));
    assert!(
        fs::read_to_string(root.join(".state/agents/aa-test/agent.md"))
            .unwrap()
            .contains("status = \"failed\"")
    );
}

struct RunningChild(Option<std::process::Child>);

impl Drop for RunningChild {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_until(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !predicate() {
        assert!(Instant::now() < deadline, "condition did not become true");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn native_codex_steering_through_run_owner_preserves_state_output_and_cleanup() {
    for interrupt in [false, true] {
        let mut run = SteeringRun::start("steering-lifecycle");
        let before = run.snapshot();
        let prompt = "  exact\nλ 'quotes' \"double\" $(touch /never) & ; ";
        let output = run.steer(prompt).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!({"agent_id":run.agent_id, "accepted":true})
        );
        assert_eq!(run.snapshot(), before);
        if interrupt {
            run.stop();
        } else {
            let output = run.steer("second").output().unwrap();
            assert!(output.status.success(), "{output:?}");
            fs::write(run.repo.path().join("release"), "complete").unwrap();
        }
        run.finish(if interrupt { "aborted" } else { "completed" }, true);
        assert!(fs::read_to_string(run.repo.path().join("run.stdout"))
            .unwrap()
            .contains("steered output"));
        let requests = run.steering_requests();
        assert_eq!(requests.len(), if interrupt { 1 } else { 2 });
        assert_eq!(
            requests[0]["params"],
            json!({"threadId":"th_test","expectedTurnId":"tu_test",
                "input":[{"type":"text","text":prompt}]})
        );
        assert_eq!(
            run.requests()
                .iter()
                .filter(|request| request["method"] == "turn/interrupt")
                .count(),
            usize::from(interrupt)
        );
        assert!(waap(run.repo.path(), &["check"], "steering")
            .status
            .success());
    }
}

#[test]
fn both_os_signals_use_native_interrupt_and_reap_the_owned_child() {
    for signal in ["-INT", "-TERM"] {
        let mut run = SteeringRun::start("steering-lifecycle");
        let pid = run.child.0.as_ref().unwrap().id().to_string();
        assert!(Command::new("kill")
            .args([signal, &pid])
            .status()
            .unwrap()
            .success());
        run.finish("aborted", true);
        let interrupts: Vec<Value> = run
            .requests()
            .into_iter()
            .filter(|request| request["method"] == "turn/interrupt")
            .collect();
        assert_eq!(interrupts.len(), 1);
        assert_eq!(
            interrupts[0]["params"],
            json!({"threadId":"th_test","turnId":"tu_test"})
        );
    }
}

struct SteeringRun {
    repo: tempfile::TempDir,
    runtime: tempfile::TempDir,
    child: RunningChild,
    mode: &'static str,
    agent_id: String,
    socket: std::path::PathBuf,
}

impl SteeringRun {
    fn start(mode: &'static str) -> Self {
        let repo = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let root = repo.path();
        init_repo(root);
        seed_backend(root);
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(waap(root, &["init"], mode).status.success());
        assert!(waap(
            root,
            &["agent", "new", "--system=codex", "--name", mode],
            mode
        )
        .status
        .success());
        let agent_id = format!("aa-{mode}");
        let child = RunningChild(Some(
            waap_command(root, mode, runtime.path())
                .args([
                    "agent",
                    "prompt",
                    "--delivery=start",
                    "--agent-id",
                    &agent_id,
                    "--text",
                    TASK,
                ])
                .stdout(fs::File::create(root.join("run.stdout")).unwrap())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ));
        use std::os::unix::ffi::OsStrExt;
        let digest = ring::digest::digest(
            &ring::digest::SHA256,
            root.canonicalize().unwrap().as_os_str().as_bytes(),
        );
        let hash: String = digest.as_ref()[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let socket = runtime
            .path()
            .join("waap")
            .join(hash)
            .join(format!("{agent_id}.sock"));
        wait_until(|| {
            socket.exists()
                && if mode == "steering-startup" {
                    fs::read_to_string(root.join("requests.ndjson"))
                        .unwrap_or_default()
                        .contains("turn/start")
                } else {
                    fs::read_to_string(root.join("run.stdout"))
                        .unwrap()
                        .contains("native turn active")
                }
        });
        Self {
            repo,
            runtime,
            child,
            mode,
            agent_id,
            socket,
        }
    }

    fn steer(&self, prompt: &str) -> Command {
        let mut command = waap_command(self.repo.path(), self.mode, self.runtime.path());
        command.args([
            "--output-format",
            "json",
            "agent",
            "prompt",
            "--delivery=steer",
            "--agent-id",
            &self.agent_id,
            "--text",
            prompt,
        ]);
        command
    }

    fn snapshot(&self) -> (Vec<u8>, String, String) {
        let state = self.repo.path().join(".state");
        (
            fs::read(state.join(format!("agents/{}/agent.md", self.agent_id))).unwrap(),
            git(&state, &["rev-parse", "HEAD"]),
            git(&state, &["status", "--porcelain", "--", "."]),
        )
    }

    fn requests(&self) -> Vec<Value> {
        fs::read_to_string(self.repo.path().join("requests.ndjson"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn steering_requests(&self) -> Vec<Value> {
        self.requests()
            .into_iter()
            .filter(|request| request["method"] == "turn/steer")
            .collect()
    }

    fn stop(&self) {
        let stopped = waap_command(self.repo.path(), self.mode, self.runtime.path())
            .args(["agent", "stop", "--agent-id", &self.agent_id])
            .output()
            .unwrap();
        assert!(stopped.status.success(), "{stopped:?}");
    }

    fn finish(&mut self, status: &str, success: bool) {
        wait_until(|| self.child.0.as_mut().unwrap().try_wait().unwrap().is_some());
        let output = self.child.0.take().unwrap().wait_with_output().unwrap();
        assert_eq!(output.status.success(), success, "{output:?}");
        let snapshot = self.snapshot();
        let record = String::from_utf8(snapshot.0.clone()).unwrap();
        assert!(
            record.contains(&format!("status = \"{status}\"")),
            "{record}"
        );
        assert!(record.contains("session_id = \"th_test\""));
        assert!(!self.repo.path().join("pkill-used").exists());
        assert!(!self.socket.exists());
        let pid = fs::read_to_string(self.repo.path().join("backend.pid")).unwrap();
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        let later = self.steer("after exit").output().unwrap();
        assert!(!later.status.success(), "{later:?}");
        assert!(String::from_utf8_lossy(&later.stderr).contains("expected running"));
        assert_eq!(self.snapshot(), snapshot);
        for method in ["initialize", "thread/start", "turn/start"] {
            assert_eq!(
                self.requests()
                    .iter()
                    .filter(|request| request["method"] == method)
                    .count(),
                1,
            );
        }
        assert!(self.requests().iter().all(|request| matches!(
            request["method"].as_str(),
            Some(
                "initialize"
                    | "initialized"
                    | "thread/start"
                    | "turn/start"
                    | "turn/steer"
                    | "turn/interrupt"
            )
        )));
    }
}

#[test]
fn startup_steering_is_rejected_without_deferring_delivery_to_the_active_turn() {
    let mut run = SteeringRun::start("steering-startup");
    let before = run.snapshot();
    let output = run.steer("too early").output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("no_active_turn"));
    assert_eq!(run.snapshot(), before);
    fs::write(run.repo.path().join("release-start"), "activate").unwrap();
    wait_until(|| {
        fs::read_to_string(run.repo.path().join("run.stdout"))
            .unwrap()
            .contains("native turn active")
    });
    run.stop();
    run.finish("aborted", true);
    assert!(run.steering_requests().is_empty());
}

#[test]
fn native_failures_reach_cli_without_prompt_disclosure_retries_or_lifecycle_changes() {
    for (mode, diagnostic) in [
        ("steering-rejected", "backend_rejected"),
        ("steering-missing", "unsupported_backend_version"),
        ("steering-eof", "acceptance is unknown"),
        ("steering-invalid-error", "acceptance is unknown"),
    ] {
        let mut run = SteeringRun::start(mode);
        let before = run.snapshot();
        let prompt = "secret-should-not-appear-in-diagnostics";
        let output = run.steer(prompt).output().unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!stderr.contains(prompt), "{stderr}");
        assert_eq!(run.steering_requests().len(), 1);
        assert_eq!(
            run.steering_requests()[0]["params"],
            json!({
                "threadId":"th_test", "expectedTurnId":"tu_test",
                "input":[{"type":"text", "text":prompt}]
            })
        );
        if mode == "steering-eof" {
            run.finish("failed", false);
        } else {
            assert_eq!(run.snapshot(), before);
            assert!(run.socket.exists());
            run.stop();
            run.finish("aborted", true);
        }
    }
}

#[test]
fn concurrent_cli_call_is_busy_while_native_ack_and_run_output_continue() {
    let mut run = SteeringRun::start("steering-held");
    let before = run.snapshot();
    let mut first = RunningChild(Some(
        run.steer("first").stdout(Stdio::piped()).spawn().unwrap(),
    ));
    wait_until(|| run.steering_requests().len() == 1);
    let mut second = RunningChild(Some(
        run.steer("second")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    wait_until(|| {
        fs::read_to_string(run.repo.path().join("run.stdout"))
            .unwrap()
            .contains("waiting for acknowledgement")
    });
    assert!(first.0.as_mut().unwrap().try_wait().unwrap().is_none());
    wait_until(|| second.0.as_mut().unwrap().try_wait().unwrap().is_some());
    let rejected = second.0.take().unwrap().wait_with_output().unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("busy"));
    assert!(first.0.as_mut().unwrap().try_wait().unwrap().is_none());
    assert_eq!(
        run.steering_requests().len(),
        1,
        "only one native dispatch may be active"
    );
    assert_eq!(run.snapshot(), before);
    fs::write(run.repo.path().join("release-steer"), "acknowledge").unwrap();
    wait_until(|| first.0.as_mut().unwrap().try_wait().unwrap().is_some());
    let output = first.0.take().unwrap().wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"agent_id":run.agent_id, "accepted":true})
    );
    let next = run.steer("after acknowledgement").output().unwrap();
    assert!(next.status.success(), "{next:?}");
    let requests = run.steering_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["params"]["input"][0]["text"], "first");
    assert_eq!(
        requests[1]["params"]["input"][0]["text"],
        "after acknowledgement"
    );
    assert_ne!(requests[0]["id"], requests[1]["id"]);
    assert_eq!(run.snapshot(), before);
    fs::write(run.repo.path().join("release"), "complete").unwrap();
    run.finish("completed", true);
}

#[test]
fn completion_during_native_submission_reports_uncertainty_without_retry() {
    let mut run = SteeringRun::start("steering-held");
    let mut active = RunningChild(Some(
        run.steer("active").stderr(Stdio::piped()).spawn().unwrap(),
    ));
    wait_until(|| run.steering_requests().len() == 1);
    let mut pending = RunningChild(Some(
        run.steer("pending").stderr(Stdio::piped()).spawn().unwrap(),
    ));
    fs::write(
        run.repo.path().join("complete"),
        "exit before acknowledgement",
    )
    .unwrap();
    wait_until(|| active.0.as_mut().unwrap().try_wait().unwrap().is_some());
    let output = active.0.take().unwrap().wait_with_output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("acceptance is unknown"));
    wait_until(|| pending.0.as_mut().unwrap().try_wait().unwrap().is_some());
    let pending = pending.0.take().unwrap().wait_with_output().unwrap();
    assert!(!pending.status.success(), "{pending:?}");
    assert_eq!(
        run.steering_requests().len(),
        1,
        "pending calls must not dispatch after completion"
    );
    run.finish("completed", true);
}

#[test]
fn stop_all_preserves_stale_socket_and_aborts_missing_socket_alongside_live_codex() {
    let mut run = SteeringRun::start("steering-lifecycle");
    let root = run.repo.path();
    let state = root.join(".state");
    for (id, status, system) in [
        ("aa-000legacy", "running", "claude"),
        ("aa-ready", "ready", "codex"),
    ] {
        let dir = state.join("agents").join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("agent.md"), format!("+++\ncreation_date = 2026-06-18T15:00:34Z\nstatus = \"{status}\"\nsystem = \"{system}\"\n+++\n")).unwrap();
    }
    let legacy = state.join("agents/aa-000legacy/agent.md");
    let contents = fs::read_to_string(&legacy).unwrap().replace(
        "status = \"running\"",
        "status = \"running\"\nsession_id = \"ses_claude\"",
    );
    fs::write(&legacy, contents).unwrap();

    // A stale existing socket still blocks stop-all without mutating state.
    let stale_socket = run.socket.parent().unwrap().join("aa-000legacy.sock");
    drop(std::os::unix::net::UnixDatagram::bind(&stale_socket).unwrap());
    let output = waap_command(root, run.mode, run.runtime.path())
        .args(["--output-format", "json", "agent", "stop"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("aa-000legacy") && stderr.contains("stale endpoint"),
        "{stderr}"
    );
    assert!(
        fs::read_to_string(state.join("agents/aa-000legacy/agent.md"))
            .unwrap()
            .contains("status = \"running\"")
    );
    assert!(fs::read_to_string(state.join("agents/aa-ready/agent.md"))
        .unwrap()
        .contains("status = \"ready\""));

    // Once the socket is absent (ENOENT), stop-all aborts the missing-socket record
    // and still dispatches native stop to the live Codex run.
    fs::remove_file(&stale_socket).unwrap();
    let output = waap_command(root, run.mode, run.runtime.path())
        .args(["--output-format", "json", "agent", "stop"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let stopped = report["stopped_agents"].as_array().unwrap();
    assert_eq!(stopped.len(), 2);
    assert_eq!(stopped[0]["agent_id"], "aa-000legacy");
    assert_eq!(stopped[0]["metadata"]["status"], "aborted");
    assert_eq!(stopped[1]["agent_id"], run.agent_id);
    assert!(fs::read_to_string(&legacy)
        .unwrap()
        .contains("status = \"aborted\""));
    assert!(fs::read_to_string(state.join("agents/aa-ready/agent.md"))
        .unwrap()
        .contains("status = \"ready\""));
    run.finish("aborted", true);
    let interrupts: Vec<_> = run
        .requests()
        .into_iter()
        .filter(|r| r["method"] == "turn/interrupt")
        .collect();
    assert_eq!(interrupts.len(), 1);
}

#[test]
fn failed_native_stop_remains_failed_and_cleans_up() {
    for mode in [
        "steering-stop-rejected",
        "steering-stop-eof",
        "steering-stop-malformed",
    ] {
        let mut run = SteeringRun::start(mode);
        let output = waap_command(run.repo.path(), mode, run.runtime.path())
            .args(["agent", "stop", "--agent-id", &run.agent_id])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty());
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(
            diagnostic.contains(if mode.ends_with("rejected") {
                "backend_rejected"
            } else {
                "acceptance is unknown"
            }),
            "{diagnostic}"
        );
        run.finish("failed", false);
    }
}

#[test]
fn stop_before_turn_id_waits_for_native_acceptance() {
    let mut run = SteeringRun::start("steering-startup");
    let mut stop = RunningChild(Some(
        waap_command(run.repo.path(), run.mode, run.runtime.path())
            .args(["agent", "stop", "--agent-id", &run.agent_id])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    thread::sleep(Duration::from_millis(50));
    assert!(stop.0.as_mut().unwrap().try_wait().unwrap().is_none());
    assert!(!run
        .requests()
        .iter()
        .any(|r| r["method"] == "turn/interrupt"));
    fs::write(run.repo.path().join("release-start"), "go").unwrap();
    wait_until(|| stop.0.as_mut().unwrap().try_wait().unwrap().is_some());
    let output = stop.0.take().unwrap().wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    run.finish("aborted", true);
}

#[test]
fn stop_does_not_wait_for_pending_steering_acknowledgement() {
    let mut run = SteeringRun::start("steering-pending");
    let mut steer = RunningChild(Some(
        run.steer("pending")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    wait_until(|| run.steering_requests().len() == 1);
    run.stop();
    run.finish("aborted", true);
    wait_until(|| steer.0.as_mut().unwrap().try_wait().unwrap().is_some());
    let output = steer.0.take().unwrap().wait_with_output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("acceptance is unknown"));
    assert_eq!(
        run.requests()
            .iter()
            .filter(|r| r["method"] == "turn/start")
            .count(),
        1
    );
}

#[test]
fn stop_waits_for_ack_after_completion_and_releases_state_lock() {
    let mut run = SteeringRun::start("steering-stop-complete-first");
    let mut stop = RunningChild(Some(
        waap_command(run.repo.path(), run.mode, run.runtime.path())
            .args([
                "--output-format",
                "json",
                "agent",
                "stop",
                "--agent-id",
                &run.agent_id,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    wait_until(|| {
        run.requests()
            .iter()
            .any(|r| r["method"] == "turn/interrupt")
    });
    assert!(stop.0.as_mut().unwrap().try_wait().unwrap().is_none());
    let before = run.snapshot();
    let mut writer = RunningChild(Some(
        waap_command(run.repo.path(), run.mode, run.runtime.path())
            .args(["agent", "new", "--name", "Concurrent writer"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    wait_until(|| writer.0.as_mut().unwrap().try_wait().unwrap().is_some());
    let output = writer.0.take().unwrap().wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        run.snapshot().0,
        before.0,
        "stop must not persist terminal state"
    );
    assert!(stop.0.as_mut().unwrap().try_wait().unwrap().is_none());
    fs::write(run.repo.path().join("release-interrupt"), "acknowledge").unwrap();
    wait_until(|| stop.0.as_mut().unwrap().try_wait().unwrap().is_some());
    let output = stop.0.take().unwrap().wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report.get("commit").is_none());
    assert_eq!(report["stopped_agents"][0]["agent_id"], run.agent_id);
    run.finish("aborted", true);
}

#[test]
fn accepted_stop_preserves_racing_natural_completion() {
    let mut run = SteeringRun::start("steering-stop-natural");
    run.stop();
    run.finish("completed", true);
    assert_eq!(
        run.requests()
            .iter()
            .filter(|r| r["method"] == "turn/interrupt")
            .count(),
        1
    );
}

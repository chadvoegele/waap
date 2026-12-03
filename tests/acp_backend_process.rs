mod common;

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};

const ID: &str = "aa-acp-test";
const SESSION: &str = "fixture-session-雪";
const TASK: &str = "  # Test 雪\n\n'quoted' `$HOME`\n";
const STREAMED: &str = " §first  second雪 ";
const LIMIT: Duration = Duration::from_secs(10);

struct Project {
    scratch: TempDir,
    repo: PathBuf,
    state: PathBuf,
}

impl Project {
    fn new() -> Self {
        let scratch = tempdir().unwrap();
        let repo = scratch.path().join("repo");
        fs::create_dir(&repo).unwrap();
        common::init_repo(&repo);
        let runtime = scratch.path().join("runtime");
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let state = scratch.path().join("state");
        let project = Self {
            scratch,
            repo,
            state,
        };
        assert_ok(project.cli().arg("init").output().unwrap());
        project
    }

    fn file(&self, name: &str) -> PathBuf {
        self.scratch.path().join(name)
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_waap"));
        common::isolate_git_config(&mut command);
        command
            .current_dir(&self.repo)
            .args(["--output-format", "json", "--waap-root"])
            .arg(&self.state)
            .env("XDG_RUNTIME_DIR", self.file("runtime"))
            .env_remove("WAAP_ACP_COMMAND")
            .stdin(Stdio::null());
        command
    }

    fn register(&self) {
        assert_ok(
            self.cli()
                .args(["agent", "new", "--system=acp", "--name=acp-test"])
                .output()
                .unwrap(),
        );
        self.assert_record("ready", None);
    }

    fn record(&self) -> PathBuf {
        self.state.join("agents").join(ID).join("agent.md")
    }

    fn assert_record(&self, status: &str, session: Option<&str>) {
        let record = fs::read_to_string(self.record()).unwrap();
        assert!(record.contains("system = \"acp\""), "{record}");
        assert!(
            record.contains(&format!("status = \"{status}\"")),
            "{record}"
        );
        match session {
            Some(id) => assert!(
                record.contains(&format!("session_id = \"{id}\"")),
                "{record}"
            ),
            None => assert!(!record.contains("session_id"), "{record}"),
        }
    }

    fn socket(&self) -> PathBuf {
        let repo = self.repo.canonicalize().unwrap();
        let digest = ring::digest::digest(&ring::digest::SHA256, repo.as_os_str().as_bytes());
        let hash: String = digest.as_ref()[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        self.file("runtime/waap")
            .join(hash)
            .join(format!("{ID}.sock"))
    }

    fn launch(&self, mode: &str, cwd: &Path, task: &str, delivery: &str) -> Owner {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-acp-server.py");
        let script = self.file("script with spaces.py");
        fs::copy(fixture, &script).unwrap();
        fs::write(self.file("task"), task).unwrap();
        let launch = format!(
            r#"python3 '{}' quoted\ words '' $HOME ; * $(id)"#,
            script.display()
        );
        let child = self
            .cli()
            .current_dir(cwd)
            .env("WAAP_ACP_COMMAND", launch)
            .env("FAKE_ACP_ROOT", self.scratch.path())
            .env("FAKE_ACP_MODE", mode)
            .env("FAKE_ACP_RECORD", self.record())
            .env("FAKE_ACP_INHERITED", "kept")
            .args(["agent", "prompt", "--agent-id", ID, "--delivery", delivery])
            .stdin(File::open(self.file("task")).unwrap())
            .stdout(File::create(self.file("stdout")).unwrap())
            .stderr(File::create(self.file("stderr")).unwrap())
            .spawn()
            .unwrap();
        Owner {
            child,
            artifacts: self.scratch.path().to_owned(),
        }
    }

    fn received(&self) -> Vec<Value> {
        read_json_lines(&self.file("received"))
    }

    fn assert_cleaned_up(&self) {
        assert!(!self.socket().exists());
        let launches = read_json_lines(&self.file("launches"));
        assert_eq!(launches.len(), 1);
        #[cfg(target_os = "linux")]
        assert!(!Path::new("/proc")
            .join(launches[0]["pid"].to_string())
            .exists());
    }
}

struct Owner {
    child: Child,
    artifacts: PathBuf,
}

impl Owner {
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&fs::read(self.artifacts.join("stdout")).unwrap()).into_owned()
    }

    fn signal(&self, signal: libc::c_int) {
        // Address WAAP only, not its child or the test's process group.
        assert_eq!(
            unsafe { libc::kill(self.child.id() as libc::pid_t, signal) },
            0
        );
    }

    fn finish(mut self) -> (ExitStatus, String, String) {
        let mut status = None;
        wait_for("owning invocation to exit", || {
            status = self.child.try_wait().unwrap();
            status.is_some()
        });
        (
            status.unwrap(),
            self.stdout(),
            fs::read_to_string(self.artifacts.join("stderr")).unwrap(),
        )
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            if let Ok(data) = fs::read(self.artifacts.join("launches")) {
                for launch in data
                    .split(|byte| *byte == b'\n')
                    .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
                {
                    if let Some(pid) = launch["pid"].as_i64() {
                        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
                    }
                }
            }
        }
    }
}

fn read_json_lines(path: &Path) -> Vec<Value> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!("could not read {}: {error}", path.display()),
    };
    contents
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn wait_for(description: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn assert_ok(output: Output) -> Output {
    assert!(output.status.success(), "{output:?}");
    output
}

fn assert_rejected(output: Output, detail: &str) {
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(detail),
        "expected {detail:?} in stderr: {output:?}"
    );
}

#[test]
fn registration_and_invalid_commands_do_not_launch_or_claim() {
    let project = Project::new();
    project.register();
    let sentinel = project.file("sentinel");
    assert_ok(
        project
            .cli()
            .env(
                "WAAP_ACP_COMMAND",
                format!("touch '{}'", sentinel.display()),
            )
            .args(["agent", "new", "--system=acp", "--name=sentinel"])
            .output()
            .unwrap(),
    );
    assert!(!sentinel.exists());
    assert_rejected(
        project
            .cli()
            .args(["agent", "new", "--system=acp", "--model=example"])
            .output()
            .unwrap(),
        "only supported with --system claude, codex, or pi",
    );
    assert_rejected(
        project
            .cli()
            .args(["agent", "new", "--system=acp", "--reasoning-effort=high"])
            .output()
            .unwrap(),
        "only supported with --system claude, codex, or pi",
    );

    let before = fs::read(project.record()).unwrap();
    let nonunicode = OsString::from_vec(vec![0xff]);
    for value in [
        None,
        Some(OsStr::new(" \t")),
        Some(OsStr::new("agy 'acp")),
        Some(OsStr::new("'' acp")),
        Some(nonunicode.as_os_str()),
    ] {
        let mut command = project.cli();
        if let Some(value) = value {
            command.env("WAAP_ACP_COMMAND", value);
        }
        assert_rejected(
            command
                .args(["agent", "prompt", "--agent-id", ID, "--text=test"])
                .output()
                .unwrap(),
            "set WAAP_ACP_COMMAND",
        );
        assert_eq!(fs::read(project.record()).unwrap(), before);
        assert!(!project.socket().exists());
    }

    let pi = assert_ok(
        project
            .cli()
            .env("WAAP_ACP_COMMAND", "'")
            .args(["agent", "new", "--name=default"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&pi.stdout).unwrap()["metadata"]["system"],
        "pi"
    );
    assert_ok(
        project
            .cli()
            .args(["agent", "stop", "--agent-id", ID])
            .output()
            .unwrap(),
    );
    project.assert_record("aborted", None);
    assert!(!project.file("launches").exists());
}

#[test]
fn a_syntactically_valid_missing_executable_fails_after_claim() {
    let project = Project::new();
    project.register();
    let output = project
        .cli()
        .env(
            "WAAP_ACP_COMMAND",
            format!("'{}'", project.file("missing").display()),
        )
        .args(["agent", "prompt", "--agent-id", ID, "--text=test"])
        .output()
        .unwrap();
    assert_rejected(output, "check that WAAP_ACP_COMMAND names an executable");
    project.assert_record("failed", None);
    assert!(!project.socket().exists());
}

#[test]
fn streams_matching_text_before_settlement_from_the_invoking_checkout() {
    for (mode, status, delivery) in [
        ("completed", "completed", "start"),
        ("cancelled", "aborted", "asap"),
    ] {
        let project = Project::new();
        project.register();
        let worktree = project.file("linked-worktree");
        common::git(
            &project.repo,
            &["worktree", "add", "--detach", worktree.to_str().unwrap()],
        );
        let invocation = worktree.join("subdir");
        fs::create_dir(&invocation).unwrap();
        let owner = project.launch(mode, &invocation, TASK, delivery);
        wait_for("assistant text without a newline", || {
            owner.stdout().ends_with(STREAMED)
        });
        project.assert_record("running", Some(SESSION));
        let launches = read_json_lines(&project.file("launches"));
        assert_eq!(
            launches[0]["cwd"],
            worktree.canonicalize().unwrap().to_str().unwrap()
        );
        assert_eq!(launches[0]["inherited"], "kept");
        assert_eq!(
            launches[0]["args"],
            json!(["quoted words", "", "$HOME", ";", "*", "$(id)"])
        );
        let frames = project.received();
        assert_eq!(frames.len(), 6);
        assert_eq!(
            frames[2]["params"]["prompt"],
            json!([{"type":"text","text":TASK}])
        );

        assert_active_rejections(&project);
        for operation in [
            json!({"method":"steer","prompt":"ignored"}),
            json!({"method":"stop"}),
        ] {
            assert_control_rejected(&project.socket(), operation);
        }
        assert_eq!(project.received(), frames);
        fs::write(project.file("release"), "").unwrap();
        let (exit, stdout, stderr) = owner.finish();
        assert!(exit.success(), "stdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.contains(STREAMED));
        for noise in [
            "WRONG SESSION",
            "THOUGHT",
            "USER CHUNK",
            "fixture stderr marker",
        ] {
            assert!(!stdout.contains(noise), "{stdout}");
        }
        assert!(stderr.contains("fixture stderr marker"), "{stderr}");
        project.assert_record(status, Some(SESSION));
        if mode == "completed" {
            assert!(project.file("closed").exists());
        }
        let before = fs::read(project.record()).unwrap();
        assert_rejected(
            project
                .cli()
                .args(["agent", "prompt", "--agent-id", ID, "--text=follow-up"])
                .output()
                .unwrap(),
            "create a fresh ACP agent",
        );
        assert_eq!(fs::read(project.record()).unwrap(), before);
        assert_eq!(project.received(), frames);
        project.assert_cleaned_up();
    }
}

fn assert_active_rejections(project: &Project) {
    let before = fs::read(project.record()).unwrap();
    for (delivery, detail) in [
        ("steer", "acp: steering"),
        ("asap", "acp: steering"),
        ("start", "running -> running"),
    ] {
        assert_rejected(
            project
                .cli()
                .args([
                    "agent",
                    "prompt",
                    "--agent-id",
                    ID,
                    "--delivery",
                    delivery,
                    "--text=not delivered",
                ])
                .output()
                .unwrap(),
            detail,
        );
    }
    for args in [
        vec!["agent", "stop", "--agent-id", ID],
        vec!["agent", "stop"],
    ] {
        assert_rejected(
            project.cli().args(args).output().unwrap(),
            "interrupt the owning invocation",
        );
    }
    assert_eq!(fs::read(project.record()).unwrap(), before);
}

fn assert_control_rejected(socket: &Path, mut request: Value) {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.set_read_timeout(Some(LIMIT)).unwrap();
    request["version"] = json!(1);
    request["request_id"] = json!(uuid::Uuid::new_v4().to_string());
    writeln!(stream, "{request}").unwrap();
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response).unwrap();
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["accepted"], false);
    assert_eq!(response["error"]["code"], "not_implemented");
}

#[test]
fn protocol_failures_reap_and_retain_only_published_session_ids() {
    for (mode, stage, detail, count) in [
        ("bad-version", "initialize", "expected protocolVersion 1", 1),
        ("malformed", "initialize", "invalid JSON-RPC frame", 1),
        ("error:initialize", "initialize", "error -32001", 1),
        (
            "no-session",
            "session/new",
            "expected a nonempty sessionId",
            2,
        ),
        ("error:session/new", "session/new", "error -32001", 2),
        ("error:session/prompt", "session/prompt", "error -32001", 3),
        ("early-eof", "session/prompt", "closed before response", 3),
    ] {
        let project = Project::new();
        project.register();
        let (exit, stdout, stderr) = project.launch(mode, &project.repo, TASK, "start").finish();
        assert!(
            !exit.success() && stderr.contains(&format!("acp {stage}:")) && stderr.contains(detail),
            "{mode}: {stderr}"
        );
        assert!(!stderr.contains("private"), "{stderr}");
        if mode == "early-eof" {
            assert!(stdout.contains("text without settlement"));
        }
        project.assert_record("failed", (count == 3).then_some(SESSION));
        assert_eq!(project.received().len(), count);
        project.assert_cleaned_up();
    }
}

#[test]
fn publication_and_bind_failures_never_submit_the_prompt() {
    for (mode, detail, session) in [
        ("publication-failed", "already has session id", "existing"),
        ("bind-failed", "failed to bind control socket", SESSION),
    ] {
        let project = Project::new();
        project.register();
        if mode == "bind-failed" {
            let socket = project.socket();
            for directory in [
                socket.parent().unwrap().parent().unwrap(),
                socket.parent().unwrap(),
            ] {
                fs::create_dir(directory).unwrap();
                fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::write(socket, "existing endpoint").unwrap();
        }
        let (exit, _, stderr) = project.launch(mode, &project.repo, TASK, "start").finish();
        assert!(
            !exit.success() && stderr.contains(detail),
            "{mode}: {stderr}"
        );
        project.assert_record("failed", Some(session));
        assert_eq!(project.received().len(), 2);
        assert!(project.file("closed").exists());
        if mode == "bind-failed" {
            assert_eq!(
                fs::read_to_string(project.socket()).unwrap(),
                "existing endpoint"
            );
            fs::remove_file(project.socket()).unwrap();
        }
        project.assert_cleaned_up();
    }
}

#[test]
fn owner_signals_interrupt_startup_and_active_transport_and_reap_the_child() {
    for (mode, signal, count) in [
        ("hold-initialize", libc::SIGTERM, 1),
        ("hold-new", libc::SIGINT, 2),
        ("hold-prompt", libc::SIGTERM, 6),
        ("blocked-prompt-write", libc::SIGINT, 2),
    ] {
        let project = Project::new();
        project.register();
        let task = if mode == "blocked-prompt-write" {
            "x".repeat(1024 * 1024)
        } else {
            TASK.to_owned()
        };
        let owner = project.launch(mode, &project.repo, &task, "start");
        wait_for(mode, || match mode {
            "hold-prompt" => owner.stdout().ends_with(STREAMED),
            "blocked-prompt-write" => project.file("prompt-pipe-readable").exists(),
            _ => fs::read_to_string(project.file("received"))
                .is_ok_and(|frames| frames.matches('\n').count() == count),
        });
        let in_prompt = matches!(mode, "hold-prompt" | "blocked-prompt-write");
        project.assert_record("running", in_prompt.then_some(SESSION));
        assert_active_rejections(&project);
        owner.signal(signal);
        let (exit, stdout, stderr) = owner.finish();
        assert_eq!(exit.success(), in_prompt, "{mode}: {stdout}\n{stderr}");
        if !in_prompt {
            let stage = if mode == "hold-initialize" {
                "initialize"
            } else {
                "session/new"
            };
            assert!(
                stderr.contains(&format!("acp {stage}: startup interrupted")),
                "{stderr}"
            );
        }
        project.assert_record(
            if in_prompt { "aborted" } else { "failed" },
            in_prompt.then_some(SESSION),
        );
        assert_eq!(project.received().len(), count);
        project.assert_cleaned_up();
    }
}

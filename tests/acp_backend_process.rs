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
        self.register_with_options(None, None);
    }

    fn register_with_options(&self, model: Option<&str>, effort: Option<&str>) {
        let mut command = self.cli();
        command.args(["agent", "new", "--system=acp", "--name=acp-test"]);
        if let Some(model) = model {
            command.args(["--model", model]);
        }
        if let Some(effort) = effort {
            command.args(["--reasoning-effort", effort]);
        }
        assert_ok(command.output().unwrap());
        self.assert_record("ready", None);
        let record = fs::read_to_string(self.record()).unwrap();
        match model {
            Some(model) => assert!(record.contains(&format!("model = \"{model}\"")), "{record}"),
            None => assert!(!record.contains("model ="), "{record}"),
        }
        match effort {
            Some(effort) => assert!(
                record.contains(&format!("reasoning_effort = \"{effort}\"")),
                "{record}"
            ),
            None => assert!(!record.contains("reasoning_effort ="), "{record}"),
        }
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
        self.launch_turn("new", mode, cwd, task, delivery)
    }

    fn launch_resume(&self, mode: &str, cwd: &Path, task: &str, delivery: &str) -> Owner {
        self.launch_turn("resume", mode, cwd, task, delivery)
    }

    fn launch_turn(&self, turn: &str, mode: &str, cwd: &Path, task: &str, delivery: &str) -> Owner {
        self.launch_turn_with_config(turn, mode, None, cwd, task, delivery)
    }

    fn launch_turn_with_config(
        &self,
        turn: &str,
        mode: &str,
        config: Option<&str>,
        cwd: &Path,
        task: &str,
        delivery: &str,
    ) -> Owner {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-acp-server.py");
        let script = self.file("script with spaces.py");
        fs::copy(fixture, &script).unwrap();
        fs::write(self.file("task"), task).unwrap();
        let _ = fs::remove_file(self.file("closed"));
        let _ = fs::remove_file(self.file("release"));
        let launch = format!(
            r#"python3 '{}' quoted\ words '' $HOME ; * $(id)"#,
            script.display()
        );
        let mut command = self.cli();
        command
            .current_dir(cwd)
            .env("WAAP_ACP_COMMAND", launch)
            .env("FAKE_ACP_ROOT", self.scratch.path())
            .env("FAKE_ACP_MODE", mode)
            .env("FAKE_ACP_TURN", turn)
            .env("FAKE_ACP_RECORD", self.record())
            .env("FAKE_ACP_INHERITED", "kept")
            .args(["agent", "prompt", "--agent-id", ID, "--delivery", delivery])
            .stdin(File::open(self.file("task")).unwrap())
            .stdout(File::create(self.file("stdout")).unwrap())
            .stderr(File::create(self.file("stderr")).unwrap());
        if let Some(config) = config {
            command.env("FAKE_ACP_CONFIG", config);
        }
        let child = command.spawn().unwrap();
        Owner {
            child,
            artifacts: self.scratch.path().to_owned(),
        }
    }

    fn received(&self) -> Vec<Value> {
        read_json_lines(&self.file("received"))
    }

    fn assert_cleaned_up(&self) {
        self.assert_launches_cleaned_up(1);
    }

    fn assert_launches_cleaned_up(&self, expected_launches: usize) {
        assert!(!self.socket().exists());
        let launches = read_json_lines(&self.file("launches"));
        assert_eq!(launches.len(), expected_launches);
        #[cfg(target_os = "linux")]
        for launch in launches {
            assert!(!Path::new("/proc").join(launch["pid"].to_string()).exists());
        }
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

fn assert_invalid_commands_rejected(project: &Project) {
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
            .args([
                "agent",
                "new",
                "--system=acp",
                "--name=sentinel",
                "--model=gemini-4-neon",
                "--reasoning-effort=high",
            ])
            .output()
            .unwrap(),
    );
    assert!(!sentinel.exists());
    let sentinel_record =
        fs::read_to_string(project.state.join("agents/aa-sentinel/agent.md")).unwrap();
    assert!(sentinel_record.contains("system = \"acp\""));
    assert!(sentinel_record.contains("model = \"gemini-4-neon\""));
    assert!(sentinel_record.contains("reasoning_effort = \"high\""));
    assert!(!sentinel_record.contains("session_id"));
    assert_ok(project.cli().arg("check").output().unwrap());
    assert_rejected(
        project
            .cli()
            .args(["agent", "new", "--system=acp", "--model= "])
            .output()
            .unwrap(),
        "model must not be empty",
    );

    assert_invalid_commands_rejected(&project);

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
    let aborted_before = fs::read(project.record()).unwrap();
    assert_rejected(
        project
            .cli()
            .env(
                "WAAP_ACP_COMMAND",
                format!("touch '{}'", sentinel.display()),
            )
            .args(["agent", "prompt", "--agent-id", ID, "--text=follow-up"])
            .output()
            .unwrap(),
        "has no saved session to resume",
    );
    assert_eq!(fs::read(project.record()).unwrap(), aborted_before);
    assert!(!sentinel.exists());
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

        assert_active_prompt_rejections(&project);
        assert_control_rejected(
            &project.socket(),
            json!({"method":"steer","prompt":"ignored"}),
        );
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
        assert_invalid_commands_rejected(&project);
        assert_eq!(project.received(), frames);
        project.assert_cleaned_up();
    }
}

fn finish_streamed_turn(project: &Project, owner: Owner, expected_status: &str) {
    wait_for("streamed output", || owner.stdout().ends_with(STREAMED));
    project.assert_record("running", Some(SESSION));
    assert_active_prompt_rejections(project);
    fs::write(project.file("release"), "").unwrap();
    let (exit, stdout, stderr) = owner.finish();
    assert!(exit.success(), "stdout: {stdout}\nstderr: {stderr}");
    assert!(!stdout.contains("HISTORY BEFORE PROMPT"), "{stdout}");
    project.assert_record(expected_status, Some(SESSION));
}

fn assert_turn_requests(project: &Project, method: &str, task: &str) {
    let frames = project.received();
    let methods: Vec<_> = frames
        .iter()
        .filter_map(|frame| frame["method"].as_str())
        .collect();
    assert_eq!(methods, ["initialize", method, "session/prompt"]);
    let prompt = frames
        .iter()
        .find(|frame| frame["method"] == "session/prompt")
        .unwrap();
    assert_eq!(
        prompt["params"],
        json!({"sessionId":SESSION,"prompt":[{"type":"text","text":task}]})
    );
}

#[test]
fn resume_completed_session_in_another_worktree() {
    let project = Project::new();
    project.register();
    let first = project.launch("completed", &project.repo, TASK, "start");
    finish_streamed_turn(&project, first, "completed");
    assert_turn_requests(&project, "session/new", TASK);
    fs::remove_file(project.file("received")).unwrap();

    let worktree = project.file("resume-worktree");
    common::git(
        &project.repo,
        &["worktree", "add", "--detach", worktree.to_str().unwrap()],
    );
    let subdir = worktree.join("nested");
    fs::create_dir(&subdir).unwrap();
    let followup = "  # Follow-up 雪\n\n`$HOME` 'literal'\n";
    let second = project.launch_resume("cancelled", &subdir, followup, "asap");
    finish_streamed_turn(&project, second, "aborted");
    assert_turn_requests(&project, "session/resume", followup);
    let launches = read_json_lines(&project.file("launches"));
    assert_eq!(
        launches.last().unwrap()["cwd"],
        json!(worktree.canonicalize().unwrap())
    );
    project.assert_launches_cleaned_up(2);
}

#[test]
fn resume_aborted_session_after_interrupt() {
    let project = prepare_resume("aborted");
    let owner = project.launch_resume("hold-prompt", &project.repo, TASK, "start");
    wait_for("resumed turn streamed output", || {
        owner.stdout().ends_with(STREAMED)
    });
    owner.signal(libc::SIGINT);
    let (exit, stdout, stderr) = owner.finish();
    assert!(exit.success(), "stdout: {stdout}\nstderr: {stderr}");
    project.assert_record("aborted", Some(SESSION));
    assert_turn_requests(&project, "session/resume", TASK);
    fs::remove_file(project.file("received")).unwrap();

    let followup = "Follow-up after signal abort";
    let resumed = project.launch_resume("completed", &project.repo, followup, "asap");
    finish_streamed_turn(&project, resumed, "completed");
    assert_turn_requests(&project, "session/resume", followup);
    assert!(project.file("closed").exists());
    project.assert_launches_cleaned_up(2);
}

#[test]
fn reject_servers_without_resume_support() {
    for mode in [
        "cap:omitted",
        "cap:empty",
        "cap:load-only",
        "cap:resume-null",
        "cap:resume-false",
    ] {
        assert_resume_failure(
            mode,
            "session/resume",
            "does not advertise sessionCapabilities.resume",
            1,
        );
    }
}

#[test]
fn retain_session_on_protocol_failure() {
    for (mode, stage, detail, count) in [
        (
            "cap:malformed",
            "initialize",
            "expected sessionCapabilities.resume to be an object",
            1,
        ),
        ("error:session/resume", "session/resume", "error -32001", 2),
        ("resume-eof", "session/resume", "closed before response", 2),
        (
            "resume-non-object",
            "session/resume",
            "expected a JSON object from session/resume",
            2,
        ),
        (
            "resume-wrong-session",
            "session/resume",
            "different sessionId from session/resume",
            2,
        ),
        ("error:session/prompt", "session/prompt", "error -32001", 3),
    ] {
        assert_resume_failure(mode, stage, detail, count);
    }
}

fn assert_resume_failure(mode: &str, stage: &str, detail: &str, count: usize) {
    let project = prepare_resume("completed");
    let (exit, _, stderr) = project
        .launch_resume(mode, &project.repo, TASK, "start")
        .finish();
    assert!(
        !exit.success() && stderr.contains(&format!("acp {stage}:")) && stderr.contains(detail),
        "{mode}: {stderr}"
    );
    assert!(!stderr.contains("private"), "{mode}: {stderr}");
    project.assert_record("failed", Some(SESSION));
    let frames = project.received();
    assert_eq!(frames.len(), count, "{mode}: {frames:?}");
    assert!(!frames
        .iter()
        .any(|frame| frame["method"] == "session/new" || frame["method"] == "session/load"));
    if mode != "resume-eof" && mode != "error:session/prompt" {
        assert!(project.file("closed").exists(), "{mode}");
    }
    project.assert_cleaned_up();
}

#[test]
fn reject_retry_after_failed_resume() {
    let project = prepare_resume("failed");
    let failed_before = fs::read(project.record()).unwrap();
    assert_rejected(
        project
            .cli()
            .env("WAAP_ACP_COMMAND", "agy acp")
            .args(["agent", "prompt", "--agent-id", ID, "--text=retry"])
            .output()
            .unwrap(),
        "failed -> running",
    );
    assert_eq!(fs::read(project.record()).unwrap(), failed_before);
}

#[test]
fn retain_session_on_resume_bind_failure() {
    let project = prepare_resume("aborted");
    let socket = project.socket();
    for directory in [
        socket.parent().unwrap().parent().unwrap(),
        socket.parent().unwrap(),
    ] {
        fs::create_dir(directory).unwrap();
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(&socket, "existing endpoint").unwrap();
    let (exit, _, stderr) = project
        .launch_resume("bind-failed", &project.repo, TASK, "asap")
        .finish();
    assert!(!exit.success() && stderr.contains("failed to bind control socket"));
    project.assert_record("failed", Some(SESSION));
    assert_eq!(project.received().len(), 2);
    assert!(project.file("closed").exists());
    fs::remove_file(socket).unwrap();
    project.assert_cleaned_up();
}

#[test]
fn retain_session_on_interrupted_resume() {
    let project = prepare_resume("completed");
    let owner = project.launch_resume("hold-resume", &project.repo, TASK, "start");
    wait_for("session/resume received", || {
        fs::read_to_string(project.file("received"))
            .is_ok_and(|frames| frames.matches('\n').count() == 2)
    });
    project.assert_record("running", Some(SESSION));
    owner.signal(libc::SIGTERM);
    let (exit, _, stderr) = owner.finish();
    assert!(!exit.success());
    assert!(
        stderr.contains("acp session/resume: startup interrupted"),
        "{stderr}"
    );
    project.assert_record("failed", Some(SESSION));
    assert_eq!(project.received().len(), 2);
    project.assert_cleaned_up();
}

#[test]
fn retain_session_on_resume_spawn_failure() {
    let project = prepare_resume("completed");
    let output = project
        .cli()
        .env(
            "WAAP_ACP_COMMAND",
            format!("'{}'", project.file("missing").display()),
        )
        .args(["agent", "prompt", "--agent-id", ID, "--text=follow-up"])
        .output()
        .unwrap();
    assert_rejected(output, "check that WAAP_ACP_COMMAND names an executable");
    project.assert_record("failed", Some(SESSION));
    assert!(!project.socket().exists());
}

fn prepare_resume(status: &str) -> Project {
    prepare_resume_with_options(status, None, None)
}

fn prepare_resume_with_options(status: &str, model: Option<&str>, effort: Option<&str>) -> Project {
    let project = Project::new();
    project.register_with_options(model, effort);
    let session = SESSION;
    let contents = fs::read_to_string(project.record()).unwrap().replace(
        "status = \"ready\"\n",
        &format!("status = \"{status}\"\nsession_id = \"{session}\"\n"),
    );
    fs::write(project.record(), contents).unwrap();
    project.assert_record(status, Some(session));
    project
}

fn assert_active_prompt_rejections(project: &Project) {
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
        assert_active_prompt_rejections(&project);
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

fn set_config_calls(project: &Project) -> Vec<(String, String)> {
    project
        .received()
        .into_iter()
        .filter(|frame| frame["method"] == "session/set_config_option")
        .map(|frame| {
            assert_eq!(frame["params"]["sessionId"], SESSION);
            (
                frame["params"]["configId"].as_str().unwrap().to_owned(),
                frame["params"]["value"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn request_methods(project: &Project) -> Vec<String> {
    project
        .received()
        .into_iter()
        .filter_map(|frame| frame["method"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn applies_model_and_effort_on_fresh_and_reapplies_after_resume_reset() {
    let project = Project::new();
    project.register_with_options(Some("gemini-4-neon"), Some("high"));

    let first = project.launch_turn_with_config(
        "new",
        "completed",
        Some("reset"),
        &project.repo,
        TASK,
        "start",
    );
    finish_streamed_turn(&project, first, "completed");
    assert_eq!(
        request_methods(&project),
        [
            "initialize",
            "session/new",
            "session/set_config_option",
            "session/set_config_option",
            "session/prompt",
        ]
    );
    assert_eq!(
        set_config_calls(&project),
        [
            ("selected_model".to_owned(), "gemini-4-neon".to_owned()),
            ("thinking_level".to_owned(), "high".to_owned()),
        ]
    );

    fs::remove_file(project.file("received")).unwrap();
    let second = project.launch_turn_with_config(
        "resume",
        "completed",
        Some("reset"),
        &project.repo,
        "Follow-up turn",
        "asap",
    );
    finish_streamed_turn(&project, second, "completed");
    assert_eq!(
        request_methods(&project),
        [
            "initialize",
            "session/resume",
            "session/set_config_option",
            "session/set_config_option",
            "session/prompt",
        ]
    );
    assert_eq!(
        set_config_calls(&project),
        [
            ("selected_model".to_owned(), "gemini-4-neon".to_owned()),
            ("thinking_level".to_owned(), "high".to_owned()),
        ]
    );
    project.assert_launches_cleaned_up(2);
}

#[test]
fn applies_explicit_overrides_even_when_current_value_already_matches() {
    for (turn, model, effort, expected_calls) in [
        (
            "new",
            Some("gemini-4-flash"),
            Some("medium"),
            vec![
                ("selected_model".to_owned(), "gemini-4-flash".to_owned()),
                ("thinking_level".to_owned(), "medium".to_owned()),
            ],
        ),
        (
            "resume",
            Some("gemini-4-flash"),
            Some("medium"),
            vec![
                ("selected_model".to_owned(), "gemini-4-flash".to_owned()),
                ("thinking_level".to_owned(), "medium".to_owned()),
            ],
        ),
        (
            "new",
            None,
            Some("medium"),
            vec![("thinking_level".to_owned(), "medium".to_owned())],
        ),
    ] {
        let project = if turn == "resume" {
            prepare_resume_with_options("completed", model, effort)
        } else {
            let project = Project::new();
            project.register_with_options(model, effort);
            project
        };
        let owner = project.launch_turn_with_config(
            turn,
            "completed",
            Some("reset"),
            &project.repo,
            TASK,
            "start",
        );
        finish_streamed_turn(&project, owner, "completed");
        assert_eq!(set_config_calls(&project), expected_calls);
        project.assert_cleaned_up();
    }
}

#[test]
fn refreshes_config_options_for_effort_dependent_on_model() {
    let unlocked = Project::new();
    unlocked.register_with_options(Some("gemini-4-neon"), Some("high"));
    let owner = unlocked.launch_turn_with_config(
        "new",
        "completed",
        Some("model-unlocks-effort"),
        &unlocked.repo,
        TASK,
        "start",
    );
    finish_streamed_turn(&unlocked, owner, "completed");
    assert_eq!(
        set_config_calls(&unlocked),
        [
            ("selected_model".to_owned(), "gemini-4-neon".to_owned()),
            ("neon_thought".to_owned(), "high".to_owned()),
        ]
    );
    unlocked.assert_cleaned_up();

    let removed = Project::new();
    removed.register_with_options(Some("no-effort-model"), Some("high"));
    let (exit, _, stderr) = removed
        .launch_turn_with_config(
            "new",
            "completed",
            Some("model-removes-effort"),
            &removed.repo,
            TASK,
            "start",
        )
        .finish();
    assert!(
        !exit.success()
            && stderr.contains("acp session/new: session/set_config_option:")
            && stderr.contains("does not advertise a selectable thought_level config option"),
        "{stderr}"
    );
    assert_eq!(
        request_methods(&removed),
        ["initialize", "session/new", "session/set_config_option"]
    );
    removed.assert_record("failed", None);
    assert!(removed.file("closed").exists());
    removed.assert_cleaned_up();
}

#[test]
fn config_option_failures_abort_before_prompt_sanitize_errors_and_reap() {
    for (turn, model, effort, config, detail, expected_sets) in [
        (
            "new",
            Some("gemini-4-neon"),
            None,
            Some("missing-config"),
            "does not advertise a selectable model config option",
            0,
        ),
        (
            "resume",
            Some("gemini-4-neon"),
            None,
            Some("missing-config"),
            "does not advertise a selectable model config option",
            0,
        ),
        (
            "new",
            Some("unsupported-model"),
            Some("high"),
            Some("reset"),
            "server returned JSON-RPC error -32602",
            1,
        ),
        (
            "resume",
            Some("unsupported-model"),
            Some("high"),
            Some("reset"),
            "server returned JSON-RPC error -32602",
            1,
        ),
        (
            "new",
            Some("gemini-4-neon"),
            Some("high"),
            Some("mismatch-model"),
            "server did not apply model value \"gemini-4-neon\"",
            2,
        ),
    ] {
        let project = if turn == "resume" {
            prepare_resume_with_options("completed", model, effort)
        } else {
            let project = Project::new();
            project.register_with_options(model, effort);
            project
        };
        let (exit, _, stderr) = project
            .launch_turn_with_config(turn, "completed", config, &project.repo, TASK, "start")
            .finish();
        let expected_stage = if turn == "resume" {
            "acp session/resume: session/set_config_option:"
        } else {
            "acp session/new: session/set_config_option:"
        };
        assert!(
            !exit.success() && stderr.contains(expected_stage) && stderr.contains(detail),
            "{turn}/{config:?}: {stderr}"
        );
        assert!(!stderr.contains("private"), "{turn}/{config:?}: {stderr}");
        assert!(!request_methods(&project)
            .iter()
            .any(|method| method == "session/prompt"));
        assert_eq!(set_config_calls(&project).len(), expected_sets);
        project.assert_record("failed", (turn == "resume").then_some(SESSION));
        assert!(project.file("closed").exists(), "{turn}/{config:?}");
        project.assert_cleaned_up();
    }
}

#[test]
fn owner_signal_interrupts_set_config_option_and_reaps_child() {
    for turn in ["new", "resume"] {
        let project = if turn == "resume" {
            prepare_resume_with_options("completed", Some("gemini-4-neon"), Some("high"))
        } else {
            let project = Project::new();
            project.register_with_options(Some("gemini-4-neon"), Some("high"));
            project
        };
        let owner = project.launch_turn_with_config(
            turn,
            "completed",
            Some("hold-set-config"),
            &project.repo,
            TASK,
            "start",
        );
        wait_for("session/set_config_option received", || {
            fs::read_to_string(project.file("received"))
                .is_ok_and(|frames| frames.matches('\n').count() == 3)
        });
        owner.signal(libc::SIGTERM);
        let (exit, _, stderr) = owner.finish();
        assert!(!exit.success(), "{turn}: {stderr}");
        let stage = if turn == "resume" {
            "session/resume"
        } else {
            "session/new"
        };
        assert!(
            stderr.contains(&format!("acp {stage}: startup interrupted")),
            "{turn}: {stderr}"
        );
        project.assert_record("failed", (turn == "resume").then_some(SESSION));
        assert_eq!(
            request_methods(&project),
            ["initialize", stage, "session/set_config_option"]
        );
        project.assert_cleaned_up();
    }
}

#[test]
fn targeted_and_all_agent_stop_cancel_then_allow_resume() {
    for targeted in [true, false] {
        let project = Project::new();
        project.register();
        assert_ok(
            project
                .cli()
                .args(["agent", "new", "--name=idle"])
                .output()
                .unwrap(),
        );
        let owner = project.launch("stop-cancelled", &project.repo, TASK, "start");
        wait_for("streamed output", || owner.stdout().ends_with(STREAMED));
        assert_active_prompt_rejections(&project);
        let mut stop = project.cli();
        stop.args(["agent", "stop"]);
        if targeted {
            stop.args(["--agent-id", ID]);
        }
        let stop = thread::spawn(move || stop.output().unwrap());
        wait_for("cancel notification", || project.received().len() == 7);
        assert_eq!(
            project.received()[6],
            json!({
                "jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":SESSION}
            })
        );
        project.assert_record("running", Some(SESSION));
        assert!(
            !stop.is_finished(),
            "stop returned before the prompt response"
        );
        assert_control_rejected(
            &project.socket(),
            json!({"method":"steer","prompt":"ignored"}),
        );
        assert_rejected(
            project
                .cli()
                .args(["agent", "stop", "--agent-id", ID])
                .output()
                .unwrap(),
            "ACP cancellation is already pending",
        );
        assert_ok(
            project
                .cli()
                .args(["agent", "new", "--name=while-cancelling"])
                .output()
                .unwrap(),
        );
        assert_eq!(project.received().len(), 7);
        fs::write(project.file("release"), "").unwrap();
        let report: Value =
            serde_json::from_slice(&assert_ok(stop.join().unwrap()).stdout).unwrap();
        assert_eq!(report["stopped_agents"].as_array().unwrap().len(), 1);
        assert_eq!(report["stopped_agents"][0]["agent_id"], ID);
        assert_eq!(
            report["stopped_agents"][0]["metadata"]["session_id"],
            SESSION
        );
        let (exit, stdout, stderr) = owner.finish();
        assert!(exit.success(), "{stdout}\n{stderr}");
        project.assert_record("aborted", Some(SESSION));
        assert!(project.file("closed").exists());
        project.assert_cleaned_up();

        fs::remove_file(project.file("received")).unwrap();
        let followup = "Follow-up after agent stop";
        let resumed = project.launch_resume("completed", &project.repo, followup, "asap");
        finish_streamed_turn(&project, resumed, "completed");
        assert_turn_requests(&project, "session/resume", followup);
        project.assert_launches_cleaned_up(2);
    }
}

#[test]
fn stop_does_not_report_cancellation_for_normal_completion_or_errors() {
    for (mode, status, detail) in [
        (
            "stop-completed",
            "completed",
            "finished without cancellation",
        ),
        ("stop-error", "failed", "ACP did not confirm cancellation"),
        (
            "stop-malformed",
            "failed",
            "ACP did not confirm cancellation",
        ),
        ("stop-eof", "failed", "ACP did not confirm cancellation"),
    ] {
        let project = Project::new();
        project.register();
        let owner = project.launch(mode, &project.repo, TASK, "start");
        wait_for("streamed output", || owner.stdout().ends_with(STREAMED));
        assert_rejected(
            project
                .cli()
                .args(["agent", "stop", "--agent-id", ID])
                .output()
                .unwrap(),
            detail,
        );
        let (exit, stdout, stderr) = owner.finish();
        assert_eq!(exit.success(), status == "completed", "{stdout}\n{stderr}");
        assert!(!stderr.contains("private RPC error text"), "{stderr}");
        project.assert_record(status, Some(SESSION));
        project.assert_cleaned_up();
    }
}

#[test]
fn stop_aborts_running_acp_with_missing_socket_and_preserves_stale_and_runtime_errors() {
    let project = prepare_resume("running");
    let before = fs::read(project.record()).unwrap();

    // Runtime configuration and permission errors still fail without mutating state.
    assert_rejected(
        project
            .cli()
            .env_remove("XDG_RUNTIME_DIR")
            .args(["agent", "stop", "--agent-id", ID])
            .output()
            .unwrap(),
        "XDG_RUNTIME_DIR must be set",
    );
    fs::set_permissions(project.file("runtime"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_rejected(
        project
            .cli()
            .args(["agent", "stop", "--agent-id", ID])
            .output()
            .unwrap(),
        "private (0700)",
    );
    fs::set_permissions(project.file("runtime"), fs::Permissions::from_mode(0o700)).unwrap();

    // Stale sockets and dangling symlinks do not trigger the missing socket fallback.
    let socket = project.socket();
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    drop(std::os::unix::net::UnixDatagram::bind(&socket).unwrap());
    assert_rejected(
        project
            .cli()
            .args(["agent", "stop", "--agent-id", ID])
            .output()
            .unwrap(),
        "stale endpoint",
    );
    assert_eq!(fs::read(project.record()).unwrap(), before);
    fs::remove_file(&socket).unwrap();

    std::os::unix::fs::symlink(project.file("nowhere"), &socket).unwrap();
    assert_rejected(
        project
            .cli()
            .args(["agent", "stop", "--agent-id", ID])
            .output()
            .unwrap(),
        "cannot connect",
    );
    assert_eq!(fs::read(project.record()).unwrap(), before);
    fs::remove_file(&socket).unwrap();

    // Missing socket (ENOENT) aborts specific and stop-all without WAAP_ACP_COMMAND.
    let specific = assert_ok(
        project
            .cli()
            .args(["agent", "stop", "--agent-id", ID])
            .output()
            .unwrap(),
    );
    let report: Value = serde_json::from_slice(&specific.stdout).unwrap();
    assert_eq!(report["stopped_agents"][0]["agent_id"], ID);
    assert_eq!(report["stopped_agents"][0]["metadata"]["status"], "aborted");
    project.assert_record("aborted", Some(SESSION));

    let project_all = prepare_resume("running");
    let all = assert_ok(project_all.cli().args(["agent", "stop"]).output().unwrap());
    let report: Value = serde_json::from_slice(&all.stdout).unwrap();
    assert_eq!(report["stopped_agents"][0]["agent_id"], ID);
    assert_eq!(report["stopped_agents"][0]["metadata"]["status"], "aborted");
    project_all.assert_record("aborted", Some(SESSION));
}

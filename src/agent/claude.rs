use std::env;
use std::io::{self, Write};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command as ProcessCommand};
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::mpsc::Receiver;
use uuid::Uuid;

use super::backend::{AgentSessionRun, RunOutcome, Runner, StartContext};
use super::commands::{Command, CommandError, CommandRequest};
use super::process::{collapse_errors, AgentProcess, ExitExpectation};
use super::{AgentRunOptions, ReasoningEffort};

const TIMEOUT: Duration = Duration::from_secs(30);
const EXIT_GRACE: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct ClaudeBackend {
    model: Option<String>,
    effort: Option<ReasoningEffort>,
}

impl ClaudeBackend {
    pub(super) fn validate_options(options: &AgentRunOptions) -> io::Result<()> {
        if let Some(effort) = options.reasoning_effort {
            use ReasoningEffort::*;
            if !matches!(effort, Low | Medium | High | Xhigh | Max) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Claude does not support reasoning effort {}; use low, medium, high, xhigh, or max", effort.as_str()),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn from_env(options: &AgentRunOptions) -> Self {
        Self {
            model: options.model.clone().or_else(|| {
                env::var("CLAUDE_MODEL")
                    .ok()
                    .filter(|model| !model.is_empty())
            }),
            effort: options.reasoning_effort,
        }
    }

    fn build_command(&self, root: &Path, session_id: &str, resume: bool) -> ProcessCommand {
        let mut command = ProcessCommand::new("claude");
        command
            .current_dir(root)
            .env_remove("CLAUDECODE")
            .args([
                "-p",
                if resume { "--resume" } else { "--session-id" },
                session_id,
            ])
            .args([
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                // Preserve WAAP's existing autonomous execution policy.
                "--permission-mode",
                "bypassPermissions",
                "--settings",
                r#"{"sandbox":{"enabled":false}}"#,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(model) = &self.model {
            command.arg("--model").arg(model);
        }
        if let Some(effort) = self.effort {
            command.args(["--effort", effort.as_str()]);
        }
        command
    }

    pub(super) async fn start(
        &mut self,
        context: StartContext<'_>,
        saved_session: Option<&str>,
        receiver: Receiver<Command>,
    ) -> io::Result<AgentSessionRun> {
        let sigterm = signal(SignalKind::terminate())?;
        let sigint = signal(SignalKind::interrupt())?;
        let session_id = match saved_session {
            Some(id) => {
                Uuid::parse_str(id).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "saved Claude session is not a UUID; create a new agent",
                    )
                })?;
                id.to_owned()
            }
            None => Uuid::new_v4().to_string(),
        };
        let mut command = self.build_command(
            context.repository_root,
            &session_id,
            saved_session.is_some(),
        );
        let mut process = AgentProcess::spawn(&mut command)?;
        let writer = process.take_stdin()?;
        let reader = BufReader::new(process.take_stdout()?);
        Ok(AgentSessionRun::new(
            session_id.clone(),
            Runner::Claude(Box::new(ClaudeRunner {
                process,
                reader,
                writer: Some(writer),
                frame: Vec::new(),
                session_id,
                prompt: context.prompt.into(),
                sigterm,
                sigint,
                shutdown_timeout: TIMEOUT,
            })),
            receiver,
        ))
    }
}

pub(super) struct ClaudeRunner {
    process: AgentProcess,
    reader: BufReader<ChildStdout>,
    writer: Option<ChildStdin>,
    frame: Vec<u8>,
    session_id: String,
    prompt: String,
    sigterm: Signal,
    sigint: Signal,
    shutdown_timeout: Duration,
}

struct Interrupt {
    id: String,
    request: Option<CommandRequest>,
    deadline: Instant,
}

struct Steering {
    id: String,
    reply: CommandRequest,
    started: bool,
    start_deadline: Option<Instant>,
}

impl Steering {
    fn deadline(&self) -> Option<Instant> {
        if self.reply.has_reply_sender() {
            Some(self.reply.deadline)
        } else {
            self.start_deadline
        }
    }

    fn observe_lifecycle(&mut self, event: &Value, stopping: bool) -> io::Result<()> {
        if event["command_uuid"] != self.id {
            return Ok(());
        }
        match event["state"].as_str() {
            Some("queued") => self.reply.respond(Ok(())),
            Some("started" | "absorbed_mid_turn" | "completed") => {
                self.started = true;
                self.start_deadline = None;
                self.reply.respond(Ok(()));
            }
            // cancel_queued can emit this before its interrupt acknowledgement.
            Some("cancelled") if !stopping => {
                let message = "Claude cancelled the steering message";
                reject_control(&mut self.reply, "backend_rejected", message);
                return Err(io::Error::other(message));
            }
            _ => {}
        }
        Ok(())
    }

    fn matches_result(&self, event: &Value) -> bool {
        answers(event, &self.id)
    }
}

struct RunState {
    initial_id: String,
    /// Claude reported lifecycle events for the prompt, so its results carry message IDs.
    correlates: bool,
    active: bool,
    steering: Option<Steering>,
    interrupt: Option<Interrupt>,
}

#[derive(Debug, PartialEq)]
enum Settlement {
    Result(Value),
    Interrupted,
}

impl RunState {
    fn new(initial_id: String) -> Self {
        Self {
            initial_id,
            correlates: false,
            active: false,
            steering: None,
            interrupt: None,
        }
    }

    fn observe_event(&mut self, session_id: &str, event: Value) -> io::Result<Option<Settlement>> {
        match event["type"].as_str() {
            Some("command_lifecycle") if event["session_id"] == session_id => {
                if event["command_uuid"] == self.initial_id {
                    self.correlates = true;
                    self.active |= event["state"] == "started";
                }
                if let Some(steering) = &mut self.steering {
                    steering.observe_lifecycle(&event, self.interrupt.is_some())?;
                }
                Ok(None)
            }
            Some("result") => self.observe_result(session_id, event),
            Some("control_response") => self.observe_interrupt(&event["response"]),
            _ => Ok(None),
        }
    }

    fn observe_result(
        &mut self,
        session_id: &str,
        result: Value,
    ) -> io::Result<Option<Settlement>> {
        let Some(steering) = &mut self.steering else {
            // A background task notification can produce its own successful
            // result, e.g. before a resumed prompt starts. Never settle on it.
            if self.correlates && result["is_error"] == false && !answers(&result, &self.initial_id)
            {
                log::debug!("ignoring a Claude result that does not answer the prompt");
                return Ok(None);
            }
            return Ok(Some(Settlement::Result(result)));
        };
        if steering.matches_result(&result) {
            if result["session_id"] != session_id {
                return Err(io::Error::other(
                    "Claude result does not match the requested session",
                ));
            }
            steering.reply.respond(Ok(()));
            return Ok(Some(Settlement::Result(result)));
        }
        if !result["user_message_uuid"].is_string()
            && result["user_message_uuids"]
                .as_array()
                .is_none_or(Vec::is_empty)
        {
            if self.interrupt.is_some() {
                return Ok(None);
            }
            return Err(io::Error::other(
                "Claude result is missing user message IDs; cannot settle the steering message",
            ));
        }
        if !steering.started && steering.start_deadline.is_none() {
            steering.start_deadline = Some(Instant::now() + TIMEOUT);
        }
        Ok(None)
    }

    fn observe_interrupt(&mut self, response: &Value) -> io::Result<Option<Settlement>> {
        let Some(interrupt) = &mut self.interrupt else {
            return Ok(None);
        };
        if response["request_id"] != interrupt.id {
            return Ok(None);
        }
        match response["subtype"].as_str() {
            Some("success") => {
                if let Some(request) = &mut interrupt.request {
                    request.respond(Ok(()));
                }
                Ok(Some(Settlement::Interrupted))
            }
            Some("error") => {
                let Some(mut request) = interrupt.request.take() else {
                    return Err(io::Error::other("Claude rejected the interrupt"));
                };
                reject_control(
                    &mut request,
                    "backend_rejected",
                    "Claude rejected the interrupt",
                );
                self.interrupt = None;
                Ok(None)
            }
            _ => Err(io::Error::other(
                "Claude sent an invalid interrupt response",
            )),
        }
    }
}

impl ClaudeRunner {
    pub(super) async fn run(&mut self, mut commands: Receiver<Command>) -> io::Result<RunOutcome> {
        if self.cancel_before_prompt(&mut commands).await {
            return Ok(RunOutcome::Aborted);
        }
        let state = RunState::new(Uuid::new_v4().to_string());
        match self.send_initial_prompt(&state.initial_id).await {
            Ok(()) => self.drive(state, commands).await,
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                // A closed input pipe can precede the child's exit status.
                match self.close_and_wait(ExitExpectation::Normal).await {
                    Ok(status) if !status.success() => Ok(RunOutcome::from_exit_status(status)),
                    Ok(_) => Err(error),
                    Err(wait_error) => collapse_errors(Err(error), Err(wait_error)),
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn cancel_before_prompt(&mut self, commands: &mut Receiver<Command>) -> bool {
        tokio::select! {
            biased;
            _ = self.sigterm.recv() => true,
            _ = self.sigint.recv() => true,
            Some(command) = commands.recv() => match command {
                Command::Stop(mut request) => {
                    if reject_if_expired(&mut request) {
                        return false;
                    }
                    request.respond(Ok(()));
                    true
                }
                Command::Steer { mut request, .. } => {
                    reject_inactive_steering(&mut request);
                    false
                }
            },
            _ = std::future::ready(()) => false,
        }
    }

    async fn send_initial_prompt(&mut self, id: &str) -> io::Result<()> {
        let message = build_user_message(&self.session_id, id, &self.prompt);
        self.send(message, Instant::now() + TIMEOUT).await
    }

    async fn drive(
        &mut self,
        mut state: RunState,
        mut commands: Receiver<Command>,
    ) -> io::Result<RunOutcome> {
        loop {
            let stop_deadline = state.interrupt.as_ref().map(|pending| pending.deadline);
            let steer_deadline = state.steering.as_ref().and_then(Steering::deadline);
            tokio::select! {
                biased;
                _ = wait_for_deadline(stop_deadline) => {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "Claude interrupt was not acknowledged"));
                }
                _ = wait_for_deadline(steer_deadline), if state.interrupt.is_none() => {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "Claude did not acknowledge or start the steering message"));
                }
                event = read_record(&mut self.reader, &mut self.frame) => {
                    let Some(event) = event? else {
                        return self.finish_without_result().await;
                    };
                    match state.observe_event(&self.session_id, event)? {
                        Some(Settlement::Result(result)) => return self.finish(result).await,
                        Some(Settlement::Interrupted) => return self.finish_interrupt().await,
                        None => {},
                    }
                }
                _ = self.sigint.recv(), if state.interrupt.is_none() => state.interrupt = Some(self.send_interrupt(None).await?),
                _ = self.sigterm.recv(), if state.interrupt.is_none() => state.interrupt = Some(self.send_interrupt(None).await?),
                Some(command) = commands.recv() => self.dispatch_control(&mut state, command).await?,
            }
        }
    }

    async fn dispatch_control(&mut self, state: &mut RunState, command: Command) -> io::Result<()> {
        match command {
            Command::Steer { prompt, request } => self.send_steering(state, &prompt, request).await,
            Command::Stop(mut request) => {
                if reject_if_expired(&mut request) {
                    return Ok(());
                }
                if state.interrupt.is_some() {
                    reject_control(&mut request, "busy", "Claude is already stopping");
                    return Ok(());
                }
                state.interrupt = Some(self.send_interrupt(Some(request)).await?);
                Ok(())
            }
        }
    }

    async fn send_steering(
        &mut self,
        state: &mut RunState,
        prompt: &str,
        mut request: CommandRequest,
    ) -> io::Result<()> {
        if reject_if_expired(&mut request) {
            return Ok(());
        }
        if !state.active {
            reject_inactive_steering(&mut request);
            return Ok(());
        }
        if state.interrupt.is_some()
            || state
                .steering
                .as_ref()
                .is_some_and(|s| s.reply.has_reply_sender())
        {
            reject_control(
                &mut request,
                "busy",
                "Claude is awaiting a control acknowledgement",
            );
            return Ok(());
        }
        let id = Uuid::new_v4().to_string();
        let mut message = build_user_message(&self.session_id, &id, prompt);
        message["priority"] = json!("now");
        self.send(message, request.deadline).await?;
        state.steering = Some(Steering {
            id,
            reply: request,
            started: false,
            start_deadline: None,
        });
        Ok(())
    }

    async fn send_interrupt(&mut self, request: Option<CommandRequest>) -> io::Result<Interrupt> {
        let deadline = request
            .as_ref()
            .map_or_else(|| Instant::now() + TIMEOUT, |request| request.deadline);
        let id = Uuid::new_v4().to_string();
        self.send(
            json!({
                "type": "control_request", "request_id": id,
                "request": {"subtype": "interrupt", "cancel_queued": true},
            }),
            deadline,
        )
        .await?;
        Ok(Interrupt {
            id,
            request,
            deadline,
        })
    }

    async fn send(&mut self, frame: Value, deadline: Instant) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&frame)?;
        bytes.push(b'\n');
        let writer = self.writer.as_mut().expect("stdin open before settlement");
        tokio::time::timeout_at(deadline.into(), writer.write_all(&bytes))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "Claude protocol write timed out")
            })?
    }

    async fn finish(&mut self, result: Value) -> io::Result<RunOutcome> {
        let is_error = result["is_error"]
            .as_bool()
            .ok_or_else(|| io::Error::other("Claude result is missing is_error"))?;
        if !is_error && result["session_id"] != self.session_id {
            return Err(io::Error::other(
                "Claude result does not match the requested session",
            ));
        }
        writeln!(io::stdout().lock(), "{result}")?;
        if !is_error {
            return self.finish_success().await;
        }
        let outcome =
            RunOutcome::from_exit_status(self.close_and_wait(ExitExpectation::Normal).await?);
        if outcome == RunOutcome::Completed {
            return Err(io::Error::other("Claude reported an unsuccessful result"));
        }
        Ok(outcome)
    }

    /// The turn already succeeded, so a child that does not exit by the
    /// shutdown deadline is terminated rather than failing the turn.
    async fn finish_success(&mut self) -> io::Result<RunOutcome> {
        let deadline = Instant::now() + self.shutdown_timeout;
        let mut trace = ShutdownTrace::default();
        let shutdown = async {
            trace.request_id = self.request_end_session(deadline).await?;
            self.writer.take();
            let status = tokio::select! {
                status = self.process.wait_for(ExitExpectation::Normal) => status?,
                () = trace.read(&mut self.reader, &mut self.frame) => {
                    self.process.wait_for(ExitExpectation::Normal).await?
                }
            };
            // Claude can exit before WAAP reads its last records.
            let _ = tokio::time::timeout(EXIT_GRACE, trace.read(&mut self.reader, &mut self.frame))
                .await;
            Ok(status)
        };
        let shutdown = tokio::time::timeout_at(deadline.into(), shutdown)
            .await
            .unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Claude did not exit before the shutdown deadline",
                ))
            });
        match shutdown {
            Ok(status) if trace.explains_exit(status) => {
                log::warn!(
                    "Claude exited with {status} after acknowledging end_session and reporting only an interrupted background turn; keeping the successful result"
                );
                Ok(RunOutcome::Completed)
            }
            Ok(status) => Ok(RunOutcome::from_exit_status(status)),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                log::warn!("{error}; terminating it after its successful result");
                self.process.terminate().await?;
                Ok(RunOutcome::Completed)
            }
            Err(error) => Err(error),
        }
    }

    /// Claude exits on its own after this request; no acknowledgement is awaited.
    /// Returns the request ID, or `None` if Claude already closed its input.
    async fn request_end_session(&mut self, deadline: Instant) -> io::Result<Option<String>> {
        let Some(writer) = self.writer.as_mut() else {
            return Ok(None);
        };
        let id = Uuid::new_v4().to_string();
        let frame = json!({
            "type": "control_request", "request_id": id,
            "request": {"subtype": "end_session"},
        });
        let mut bytes = serde_json::to_vec(&frame)?;
        bytes.push(b'\n');
        let write = async {
            writer.write_all(&bytes).await?;
            writer.flush().await
        };
        match tokio::time::timeout_at(deadline.into(), write).await {
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Claude did not accept the end_session request",
            )),
            // Claude may already have closed its input; still wait for its exit.
            Ok(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe => Ok(None),
            Ok(result) => result.map(|()| Some(id)),
        }
    }

    async fn finish_interrupt(&mut self) -> io::Result<RunOutcome> {
        self.close_and_wait(ExitExpectation::Interrupted).await?;
        Ok(RunOutcome::Aborted)
    }

    async fn finish_without_result(&mut self) -> io::Result<RunOutcome> {
        let status = self.close_and_wait(ExitExpectation::Normal).await?;
        if status.success() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Claude exited without a result",
            ));
        }
        Ok(RunOutcome::from_exit_status(status))
    }

    async fn close_and_wait(&mut self, expectation: ExitExpectation) -> io::Result<ExitStatus> {
        self.writer.take();
        let mut sink = tokio::io::sink();
        let drain = async {
            tokio::select! {
                status = self.process.wait_for(expectation) => status,
                copy = tokio::io::copy(&mut self.reader, &mut sink) => {
                    copy?;
                    self.process.wait_for(expectation).await
                }
            }
        };
        tokio::time::timeout(self.shutdown_timeout, drain)
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Claude did not exit before the shutdown deadline",
                )
            })?
    }

    pub(super) async fn cleanup(&mut self) -> io::Result<()> {
        self.writer.take();
        self.process.terminate().await
    }
}

/// What Claude reports after `end_session`, used to recognize one benign exit.
///
/// Observed with an active background Monitor: Claude acknowledges
/// `end_session`, aborts the idle background-notification turn, reports that
/// as an uncorrelated `error_during_execution` result, and exits with 1.
#[derive(Default)]
struct ShutdownTrace {
    request_id: Option<String>,
    acknowledged: bool,
    interrupted_results: usize,
    other_results: usize,
    unreadable: bool,
}

impl ShutdownTrace {
    async fn read(&mut self, reader: &mut BufReader<ChildStdout>, frame: &mut Vec<u8>) {
        loop {
            match read_record(reader, frame).await {
                Ok(Some(event)) => self.observe(&event),
                Ok(None) => return,
                Err(_) => {
                    self.unreadable = true;
                    let _ = tokio::io::copy(reader, &mut tokio::io::sink()).await;
                    return;
                }
            }
        }
    }

    fn observe(&mut self, event: &Value) {
        match event["type"].as_str() {
            Some("control_response") => {
                let response = &event["response"];
                if self.request_id.is_some()
                    && response["request_id"].as_str() == self.request_id.as_deref()
                {
                    self.acknowledged = response["subtype"] == "success";
                }
            }
            Some("result") if self.acknowledged => {
                let uncorrelated = event["user_message_uuid"].is_null()
                    && event["user_message_uuids"]
                        .as_array()
                        .is_none_or(Vec::is_empty);
                if uncorrelated
                    && event["is_error"] == true
                    && event["subtype"] == "error_during_execution"
                {
                    self.interrupted_results += 1;
                } else {
                    self.other_results += 1;
                }
            }
            _ => {}
        }
    }

    fn explains_exit(&self, status: ExitStatus) -> bool {
        status.code() == Some(1)
            && self.acknowledged
            && !self.unreadable
            && self.interrupted_results > 0
            && self.other_results == 0
    }
}

fn answers(result: &Value, id: &str) -> bool {
    result["user_message_uuid"] == id
        || result["user_message_uuids"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|candidate| candidate == id))
}

fn build_user_message(session_id: &str, id: &str, prompt: &str) -> Value {
    json!({
        "type": "user", "uuid": id, "session_id": session_id,
        "parent_tool_use_id": null, "message": {"role": "user", "content": prompt},
    })
}

async fn wait_for_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(time) => tokio::time::sleep_until(time.into()).await,
        None => std::future::pending().await,
    }
}

fn reject_inactive_steering(request: &mut CommandRequest) {
    reject_control(request, "no_active_turn", "Claude has not reported an active command; wait for startup or use a Claude Code version with command lifecycle events");
}

fn reject_if_expired(request: &mut CommandRequest) -> bool {
    if Instant::now() < request.deadline {
        return false;
    }
    reject_control(
        request,
        "timeout",
        "Claude control request expired before dispatch",
    );
    true
}

fn reject_control(request: &mut CommandRequest, code: &'static str, message: &str) {
    request.respond(Err(CommandError::Rejected {
        code,
        message: message.into(),
    }));
}

async fn read_record(
    reader: &mut BufReader<ChildStdout>,
    frame: &mut Vec<u8>,
) -> io::Result<Option<Value>> {
    // read_until is cancellation-safe with a buffer kept across select! calls.
    const MAX_RECORD_BYTES: u64 = 64 * 1024 * 1024;
    let budget = MAX_RECORD_BYTES + 1 - frame.len() as u64;
    (&mut *reader).take(budget).read_until(b'\n', frame).await?;
    if frame.is_empty() {
        return Ok(None);
    }
    if frame.len() as u64 > MAX_RECORD_BYTES || !frame.ends_with(b"\n") {
        return Err(io::Error::other(
            "Claude sent an oversized or unterminated JSONL record",
        ));
    }
    let event: Value = serde_json::from_slice(frame).map_err(|error| {
        io::Error::other(format!(
            "Claude sent invalid JSONL at column {}",
            error.column()
        ))
    })?;
    frame.clear();
    if !event["type"].is_string() {
        return Err(io::Error::other("Claude protocol record is missing type"));
    }
    Ok(Some(event))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    const SESSION: &str = "00000000-0000-4000-8000-000000000000";

    fn result(is_error: bool) -> String {
        json!({"type": "result", "is_error": is_error, "session_id": SESSION}).to_string()
    }

    fn runner(script: &str, timeout: Duration) -> (ClaudeRunner, u32) {
        let mut command = ProcessCommand::new("sh");
        command
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut process = AgentProcess::spawn(&mut command).unwrap();
        let pid = process.pid().unwrap();
        let writer = process.take_stdin().unwrap();
        let reader = BufReader::new(process.take_stdout().unwrap());
        let runner = ClaudeRunner {
            process,
            reader,
            writer: Some(writer),
            frame: Vec::new(),
            session_id: SESSION.into(),
            prompt: "prompt".into(),
            sigterm: signal(SignalKind::terminate()).unwrap(),
            sigint: signal(SignalKind::interrupt()).unwrap(),
            shutdown_timeout: timeout,
        };
        (runner, pid)
    }

    /// Reads the prompt, emits a result, then runs `after`.
    fn replying_runner(is_error: bool, after: &str) -> (ClaudeRunner, u32) {
        let script = format!("read -r _; echo '{}'; {after}", result(is_error));
        runner(&script, Duration::from_secs(30))
    }

    /// The child ignores end_session and stdin EOF.
    fn lingering_runner(is_error: bool) -> (ClaudeRunner, u32) {
        let script = format!("read -r _; echo '{}'; exec sleep 3600", result(is_error));
        runner(&script, Duration::from_millis(200))
    }

    async fn run(mut runner: ClaudeRunner) -> io::Result<RunOutcome> {
        let (_sender, receiver) = mpsc::channel(1);
        let outcome = runner.run(receiver).await;
        runner.cleanup().await.unwrap();
        outcome
    }

    #[tokio::test(flavor = "current_thread")]
    async fn successful_result_requests_end_session_and_exits_without_acknowledgement() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("input");
        // Exit only after reading end_session and stdin EOF, without replying.
        let after = format!("cat > '{}'", log.display());
        let (runner, _) = replying_runner(false, &after);
        let started = Instant::now();
        assert_eq!(run(runner).await.unwrap(), RunOutcome::Completed);
        assert!(started.elapsed() < Duration::from_secs(5));
        let frame: Value = serde_json::from_str(&std::fs::read_to_string(log).unwrap()).unwrap();
        assert_eq!(frame["type"], "control_request");
        assert_eq!(frame["request"], json!({"subtype": "end_session"}));
        Uuid::parse_str(frame["request_id"].as_str().unwrap()).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn end_session_tolerates_already_closed_input() {
        // Close stdin before the result so the write finds no reader.
        let script = format!("read -r _; exec 0<&-; echo '{}'; sleep 0.2", result(false));
        let (runner, _) = runner(&script, Duration::from_secs(30));
        assert_eq!(run(runner).await.unwrap(), RunOutcome::Completed);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn nonzero_exit_after_end_session_fails_the_turn() {
        let (runner, _) = replying_runner(false, "cat > /dev/null; exit 3");
        assert_eq!(
            run(runner).await.unwrap(),
            RunOutcome::Failed(std::process::ExitCode::from(3))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    #[cfg(target_os = "linux")]
    async fn successful_result_survives_shutdown_timeout_and_reaps_child() {
        let (mut runner, pid) = lingering_runner(false);
        let (_sender, receiver) = mpsc::channel(1);
        assert_eq!(runner.run(receiver).await.unwrap(), RunOutcome::Completed);
        // A zombie keeps its /proc entry, so absence proves the child was reaped.
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unsuccessful_result_still_fails_on_shutdown_timeout() {
        let (mut runner, _) = lingering_runner(true);
        let (_sender, receiver) = mpsc::channel(1);
        let error = runner.run(receiver).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        runner.cleanup().await.unwrap();
    }

    #[test]
    fn shutdown_trace_explains_only_an_acknowledged_interrupted_background_turn() {
        use std::os::unix::process::ExitStatusExt;
        let ack = |id: &str, subtype: &str| json!({"type": "control_response", "response": {"request_id": id, "subtype": subtype}});
        let interrupted =
            json!({"type": "result", "is_error": true, "subtype": "error_during_execution"});
        let exit = |code: i32| ExitStatus::from_raw(code << 8);
        let trace = |events: &[Value], request: Option<&str>| {
            let mut trace = ShutdownTrace {
                request_id: request.map(str::to_owned),
                ..ShutdownTrace::default()
            };
            for event in events {
                trace.observe(event);
            }
            trace
        };
        let expected = [ack("end", "success"), interrupted.clone()];
        assert!(trace(&expected, Some("end")).explains_exit(exit(1)));
        assert!(!trace(&expected, Some("end")).explains_exit(exit(2)));
        assert!(!trace(&expected, None).explains_exit(exit(1)));
        for events in [
            vec![interrupted.clone()],
            vec![ack("end", "success")],
            vec![interrupted.clone(), ack("end", "success")],
            vec![ack("other", "success"), interrupted.clone()],
            vec![ack("end", "error"), interrupted.clone()],
            vec![
                ack("end", "success"),
                interrupted.clone(),
                json!({"type": "result", "is_error": true, "subtype": "error_during_execution", "user_message_uuids": ["prompt"]}),
            ],
            vec![
                ack("end", "success"),
                json!({"type": "result", "is_error": true, "subtype": "error_max_turns"}),
            ],
        ] {
            assert!(
                !trace(&events, Some("end")).explains_exit(exit(1)),
                "{events:?}"
            );
        }
        let mut unreadable = trace(&expected, Some("end"));
        unreadable.unreadable = true;
        assert!(!unreadable.explains_exit(exit(1)));
    }
}

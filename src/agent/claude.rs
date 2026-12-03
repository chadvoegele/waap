use std::env;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command as ProcessCommand};
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::mpsc::Receiver;
use uuid::Uuid;

use super::backend::{
    AbortContext, AbortOutcome, AgentSessionRun, RunOutcome, Runner, StartContext,
};
use super::commands::{Command, CommandError, CommandRequest};
use super::control::{client::ControlClient, SocketPath};
use super::process::AgentProcess;
use super::{AgentRunOptions, ReasoningEffort};

const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RECORD_BYTES: u64 = 64 * 1024 * 1024;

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

    fn command(&self, root: &Path, session_id: &str, resume: bool) -> ProcessCommand {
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
                        "saved Claude session is not a UUID",
                    )
                })?;
                id.to_owned()
            }
            None => Uuid::new_v4().to_string(),
        };
        let mut command = self.command(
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
            })),
            receiver,
        ))
    }

    pub(super) async fn abort(&mut self, context: AbortContext<'_>) -> io::Result<AbortOutcome> {
        let root = context
            .control_root
            .as_ref()
            .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
        let path = SocketPath::for_agent(root, context.agent_id)?;
        async { ControlClient::connect(path.as_path()).await?.stop().await }
            .await
            .map_err(|error| {
                io::Error::new(error.kind(), format!("agent {}: {error}", context.agent_id))
            })?;
        Ok(AbortOutcome::StopAccepted)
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
                self.reply.respond(Err(CommandError::Rejected {
                    code: "backend_rejected",
                    message: "Claude cancelled the steering message".into(),
                }));
                return Err(io::Error::other("Claude cancelled the steering message"));
            }
            _ => {}
        }
        Ok(())
    }

    fn matches_result(&self, event: &Value) -> bool {
        event["user_message_uuid"] == self.id
            || event["user_message_uuids"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|id| *id == self.id))
    }
}

impl ClaudeRunner {
    pub(super) async fn run(&mut self, mut receiver: Receiver<Command>) -> io::Result<RunOutcome> {
        // Do not send a prompt if stop already won before the control loop starts.
        tokio::select! {
            biased;
            _ = self.sigterm.recv() => return Ok(RunOutcome::Aborted),
            _ = self.sigint.recv() => return Ok(RunOutcome::Aborted),
            Some(command) = receiver.recv() => match command {
                Command::Stop(mut request) => {
                    if !expired(&mut request) {
                        request.respond(Ok(()));
                        return Ok(RunOutcome::Aborted);
                    }
                }
                Command::Steer { mut request, .. } => reject_inactive_steering(&mut request),
            },
            _ = std::future::ready(()) => {},
        }
        let initial_id = Uuid::new_v4().to_string();
        if let Err(error) = self
            .send(
                user_message(&self.session_id, &initial_id, &self.prompt, false),
                Instant::now() + TIMEOUT,
            )
            .await
        {
            if error.kind() == io::ErrorKind::BrokenPipe {
                // Claude can close stdin before its exit status is available.
                // Let it finish rather than losing the failure to cleanup.
                return match self.close_and_wait().await {
                    Ok(status) if !status.success() => Ok(RunOutcome::from_exit_status(status)),
                    Ok(_) => Err(error),
                    Err(wait_error) => super::process::collapse_errors(Err(error), Err(wait_error)),
                };
            }
            return Err(error);
        }
        let mut active = false;
        let mut steering: Option<Steering> = None;
        let mut interrupt: Option<Interrupt> = None;
        loop {
            let stop_deadline = interrupt.as_ref().map(|pending| pending.deadline);
            let steer_deadline = steering.as_ref().and_then(Steering::deadline);
            tokio::select! {
                biased;
                _ = sleep_until(stop_deadline) => {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "Claude interrupt was not acknowledged"));
                }
                _ = sleep_until(steer_deadline), if interrupt.is_none() => {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "Claude did not acknowledge or start the steering message"));
                }
                event = read_record(&mut self.reader, &mut self.frame) => {
                    let Some(event) = event? else {
                        self.writer.take();
                        let status = self.wait_for_exit().await?;
                        return if !status.success() {
                            Ok(RunOutcome::from_exit_status(status))
                        } else {
                            Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Claude exited without a result"))
                        };
                    };
                    if event["type"] == "command_lifecycle" && event["session_id"] == self.session_id {
                        if event["command_uuid"] == initial_id && event["state"] == "started" {
                            active = true;
                        }
                        if let Some(steer) = &mut steering {
                            steer.observe_lifecycle(&event, interrupt.is_some())?;
                        }
                    }
                    if event["type"] == "result" {
                        if let Some(steer) = &mut steering {
                            if steer.matches_result(&event) && event["session_id"] == self.session_id {
                                steer.reply.respond(Ok(()));
                            } else {
                                // An interrupted or completed earlier turn can report its own result.
                                // Keep the process attached until the newest submitted message settles.
                                if !steer.started && steer.start_deadline.is_none() {
                                    steer.start_deadline = Some(Instant::now() + TIMEOUT);
                                }
                                continue;
                            }
                        }
                        return self.finish(event).await;
                    }
                    if let Some(pending) = &mut interrupt {
                        let response = &event["response"];
                        if event["type"] == "control_response" && response["request_id"] == pending.id {
                            match response["subtype"].as_str() {
                                Some("success") => {
                                    if let Some(request) = &mut pending.request {
                                        request.respond(Ok(()));
                                    }
                                    return self.finish_interrupt().await;
                                }
                                Some("error") => {
                                    let Some(mut request) = pending.request.take() else {
                                        return Err(io::Error::other("Claude rejected the interrupt"));
                                    };
                                    request.respond(Err(CommandError::Rejected {
                                        code: "backend_rejected", message: "Claude rejected the interrupt".into(),
                                    }));
                                    interrupt = None;
                                }
                                _ => return Err(io::Error::other("Claude sent an invalid interrupt response")),
                            }
                        }
                    }
                }
                _ = self.sigint.recv(), if interrupt.is_none() => interrupt = Some(self.interrupt(None).await?),
                _ = self.sigterm.recv(), if interrupt.is_none() => interrupt = Some(self.interrupt(None).await?),
                Some(command) = receiver.recv() => match command {
                    Command::Steer { prompt, mut request } => {
                        if expired(&mut request) {
                            continue;
                        }
                        if !active {
                            reject_inactive_steering(&mut request);
                        } else if interrupt.is_some() || steering.as_ref().is_some_and(|s| s.reply.has_reply_sender()) {
                            request.respond(Err(CommandError::Rejected {
                                code: "busy", message: "Claude is awaiting a control acknowledgement".into(),
                            }));
                        } else {
                            let id = Uuid::new_v4().to_string();
                            self.send(user_message(&self.session_id, &id, &prompt, true), request.deadline).await?;
                            steering = Some(Steering { id, reply: request, started: false, start_deadline: None });
                        }
                    }
                    Command::Stop(mut request) => {
                        if !expired(&mut request) {
                            if interrupt.is_some() {
                                request.respond(Err(CommandError::Rejected {
                                    code: "busy", message: "Claude is already stopping".into(),
                                }));
                            } else {
                                interrupt = Some(self.interrupt(Some(request)).await?);
                            }
                        }
                    }
                }
            }
        }
    }

    async fn interrupt(&mut self, request: Option<CommandRequest>) -> io::Result<Interrupt> {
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
        // Preserve the original one-shot JSON result on stdout; protocol events are private.
        {
            use std::io::Write;
            writeln!(io::stdout().lock(), "{result}")?;
        }
        let outcome = RunOutcome::from_exit_status(self.close_and_wait().await?);
        if is_error && outcome == RunOutcome::Completed {
            return Err(io::Error::other("Claude reported an unsuccessful result"));
        }
        Ok(outcome)
    }

    async fn finish_interrupt(&mut self) -> io::Result<RunOutcome> {
        // Claude exits nonzero after an acknowledged interrupt.
        self.close_and_wait().await?;
        Ok(RunOutcome::Aborted)
    }

    async fn wait_for_exit(&mut self) -> io::Result<std::process::ExitStatus> {
        tokio::time::timeout(TIMEOUT, self.process.wait())
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Claude did not exit after closing its stream",
                )
            })?
    }

    async fn close_and_wait(&mut self) -> io::Result<std::process::ExitStatus> {
        self.writer.take();
        let mut sink = tokio::io::sink();
        let drain = async {
            tokio::select! {
                status = self.process.wait() => status,
                copy = tokio::io::copy(&mut self.reader, &mut sink) => {
                    copy?;
                    self.process.wait().await
                }
            }
        };
        tokio::time::timeout(TIMEOUT, drain).await.map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "Claude did not exit after stdin closed",
            )
        })?
    }

    pub(super) async fn cleanup(&mut self) -> io::Result<()> {
        self.writer.take();
        self.process.terminate().await
    }
}

fn user_message(session_id: &str, id: &str, prompt: &str, steer: bool) -> Value {
    let mut message = json!({
        "type": "user", "uuid": id, "session_id": session_id,
        "parent_tool_use_id": null, "message": {"role": "user", "content": prompt},
    });
    if steer {
        message["priority"] = json!("now");
    }
    message
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(time) => tokio::time::sleep_until(time.into()).await,
        None => std::future::pending().await,
    }
}

fn reject_inactive_steering(request: &mut CommandRequest) {
    request.respond(Err(CommandError::Rejected {
        code: "no_active_turn",
        message: "Claude has not reported an active command; streaming steering requires command lifecycle events".into(),
    }));
}

fn expired(request: &mut CommandRequest) -> bool {
    if Instant::now() < request.deadline {
        return false;
    }
    request.respond(Err(CommandError::Rejected {
        code: "timeout",
        message: "Claude control request expired before dispatch".into(),
    }));
    true
}

async fn read_record(
    reader: &mut BufReader<ChildStdout>,
    frame: &mut Vec<u8>,
) -> io::Result<Option<Value>> {
    // read_until is cancellation-safe with a buffer kept across select! calls.
    use tokio::io::AsyncReadExt;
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

use std::future::Future;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{BufReader, Stdout};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::mpsc::Receiver;

use super::backend::{AgentSessionRun, RunOutcome, Runner, StartContext};
use super::commands::Command;
use super::process::{collapse_errors, AgentProcess};
use super::unsupported_commands::await_with_unsupported_commands;
use super::{AgentRunOptions, AgentStatus};
use crate::cli::Delivery;
use rpc::{find_select_option, Client};
use serde_json::Value;

mod rpc;

#[derive(Debug)]
struct Launch {
    program: String,
    args: Vec<String>,
}

impl Launch {
    fn parse(command: &str) -> io::Result<Self> {
        let mut words = shlex::split(command)
            .filter(|_| !command.trim().is_empty())
            .ok_or_else(command_error)?
            .into_iter();
        let program = words
            .next()
            .filter(|word| !word.is_empty())
            .ok_or_else(command_error)?;
        Ok(Self {
            program,
            args: words.collect(),
        })
    }
}

fn command_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "acp: set WAAP_ACP_COMMAND to an executable and optional quoted arguments, e.g. 'agy acp'",
    )
}

pub(super) fn validate_delivery(
    status: AgentStatus,
    session_id: Option<&str>,
    delivery: Delivery,
) -> io::Result<()> {
    match (status, delivery) {
        (_, Delivery::Steer) | (AgentStatus::Running, Delivery::Asap) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "acp: steering is not supported",
        )),
        (AgentStatus::Ready, _) if session_id.is_some() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "acp: ready agent has a saved session ID; create a new agent for a fresh session",
        )),
        (AgentStatus::Completed | AgentStatus::Aborted, _)
            if session_id.is_some_and(|id| id.trim().is_empty()) =>
        {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "acp: empty saved session ID; create a new agent for a fresh session",
            ))
        }
        _ => Ok(()),
    }
}

pub(super) fn active_stop_unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "acp: cannot stop an active turn here; interrupt the owning invocation",
    )
}

fn stage(stage: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("acp {stage}: {error}"))
}

pub(super) struct AcpBackend {
    launch: Launch,
    options: AgentRunOptions,
}

impl AcpBackend {
    pub(super) fn from_env(options: &AgentRunOptions) -> io::Result<Self> {
        let command = std::env::var("WAAP_ACP_COMMAND").map_err(|_| command_error())?;
        Ok(Self {
            launch: Launch::parse(&command)?,
            options: options.clone(),
        })
    }

    pub(super) async fn start(
        &mut self,
        context: StartContext<'_>,
        saved_session: Option<&str>,
        receiver: Receiver<Command>,
    ) -> io::Result<AgentSessionRun> {
        let mut signals =
            OwnerSignals::register().map_err(|error| stage("register signals", error))?;
        let mut command = tokio::process::Command::new(&self.launch.program);
        command
            .args(&self.launch.args)
            .current_dir(context.repository_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut process = AgentProcess::spawn(&mut command).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("acp spawn: {error}; check that WAAP_ACP_COMMAND names an executable"),
            )
        })?;
        let (client, session_id) = match establish_session(
            &mut process,
            &mut signals,
            context.repository_root,
            saved_session,
            &self.options,
        )
        .await
        {
            Ok(session) => session,
            Err(error) => return collapse_errors(Err(error), reap(&mut process).await),
        };
        Ok(AgentSessionRun::new(
            session_id.clone(),
            Runner::Acp(Box::new(AcpRunner {
                process,
                client: Some(client),
                signals,
                session_id,
                prompt: context.prompt.to_owned(),
            })),
            receiver,
        ))
    }
}

type StdioClient = Client<BufReader<ChildStdout>, ChildStdin, Stdout>;

async fn establish_session(
    process: &mut AgentProcess,
    signals: &mut OwnerSignals,
    cwd: &Path,
    saved_session: Option<&str>,
    options: &AgentRunOptions,
) -> io::Result<(StdioClient, String)> {
    let stdin = process
        .take_stdin()
        .map_err(|error| stage("stdio", error))?;
    let stdout = process
        .take_stdout()
        .map_err(|error| stage("stdio", error))?;
    let mut client = Client::new(BufReader::new(stdout), stdin, tokio::io::stdout());
    let capabilities = signals.startup("initialize", client.initialize()).await?;
    let (session_id, config_options) = match saved_session {
        None => {
            signals
                .startup("session/new", client.new_session(cwd))
                .await?
        }
        Some(session_id) => {
            capabilities
                .require_resume()
                .map_err(|error| stage("session/resume", error))?;
            let config_options = signals
                .startup("session/resume", client.resume_session(session_id, cwd))
                .await?;
            (session_id.to_owned(), config_options)
        }
    };
    apply_config_options(&mut client, signals, &session_id, config_options, options).await?;
    Ok((client, session_id))
}

async fn apply_config_options(
    client: &mut StdioClient,
    signals: &mut OwnerSignals,
    session_id: &str,
    mut config_options: Option<Value>,
    options: &AgentRunOptions,
) -> io::Result<()> {
    let requested = [
        options.model.as_deref().map(|value| ("model", value)),
        options
            .reasoning_effort
            .map(|effort| ("thought_level", effort.as_str())),
    ];
    if requested.iter().all(Option::is_none) {
        return Ok(());
    }
    for (category, value) in requested.into_iter().flatten() {
        let option = find_select_option(config_options.as_ref(), category)
            .map_err(|error| stage("session/set_config_option", error))?;
        let Some(advertised_value) = option.values.iter().find(|choice| choice.as_str() == value)
        else {
            return Err(stage(
                "session/set_config_option",
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("server does not advertise {category} value {value:?}"),
                ),
            ));
        };
        if option.current_value != *advertised_value {
            let updated = signals
                .startup(
                    "session/set_config_option",
                    client.set_config_option(session_id, &option.id, advertised_value),
                )
                .await?;
            config_options = Some(updated);
            verify_config_option(config_options.as_ref(), category, value)?;
        }
    }
    for (category, value) in requested.into_iter().flatten() {
        verify_config_option(config_options.as_ref(), category, value)?;
    }
    Ok(())
}

fn verify_config_option(
    config_options: Option<&Value>,
    category: &str,
    expected: &str,
) -> io::Result<()> {
    let option = find_select_option(config_options, category)
        .map_err(|error| stage("session/set_config_option", error))?;
    if option.current_value != expected {
        return Err(stage(
            "session/set_config_option",
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("server did not apply {category} value {expected:?}"),
            ),
        ));
    }
    Ok(())
}

struct OwnerSignals {
    interrupt: Signal,
    terminate: Signal,
}

impl OwnerSignals {
    fn register() -> io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    async fn race<T>(&mut self, operation: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            _ = self.interrupt.recv() => None,
            _ = self.terminate.recv() => None,
            result = operation => Some(result),
        }
    }

    async fn startup<T>(
        &mut self,
        method: &str,
        operation: impl Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        self.race(operation)
            .await
            .unwrap_or_else(|| {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "startup interrupted",
                ))
            })
            .map_err(|error| stage(method, error))
    }
}

pub(super) struct AcpRunner {
    process: AgentProcess,
    client: Option<StdioClient>,
    signals: OwnerSignals,
    session_id: String,
    prompt: String,
}

impl AcpRunner {
    pub(super) async fn run(&mut self, receiver: Receiver<Command>) -> io::Result<RunOutcome> {
        let client = self.client.as_mut().expect("run before cleanup");
        let turn = async {
            self.signals
                .race(client.prompt(&self.session_id, &self.prompt))
                .await
                .unwrap_or(Ok(RunOutcome::Aborted))
                .map_err(|error| stage("session/prompt", error))
        };
        await_with_unsupported_commands(turn, receiver, "acp").await
    }

    pub(super) async fn cleanup(&mut self) -> io::Result<()> {
        drop(self.client.take());
        reap(&mut self.process).await
    }
}

async fn reap(process: &mut AgentProcess) -> io::Result<()> {
    let grace = Duration::from_millis(250);
    match tokio::time::timeout(grace, process.wait()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => collapse_errors(Err(error), process.terminate().await),
        Err(_) => process.terminate().await,
    }
    .map_err(|error| stage("cleanup", error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_launch_words_without_expansion() {
        for (command, program, args) in [
            ("pid-acp", "pid-acp", &[][..]),
            ("agy acp", "agy", &["acp"][..]),
            (
                r#""/some path/wrapper" word\ with\ spaces '' "$HOME" ; * $(id) `id`"#,
                "/some path/wrapper",
                &["word with spaces", "", "$HOME", ";", "*", "$(id)", "`id`"][..],
            ),
        ] {
            let launch = Launch::parse(command).unwrap();
            assert_eq!(launch.program, program);
            assert_eq!(launch.args, args);
        }
    }

    #[test]
    fn rejects_invalid_launch_words() {
        for command in [
            "",
            " \t\n",
            "\r",
            "'' acp",
            "agy 'acp",
            "agy \"acp",
            "agy acp\\",
            "# comment",
        ] {
            let error = Launch::parse(command).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains("WAAP_ACP_COMMAND"));
        }
    }
}

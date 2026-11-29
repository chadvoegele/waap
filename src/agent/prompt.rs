use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

use super::backend::{AgentSessionRun, Backend, RunOutcome, StartContext};
use super::commands::CommandDispatcher;
use super::control::{ControlServer, SocketListener, SocketPath};
use super::process::collapse_errors;
use super::{
    agent_report_json, load_agent_metadata, load_agent_report, print_agent_report_human,
    transition_agent_status, write_agent_record, AgentReport, AgentStatus, AgentSystem,
};
use crate::cli::{Delivery, OutputFormat};
use crate::root::ControlRoot;

pub(crate) fn read_prompt(
    text: Option<String>,
    terminal: bool,
    mut stdin: impl Read,
) -> io::Result<String> {
    let text = match text {
        Some(text) => text,
        None if terminal => return Err(invalid("supply --text or redirect prompt input")),
        None => {
            let mut text = String::new();
            stdin.read_to_string(&mut text)?;
            text
        }
    };
    if text.trim().is_empty() {
        return Err(invalid("prompt must contain a non-whitespace character"));
    }
    Ok(text)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

enum Route {
    Steer,
    Start {
        backend: Box<Backend>,
        session_id: Option<String>,
    },
}

fn decide_and_claim(root: &Path, id: &str, delivery: Delivery) -> io::Result<Route> {
    let _lock = crate::state::StateLock::acquire(root)?;
    let mut metadata = load_agent_metadata(root, id)?;
    let status = AgentStatus::parse(&metadata.status).expect("validated status");
    if status == AgentStatus::Running && delivery != Delivery::Start {
        return Ok(Route::Steer);
    }
    if delivery == Delivery::Steer {
        return Err(invalid(format!(
            "agent {id} is {}, expected running",
            status.as_str()
        )));
    }
    transition_agent_status(&mut metadata, AgentStatus::Running)?;
    if status != AgentStatus::Ready && metadata.session_id.is_none() {
        return Err(invalid(format!(
            "agent {id} has no saved session to resume; register a new agent for a fresh session"
        )));
    }
    let system = metadata.system.as_ref().ok_or_else(|| {
        invalid(format!(
            "agent {id} has no registered system; register a new agent"
        ))
    })?;
    if metadata.session_id.is_some() && *system != AgentSystem::Pi {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{} does not support session resume; register a new agent for a fresh session",
                system.as_str()
            ),
        ));
    }
    let backend = system.backend(Some(&metadata.options))?;
    write_agent_record(root, id, &metadata)?;
    Ok(Route::Start {
        backend: Box::new(backend),
        session_id: metadata.session_id,
    })
}

pub(crate) fn prompt_agent(
    repository_root: &Path,
    root: &Path,
    control: io::Result<ControlRoot>,
    output: &OutputFormat,
    agent_id: &str,
    delivery: Delivery,
    text: &str,
) -> io::Result<ExitCode> {
    match decide_and_claim(root, agent_id, delivery)? {
        Route::Steer => {
            super::steer::steer_agent(control, agent_id, text)?;
            super::steer::print_steering_report(output, agent_id);
            Ok(ExitCode::SUCCESS)
        }
        Route::Start {
            mut backend,
            session_id,
        } => own_turn(
            root,
            control,
            output,
            StartContext {
                agent_id,
                prompt: text,
                repository_root,
            },
            session_id.as_deref(),
            &mut backend,
        ),
    }
}

fn print_run_agent_report(output_format: &OutputFormat, header: &str, report: &AgentReport) {
    match output_format {
        OutputFormat::Json => println!("{}", agent_report_json(report)),
        OutputFormat::HumanReadable => print_agent_report_human(header, report),
    }
}

fn own_turn(
    waap_root: &Path,
    control_root: io::Result<ControlRoot>,
    output_format: &OutputFormat,
    context: StartContext<'_>,
    session_id: Option<&str>,
    backend: &mut Backend,
) -> io::Result<ExitCode> {
    let id = context.agent_id;
    let execution = execute_turn(
        waap_root,
        control_root,
        output_format,
        context,
        session_id,
        backend,
    );
    let (status, header, result) = match execution {
        Ok(RunOutcome::Completed) => (
            AgentStatus::Completed,
            "Completed agent",
            Ok(ExitCode::SUCCESS),
        ),
        Ok(RunOutcome::Aborted) => (AgentStatus::Aborted, "Aborted agent", Ok(ExitCode::SUCCESS)),
        Ok(RunOutcome::Failed(code)) => (AgentStatus::Failed, "Failed agent", Ok(code)),
        Err(error) => (AgentStatus::Failed, "Failed agent", Err(error)),
    };
    let settlement = persist_agent_status(waap_root, output_format, id, status, header);
    match (result, settlement) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(error),
        (Err(primary), Err(error)) => Err(io::Error::new(
            primary.kind(),
            format!(
                "{primary}; failed to persist agent {} state: {error}",
                status.as_str()
            ),
        )),
    }
}

fn execute_turn(
    waap_root: &Path,
    control_root: io::Result<ControlRoot>,
    output_format: &OutputFormat,
    context: StartContext<'_>,
    session_id: Option<&str>,
    backend: &mut Backend,
) -> io::Result<RunOutcome> {
    let agent_id = context.agent_id;
    let report = load_agent_report(waap_root, agent_id)?;
    print_run_agent_report(output_format, "Running agent", &report);
    let repository_root = context.repository_root.canonicalize()?;
    let socket_path = SocketPath::for_agent(&control_root?, agent_id)?;
    super::runtime::new()?.block_on(async {
        let (dispatcher, receiver) = CommandDispatcher::create_channel();
        let mut session_run = backend
            .start(
                StartContext {
                    repository_root: &repository_root,
                    ..context
                },
                session_id,
                receiver,
            )
            .await?;
        let listener = (|| {
            if session_id.is_none() {
                update_agent_session(waap_root, output_format, agent_id, &session_run.session_id)?;
            }
            SocketListener::bind(socket_path)
        })();
        match listener {
            Ok(listener) => {
                AgentApp::new(session_run, ControlServer::new(listener, dispatcher))
                    .run()
                    .await
            }
            Err(error) => collapse_errors(Err(error), session_run.runner.cleanup().await),
        }
    })
}

pub(super) struct AgentApp {
    run: AgentSessionRun,
    control: ControlServer,
}

impl AgentApp {
    pub(super) fn new(run: AgentSessionRun, control: ControlServer) -> Self {
        Self { run, control }
    }

    pub(super) async fn run(&mut self) -> io::Result<RunOutcome> {
        use futures_util::FutureExt;
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let (outcome, control) = tokio::join!(
            async {
                let result = std::panic::AssertUnwindSafe(self.run.run())
                    .catch_unwind()
                    .await;
                let _ = shutdown.send(());
                result.unwrap_or_else(|_| Err(io::Error::other("agent wait panicked")))
            },
            self.control.run(async {
                let _ = stopped.await;
            }),
        );
        if let Err(error) = control {
            log::error!("control server failed: {error}");
        }
        let outcome = collapse_errors(outcome, self.control.close());
        collapse_errors(outcome, self.cleanup().await)
    }

    async fn cleanup(&mut self) -> io::Result<()> {
        self.run.runner.cleanup().await
    }
}

fn update_agent_session(
    waap_root: &Path,
    output_format: &OutputFormat,
    agent_id: &str,
    session_id: &str,
) -> io::Result<()> {
    let report = {
        let _lock = crate::state::StateLock::acquire(waap_root)?;
        let mut metadata = load_agent_metadata(waap_root, agent_id)?;
        if metadata.status != AgentStatus::Running.as_str() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("agent {agent_id} must be running to assign a session"),
            ));
        }
        if let Some(existing_session_id) = &metadata.session_id {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("agent {agent_id} already has session id {existing_session_id}"),
            ));
        }
        metadata.session_id = Some(session_id.to_string());
        write_agent_record(waap_root, agent_id, &metadata)?;
        load_agent_report(waap_root, agent_id)?
    };
    print_run_agent_report(
        output_format,
        &format!(
            "{} session",
            report
                .metadata
                .system
                .as_ref()
                .map_or("Agent", AgentSystem::as_str)
        ),
        &report,
    );
    Ok(())
}

fn persist_agent_status(
    waap_root: &Path,
    output_format: &OutputFormat,
    agent_id: &str,
    status: AgentStatus,
    header: &str,
) -> io::Result<()> {
    let report = {
        let _lock = crate::state::StateLock::acquire(waap_root)?;
        let mut metadata = load_agent_metadata(waap_root, agent_id)?;
        if metadata.status == status.as_str() {
            return Ok(());
        }
        transition_agent_status(&mut metadata, status)?;
        write_agent_record(waap_root, agent_id, &metadata)?;
        load_agent_report(waap_root, agent_id)?
    };
    print_run_agent_report(output_format, header, &report);
    Ok(())
}

#[cfg(test)]
mod tests;

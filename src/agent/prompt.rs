use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

use serde_json::json;

use super::backend::{AgentSessionRun, Backend, RunOutcome, StartContext};
use super::commands::CommandDispatcher;
use super::control::{client::ControlClient, ControlServer, SocketListener, SocketPath};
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

fn route_prompt(
    root: &Path,
    id: &str,
    delivery: Delivery,
    resume_failed: bool,
) -> io::Result<Route> {
    let _lock = crate::state::StateLock::acquire(root)?;
    let mut metadata = load_agent_metadata(root, id)?;
    let status = AgentStatus::parse(&metadata.status).expect("validated status");
    if resume_failed {
        validate_failed_resume(id, status, &metadata, delivery)?;
        // failed -> running is allowed only for this explicit recovery request.
        metadata.status = AgentStatus::Running.as_str().to_owned();
    } else {
        if let Some(system) = &metadata.system {
            system.validate_delivery(status, metadata.session_id.is_some(), delivery)?;
        }
        if status == AgentStatus::Running && delivery != Delivery::Start {
            return Ok(Route::Steer);
        }
        if delivery == Delivery::Steer {
            return Err(invalid(format!(
                "agent {id} is {}, expected running",
                status.as_str()
            )));
        }
        transition_agent_status(&mut metadata, AgentStatus::Running).map_err(|error| {
            if status == AgentStatus::Failed
                && metadata.system == Some(AgentSystem::Claude)
                && metadata.session_id.is_some()
            {
                invalid(format!(
                    "{error}; to continue agent {id}'s saved Claude session, rerun with --resume-failed"
                ))
            } else {
                error
            }
        })?;
    }
    if status != AgentStatus::Ready && metadata.session_id.is_none() {
        return Err(invalid(format!(
            "agent {id} has no saved session to resume; create a new agent for a fresh session"
        )));
    }
    let system = metadata
        .system
        .as_ref()
        .ok_or_else(|| invalid(format!("agent {id} has no backend set; create a new agent")))?;
    if metadata.session_id.is_some() && !system.supports_resume() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{} does not support session resume; create a new agent for a fresh session",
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

pub(crate) struct PromptRequest<'a> {
    pub(crate) agent_id: &'a str,
    pub(crate) delivery: Delivery,
    /// Explicitly resume a failed Claude agent's saved session.
    pub(crate) resume_failed: bool,
    pub(crate) text: &'a str,
}

/// Recovery never replays the failed prompt or falls back to a fresh session.
fn validate_failed_resume(
    id: &str,
    status: AgentStatus,
    metadata: &super::AgentMetadata,
    delivery: Delivery,
) -> io::Result<()> {
    if status != AgentStatus::Failed {
        return Err(invalid(format!(
            "agent {id} is {}; --resume-failed applies only to failed agents",
            status.as_str()
        )));
    }
    if delivery == Delivery::Steer {
        return Err(invalid(
            "--resume-failed starts a turn; it cannot be combined with --delivery=steer",
        ));
    }
    if metadata.system != Some(AgentSystem::Claude) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "--resume-failed supports only Claude agents",
        ));
    }
    let Some(session_id) = &metadata.session_id else {
        return Err(invalid(format!(
            "agent {id} has no saved session to resume; create a new agent for a fresh session"
        )));
    };
    uuid::Uuid::parse_str(session_id).map_err(|_| {
        invalid(format!(
            "agent {id} has an invalid saved Claude session; create a new agent"
        ))
    })?;
    Ok(())
}

pub(crate) fn prompt_agent(
    repository_root: &Path,
    root: &Path,
    control: io::Result<ControlRoot>,
    output: &OutputFormat,
    request: PromptRequest<'_>,
) -> io::Result<ExitCode> {
    let PromptRequest {
        agent_id,
        delivery,
        resume_failed,
        text,
    } = request;
    match route_prompt(root, agent_id, delivery, resume_failed)? {
        Route::Steer => {
            steer_agent(control, agent_id, text)?;
            print_steering_report(output, agent_id);
            Ok(ExitCode::SUCCESS)
        }
        Route::Start {
            mut backend,
            session_id,
        } => run_turn(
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

fn steer_agent(
    control_root: io::Result<ControlRoot>,
    agent_id: &str,
    prompt: &str,
) -> io::Result<()> {
    let path = SocketPath::for_agent(&control_root?, agent_id)?;
    super::runtime::new()?.block_on(async {
        ControlClient::connect(path.as_path())
            .await?
            .steer(prompt)
            .await
    })
}

fn print_steering_report(format: &OutputFormat, agent_id: &str) {
    match format {
        OutputFormat::Json => println!("{}", json!({"agent_id": agent_id, "accepted": true})),
        OutputFormat::HumanReadable => println!("Steering accepted for agent {agent_id}"),
    }
}

fn print_run_agent_report(output_format: &OutputFormat, header: &str, report: &AgentReport) {
    match output_format {
        OutputFormat::Json => println!("{}", agent_report_json(report)),
        OutputFormat::HumanReadable => print_agent_report_human(header, report),
    }
}

fn run_turn(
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
mod tests {
    use super::PromptRequest;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::atomic::Ordering;
    use std::{fs, io};

    use clap::ValueEnum;
    use serde_json::json;
    use tempfile::tempdir;

    use super::{prompt_agent, read_prompt, route_prompt, update_agent_session, Route};
    use crate::agent::backend::{fake::FakeBackend, Backend, RunOutcome, StartContext};
    use crate::agent::control::SocketPath;
    use crate::agent::{
        agent_path, agent_report_json, load_agent_metadata, read_agent_record,
        transition_agent_status, write_agent_record, AgentMetadata, AgentReport, AgentRunOptions,
        AgentStatus, AgentSystem, CODEX_ENV_LOCK, PI_ENV_LOCK,
    };
    use crate::cli::{Delivery, OutputFormat};
    use crate::test_git::{init_repo_with_commit, run as git};

    const PROMPT: &str = "  # 雪\n\n'quoted' `$HOME`\n";

    fn claim_and_run(
        repository_root: &Path,
        root: &Path,
        control: std::io::Result<crate::root::ControlRoot>,
        output: &OutputFormat,
        id: &str,
        backend: &mut Backend,
    ) -> std::io::Result<ExitCode> {
        let route = {
            let _lock = CODEX_ENV_LOCK.lock().unwrap();
            route_prompt(root, id, Delivery::Start, false)?
        };
        let Route::Start { session_id, .. } = route else {
            unreachable!()
        };
        super::run_turn(
            root,
            control,
            output,
            StartContext {
                agent_id: id,
                prompt: PROMPT,
                repository_root,
            },
            session_id.as_deref(),
            backend,
        )
    }

    fn run_agent_with_backend(
        repository_root: &Path,
        waap_root: &Path,
        output_format: &OutputFormat,
        agent_id: &str,
        backend: &mut Backend,
    ) -> std::io::Result<ExitCode> {
        let runtime = tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        claim_and_run(
            repository_root,
            waap_root,
            crate::root::find_control_root_in(repository_root, Some(runtime.path().as_os_str())),
            output_format,
            agent_id,
            backend,
        )
    }

    fn mark_completed(root: &Path, output: &OutputFormat, id: &str) -> std::io::Result<()> {
        super::persist_agent_status(root, output, id, AgentStatus::Completed, "Completed agent")
    }

    fn mark_failed(root: &Path, output: &OutputFormat, id: &str) -> std::io::Result<()> {
        super::persist_agent_status(root, output, id, AgentStatus::Failed, "Failed agent")
    }

    #[test]
    fn acp_delivery_rejections_leave_the_record_unchanged() {
        let root = tempdir().unwrap();
        init_repo_with_commit(root.path());
        let id = "aa-acp";
        let record = seed_agent_record(root.path(), id, "ready");
        for status in AgentStatus::value_variants() {
            for session_id in [None, Some("previous-session".to_owned())] {
                let mut metadata = load_agent_metadata(root.path(), id).unwrap();
                metadata.status = status.as_str().to_owned();
                metadata.system = Some(AgentSystem::Acp);
                metadata.session_id = session_id.clone();
                write_agent_record(root.path(), id, &metadata).unwrap();
                let before = fs::read(&record).unwrap();
                for delivery in [Delivery::Steer, Delivery::Asap, Delivery::Start] {
                    if *status == AgentStatus::Ready
                        && session_id.is_none()
                        && delivery != Delivery::Steer
                    {
                        continue;
                    }
                    let Err(error) = route_prompt(root.path(), id, delivery, false) else {
                        panic!("unexpected ACP route for {status:?}, {session_id:?}, {delivery:?}");
                    };
                    let kind = if *status == AgentStatus::Running && delivery == Delivery::Start {
                        io::ErrorKind::InvalidInput
                    } else {
                        io::ErrorKind::Unsupported
                    };
                    assert_eq!(error.kind(), kind);
                    assert_eq!(fs::read(&record).unwrap(), before);
                }
            }
        }
    }

    #[test]
    fn socket_runs_without_state_lock_or_steering_metadata_changes() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let repository = tempdir().unwrap();
        init_repo_with_commit(repository.path());
        let agent_id = "aa-1";
        let record = seed_agent_record(repository.path(), agent_id, "ready");
        let runtime = tempdir().unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path =
            crate::root::find_control_root_in(repository.path(), Some(runtime.path().as_os_str()))
                .unwrap()
                .path()
                .join("aa-1.sock");
        let endpoint = path.clone();
        let root = repository.path().to_path_buf();
        let prompt = "  λ\n'\" $() `prompt`  ";
        let mut backend = Backend::Fake(FakeBackend {
            wait_action: Some(Box::new(move || {
                let _lock = crate::state::StateLock::acquire(&root)?;
                let record = root.join("agents/aa-1/agent.md");
                let before = fs::read(&record)?;
                let head = git(&root, &["rev-parse", "HEAD"]);
                let mut socket = UnixStream::connect(&path)?;
                socket.set_read_timeout(Some(Duration::from_secs(5)))?;
                writeln!(
                    socket,
                    "{}",
                    json!({"version":1,"request_id":uuid::Uuid::from_u128(1).to_string(),"method":"steer","prompt":prompt})
                )?;
                let mut line = String::new();
                BufReader::new(socket).read_line(&mut line)?;
                let response: serde_json::Value = serde_json::from_str(&line)?;
                assert_eq!(response["accepted"], true);
                assert_eq!(fs::read(&record)?, before);
                assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
                fs::write(root.join("output"), "backend output continued")?;
                Ok(())
            })),
            ..FakeBackend::default()
        });
        let result = claim_and_run(
            repository.path(),
            repository.path(),
            crate::root::find_control_root_in(repository.path(), Some(runtime.path().as_os_str())),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap();
        assert_eq!(result, ExitCode::SUCCESS);
        assert_eq!(backend.fake().steer_calls.lock().unwrap()[0].0, prompt);
        assert_eq!(
            fs::read_to_string(repository.path().join("output")).unwrap(),
            "backend output continued"
        );
        assert!(fs::read_to_string(record)
            .unwrap()
            .contains("status = \"completed\""));
        assert!(!endpoint.exists());
    }

    #[test]
    fn wait_panic_persists_failure() {
        let mut backend = Backend::Fake(FakeBackend {
            wait_action: Some(Box::new(|| panic!("wait failed"))),
            ..FakeBackend::default()
        });
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");

        let error = run_agent_with_backend(
            dir.path(),
            dir.path(),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "agent wait panicked");
        assert_eq!(
            read_agent_record(dir.path(), agent_id).unwrap().0.status,
            "failed"
        );
    }

    #[test]
    fn run_report_json_includes_running_status_and_session_id() {
        let report = AgentReport {
            agent_id: "aa-3881fda0".to_string(),
            path: std::path::PathBuf::from("agents/aa-3881fda0/agent.md"),
            metadata: AgentMetadata {
                name: None,
                creation_date: "2026-06-18T15:00:34Z".to_string(),
                status: "running".to_string(),
                session_id: Some("ses_abc123".to_string()),
                system: Some(AgentSystem::Codex),
                options: Default::default(),
            },
            file_size: 512,
        };

        let json = agent_report_json(&report);

        assert_eq!(json["metadata"]["status"], "running");
        assert_eq!(json["metadata"]["session_id"], "ses_abc123");
        assert_eq!(
            json,
            json!({
                "agent_id": "aa-3881fda0",
                "path": "agents/aa-3881fda0/agent.md",
                "metadata": {
                    "name": null,
                    "creation_date": "2026-06-18T15:00:34Z",
                    "status": "running",
                    "session_id": "ses_abc123",
                    "system": "codex",
                    "model": null,
                    "reasoning_effort": null,
                },
                "file_size": 512,
            })
        );
    }

    fn set_system(root: &Path, id: &str, system: AgentSystem) {
        let mut metadata = load_agent_metadata(root, id).unwrap();
        metadata.system = Some(system);
        write_agent_record(root, id, &metadata).unwrap();
    }

    fn write_file(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn seed_agent_record(root: &Path, agent_id: &str, status: &str) -> PathBuf {
        let path = root.join(format!("agents/{agent_id}/agent.md"));
        write_file(
            &path,
            &format!(
                "+++\ncreation_date = 2026-06-18T15:00:34Z\nstatus = \"{status}\"\nsystem = \"codex\"\n+++\n\n# Purpose\nDo work\n"
            ),
        );
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "seed agent"]);
        path
    }

    #[test]
    fn start_rejects_running_status() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "running");

        let error = route_prompt(dir.path(), agent_id, Delivery::Start, false)
            .err()
            .unwrap();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            error.to_string(),
            "invalid agent status transition: running -> running"
        );
    }

    #[test]
    fn competing_run_does_not_mark_the_active_owner_failed() {
        use std::sync::mpsc;
        use std::time::Duration;
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let state = tempdir().unwrap();
        let agent_id = "aa-00000001";
        write_file(
            &state.path().join("agents/aa-00000001/agent.md"),
            "+++\ncreation_date = 2026-06-18T15:00:34Z\nstatus = \"ready\"\nsystem = \"codex\"\n+++\n",
        );
        let root = dir.path().to_path_buf();
        let state_root = state.path().to_path_buf();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let owner = std::thread::spawn(move || {
            let mut backend = Backend::Fake(FakeBackend {
                wait_action: Some(Box::new(move || {
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(())
                })),
                ..FakeBackend::default()
            });
            run_agent_with_backend(
                &root,
                &state_root,
                &OutputFormat::Json,
                agent_id,
                &mut backend,
            )
            .unwrap()
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut contender = Backend::Fake(FakeBackend::default());
        let error = run_agent_with_backend(
            dir.path(),
            state.path(),
            &OutputFormat::Json,
            agent_id,
            &mut contender,
        )
        .unwrap_err();
        assert!(error.to_string().contains("running -> running"));
        assert!(contender.fake().start_calls.is_empty());
        assert_eq!(
            read_agent_record(state.path(), agent_id).unwrap().0.status,
            "running"
        );
        release_tx.send(()).unwrap();
        assert_eq!(owner.join().unwrap(), ExitCode::SUCCESS);
        assert_eq!(
            read_agent_record(state.path(), agent_id).unwrap().0.status,
            "completed"
        );
    }

    #[test]
    fn production_run_rejects_running_before_loading_opencode_environment() {
        let _lock = crate::agent::OPENCODE_ENV_LOCK.lock().unwrap();
        let names = [
            "OPENCODE_SERVER_URL",
            "OPENCODE_SERVER_USERNAME",
            "OPENCODE_SERVER_PASSWORD",
            "OPENCODE_SERVER_MODEL",
        ];
        let previous = names.map(std::env::var_os);
        for name in names {
            std::env::remove_var(name);
        }
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "running");
        set_system(dir.path(), agent_id, AgentSystem::Opencode);

        let error = prompt_agent(
            dir.path(),
            dir.path(),
            Err(std::io::Error::other("control root unavailable")),
            &OutputFormat::Json,
            PromptRequest {
                agent_id,
                delivery: Delivery::Start,
                resume_failed: false,
                text: PROMPT,
            },
        )
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        for (name, value) in names.into_iter().zip(previous) {
            if let Some(value) = value {
                std::env::set_var(name, value);
            }
        }
    }

    #[test]
    fn backend_construction_error_leaves_ready_agent_unchanged() {
        let _lock = crate::agent::OPENCODE_ENV_LOCK.lock().unwrap();
        let names = [
            "OPENCODE_SERVER_URL",
            "OPENCODE_SERVER_USERNAME",
            "OPENCODE_SERVER_PASSWORD",
            "OPENCODE_SERVER_MODEL",
        ];
        let previous = names.map(std::env::var_os);
        for name in names {
            std::env::remove_var(name);
        }
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        set_system(dir.path(), agent_id, AgentSystem::Opencode);

        let error = prompt_agent(
            dir.path(),
            dir.path(),
            Err(std::io::Error::other("control root unavailable")),
            &OutputFormat::Json,
            PromptRequest {
                agent_id,
                delivery: Delivery::Start,
                resume_failed: false,
                text: PROMPT,
            },
        )
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(
            read_agent_record(dir.path(), agent_id).unwrap().0.status,
            "ready"
        );
        for (name, value) in names.into_iter().zip(previous) {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }

    #[test]
    fn invalid_codex_environment_is_rejected_before_state_changes() {
        let _lock = CODEX_ENV_LOCK.lock().unwrap();
        let previous = std::env::var_os("CODEX_REASONING_EFFORT");
        std::env::set_var("CODEX_REASONING_EFFORT", "extreme");
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");

        let error = prompt_agent(
            dir.path(),
            dir.path(),
            Err(std::io::Error::other("control root unavailable")),
            &OutputFormat::Json,
            PromptRequest {
                agent_id,
                delivery: Delivery::Start,
                resume_failed: false,
                text: PROMPT,
            },
        )
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("CODEX_REASONING_EFFORT"));
        assert_eq!(
            read_agent_record(dir.path(), agent_id).unwrap().0.status,
            "ready"
        );

        match previous {
            Some(value) => std::env::set_var("CODEX_REASONING_EFFORT", value),
            None => std::env::remove_var("CODEX_REASONING_EFFORT"),
        }
    }

    #[test]
    fn invalid_pi_configuration_is_rejected_before_state_changes() {
        let _lock = PI_ENV_LOCK.lock().unwrap();
        let previous = std::env::var_os("WAAP_PI_REASONING_EFFORT");
        std::env::set_var("WAAP_PI_REASONING_EFFORT", "ultra");
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        set_system(dir.path(), agent_id, AgentSystem::Pi);

        let error = prompt_agent(
            dir.path(),
            dir.path(),
            Err(std::io::Error::other("control root unavailable")),
            &OutputFormat::Json,
            PromptRequest {
                agent_id,
                delivery: Delivery::Start,
                resume_failed: false,
                text: PROMPT,
            },
        )
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("WAAP_PI_REASONING_EFFORT"));
        assert_eq!(
            read_agent_record(dir.path(), agent_id).unwrap().0.status,
            "ready"
        );
        match previous {
            Some(value) => std::env::set_var("WAAP_PI_REASONING_EFFORT", value),
            None => std::env::remove_var("WAAP_PI_REASONING_EFFORT"),
        }
    }

    #[test]
    fn run_agent_passes_start_context_for_application_checkout() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        let mut backend = Backend::Fake(FakeBackend {
            session_id: "ses_started".to_string(),
            ..FakeBackend::default()
        });

        let code = run_agent_with_backend(
            dir.path(),
            dir.path(),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap();

        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(backend.fake().start_calls.len(), 1);
        assert_eq!(backend.fake().wait_calls.load(Ordering::SeqCst), 1);
        let call = &backend.fake().start_calls[0];
        assert_eq!(call.agent_id, agent_id);
        assert_eq!(call.prompt, PROMPT);
        assert_eq!(call.repository_root, dir.path().canonicalize().unwrap());

        let (metadata, _) = read_agent_record(dir.path(), agent_id).unwrap();
        assert_eq!(metadata.status, "completed");
        assert_eq!(metadata.system, Some(AgentSystem::Codex));
        assert_eq!(metadata.session_id.as_deref(), Some("ses_started"));
    }

    #[test]
    fn run_agent_persists_started_session_before_wait_completion() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        let mut backend = Backend::Fake(FakeBackend {
            session_id: "th_authentic".to_string(),
            ..FakeBackend::default()
        });

        let code = run_agent_with_backend(
            dir.path(),
            dir.path(),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap();

        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(backend.fake().start_calls.len(), 1);
        assert_eq!(backend.fake().wait_calls.load(Ordering::SeqCst), 1);
        let (metadata, _) = read_agent_record(dir.path(), agent_id).unwrap();
        assert_eq!(metadata.session_id.as_deref(), Some("th_authentic"));
        assert_eq!(metadata.status, "completed");
    }

    #[test]
    fn run_agent_failed_outcome_persists_failed_status() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        let mut backend = Backend::Fake(FakeBackend {
            outcome: Some(RunOutcome::Failed(ExitCode::from(7))),
            session_id: "claude-session".to_string(),
            ..FakeBackend::default()
        });

        let code = run_agent_with_backend(
            dir.path(),
            dir.path(),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap();

        assert_eq!(code, ExitCode::from(7));
        let metadata = read_agent_record(dir.path(), agent_id).unwrap().0;
        assert_eq!(metadata.status, "failed");
        assert_eq!(metadata.session_id.as_deref(), Some("claude-session"));
        assert_eq!(backend.fake().wait_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn successful_run_accepts_agent_persisted_completed_status() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        let root = dir.path().to_path_buf();
        let mut backend = Backend::Fake(FakeBackend {
            wait_action: Some(Box::new(move || {
                simulate_external_settlement(&root, agent_id, AgentStatus::Completed)
            })),
            ..FakeBackend::default()
        });

        let code = run_agent_with_backend(
            dir.path(),
            dir.path(),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap();

        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(
            read_agent_record(dir.path(), agent_id).unwrap().0.status,
            "completed"
        );
        assert_eq!(
            git(dir.path(), &["log", "-1", "--format=%s"]),
            "agent persisted completed"
        );
    }

    #[test]
    fn failed_run_preserves_exit_code_when_agent_persisted_failed_status() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        let root = dir.path().to_path_buf();
        let mut backend = Backend::Fake(FakeBackend {
            outcome: Some(RunOutcome::Failed(ExitCode::from(7))),
            wait_action: Some(Box::new(move || {
                simulate_external_settlement(&root, agent_id, AgentStatus::Failed)
            })),
            ..FakeBackend::default()
        });

        let code = run_agent_with_backend(
            dir.path(),
            dir.path(),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap();

        assert_eq!(code, ExitCode::from(7));
        assert_eq!(
            read_agent_record(dir.path(), agent_id).unwrap().0.status,
            "failed"
        );
        assert_eq!(
            git(dir.path(), &["log", "-1", "--format=%s"]),
            "agent persisted failed"
        );
    }

    #[test]
    fn long_socket_path_fails_before_socket_or_backend_creation() {
        use std::os::unix::fs::PermissionsExt;

        let repository = tempdir().unwrap();
        init_repo_with_commit(repository.path());
        let agent_id = "aa-long-path";
        seed_agent_record(repository.path(), agent_id, "ready");
        let runtime_base = tempdir().unwrap();
        let runtime = runtime_base.path().join("x".repeat(100));
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let mut backend = Backend::Fake(FakeBackend::default());
        let error = claim_and_run(
            repository.path(),
            repository.path(),
            crate::root::find_control_root_in(repository.path(), Some(runtime.as_os_str())),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("platform limit"));
        assert!(error.to_string().contains("shorten XDG_RUNTIME_DIR"));
        assert!(backend.fake().start_calls.is_empty());
        assert_eq!(backend.fake().wait_calls.load(Ordering::SeqCst), 0);
        assert!(!runtime.join("waap").exists());
    }

    #[test]
    fn run_agent_backend_error_propagates() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        let mut backend = Backend::Fake(FakeBackend {
            start_error: Some("launch failed".to_string()),
            ..FakeBackend::default()
        });

        let error = run_agent_with_backend(
            dir.path(),
            dir.path(),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "launch failed");
        assert_eq!(backend.fake().start_calls.len(), 1);
        assert_eq!(backend.fake().wait_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            read_agent_record(dir.path(), agent_id).unwrap().0.status,
            "failed"
        );
    }

    #[test]
    fn run_agent_wait_error_occurs_after_session_persistence() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        let mut backend = Backend::Fake(FakeBackend {
            session_id: "ses_started".to_string(),
            wait_error: Some("wait failed".to_string()),
            ..FakeBackend::default()
        });

        let error = run_agent_with_backend(
            dir.path(),
            dir.path(),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "wait failed");
        assert_eq!(backend.fake().wait_calls.load(Ordering::SeqCst), 1);
        let metadata = read_agent_record(dir.path(), agent_id).unwrap().0;
        assert_eq!(metadata.status, "failed");
        assert_eq!(metadata.session_id.as_deref(), Some("ses_started"));
    }

    #[test]
    fn run_agent_preserves_runner_error_when_agent_persisted_failed_status() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        let root = dir.path().to_path_buf();
        let mut backend = Backend::Fake(FakeBackend {
            wait_error: Some("wait failed".to_string()),
            wait_action: Some(Box::new(move || {
                simulate_external_settlement(&root, agent_id, AgentStatus::Failed)
            })),
            ..FakeBackend::default()
        });

        let error = run_agent_with_backend(
            dir.path(),
            dir.path(),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "wait failed");
        assert_eq!(
            read_agent_record(dir.path(), agent_id).unwrap().0.status,
            "failed"
        );
        assert_eq!(
            git(dir.path(), &["log", "-1", "--format=%s"]),
            "agent persisted failed"
        );
    }

    #[test]
    fn run_agent_preserves_wait_error_when_failure_persistence_is_rejected() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        let root = dir.path().to_path_buf();
        let mut backend = Backend::Fake(FakeBackend {
            wait_error: Some("wait failed".to_string()),
            wait_action: Some(Box::new(move || abort_agent(&root, agent_id))),
            ..FakeBackend::default()
        });

        let error = run_agent_with_backend(
            dir.path(),
            dir.path(),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(error.to_string().starts_with("wait failed;"));
        assert!(error
            .to_string()
            .contains("failed to persist agent failed state"));
        assert_eq!(
            read_agent_record(dir.path(), agent_id).unwrap().0.status,
            "aborted"
        );
    }

    #[test]
    fn successful_run_does_not_overwrite_concurrent_abort() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        let root = dir.path().to_path_buf();
        let mut backend = Backend::Fake(FakeBackend {
            wait_action: Some(Box::new(move || abort_agent(&root, agent_id))),
            ..FakeBackend::default()
        });

        let error = run_agent_with_backend(
            dir.path(),
            dir.path(),
            &OutputFormat::Json,
            agent_id,
            &mut backend,
        )
        .unwrap_err();

        assert!(error
            .to_string()
            .starts_with("invalid agent status transition: aborted -> completed"));
        assert_eq!(
            read_agent_record(dir.path(), agent_id).unwrap().0.status,
            "aborted"
        );
    }

    #[test]
    fn run_agent_rejects_failed_and_sessionless_followups() {
        for status in ["completed", "failed", "aborted"] {
            let dir = tempdir().unwrap();
            init_repo_with_commit(dir.path());
            let agent_id = "aa-00000001";
            seed_agent_record(dir.path(), agent_id, status);
            let mut backend = Backend::Fake(FakeBackend::default());

            let error = run_agent_with_backend(
                dir.path(),
                dir.path(),
                &OutputFormat::Json,
                agent_id,
                &mut backend,
            )
            .unwrap_err();

            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains(if status == "failed" {
                "failed -> running"
            } else {
                "has no saved session"
            }));
            assert!(backend.fake().start_calls.is_empty());
            assert_eq!(
                read_agent_record(dir.path(), agent_id).unwrap().0.status,
                status
            );
        }
    }

    #[test]
    fn mark_running_persists_running_transition() {
        let _lock = CODEX_ENV_LOCK.lock().unwrap();
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");
        assert!(matches!(
            route_prompt(dir.path(), agent_id, Delivery::Start, false).unwrap(),
            Route::Start { .. }
        ));
        assert_eq!(
            read_agent_record(dir.path(), agent_id).unwrap().0.status,
            "running"
        );
    }

    #[test]
    fn generated_session_ids_are_visible_in_shared_state_during_runs() {
        for (system, session_id) in [
            (AgentSystem::Opencode, "ses_live"),
            (AgentSystem::Codex, "th_live"),
            (AgentSystem::Pi, "pi_live"),
        ] {
            let dir = tempdir().unwrap();
            init_repo_with_commit(dir.path());
            let agent_id = "aa-00000001";
            seed_agent_record(dir.path(), agent_id, "running");
            let mut metadata = load_agent_metadata(dir.path(), agent_id).unwrap();
            metadata.system = Some(system.clone());

            write_agent_record(dir.path(), agent_id, &metadata).unwrap();
            update_agent_session(dir.path(), &OutputFormat::Json, agent_id, session_id).unwrap();

            let (main_metadata, _) = read_agent_record(dir.path(), agent_id).unwrap();
            assert_eq!(main_metadata.status, "running");
            assert_eq!(main_metadata.system, Some(system));
            assert_eq!(main_metadata.session_id.as_deref(), Some(session_id));
        }
    }

    #[test]
    fn mark_completed_updates_status() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        let path = seed_agent_record(dir.path(), agent_id, "running");

        mark_completed(dir.path(), &OutputFormat::Json, agent_id).unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("status = \"completed\"\n"));
    }

    #[test]
    fn mark_completed_is_idempotent_without_writing_or_committing() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        let path = seed_agent_record(dir.path(), agent_id, "completed");
        let head_before = git(dir.path(), &["rev-parse", "HEAD"]);

        let contents_before = fs::read_to_string(&path).unwrap();

        mark_completed(dir.path(), &OutputFormat::Json, agent_id).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), contents_before);
        let head_after = git(dir.path(), &["rev-parse", "HEAD"]);
        assert_eq!(head_before, head_after);
    }

    #[test]
    fn mark_failed_is_idempotent_without_writing_or_committing() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        let path = seed_agent_record(dir.path(), agent_id, "failed");
        let contents_before = fs::read_to_string(&path).unwrap();
        let head_before = git(dir.path(), &["rev-parse", "HEAD"]);

        mark_failed(dir.path(), &OutputFormat::Json, agent_id).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), contents_before);
        assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), head_before);
    }

    #[test]
    fn runner_terminal_persistence_rejects_conflicting_statuses() {
        for (current, desired) in [
            (AgentStatus::Completed, AgentStatus::Failed),
            (AgentStatus::Failed, AgentStatus::Completed),
            (AgentStatus::Aborted, AgentStatus::Completed),
            (AgentStatus::Aborted, AgentStatus::Failed),
        ] {
            let dir = tempdir().unwrap();
            init_repo_with_commit(dir.path());
            let agent_id = "aa-00000001";
            seed_agent_record(dir.path(), agent_id, current.as_str());
            let head_before = git(dir.path(), &["rev-parse", "HEAD"]);

            let error = match desired {
                AgentStatus::Completed => {
                    mark_completed(dir.path(), &OutputFormat::Json, agent_id).unwrap_err()
                }
                AgentStatus::Failed => {
                    mark_failed(dir.path(), &OutputFormat::Json, agent_id).unwrap_err()
                }
                _ => unreachable!(),
            };

            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            assert_eq!(
                error.to_string(),
                format!(
                    "invalid agent status transition: {} -> {}",
                    current.as_str(),
                    desired.as_str()
                )
            );
            assert_eq!(
                read_agent_record(dir.path(), agent_id).unwrap().0.status,
                current.as_str()
            );
            assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), head_before);
        }
    }

    #[test]
    fn mark_completed_does_not_change_ticket_status() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "running");

        let ticket_path = dir.path().join("tickets/tt-some-ticket/ticket.md");
        write_file(
            &ticket_path,
            "+++\ntitle = \"Some ticket\"\ncreation_date = 2026-06-18T15:00:34Z\nstatus = \"in-progress\"\n+++\n\n# Problem\nstuff\n",
        );
        let ticket_before = fs::read_to_string(&ticket_path).unwrap();

        mark_completed(dir.path(), &OutputFormat::Json, agent_id).unwrap();

        let ticket_after = fs::read_to_string(&ticket_path).unwrap();
        assert_eq!(ticket_before, ticket_after);
    }

    #[test]
    fn run_agent_claude_updates_status_and_session_id_in_frontmatter() {
        use crate::agent::{load_agent_metadata, load_agent_report, AgentSystem};

        let dir = tempdir().unwrap();
        let agent_id = "aa-3881fda0";
        let path = dir.path().join("agents/aa-3881fda0/agent.md");
        write_file(
            &path,
            "+++\ncreation_date = 2026-06-18T15:00:34Z\nrole = \"developer\"\nstatus = \"ready\"\nsystem = \"codex\"\n+++\n\n# Purpose\nDo work\n",
        );

        let mut metadata = load_agent_metadata(dir.path(), agent_id).unwrap();
        let session_id = "ses_test123".to_string();
        metadata.session_id = Some(session_id.clone());
        metadata.system = Some(AgentSystem::Claude);
        metadata.status = "running".to_string();
        crate::agent::write_agent_record(dir.path(), agent_id, &metadata).unwrap();

        let report = load_agent_report(dir.path(), agent_id).unwrap();

        assert_eq!(report.metadata.status, "running");
        assert_eq!(report.metadata.session_id.as_deref(), Some("ses_test123"));

        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("status = \"running\"\n"));
        assert!(contents.contains("session_id = \"ses_test123\"\n"));
        assert!(contents.contains("system = \"claude\"\n"));
        assert!(contents.ends_with("+++\n"));
    }

    #[test]
    fn update_agent_session_writes_codex_session_id_and_system() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        let path = seed_agent_record(dir.path(), agent_id, "running");

        update_agent_session(dir.path(), &OutputFormat::Json, agent_id, "th_abc123").unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("status = \"running\"\n"));
        assert!(contents.contains("session_id = \"th_abc123\"\n"));
        assert!(contents.contains("system = \"codex\"\n"));
    }

    #[test]
    fn update_agent_session_rejects_non_running_agent() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "ready");

        let error = update_agent_session(dir.path(), &OutputFormat::Json, agent_id, "th_abc123")
            .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("must be running"));
        assert_eq!(
            read_agent_record(dir.path(), agent_id).unwrap().0.status,
            "ready"
        );
    }

    #[test]
    fn update_agent_session_rejects_any_existing_session_id_without_committing() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "running");

        update_agent_session(dir.path(), &OutputFormat::Json, agent_id, "th_abc123").unwrap();
        let head_after_first = git(dir.path(), &["rev-parse", "HEAD"]);

        for session_id in ["th_abc123", "th_different"] {
            let error = update_agent_session(dir.path(), &OutputFormat::Json, agent_id, session_id)
                .unwrap_err();

            assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(
                error.to_string(),
                format!("agent {agent_id} already has session id th_abc123")
            );
            assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), head_after_first);
        }
    }

    #[test]
    fn update_agent_session_accepts_matching_system_without_session_id() {
        let dir = tempdir().unwrap();
        init_repo_with_commit(dir.path());
        let agent_id = "aa-00000001";
        seed_agent_record(dir.path(), agent_id, "running");

        update_agent_session(dir.path(), &OutputFormat::Json, agent_id, "th_abc123").unwrap();

        let (metadata, _) = read_agent_record(dir.path(), agent_id).unwrap();
        assert_eq!(metadata.session_id.as_deref(), Some("th_abc123"));
        assert_eq!(metadata.system, Some(AgentSystem::Codex));
    }

    fn abort_agent(root: &Path, agent_id: &str) -> std::io::Result<()> {
        let mut metadata = load_agent_metadata(root, agent_id)?;
        transition_agent_status(&mut metadata, AgentStatus::Aborted)?;
        write_agent_record(root, agent_id, &metadata)?;
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "abort agent"]);
        Ok(())
    }

    fn simulate_external_settlement(
        root: &Path,
        agent_id: &str,
        status: AgentStatus,
    ) -> std::io::Result<()> {
        let mut metadata = load_agent_metadata(root, agent_id)?;
        transition_agent_status(&mut metadata, status)?;
        write_agent_record(root, agent_id, &metadata)?;
        git(root, &["add", "-A"]);
        git(
            root,
            &[
                "commit",
                "-q",
                "-m",
                &format!("agent persisted {}", status.as_str()),
            ],
        );
        Ok(())
    }

    #[test]
    fn input_is_validated_without_trimming_or_falling_back() {
        let input = "  # 雪\n\n`'$HOME'`\n";
        assert_eq!(read_prompt(None, false, input.as_bytes()).unwrap(), input);
        assert_eq!(
            read_prompt(Some(input.into()), true, &[][..]).unwrap(),
            input
        );
        assert!(read_prompt(None, true, input.as_bytes()).is_err());
        assert!(read_prompt(None, false, &[][..]).is_err());
        assert!(read_prompt(Some("  \n".into()), false, input.as_bytes()).is_err());
    }

    #[test]
    fn steering_uses_the_owner_listening_when_it_connects() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::{fs::PermissionsExt, net::UnixListener};
        use std::time::Duration;

        let repo = tempfile::tempdir().unwrap();
        crate::test_git::init_repo_with_commit(repo.path());
        let root = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let control =
            crate::root::find_control_root_in(repo.path(), Some(runtime.path().as_os_str()))
                .unwrap();
        let id = "aa-route";
        let path = agent_path(root.path(), id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "+++\ncreation_date = 2026-06-18T15:00:34Z\nstatus = \"running\"\nsystem = \"pi\"\n+++\n",
        )
        .unwrap();
        let socket = SocketPath::for_agent(&control, id).unwrap();
        std::fs::create_dir_all(socket.as_path().parent().unwrap()).unwrap();
        let old = UnixListener::bind(socket.as_path()).unwrap();
        std::fs::remove_file(socket.as_path()).unwrap();
        let listener = UnixListener::bind(socket.as_path()).unwrap();
        let receiver = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "steer");
            assert_eq!(request["prompt"], "new owner");
            let reply = serde_json::json!({
                "version": 1, "request_id": request["request_id"], "accepted": true
            });
            writeln!(stream, "{reply}").unwrap();
        });
        let code = prompt_agent(
            repo.path(),
            root.path(),
            Ok(control),
            &OutputFormat::Json,
            PromptRequest {
                agent_id: id,
                delivery: Delivery::Asap,
                resume_failed: false,
                text: "new owner",
            },
        )
        .unwrap();
        receiver.join().unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        old.set_nonblocking(true).unwrap();
        assert_eq!(old.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn delivery_matrix_changes_state_only_for_starts() {
        use AgentStatus::*;
        use Delivery::*;
        let _lock = PI_ENV_LOCK.lock().unwrap();
        for (status, routes) in [
            (Ready, ["start", "reject", "start"]),
            (Running, ["reject", "steer", "steer"]),
            (Completed, ["start", "reject", "start"]),
            (Aborted, ["start", "reject", "start"]),
            (Failed, ["reject", "reject", "reject"]),
        ] {
            for (delivery, expected) in [Start, Steer, Asap].into_iter().zip(routes) {
                let dir = tempfile::tempdir().unwrap();
                let id = "aa-route";
                let saved = (status != Ready).then_some("saved");
                write_agent_record(
                    dir.path(),
                    id,
                    &AgentMetadata {
                        name: None,
                        creation_date: "2026-06-18T15:00:34Z".into(),
                        status: status.as_str().into(),
                        session_id: saved.map(str::to_owned),
                        system: Some(AgentSystem::Pi),
                        options: AgentRunOptions::default(),
                    },
                )
                .unwrap();
                let path = agent_path(dir.path(), id);
                let before = std::fs::read(&path).unwrap();
                let route = route_prompt(dir.path(), id, delivery, false);
                match route {
                    Ok(Route::Start { session_id, .. }) => {
                        assert_eq!(expected, "start");
                        assert_eq!(session_id.as_deref(), saved);
                        let record = load_agent_metadata(dir.path(), id).unwrap();
                        assert_eq!(record.status, "running");
                        assert_eq!(record.session_id.as_deref(), saved);
                    }
                    Ok(Route::Steer) => assert_eq!(expected, "steer"),
                    Err(error) => assert_eq!(expected, "reject", "{error}"),
                }
                if expected != "start" {
                    assert_eq!(std::fs::read(path).unwrap(), before);
                }
            }
        }
    }

    #[test]
    fn resume_failed_routes_only_failed_claude_agents_with_a_valid_session() {
        use AgentStatus::*;
        const SESSION: &str = "00000000-0000-4000-8000-000000000001";
        let claude = Some(AgentSystem::Claude);
        for (status, system, session, delivery, resume_failed, expected) in [
            (
                Failed,
                claude.clone(),
                Some(SESSION),
                Delivery::Start,
                true,
                "start",
            ),
            (
                Failed,
                claude.clone(),
                Some(SESSION),
                Delivery::Asap,
                true,
                "start",
            ),
            (
                Failed,
                claude.clone(),
                Some(SESSION),
                Delivery::Steer,
                true,
                "cannot be combined",
            ),
            (
                Failed,
                claude.clone(),
                None,
                Delivery::Asap,
                true,
                "no saved session",
            ),
            (
                Failed,
                claude.clone(),
                Some("saved"),
                Delivery::Asap,
                true,
                "invalid saved Claude session",
            ),
            (
                Failed,
                Some(AgentSystem::Pi),
                Some(SESSION),
                Delivery::Asap,
                true,
                "only Claude",
            ),
            (
                Failed,
                Some(AgentSystem::Codex),
                Some(SESSION),
                Delivery::Asap,
                true,
                "only Claude",
            ),
            (
                Failed,
                None,
                Some(SESSION),
                Delivery::Asap,
                true,
                "only Claude",
            ),
            (
                Completed,
                claude.clone(),
                Some(SESSION),
                Delivery::Asap,
                true,
                "only to failed",
            ),
            (
                Aborted,
                claude.clone(),
                Some(SESSION),
                Delivery::Asap,
                true,
                "only to failed",
            ),
            (
                Running,
                claude.clone(),
                Some(SESSION),
                Delivery::Asap,
                true,
                "only to failed",
            ),
            (
                Ready,
                claude.clone(),
                None,
                Delivery::Asap,
                true,
                "only to failed",
            ),
            (
                Failed,
                claude.clone(),
                Some(SESSION),
                Delivery::Asap,
                false,
                "rerun with --resume-failed",
            ),
            (
                Failed,
                Some(AgentSystem::Pi),
                Some(SESSION),
                Delivery::Asap,
                false,
                "failed -> running",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let id = "aa-recover";
            write_agent_record(
                dir.path(),
                id,
                &AgentMetadata {
                    name: None,
                    creation_date: "2026-06-18T15:00:34Z".into(),
                    status: status.as_str().into(),
                    session_id: session.map(str::to_owned),
                    system: system.clone(),
                    options: AgentRunOptions::default(),
                },
            )
            .unwrap();
            let path = agent_path(dir.path(), id);
            let before = std::fs::read(&path).unwrap();
            let case = format!("{status:?} {system:?} {session:?} {delivery:?} {resume_failed}");
            match route_prompt(dir.path(), id, delivery, resume_failed) {
                Ok(Route::Start { session_id, .. }) => {
                    assert_eq!(expected, "start", "{case}");
                    assert_eq!(session_id.as_deref(), session, "{case}");
                    let record = load_agent_metadata(dir.path(), id).unwrap();
                    assert_eq!(record.status, "running", "{case}");
                    assert_eq!(record.session_id.as_deref(), session, "{case}");
                }
                Ok(Route::Steer) => panic!("{case} steered"),
                Err(error) => {
                    assert!(error.to_string().contains(expected), "{case}: {error}");
                    assert_eq!(std::fs::read(&path).unwrap(), before, "{case}");
                }
            }
        }
    }
}

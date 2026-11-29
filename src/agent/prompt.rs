use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

use super::backend::StartContext;
use super::{
    read_agent_record, transition_agent_status, write_agent_record, AgentRunOptions, AgentStatus,
    AgentSystem,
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

pub(super) enum Route<B> {
    Steer,
    Start {
        backend: B,
        session_id: Option<String>,
    },
}

pub(super) fn decide_and_claim<B>(
    root: &Path,
    id: &str,
    delivery: Delivery,
    configure: impl FnOnce(&AgentSystem, &AgentRunOptions) -> io::Result<B>,
) -> io::Result<Route<B>> {
    let _lock = crate::state::StateLock::acquire(root)?;
    let (mut metadata, body) = read_agent_record(root, id)?;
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
    let backend = configure(system, &metadata.options)?;
    write_agent_record(root, id, &metadata, &body)?;
    Ok(Route::Start {
        backend,
        session_id: metadata.session_id,
    })
}

pub(crate) fn prompt_agent(
    repository_root: &Path,
    root: &Path,
    control: impl FnOnce() -> io::Result<ControlRoot>,
    output: &OutputFormat,
    agent_id: &str,
    delivery: Delivery,
    text: &str,
) -> io::Result<ExitCode> {
    match decide_and_claim(root, agent_id, delivery, |system, options| {
        system.backend(Some(options))
    })? {
        Route::Steer => {
            super::steer::steer_agent(control(), agent_id, text)?;
            super::steer::print_steering_report(output, agent_id);
            Ok(ExitCode::SUCCESS)
        }
        Route::Start {
            mut backend,
            session_id,
        } => super::run::own_turn(
            root,
            control(),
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let path = super::super::agent_path(root.path(), id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "+++\ncreation_date = 2026-06-18T15:00:34Z\nstatus = \"running\"\nsystem = \"pi\"\n+++\n").unwrap();
        let socket = super::super::control::SocketPath::for_agent(&control, id).unwrap();
        std::fs::create_dir_all(socket.as_path().parent().unwrap()).unwrap();
        let old = UnixListener::bind(socket.as_path()).unwrap();
        let mut receiver = None;
        let replace_owner = || {
            std::fs::remove_file(socket.as_path())?;
            let listener = UnixListener::bind(socket.as_path())?;
            receiver = Some(std::thread::spawn(move || {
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
            }));
            Ok(control)
        };
        let code = prompt_agent(
            repo.path(),
            root.path(),
            replace_owner,
            &OutputFormat::Json,
            id,
            Delivery::Asap,
            "new owner",
        )
        .unwrap();
        receiver.unwrap().join().unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        old.set_nonblocking(true).unwrap();
        assert_eq!(old.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn delivery_matrix_changes_state_only_for_starts() {
        use AgentStatus::*;
        use Delivery::*;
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
                    &super::super::AgentMetadata {
                        name: None,
                        creation_date: "2026-06-18T15:00:34Z".into(),
                        status: status.as_str().into(),
                        session_id: saved.map(str::to_owned),
                        system: Some(AgentSystem::Pi),
                        options: AgentRunOptions::default(),
                    },
                    "",
                )
                .unwrap();
                let path = super::super::agent_path(dir.path(), id);
                let before = std::fs::read(&path).unwrap();
                let route = decide_and_claim(dir.path(), id, delivery, |_, _| {
                    assert_eq!(expected, "start");
                    Ok(())
                });
                match route {
                    Ok(Route::Start { session_id, .. }) => {
                        assert_eq!(expected, "start");
                        assert_eq!(session_id.as_deref(), saved);
                        let (record, _) = read_agent_record(dir.path(), id).unwrap();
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
}

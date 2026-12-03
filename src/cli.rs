use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::agent::{AgentStatus, AgentSystem, ReasoningEffort};
use crate::ticket::TicketStatus;

#[derive(Debug, Parser)]
#[command(name = "waap")]
#[command(about = "Waap Agent Automation Platform")]
pub(crate) struct Cli {
    #[arg(short, long, global = true, help = "Enable debug logging")]
    pub(crate) verbose: bool,

    #[arg(long, value_enum, default_value = "human-readable", global = true)]
    pub(crate) output_format: OutputFormat,

    #[arg(
        long,
        global = true,
        help = "Override the shared state directory for the application repository"
    )]
    pub(crate) waap_root: Option<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Clone, Debug, ValueEnum)]
pub(crate) enum OutputFormat {
    Json,
    HumanReadable,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    #[command(about = "Create missing state directories without changing existing records")]
    Init,
    #[command(about = "Validate waap state")]
    Check,
    #[command(about = "Manage agents")]
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    #[command(about = "Manage tickets")]
    Ticket {
        #[command(subcommand)]
        command: TicketCommand,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Delivery {
    #[value(help = "Start a turn; reject if the agent is running")]
    Start,
    #[value(help = "Steer the running agent without starting an idle agent")]
    Steer,
    #[value(help = "Steer if running; otherwise attempt to start")]
    Asap,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AgentCommand {
    #[command(about = "Create an agent without starting a backend session")]
    New {
        #[arg(long)]
        name: Option<String>,
        #[arg(
            long,
            value_enum,
            default_value = "pi",
            help = "Backend to use for this agent"
        )]
        system: AgentSystem,
        #[arg(
            long,
            value_parser = parse_non_empty_model,
            help = "Model override for Claude, Codex, or Pi",
            long_help = "Model override for Claude, Codex, or Pi. Takes precedence over CLAUDE_MODEL, CODEX_MODEL, or WAAP_PI_MODEL, respectively."
        )]
        model: Option<String>,
        #[arg(
            long,
            value_enum,
            help = "Reasoning effort for Claude, Codex, or Pi",
            long_help = "Reasoning effort for Claude, Codex, or Pi.\n\nClaude: low, medium, high, xhigh, max.\nCodex: all listed values except off.\nPi: all listed values except none and ultra."
        )]
        reasoning_effort: Option<ReasoningEffort>,
    },
    #[command(
        about = "Start a turn or steer a running agent. Reads redirected stdin unless --text is supplied",
        after_help = "Claude and Pi can resume completed or aborted agents with a saved session ID.\nUse --resume-failed to continue a failed Claude agent's saved session.\nClaude, Codex, and Pi support steering.\nClaude steering may interrupt the current model turn and continue in the same session."
    )]
    Prompt {
        #[arg(long)]
        agent_id: String,
        #[arg(
            long,
            value_enum,
            default_value = "asap",
            help = "How to deliver the prompt"
        )]
        delivery: Delivery,
        #[arg(
            long,
            help = "Resume a failed Claude agent's saved session with this prompt",
            long_help = "Resume a failed Claude agent's saved session with this prompt.\n\nUses the same agent and Claude session. The failed prompt is not replayed, and WAAP never starts a fresh session instead. Rejected for other statuses, other backends, steering, or agents without a valid saved session."
        )]
        resume_failed: bool,
        #[arg(long)]
        text: Option<String>,
    },
    #[command(about = "Get an existing agent's record")]
    Get {
        #[arg(long)]
        agent_id: String,
    },
    Stop {
        #[arg(long)]
        agent_id: Option<String>,
    },
    #[command(about = "List existing agent ids")]
    List {
        #[arg(long, value_enum)]
        status: Option<AgentStatus>,
    },
}

fn parse_non_empty_model(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        Err("model must not be empty".to_string())
    } else {
        Ok(value.to_string())
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum TicketCommand {
    #[command(about = "Create a new ticket from stdin")]
    New {
        #[arg(long)]
        name: Option<String>,

        #[arg(long)]
        depends_on: Vec<String>,
    },
    #[command(about = "Get an existing ticket")]
    Get {
        #[arg(long)]
        ticket_id: String,
    },
    #[command(about = "Update an existing ticket")]
    Update {
        #[arg(long)]
        ticket_id: String,
        #[arg(long, value_enum)]
        set_status: Option<TicketStatus>,
        #[arg(long)]
        add_depends_on: Vec<String>,
        #[arg(long)]
        remove_depends_on: Vec<String>,
    },
    #[command(about = "List existing ticket ids")]
    List {
        #[arg(long, value_enum)]
        status: Option<TicketStatus>,
        #[arg(long, conflicts_with = "unblocked")]
        blocked: bool,
        #[arg(long, conflicts_with = "blocked")]
        unblocked: bool,
    },
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::{Parser, ValueEnum};

    use super::{AgentCommand, Cli, Command, Delivery, TicketCommand};
    use crate::agent::{AgentStatus, AgentSystem, ReasoningEffort};
    use crate::cli::OutputFormat;
    use crate::ticket::TicketStatus;

    #[test]
    fn agent_help_explains_backend_options_and_prompt_delivery() {
        let new_help = Cli::try_parse_from(["waap", "agent", "new", "--help"])
            .unwrap_err()
            .to_string();
        for detail in [
            "[default: pi]",
            "[possible values: acp, opencode, claude, codex, pi]",
            "Model override for Claude, Codex, or Pi",
            "Claude: low, medium, high, xhigh, max.",
            "Codex: all listed values except off.",
            "Pi: all listed values except none and ultra.",
        ] {
            assert!(new_help.contains(detail), "{new_help}");
        }

        let prompt_help = Cli::try_parse_from(["waap", "agent", "prompt", "--help"])
            .unwrap_err()
            .to_string();
        for detail in [
            "[default: asap]",
            "Steer if running; otherwise attempt to start",
            "Claude and Pi can resume completed or aborted agents",
            "Claude, Codex, and Pi support steering",
            "Claude steering may interrupt the current model turn",
        ] {
            assert!(prompt_help.contains(detail), "{prompt_help}");
        }
    }

    #[test]
    fn parses_init_command() {
        let cli = Cli::try_parse_from(["waap", "--waap-root", "/some/path", "init"]).unwrap();

        assert_eq!(cli.waap_root, Some(PathBuf::from("/some/path")));
        assert!(matches!(cli.command, Command::Init));
    }

    #[test]
    fn parses_waap_root_argument() {
        let cli = Cli::try_parse_from(["waap", "--waap-root", "/some/path", "check"]).unwrap();
        assert_eq!(cli.waap_root, Some(PathBuf::from("/some/path")));
    }

    #[test]
    fn waap_root_defaults_to_none() {
        let cli = Cli::try_parse_from(["waap", "check"]).unwrap();
        assert_eq!(cli.waap_root, None);
    }

    #[test]
    fn parses_global_verbose_flag() {
        let cli = Cli::try_parse_from(["waap", "check", "-v"]).unwrap();
        assert!(cli.verbose);
    }

    #[test]
    fn verbose_defaults_to_false() {
        let cli = Cli::try_parse_from(["waap", "check"]).unwrap();
        assert!(!cli.verbose);
    }

    #[test]
    fn rejects_old_waap_root_flag() {
        let result = Cli::try_parse_from(["waap", "--repo-root", "/some/path", "check"]);
        assert!(result.is_err());
    }

    #[test]
    fn parses_ticket_get_arguments() {
        let cli = Cli::try_parse_from([
            "waap",
            "--output-format",
            "json",
            "ticket",
            "get",
            "--ticket-id",
            "tt-new-ticket",
        ])
        .unwrap();

        assert!(matches!(cli.output_format, OutputFormat::Json));
        assert!(matches!(
            cli.command,
            Command::Ticket {
                command: TicketCommand::Get { ticket_id }
            } if ticket_id == "tt-new-ticket"
        ));
    }

    #[test]
    fn parses_ticket_update_set_status() {
        let cli = Cli::try_parse_from([
            "waap",
            "--output-format",
            "json",
            "ticket",
            "update",
            "--ticket-id",
            "tt-new-ticket",
            "--set-status",
            "in-progress",
        ])
        .unwrap();

        assert!(matches!(cli.output_format, OutputFormat::Json));
        assert!(matches!(
            cli.command,
            Command::Ticket {
                command: TicketCommand::Update {
                    ticket_id,
                    set_status: Some(TicketStatus::InProgress),
                    ..
                }
            } if ticket_id == "tt-new-ticket"
        ));
    }

    #[test]
    fn parses_ticket_update_add_depends_on() {
        let cli = Cli::try_parse_from([
            "waap",
            "ticket",
            "update",
            "--ticket-id",
            "tt-new-ticket",
            "--add-depends-on",
            "tt-dep-a",
            "--add-depends-on",
            "tt-dep-b",
        ])
        .unwrap();

        if let Command::Ticket {
            command:
                TicketCommand::Update {
                    ticket_id,
                    set_status,
                    add_depends_on,
                    remove_depends_on,
                },
        } = cli.command
        {
            assert_eq!(ticket_id, "tt-new-ticket");
            assert!(set_status.is_none());
            assert_eq!(add_depends_on, vec!["tt-dep-a", "tt-dep-b"]);
            assert!(remove_depends_on.is_empty());
        } else {
            panic!("unexpected command");
        }
    }

    #[test]
    fn parses_ticket_update_remove_depends_on() {
        let cli = Cli::try_parse_from([
            "waap",
            "ticket",
            "update",
            "--ticket-id",
            "tt-new-ticket",
            "--remove-depends-on",
            "tt-dep-a",
        ])
        .unwrap();

        if let Command::Ticket {
            command:
                TicketCommand::Update {
                    ticket_id,
                    set_status,
                    add_depends_on,
                    remove_depends_on,
                },
        } = cli.command
        {
            assert_eq!(ticket_id, "tt-new-ticket");
            assert!(set_status.is_none());
            assert!(add_depends_on.is_empty());
            assert_eq!(remove_depends_on, vec!["tt-dep-a"]);
        } else {
            panic!("unexpected command");
        }
    }

    #[test]
    fn ticket_update_rejects_invalid_status_argument() {
        let error = Cli::try_parse_from([
            "waap",
            "ticket",
            "update",
            "--ticket-id",
            "tt-new-ticket",
            "--set-status",
            "ready",
        ])
        .unwrap_err();

        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
    }

    #[test]
    fn parses_ticket_list_arguments() {
        let cli = Cli::try_parse_from([
            "waap",
            "--output-format",
            "json",
            "ticket",
            "list",
            "--status",
            "in-progress",
        ])
        .unwrap();

        assert!(matches!(cli.output_format, OutputFormat::Json));
        assert!(matches!(
            cli.command,
            Command::Ticket {
                command: TicketCommand::List {
                    status: Some(TicketStatus::InProgress),
                    blocked: false,
                    unblocked: false,
                }
            }
        ));
    }

    #[test]
    fn ticket_list_rejects_invalid_status_arguments() {
        let error =
            Cli::try_parse_from(["waap", "ticket", "list", "--status", "ready"]).unwrap_err();

        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
    }

    #[test]
    fn parses_ticket_list_blocked_argument() {
        let cli = Cli::try_parse_from(["waap", "ticket", "list", "--blocked"]).unwrap();

        assert!(matches!(
            cli.command,
            Command::Ticket {
                command: TicketCommand::List {
                    status: None,
                    blocked: true,
                    unblocked: false,
                }
            }
        ));
    }

    #[test]
    fn parses_ticket_list_unblocked_argument() {
        let cli = Cli::try_parse_from(["waap", "ticket", "list", "--unblocked"]).unwrap();

        assert!(matches!(
            cli.command,
            Command::Ticket {
                command: TicketCommand::List {
                    status: None,
                    blocked: false,
                    unblocked: true,
                }
            }
        ));
    }

    #[test]
    fn ticket_list_rejects_both_blocked_and_unblocked() {
        let error = Cli::try_parse_from(["waap", "ticket", "list", "--blocked", "--unblocked"])
            .unwrap_err();

        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn parses_agent_list_arguments() {
        let cli = Cli::try_parse_from([
            "waap",
            "--output-format",
            "json",
            "agent",
            "list",
            "--status",
            "running",
        ])
        .unwrap();

        assert!(matches!(cli.output_format, OutputFormat::Json));
        assert!(matches!(
            cli.command,
            Command::Agent {
                command: AgentCommand::List {
                    status: Some(AgentStatus::Running)
                }
            }
        ));
    }

    #[test]
    fn agent_list_rejects_invalid_status_arguments() {
        let error =
            Cli::try_parse_from(["waap", "agent", "list", "--status", "in-progress"]).unwrap_err();

        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
    }

    #[test]
    fn parses_failed_agent_status_for_list() {
        let list = Cli::try_parse_from(["waap", "agent", "list", "--status", "failed"]).unwrap();
        assert!(matches!(
            list.command,
            Command::Agent {
                command: AgentCommand::List {
                    status: Some(AgentStatus::Failed)
                }
            }
        ));
    }

    #[test]
    fn omitted_and_explicit_asap_parse_identically() {
        for extra in [None, Some("--delivery=asap")] {
            let args = [
                "waap",
                "--output-format",
                "json",
                "agent",
                "prompt",
                "--agent-id",
                "aa-test",
            ]
            .into_iter()
            .chain(extra);
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(cli.output_format, OutputFormat::Json));
            assert!(
                matches!(cli.command, Command::Agent { command: AgentCommand::Prompt { agent_id, delivery: Delivery::Asap, text: None, .. } } if agent_id == "aa-test")
            );
        }
    }

    #[test]
    fn parses_explicit_new_system() {
        for (name, expected) in [
            ("acp", AgentSystem::Acp),
            ("claude", AgentSystem::Claude),
            ("codex", AgentSystem::Codex),
            ("opencode", AgentSystem::Opencode),
            ("pi", AgentSystem::Pi),
        ] {
            let cli = Cli::try_parse_from(["waap", "agent", "new", "--system", name]).unwrap();
            assert!(
                matches!(cli.command, Command::Agent { command: AgentCommand::New { name: None, system, .. } } if system == expected)
            );
        }
    }

    #[test]
    fn parses_agent_new_options() {
        let cli = Cli::try_parse_from([
            "waap",
            "agent",
            "new",
            "--system=pi",
            "--model",
            "gpt-6.2-sol",
            "--reasoning-effort",
            "high",
        ])
        .unwrap();

        assert!(matches!(
            cli.command,
            Command::Agent {
                command: AgentCommand::New {
                    model: Some(model),
                    reasoning_effort: Some(ReasoningEffort::High),
                    ..
                }
            } if model == "gpt-6.2-sol"
        ));
    }

    #[test]
    fn parses_all_reasoning_efforts_before_backend_validation() {
        for effort in ReasoningEffort::value_variants() {
            let cli = Cli::try_parse_from([
                "waap",
                "agent",
                "new",
                "--reasoning-effort",
                effort.as_str(),
            ])
            .unwrap();
            assert!(matches!(
                cli.command,
                Command::Agent {
                    command: AgentCommand::New {
                        reasoning_effort: Some(parsed),
                        ..
                    }
                } if parsed == *effort
            ));
        }
    }

    #[test]
    fn agent_new_rejects_invalid_effort_and_empty_model() {
        let invalid_effort =
            Cli::try_parse_from(["waap", "agent", "new", "--reasoning-effort", "extreme"])
                .unwrap_err();
        let empty_model = Cli::try_parse_from(["waap", "agent", "new", "--model", ""]).unwrap_err();

        assert_eq!(invalid_effort.kind(), clap::error::ErrorKind::InvalidValue);
        assert_eq!(empty_model.kind(), clap::error::ErrorKind::ValueValidation);
        assert!(empty_model.to_string().contains("model must not be empty"));
    }

    #[test]
    fn new_rejects_invalid_system_argument() {
        let error =
            Cli::try_parse_from(["waap", "agent", "new", "--system", "cursor"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
    }

    #[test]
    fn parses_agent_get_arguments() {
        let cli = Cli::try_parse_from([
            "waap",
            "--output-format",
            "json",
            "agent",
            "get",
            "--agent-id",
            "aa-3881fda0",
        ])
        .unwrap();

        assert!(matches!(cli.output_format, OutputFormat::Json));
        assert!(matches!(
            cli.command,
            Command::Agent {
                command: AgentCommand::Get { agent_id }
            } if agent_id == "aa-3881fda0"
        ));
    }

    #[test]
    fn agent_get_requires_agent_id_argument() {
        let error = Cli::try_parse_from(["waap", "agent", "get"]).unwrap_err();

        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn prompt_requires_id_and_preserves_explicit_text() {
        let error = Cli::try_parse_from([
            "waap",
            "agent",
            "prompt",
            "--delivery=steer",
            "--text",
            "text",
        ])
        .unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        let prompt = "  雪\n\"quoted\" '$HOME' `echo data`  ";
        let cli = Cli::try_parse_from([
            "waap",
            "agent",
            "prompt",
            "--delivery=steer",
            "--agent-id",
            "aa-test",
            "--text",
            prompt,
        ])
        .unwrap();
        assert!(
            matches!(cli.command, Command::Agent { command: AgentCommand::Prompt { agent_id, delivery: Delivery::Steer, text: Some(parsed), .. } } if agent_id == "aa-test" && parsed == prompt)
        );
    }

    #[test]
    fn prompt_rejects_future_options_and_backend_override() {
        use clap::error::ErrorKind;
        for (option, error) in [
            ("--delivery=queue", ErrorKind::InvalidValue),
            ("--image=img.png", ErrorKind::UnknownArgument),
            ("--system=codex", ErrorKind::UnknownArgument),
            ("--model=override", ErrorKind::UnknownArgument),
            ("--reasoning-effort=off", ErrorKind::UnknownArgument),
        ] {
            assert_eq!(
                Cli::try_parse_from(["waap", "agent", "prompt", "--agent-id", "aa-test", option])
                    .unwrap_err()
                    .kind(),
                error
            );
        }
        for retired in ["run", "steer"] {
            assert_eq!(
                Cli::try_parse_from(["waap", "agent", retired])
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidSubcommand
            );
        }
    }

    #[test]
    fn parses_agent_new_arguments() {
        let cli = Cli::try_parse_from(["waap", "agent", "new"]).unwrap();

        assert!(matches!(
            cli.command,
            Command::Agent {
                command: AgentCommand::New {
                    name: None,
                    system: AgentSystem::Pi,
                    model: None,
                    reasoning_effort: None,
                }
            }
        ));
    }

    #[test]
    fn parses_agent_new_name_argument() {
        let cli = Cli::try_parse_from(["waap", "agent", "new", "--name", "Custom Agent"]).unwrap();

        assert!(matches!(
            cli.command,
            Command::Agent {
                command: AgentCommand::New { name: Some(name), system: AgentSystem::Pi, .. }
            } if name == "Custom Agent"
        ));
    }

    #[test]
    fn parses_ticket_new_with_optional_name() {
        let unnamed = Cli::try_parse_from(["waap", "ticket", "new"]).unwrap();
        let named = Cli::try_parse_from(["waap", "ticket", "new", "--name", "New Ticket"]).unwrap();

        assert!(matches!(
            unnamed.command,
            Command::Ticket {
                command: TicketCommand::New {
                    name: None,
                    depends_on
                }
            } if depends_on.is_empty()
        ));
        assert!(matches!(
            named.command,
            Command::Ticket {
                command: TicketCommand::New {
                    name: Some(name),
                    depends_on
                }
            } if name == "New Ticket" && depends_on.is_empty()
        ));
    }

    #[test]
    fn agent_new_rejects_role_argument() {
        let error =
            Cli::try_parse_from(["waap", "agent", "new", "--role", "developer"]).unwrap_err();

        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn agent_prompt_requires_agent_id_argument() {
        let error = Cli::try_parse_from(["waap", "agent", "prompt"]).unwrap_err();

        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn parses_agent_stop_arguments() {
        let cli = Cli::try_parse_from([
            "waap",
            "--output-format",
            "json",
            "agent",
            "stop",
            "--agent-id",
            "aa-3881fda0",
        ])
        .unwrap();

        assert!(matches!(cli.output_format, OutputFormat::Json));
        assert!(matches!(
            cli.command,
            Command::Agent {
                command: AgentCommand::Stop {
                    agent_id: Some(agent_id)
                }
            } if agent_id == "aa-3881fda0"
        ));
    }

    #[test]
    fn parses_agent_stop_without_agent_id() {
        let cli = Cli::try_parse_from(["waap", "agent", "stop"]).unwrap();

        assert!(matches!(
            cli.command,
            Command::Agent {
                command: AgentCommand::Stop { agent_id: None }
            }
        ));
    }

    #[test]
    fn parses_output_format_after_ticket_list_flags() {
        let cli = Cli::try_parse_from([
            "waap",
            "ticket",
            "list",
            "--status",
            "pending",
            "--unblocked",
            "--output-format",
            "json",
        ])
        .unwrap();

        assert!(matches!(cli.output_format, OutputFormat::Json));
        assert!(matches!(
            cli.command,
            Command::Ticket {
                command: TicketCommand::List {
                    status: Some(TicketStatus::Pending),
                    blocked: false,
                    unblocked: true,
                }
            }
        ));
    }

    #[test]
    fn parses_waap_root_after_ticket_list_flags() {
        let cli = Cli::try_parse_from([
            "waap",
            "ticket",
            "list",
            "--status",
            "pending",
            "--waap-root",
            "/some/path",
        ])
        .unwrap();

        assert_eq!(cli.waap_root, Some(PathBuf::from("/some/path")));
        assert!(matches!(
            cli.command,
            Command::Ticket {
                command: TicketCommand::List {
                    status: Some(TicketStatus::Pending),
                    blocked: false,
                    unblocked: false,
                }
            }
        ));
    }

    #[test]
    fn parses_output_format_after_agent_list_flags() {
        let cli = Cli::try_parse_from([
            "waap",
            "agent",
            "list",
            "--status",
            "running",
            "--output-format",
            "json",
        ])
        .unwrap();

        assert!(matches!(cli.output_format, OutputFormat::Json));
        assert!(matches!(
            cli.command,
            Command::Agent {
                command: AgentCommand::List {
                    status: Some(AgentStatus::Running)
                }
            }
        ));
    }

    #[test]
    fn parses_waap_root_after_agent_get_flags() {
        let cli = Cli::try_parse_from([
            "waap",
            "agent",
            "get",
            "--agent-id",
            "aa-3881fda0",
            "--waap-root",
            "/some/path",
        ])
        .unwrap();

        assert_eq!(cli.waap_root, Some(PathBuf::from("/some/path")));
        assert!(matches!(
            cli.command,
            Command::Agent {
                command: AgentCommand::Get { agent_id }
            } if agent_id == "aa-3881fda0"
        ));
    }
}

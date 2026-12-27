# waap

`waap` Agent Automation Platform

## Description

`waap` is an agent automation platform that structures execution of disposable AI agents. Tickets are used to describe work, and agents are used to perform work. It provides scaffolding and parallelization for sub-agents.

`waap` can be used to build an "AI software factory".

## Agent Purposes

You may give `waap` agents different roles to solve your problem. An agent's purpose is carried by its instructions/content, not by a separate metadata field.

For a software development project, consider
- Planner
	- Translates application specifications, e.g. `specs.md`, into an implementation plan via tickets.
- Developer
	- Implements their assigned ticket.
    - Merges their changes into the application repository.
    - Tests the application meets the specification for the ticket scope.

## Conventions

Application paths are relative to the application's repository root. State paths are relative to `${waap_data}`.

## Datastore

`${waap_data}` is the [shared state directory](waap-state-worktree.md). It can be unversioned or tracked in a user-managed Git checkout.

## Agents

Agents do the work in waap. Agents use the repository source code and specifications primarily as context, and use `${waap_data}` to track their own state and log partial progress.

Agent state is tracked in the `${waap_data}/agents/` directory. An agent can have an optional human-readable name. Its id is `aa-` plus the name slug, or an 8-character random hex value when unnamed.

Agent metadata is stored in TOML frontmatter.

**Agent Schema**
```
+++
name = "List Tickets Developer"
creation_date = 2026-06-18T15:00:34Z
status = "ready"  # ready, running, completed, failed, aborted
system = "pi"  # acp, pi, codex, claude, or opencode
model = "gpt-6.2-sol"  # optional; ACP, Claude, Codex, and Pi
reasoning_effort = "high"  # optional; ACP, Claude, Codex, and Pi
+++
```

Example:
`${waap_data}/agents/aa-list-tickets-developer/agent.md`

WAAP adds `session_id` when the backend provides one. Send instructions with `agent prompt` rather than storing them in the agent record.

Agents should also keep a work log, recording any work done. 

Example:
`${waap_data}/agents/aa-list-tickets-developer/work_log.md`

## Tickets

Tickets track agent work, capture partial progress, and anchor the developer lifecycle. They serve as a bridge between the specifications and the implementation, resolving ambiguity in the specifications while not fully code.

Tickets are stored in the `${waap_data}/tickets/` directory, typically as Markdown files.

Ticket metadata is stored in TOML frontmatter.

**Ticket Schema**
```
+++
name = "List Tickets"
creation_date = 2026-06-18T10:15:02Z
status = "pending"  # pending, in-progress, completed, abandoned
+++

# Spec Reference
Line 10-15 of /specs/spec.md

# Description
List tickets in `${waap_data}/tickets/`. Return in JSON format.
Additionally allow a flag to filter by status.
```

Tickets can have an optional human-readable name. A named ticket id is the name slug prefixed by `tt-`; an unnamed ticket id is `tt-` plus an 8-character random hex value. The legacy `title` metadata field is accepted as `name` when reading old tickets, but new writes use `name`.

Slug Requirements:
1. Lowercase
1. Leading and trailing spaces are trimmed
1. Spaces translated to hyphens
1. Repeated hyphens are collapsed to a single hyphen
1. Punctuation removed
1. Avoid special and non-ASCII characters
1. Less than 64 characters
    1. excess is truncated, and appended with a dash and random 4 character hex hash
    1. Example: `tt-list-all-very-long-tickets-that-are-too-long-for-a-slug-de32`

If a named ticket or agent id conflicts, append a 4-character random hex suffix.

Example:
`${waap_data}/tickets/tt-list-tickets/ticket.md`

Agents should update the `ticket.md` file with any key decisions, important commands, code fragments so that another agent can resume the work if necessary.

## Command Line Interface (CLI)

The `waap` CLI is the primary interface for interacting with waap state, though the state can be edited manually so long as it is still valid schema, e.g. passes `waap check`.

- Global Parameters
    - `--output-format`  # Choices: json, human-readable
    - `--waap-root`  # Override the resolved state directory

The default format is human-readable. Mutation commands write records atomically and do not report a Git commit hash. Use `waap check` to validate manual edits.

### waap init
Creates missing `agents/` and `tickets/` directories and reports the resolved state path.

### waap check
Validates `${waap_data}` and reports its path. For missing state, it tells the user to run `waap init`.

1. `${waap_data}` has the correct directory structure.
1. For `${waap_data}/agents/`,
    1. Every sub directory is an agent id.
    1. Each agent directory has a `agent.md` file.
    1. If there is a work log, it is named `work_log.md`.
    1. Other files are allowed in the agent directory.
1. For `${waap_data}/tickets/`,
    1. Every sub directory is a ticket id.
    1. Each ticket directory has a `ticket.md` file.
1. Agent frontmatter is valid.
1. Ticket frontmatter is valid.

Frontmatter is validated strictly: unknown fields outside the documented agent and ticket schemas are rejected. The error names the offending field and the record path so it can be located. Optional known fields such as `depends_on` remain optional.

### waap ticket
- new
    - Creates a new ticket
    - Prepends TOML frontmatter in ticket.md
    - Appends ticket.md contents from stdin
    - Parameters
        - Optional
            - `--name`
            - `--depends-on`  # Existing ticket id; repeatable
    - Streams
        - stdin: write to ticket markdown
        - stdout: reports created ticket path, metadata, and file size
- update
    - Updates an existing ticket
    - The ticket name and id cannot be changed.
    - Parameters
        - Required
            - `--ticket-id`
        - At least one of these
            - `--set-status`
            - `--add-depends-on`  # Existing ticket id; repeatable
            - `--remove-depends-on`  # Valid ticket id; repeatable; absent dependencies are ignored
    - Streams
        - stdout: reports updated ticket path, metadata, and file size
- get
    - Gets an existing ticket
    - Parameters
        - Required
            - `--ticket-id`
    - Streams
        - stdout: reports ticket metadata and content
- list
    - Lists existing tickets with filter criteria applied.
    - Parameters
        - Optional
            - `--status`  # returned list has this status
    - Streams
        - stdout: reports ticket ids

### waap agent

See [Agent prompt delivery](agent-turns.md) for agent creation, routing, and lifecycle.

- new
    - Creates an agent with optional `--name`, `--system` (default: Pi), `--model`, and `--reasoning-effort`.
    - Writes metadata and reports the agent ID without starting a session.
- prompt
    - Starts a turn or steers the active turn.
    - Requires `--agent-id`; accepts `--delivery=start|steer|asap` (default: `asap`).
    - Reads prompt text from redirected stdin or `--text`.
- stop
    - Requests cancellation. Omit `--agent-id` to target all running agents.
- get
    - Gets an existing agent
    - Parameters
        - Required
            - `--agent-id`
    - Streams
        - stdout: reports agent metadata and content
- list
    - Lists existing agents, with filter criteria applied.
    - Parameters
        - Optional
            - `--status`  # returned list has this status
    - Streams
        - stdout: reports agent ids


## Running Agents

Select a backend with `waap agent new --system`. WAAP records the backend and its session ID in the agent metadata.

### Execution Directory

The start path of `waap agent prompt` persists `running` in shared state before starting the agent’s backend. The backend starts at the root of the application checkout containing the invocation directory. The launcher does not create or remove Git worktrees; the [developer role instructions](../.agents/skills/waap/roles/developer/agent.md) manage isolation and integration.

### Pi (default)

See [Pi agent system](pi-agent-system.md).

### acp

See [ACP backend](acp-backend.md) for local stdio servers, `WAAP_ACP_COMMAND`, and `configOptions` model and reasoning-effort selection. Completed or aborted ACP agents with a saved session ID resume via `session/resume` when the server advertises `sessionCapabilities.resume`.

### opencode

opencode runs against a remote server through its authenticated HTTP API. `waap` creates the session against the canonical repository root with denied interactive permissions, establishes the repository-wide SSE event stream, then submits the prompt text to `POST /session/{sessionID}/prompt_async`. The prompt uses `$OPENCODE_SERVER_MODEL` as `provider/model` or `provider/model/variant`, the `build` agent, and a text part. Recognized OpenCode reasoning variants (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, and `max`) are forwarded in the top-level `variant` field; without one, the field is omitted so the agent default applies. Other trailing segments remain part of slash-containing model IDs, consistent with the current models.dev catalog. Matching completed text, tool, step, and error events are forwarded as JSON lines; matching idle status completes the run.

### claude

claude runs as a local headless process (`claude -p`). `waap` mints the session id itself and passes it via `--session-id`. The prompt text is passed as an argument. The model is optional and read from `$CLAUDE_MODEL`.

```
claude -p \
  --session-id "$session_id" \
  --output-format json \
  --permission-mode bypassPermissions \
  --model "$CLAUDE_MODEL" \
  -- "$prompt"
```

### codex

Codex runs through `codex app-server --stdio`. The resolved model is sent in both `thread/start.model` and `turn/start.model`. The resolved effort is sent only in `turn/start.effort`; unset fields are omitted.

## waap Skill

In addition to the CLI, waap also includes an agent skill that tells a (non-waap spawned) agent how to interact with waap. The skill includes a CLI reference as well as instructions to be passed to the waap agents.

```
- .agents/skills/waap/SKILL.md
- .agents/skills/waap/roles/planner/agent.md
- .agents/skills/waap/roles/developer/agent.md
```

### Software Development Bootstrap

To start the waap software lifecyle, first run a planner agent to create tickets as needed.

```
cd ${APP_REPO_ROOT}
planner_id=$(waap --output-format json agent new | jq -er '.agent_id')
waap agent prompt --agent-id "$planner_id" --delivery=start < .agents/skills/waap/roles/planner/agent.md
```

Then select a ticket for an agent, insert it into the developer agent.md template, and create an agent with those instructions,
```
cd ${APP_REPO_ROOT}
# replace ${ticket_id} in .agents/skills/waap/roles/developer/agent.md to create resolved_developer_agent.md
developer_id=$(waap --output-format json agent new | jq -er '.agent_id')
waap agent prompt --agent-id "$developer_id" --delivery=start < resolved_developer_agent.md
```

Multiple developer agents can be run in parallel if there are enough tickets.

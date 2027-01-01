+++
status = "final"
created = 2026-11-26
last_update = 2026-12-31
+++

# Agent prompt delivery

## Purpose

Use one WAAP command to send a prompt to an agent. The caller can start a turn, steer an active run, or let WAAP choose based on whether a turn is active.

## Context

This spec replaces storing prompts in `agent.md` and sending them with `agent run` or `agent steer`. Existing steering acknowledgements and stop behavior are unchanged.

The [shared state directory](waap-state-worktree.md) and [execution directory](spec.md#execution-directory) already separate record storage from agent execution. WAAP does not manage Git for either; users may track state in Git, and the developer role manages its own execution worktree.

## Goals

- Create an agent and select its backend without opening a session.
- Send the first prompt and later prompts through `agent prompt`, preserving the backend session across turns.
- Let callers choose delivery explicitly without changing where state is stored or where agents run.

## Non-goals

- Queued follow-ups (`--delivery=queue`) and image input (`--image`); both are future scope.
- Opening sessions during `agent new`, switching backends mid-session, or emulating resume by replaying history.
- Changing WAAP state storage, recovering stale `running` records, or retrying `failed` agents in the initial release.
- Fixing pre-existing lifecycle ownership bugs as part of the prompt change.

## Specification

```sh
waap agent new --system pi --name 'Keyboard navigation'
# Agent ID: aa-keyboard-navigation
waap agent prompt --agent-id aa-keyboard-navigation --delivery=start < task.md
# From another terminal, while a turn is active:
waap agent prompt --agent-id aa-keyboard-navigation --delivery=steer --text='Focus on keyboard navigation.'
# Omit --delivery to start or steer based on whether a turn is active:
waap agent prompt --agent-id aa-keyboard-navigation --text='Check the accessibility notes.'
```

```text
Agent creation ─→ Agent record
Prompt input ───→ Delivery routing ───→ Turn owner ───→ Backend session
                       │                    ▲
                       └──→ Live control ───┘
```

### Agent creation and input

`agent new [--system <backend>] [--name <name>] [--model <model>] [--reasoning-effort <level>]` must return a WAAP agent ID and write a metadata-only `agent.md` with `creation_date`, `status = "ready"`, and `system`. The default backend is Pi. ACP, Claude, Codex, and Pi accept model and effort settings; if supplied, store them as `model` and `reasoning_effort`. ACP applies them through `configOptions` on each start or resume, and Claude, Codex, and Pi use them ahead of their environment defaults on each start. `agent new` does not read stdin or open a session.

Naming is unchanged. With `--name`, WAAP stores the supplied name in `name` and generates an `aa-` ID from its slug using the existing length and collision rules. Without `--name`, WAAP generates an `aa-` ID with eight random hexadecimal characters and omits `name`. Later commands address the agent by ID.

`agent prompt --agent-id <id> [--delivery=<mode>] [--text=<text>]` must use `--text` if supplied, otherwise read redirected stdin to EOF. It must reject missing or whitespace-only input without changing state or contacting the backend, and must not wait for interactive input. It must preserve the text and send it as prompt content, without writing it to `agent.md` or constructing a file-reference prompt.

### Delivery modes

Omitting `--delivery` must behave exactly like `--delivery=asap`.

| Mode | Agent can start a turn | Turn active |
| --- | --- | --- |
| `start` | Start a new turn. | Reject without steering. |
| `steer` | Reject without starting a turn. | Redirect the active run using backend steering. |
| `asap` | Act as `start`. | Act as `steer`. |

Route each request once. A read of `running` selects the steering path but does not identify a specific turn. Steering targets the WAAP process that accepts the control connection, even if a new run started between the status read and the connection. Codex and Pi steer the current backend turn. [Claude](claude-agent-system.md#steering) may interrupt and continue in another model turn of the same WAAP run and Claude session. If that connection closes before delivery, the owner is unreachable or not accepting steering, or the backend does not support steering, return an error without reconnecting or falling back to `start`. If delivery may already have occurred, report uncertainty without automatically retrying. A stale `running` record must not be treated as idle. `failed` agents are outside the initial delivery scope.

Starting a turn preserves backend output streaming. Do not add an output field or event announcing which delivery mode `asap` selected.

### Starting and resuming turns

Start on the agent’s backend and send the prompt. When the record has no session ID, persist the first ID from the backend. A `completed` or `aborted` agent must have a saved ID and a backend that supports follow-up turns. ACP, Claude, and Pi support follow-up turns. Pass the saved ID to [ACP](acp-backend.md) via `session/resume` when the server advertises `sessionCapabilities.resume`, to Claude as `--resume <id>`, and to Pi as `--session-id <id>`. Leave it unchanged in WAAP state. WAAP does not inspect backend session stores.

Each WAAP process that starts a run owns it until settlement. An explicit follow-up after settlement uses a new WAAP process to resume the saved backend session. Backend turn IDs, when available, remain in memory and must not be written to WAAP state.

### Agent lifecycle

`running` means an invocation owns the turn, including startup and settlement. It does not guarantee that the backend is ready to accept steering. `completed`, `aborted`, and `failed` record the latest outcome, not whether the backend session still exists.

| From | Action or event | To |
| --- | --- | --- |
| No record | `agent new` creates the agent. | `ready` |
| `ready` | `prompt` takes the `start` path and claims the first turn. | `running` |
| `completed` or `aborted` | `prompt` takes the `start` path and claims a follow-up with a saved session ID. | `running` |
| `ready` | `agent stop --agent-id <id>` cancels the agent before its first turn. | `aborted` |
| `running` | `prompt` takes the `steer` path and delivers to the active turn. | `running` (unchanged) |
| `running` | The turn finishes successfully. | `completed` |
| `running` | `agent stop` or an interrupt cancels the active turn before it completes normally. | `aborted` |
| `running` | Backend startup or turn execution fails. | `failed` |

WAAP must claim `running` atomically under the shared state directory lock before starting backend work. Only one invocation may own a turn. Release the lock before backend work or waits on the live owner. Record changes use the existing atomic writes; these commands must not modify Git state or report commit hashes. The invocation that starts a turn stays attached through cleanup and persists the backend outcome. Stopping a `ready` agent leaves no session to resume. `agent stop` without an ID targets only `running` agents. For socket-controlled backends (`acp`, `claude`, `codex`, and `pi`), when a `running` agent's expected control socket is absent (`ENOENT`), `agent stop` marks the record `aborted` through the existing metadata check; an absent socket can occur during startup before socket binding, and this metadata update does not kill any process. Stale existing sockets and invalid runtime configuration still fail without changing state. A live [ACP](acp-backend.md#stopping-a-turn) owner confirms stop only after receiving a cancelled prompt result.

Rejected commands do not change status; `failed` has no outgoing transition in this release. Only lifecycle commands may write the status and session ID.

### Execution directory

Preserve the existing [launch behavior](spec.md#execution-directory): start the backend at the root of the application checkout containing the invocation directory, including when that checkout is a linked worktree. This is not necessarily the primary checkout used to resolve the default shared state path. WAAP does not manage execution worktrees; isolation is up to the agent or caller. A resumed session restores conversation history, not a filesystem snapshot.

## Compatibility

`agent prompt` replaces `agent run` and `agent steer`; callers that require steering only must use `--delivery=steer`. Scripts must move prompt redirection from `new` to `prompt` and select the backend at `new`. `agent update` is removed; WAAP manages status and session IDs. Existing records without `system` remain readable. Create a new agent to start a turn if the old record has no backend set.

## Future scope

`--delivery=queue` will accept follow-up prompts only while a turn is active, for delivery as a new turn after the current one finishes. Queue lifecycle and durability are outside this specification.

## Verification

- Verify `agent new` with and without `--name`, including stored names, slug collisions, and generated IDs. Verify that `new` records the explicit or default backend without reading stdin or opening a session.
- Verify lifecycle transitions and that steering and rejected commands leave status unchanged.
- Verify exact text delivery from `--text` and redirected Markdown. Reject missing or blank input and `--image` without changing state. Verify no prompt content is written to `agent.md`.
- Verify a fresh Pi turn persists the first ID. Verify a follow-up forwards the saved ID and preserves it in state. With real Pi and a local provider fixture, verify the follow-up uses the existing conversation.
- Verify all three delivery modes against active and idle agents, including that omitting `--delivery` behaves like explicit `asap`. Verify that starting a turn streams backend output without adding a field or event announcing the selected delivery mode. Verify that `--delivery=queue` is rejected without changing state.
- Verify that a replacement owner listening before the steering CLI connects is the target. If the connected owner exits while delivery is pending, verify that the CLI neither reconnects to a replacement owner nor starts a new turn.
- Verify that concurrent requests cannot create overlapping turns and that a follow-up on an unsupported backend is rejected without a launch.
- Verify agent creation and turn state changes in a plain state directory and a user-managed Git checkout with its index locked. Confirm that no Git index or ref changes and no commit hash appears in the reports.
- Verify that first and later turns launched from a subdirectory of a linked checkout start at that checkout's root, resolve the shared state, and leave existing worktrees and branches untouched.

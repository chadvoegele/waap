+++
status = "draft"
created = 2026-12-03
last_update = 2026-12-03
+++

# Claude Code backend

## Purpose

Run and resume Claude Code agents through WAAP and stop a live turn without searching for processes by session ID.

## Goals

- Verify fresh turns and session reload against Claude Code.
- Support caller-selected model and effort and owner-controlled stop.

## Non-goals

- Live steering, queued follow-ups, or hot-reloading plugins or settings.
- Repairing stale `running` records or stopping a legacy owner without a working control socket.

## Specification

- Start Claude Code in the launch checkout using its headless stream-JSON protocol. Use `--session-id` with a new UUID for the first turn and `--resume` with the saved ID for later turns. Do not fall back to a new session. An aborted agent whose session was not saved by Claude may be unable to resume.
- Prefer the stored `--model` over `CLAUDE_MODEL`. Pass stored `--reasoning-effort` as `--effort` unchanged; accept `low`, `medium`, `high`, `xhigh`, and `max`. Otherwise use Claude's configured defaults.
- Send prompt text on stdin after the owner binds its control socket. Preserve a single native result JSON object on stdout, not the protocol trace. A successful process exit without a successful result must not mark the turn completed.
- Send stop to the live owner through the shared control socket. After submitting the prompt, confirm stop only on the matching native `interrupt` acknowledgement; send `cancel_queued: true`. A SIGINT or SIGTERM to the owner uses the same interrupt path. The owner cleans up the child and persists the final status; the stop CLI does not set `aborted`.
- Reject steering without writing to Claude. A streamed user message may be folded into an active turn, but it can also start another turn if completion wins the race. That is not WAAP's [steering contract](agent-turns.md#delivery-modes). To redirect Claude explicitly, stop it, wait for `aborted`, and send a new prompt to the same agent.

## Verification

- With a fake Claude CLI, cover exact prompt and option forwarding, saved-session reuse, native stop acknowledgement and rejection, SIGTERM, and failed or missing results.
- With an authenticated Claude Code CLI, verify an initial turn, a follow-up recalling a token from history, and stopping and resuming the same session.

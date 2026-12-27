+++
status = "draft"
created = 2026-12-03
last_update = 2026-12-03
+++

# Claude Code backend

## Purpose

Run, resume, steer, and stop Claude Code agents through WAAP.

## Goals

- Verify fresh turns and session reload against Claude Code.
- Support caller-selected model and effort and owner-controlled stop.
- Redirect an active Claude run through the existing steering CLI.

## Non-goals

- Durable follow-up queues or hot-reloading plugins or settings.
- Stopping a legacy owner without a working control socket, or repairing records whose control socket still exists as a stale endpoint.

## Specification

- Start Claude Code in the launch checkout using its headless stream-JSON protocol. Use `--session-id` with a new UUID for the first turn and `--resume` with the saved ID for later turns. Do not fall back to a new session. An aborted agent whose session was not saved by Claude may be unable to resume.
- Prefer the stored `--model` over `CLAUDE_MODEL`. Pass stored `--reasoning-effort` as `--effort` unchanged; accept `low`, `medium`, `high`, `xhigh`, and `max`. Otherwise use Claude's configured defaults.
- Send prompt text on stdin after the owner binds its control socket. Preserve a single native result JSON object on stdout, not the protocol trace. A successful process exit without a successful result must not mark the turn completed. Once Claude reports a lifecycle event for the prompt, only a successful result naming the prompt's UUID in `user_message_uuid` or `user_message_uuids` settles it; ignore other successful results, such as a stale one for a background task notification while a resumed prompt is queued. Error results still settle. Without lifecycle events for the prompt, the first result settles it.
- After a successful result, send a `control_request` with a unique `request_id` and `request.subtype` `end_session`, then close stdin. Do not await an acknowledgement; if Claude already closed its input, proceed. Writing the request, draining stdout, and waiting for exit share one 30-second deadline. If Claude has not exited by then, warn, then terminate and reap it; mark the turn completed only if that cleanup succeeds. Once Claude exits, keep the turn completed even if it exits nonzero. After an unsuccessful result, only close stdin; a timeout still fails the turn.
- Send stop to the live owner through the shared control socket. After submitting the prompt, confirm stop only on the matching native `interrupt` acknowledgement; send `cancel_queued: true`. A SIGINT or SIGTERM to the owner uses the same interrupt path. Live owners clean up the child and persist the final status. When the expected control socket is absent (`ENOENT`), `agent stop` marks the running record `aborted` via the existing metadata check (`Stopped agent`); an absent socket can occur during startup, and updating metadata does not terminate any process. Stale existing sockets and invalid runtime configuration still fail without changing state.

### Steering

Use `--delivery=steer` or the active-run path of `asap`. Send a UUID-tagged user message with `priority: "now"` over the live owner's existing Claude stream. Claude may fold the message into the current model turn or interrupt that turn and continue in another one. Both stay in the same WAAP run and Claude session.

Reject steering before Claude reports the initial prompt started, or while another steer has not been acknowledged or stop is pending. Report acceptance only after a matching Claude command lifecycle event acknowledges the message or a matching result arrives. A lost acknowledgement is uncertain; do not retry or transfer the prompt to another owner.

Results that do not answer the most recent steering message must not settle the run. Publish one final result, matched by its user message UUID or list of consumed UUIDs. Stop must still interrupt the session and cancel queued input. An unexplained cancellation, missing result, or expired acknowledgement fails the run rather than claiming success for an earlier turn.

## Verification

- With a fake Claude CLI, cover exact prompt and option forwarding, saved-session reuse, native stop acknowledgement and rejection, SIGTERM, failed or missing results, the `end_session` request and exit without acknowledgement, already-closed input, a child that lingers after a successful result, then resumes the same session, and stale successful results without the prompt's UUID before the matching result or exit.
- Cover steering acceptance and uncertainty, superseded results, steering folded into a result, repeat steering through `asap`, and stop with queued input.
- With an authenticated Claude Code CLI, verify an initial turn, a follow-up recalling a token from history, redirecting work with `--delivery=steer`, and stopping and resuming the same session. With a stopped background Monitor, verify a resumed prompt answers with a marker.

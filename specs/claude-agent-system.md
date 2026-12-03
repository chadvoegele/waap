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
- Repairing stale `running` records or stopping a legacy owner without a working control socket.

## Specification

- Start Claude Code in the launch checkout using its headless stream-JSON protocol. Use `--session-id` with a new UUID for the first turn and `--resume` with the saved ID for later turns. Do not fall back to a new session. An aborted agent whose session was not saved by Claude may be unable to resume.
- Prefer the stored `--model` over `CLAUDE_MODEL`. Pass stored `--reasoning-effort` as `--effort` unchanged; accept `low`, `medium`, `high`, `xhigh`, and `max`. Otherwise use Claude's configured defaults.
- Send prompt text on stdin after the owner binds its control socket. Preserve a single native result JSON object on stdout, not the protocol trace. A successful process exit without a successful result must not mark the turn completed. Once Claude reports a lifecycle event for the prompt, only a result naming the prompt's UUID settles it successfully; ignore other successful results, such as one Claude emits for a background task notification before a resumed prompt starts.
- After a successful result, send a `control_request` with a unique `request_id` and `request.subtype` `end_session`, then close stdin. Do not await an acknowledgement; if Claude already closed its input, proceed. Writing the request, draining stdout, and waiting for exit share one 30-second deadline. If Claude has not exited by then, warn, then terminate and reap it; mark the turn completed only if that cleanup succeeds. A nonzero exit still fails the turn, with one exception: exit code 1 after Claude acknowledges this `end_session` request and then reports only uncorrelated `error_during_execution` results, which is how Claude reports aborting an idle background-task turn such as an active Monitor. Warn and keep the successful result. After an unsuccessful result, only close stdin; a timeout still fails the turn.
- Send stop to the live owner through the shared control socket. After submitting the prompt, confirm stop only on the matching native `interrupt` acknowledgement; send `cancel_queued: true`. A SIGINT or SIGTERM to the owner uses the same interrupt path. The owner cleans up the child and persists the final status; the stop CLI does not set `aborted`.

### Steering

Use `--delivery=steer` or the active-run path of `asap`. Send a UUID-tagged user message with `priority: "now"` over the live owner's existing Claude stream. Claude may fold the message into the current model turn or interrupt that turn and continue in another one. Both stay in the same WAAP run and Claude session.

Reject steering before Claude reports the initial prompt started, or while another steer has not been acknowledged or stop is pending. Report acceptance only after a matching Claude command lifecycle event acknowledges the message or a matching result arrives. A lost acknowledgement is uncertain; do not retry or transfer the prompt to another owner.

Results that do not answer the most recent steering message must not settle the run. Publish one final result, matched by its user message UUID or list of consumed UUIDs. Stop must still interrupt the session and cancel queued input. An unexplained cancellation, missing result, or expired acknowledgement fails the run rather than claiming success for an earlier turn.

### Recovering failed agents

`waap agent prompt --agent-id <id> --resume-failed --text <prompt>` resumes a `failed` Claude agent: the same agent record and its saved Claude session through `--resume`. It is never automatic. It sends only the new prompt; the failed prompt is not replayed. It claims `running` under the normal state lock, and the turn settles like any other. Reject it, without changing the record, for any other status, for `--delivery=steer`, for other backends, and for a missing or non-UUID saved session. Without the flag, prompting a `failed` agent stays rejected; the error names the flag when the agent is a Claude agent with a saved session.

## Verification

- With a fake Claude CLI, cover exact prompt and option forwarding, saved-session reuse, native stop acknowledgement and rejection, SIGTERM, failed or missing results, the `end_session` request and exit without acknowledgement, already-closed input, a child that lingers after a successful result, then resumes the same session, an acknowledged `end_session` followed by an interrupted background turn and exit 1, a nonzero exit without that signature, an uncorrelated result before the prompt starts, and recovery of a failed agent, including a hand-written record, with rejected statuses, backends, and sessions.
- Cover steering acceptance and uncertainty, superseded results, steering folded into a result, repeat steering through `asap`, and stop with queued input.
- With an authenticated Claude Code CLI, verify an initial turn, a follow-up recalling a token from history, redirecting work with `--delivery=steer`, and stopping and resuming the same session. With an active Monitor on a local timer, verify the turn completes, a follow-up recalls a marker in the same session, and `--resume-failed` recovers an agent failed by an earlier WAAP release.

+++
status = "draft"
created = 2026-11-28
last_update = 2026-12-31
+++

# ACP backend

## Purpose

Run local Agent Client Protocol (ACP) servers through WAAP's `acp` backend. Users can register an agent with optional model and reasoning effort overrides, send prompts, resume saved sessions through ACP `session/resume`, and stream output from servers such as `pid-acp` or Antigravity's `agy acp`.

## Context

This specification builds on [agent prompt delivery](agent-turns.md). The `acp` backend supports fresh turns, follow-up turns via `session/resume`, and ACP `configOptions` selection; existing backends are unchanged.

## Goals

- Select `acp` and set its launch command through `WAAP_ACP_COMMAND`.
- Persist optional `--model` and `--reasoning-effort` on `agent new` and apply them through ACP `configOptions` and `session/set_config_option` before prompting on both fresh and resumed turns.
- Launch the command over stdio, create a fresh session or resume a saved session when the server advertises `sessionCapabilities.resume`, and stream prompt turns.
- Stop active ACP turns through the owning invocation and preserve the session ID for follow-up turns.

## Non-goals

- Configuration files and custom backend names.
- Vendor-specific ACP model or reasoning-effort environment variables or legacy model-selection fallbacks such as `session/set_model`.
- `session/load` (history replay), live steering, or queueing.
- Silent fallback to `session/new` when resume is unsupported or fails.
- Remote transports, pooled servers, or WAAP-managed authentication or MCP configuration for ACP.
- Interactive permissions or WAAP-provided filesystem and terminal capabilities.

## Specification

### Backend selection and launch command

`waap agent new --system acp` must store `acp` as the agent's `system` along with any optional `--model` and `--reasoning-effort` values. Registration remains metadata-only: it does not require `WAAP_ACP_COMMAND`, start a server, validate options against a server, or assign a session ID. The default backend remains `pi`.

For each `agent prompt` that starts or resumes an ACP turn, the `acp` backend must read `WAAP_ACP_COMMAND` from the invoking process's environment. Example values are `pid-acp` and `agy acp`. There is no default command. If the variable is unset, blank, or malformed, WAAP must report how to correct `WAAP_ACP_COMMAND` before claiming the turn, leaving the agent's status and any saved `session_id` unchanged. Other backends do not use this variable. ACP does not read vendor-specific model or reasoning-effort environment variables.

WAAP must split the command using shell-style quoting and escaping, then execute the program and arguments directly without a shell or shell expansion. A trusted wrapper executable can perform any needed environment setup. The server inherits WAAP's environment and runs with the user's privileges.

### Turns, configuration options, and session resume

```text
Prompt + record → Claim turn → Launch server → initialize
                                                 ├─ New → session/new ───────────────┐
                                                 └─ Saved → Check resume support     │
                                                             └─ session/resume ──────┤
                                                                                     ↓
       Settle turn and reap child ← Stream output ← session/prompt ← Apply configOptions
                                                                      (model → thought_level)
```

1. Accept `--delivery=start` and the start path of `asap` for a `ready` ACP agent without a saved session ID, or for a `completed` or `aborted` ACP agent with a nonempty saved `session_id`. Claim `running` under the shared state lock while retaining any saved `session_id`, then launch one child in the [execution checkout root](spec.md#execution-directory). The child belongs to this invocation only.
2. Send newline-delimited ACP JSON-RPC over the child's stdin and read protocol messages from its stdout. Keep stderr separate from protocol traffic. Negotiate ACP v1 with `initialize`:
   - When the record has no saved session ID (`ready`), send `session/new` with the absolute execution directory as `cwd` and an empty `mcpServers` list.
   - When the record has a saved `session_id` (`completed` or `aborted`), require `agentCapabilities.sessionCapabilities.resume` in the `initialize` result (an empty object `{}` counts as advertised support). Send `session/resume` with the saved `sessionId`, the absolute execution directory as `cwd`, and an empty `mcpServers` list. Keep the saved `session_id` unchanged in WAAP state. Never use `session/load` or create a new session with `session/new` on a follow-up turn.
3. Before persisting a new session ID or sending `session/prompt`, apply any explicit `model` and `reasoning_effort` stored on the agent record on both fresh (`session/new`) and resumed (`session/resume`) turns:
   - When neither `model` nor `reasoning_effort` is set, leave `configOptions` untouched and send no `session/set_config_option` requests, including for servers that omit `configOptions`.
   - When `model` and/or `reasoning_effort` is set, inspect `configOptions` `select` entries by semantic `category` in order: `model`, then `thought_level`.
   - For each requested option, find its advertised `id` and send `session/set_config_option` with `sessionId`, the advertised `id` as `configId`, and the requested `value`, delegating value validation to the ACP server. Replace the active `configOptions` list from each `session/set_config_option` response before evaluating subsequent options so `thought_level` reflects any changes caused by changing `model`.
   - Verify all requested settings match `currentValue` in the final `configOptions` response before proceeding.
   - If a requested category is unsupported, `configOptions` is missing or malformed, `session/set_config_option` fails, or the resulting `currentValue` does not match, fail before `session/prompt` with a sanitized diagnostic naming the backend and stage without echoing untrusted server text. Treat owner signals during `session/set_config_option` as startup interruption.
4. For a fresh session, persist the returned `sessionId` before sending `session/prompt` with the supplied text as a text content block. Stream assistant text from matching `session/update` notifications during `session/prompt` through WAAP's normal prompt output. Wait for the matching `session/prompt` response to settle the turn; streamed text alone does not indicate success. The ACP client must not advertise filesystem or terminal capabilities. If the server requests permission, reply with the ACP `cancelled` outcome rather than approving or blocking on user input.
5. Apply the shared lifecycle: a normal prompt result completes the turn; a cancelled result or handled owner signal during `session/prompt` aborts it. Missing `sessionCapabilities.resume`, `session/resume` failures (including a mismatched returned `sessionId`), `session/set_config_option` or `configOptions` failures, spawn errors, incompatible protocol versions, RPC errors, malformed messages, or EOF before the prompt response fail the turn while retaining any previously persisted `session_id`. Report which backend and stage failed. Do not retry or create a replacement session. Close the transport and reap the child after settlement, including on errors and handled interruption; terminate it if closing stdin does not make it exit promptly.

Explicit steering, `asap` on an active ACP turn, prompts on `completed` or `aborted` ACP records without a saved session ID, prompts on `ready` ACP records with a pre-existing session ID, and prompts on `failed` ACP records must return an error without starting another server, sending another prompt, or altering the record.

### Stopping a turn

```text
agent stop → Control socket → Turn owner → session/cancel notification
                                 ↑                   ↓
       Persist and reap ← Prompt response ← Running ACP server
```

- `agent stop --agent-id <id>` targets one agent; omitting the ID targets running agents. Stopping a `ready` ACP agent uses the shared transition and leaves no session ID to resume.
- For a live ACP owner, route stop over the control socket without starting a new server or reading `WAAP_ACP_COMMAND`. After sending `session/prompt`, the owner must send a newline-delimited JSON-RPC notification on the same transport: `{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"<active ID>"}}`. There is no `id` and no separate cancel response.
- Confirm stop only when the matching prompt response returns `stopReason: "cancelled"`. The owner must persist `aborted`, retain `session_id`, and close the transport and reap the child. The stop caller does not write terminal state; its reply may arrive before cleanup and persistence finish.
- If the prompt finishes normally during stop, persist `completed` and do not report cancellation. Reject expired stop requests without sending a notification, and reject duplicates while cancellation is pending. If cancellation cannot be confirmed due to a write failure, invalid response, RPC error, EOF, or expiry of the control deadline after dispatch, report an error rather than claiming acceptance; fail the turn and clean up. Direct signals to the owner retain their existing behavior.
- If a running agent's expected socket is absent (`ENOENT`), keep the shared metadata-only transition to `aborted`. The socket may be absent during startup, and this transition does not terminate any process. Stale existing sockets and invalid runtime configuration fail without changing state.

## Verification

- Verify that registration stores `acp` along with any optional `model` and `reasoning_effort` without a session ID or child process, even with `WAAP_ACP_COMMAND` unset. Test that unset, blank, and malformed values fail before a turn is claimed or a child is spawned on both initial and follow-up turns. Check quoted arguments and literal shell metacharacters, and verify that existing backends and the `pi` default are unchanged.
- Use a fake stdio server to assert message order, execution directory, exact prompt text, session ID persistence before first submission, and assistant text streamed before the final response. Exercise cancellation, permission requests, protocol errors, early EOF, and child cleanup.
- Verify ACP `configOptions` handling on fresh and resumed turns: advertised `id` forwarding to `session/set_config_option`, `model` applied before `thought_level`, refreshing `configOptions` after each update (including when changing `model` adds or removes `thought_level`), always sending explicit options (including when `currentValue` already matches and after resume when the server resets configuration), single final `currentValue` verification, and unchanged behavior when no flags are set (including servers without `configOptions`).
- Verify negative `configOptions` paths: missing `configOptions`, unsupported category, malformed `configOptions`, server RPC rejection for unsupported values, mismatched `currentValue` (including when setting `thought_level` resets `model`), EOF, and startup signal interruption fail clearly before `session/prompt` without leaking untrusted server text, reap the child, and retain only previously persisted `session_id`s.
- Verify follow-up prompts on `completed` and `aborted` ACP agents with a saved session ID using both `--delivery=start` and `asap`, including when launched from a different checkout or linked worktree. Verify `initialize` checks `agentCapabilities.sessionCapabilities.resume` (`{}` counts), sends `session/resume` with `sessionId`, `cwd`, and `mcpServers: []` before `session/prompt`, and retains the saved `session_id`.
- Verify negative resume paths: missing, `null`, `false`, or `loadSession`-only capabilities fail clearly before sending `session/resume`; `session/resume` RPC errors, malformed or non-object results, mismatched returned `sessionId`, early EOF, bind failures, and startup interrupts fail the turn, reap the child, retain the saved `session_id`, and never call `session/new`, `session/load`, or `session/prompt`.
- Verify targeted and all-agent stop use the existing transport and exact notification envelope, wait for the matching cancelled prompt result, preserve the session ID, clean up, and allow resume. Verify natural completion, unconfirmed cancellation, duplicate or expired requests, and stale or missing sockets do not falsely acknowledge a live cancellation.
- Verify steering, sessionless `completed` or `aborted` follow-ups, `ready` records with a session ID, and `failed` records with a saved session ID fail without changing state or starting another server.

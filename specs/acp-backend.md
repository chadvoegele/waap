+++
status = "draft"
created = 2026-11-28
last_update = 2026-12-27
+++

# ACP backend

## Purpose

Run local Agent Client Protocol (ACP) servers through WAAP's `acp` backend. Users can register an agent, send prompts, resume saved sessions through ACP `session/resume`, and stream output from servers such as `pid-acp` or Antigravity's `agy acp`.

## Context

This specification builds on [agent prompt delivery](agent-turns.md). The `acp` backend supports fresh turns and follow-up turns via `session/resume`; existing backends are unchanged.

## Goals

- Select `acp` and set its launch command through `WAAP_ACP_COMMAND`.
- Launch the command over stdio, create a fresh session or resume a saved session when the server advertises `sessionCapabilities.resume`, and stream prompt turns.

## Non-goals

- Configuration files and custom backend names.
- `session/load` (history replay), live steering, queueing, or ACP cancellation.
- Silent fallback to `session/new` when resume is unsupported or fails.
- Remote transports, pooled servers, or WAAP-managed authentication, model selection, or MCP configuration for ACP.
- Interactive permissions or WAAP-provided filesystem and terminal capabilities.

## Specification

### Backend selection and launch command

`waap agent new --system acp` must store `acp` as the agent's `system`. Registration does not require a launch command, start a server, or assign a session ID. The default backend remains `pi`.

For each `agent prompt` that starts or resumes an ACP turn, the `acp` backend must read `WAAP_ACP_COMMAND` from the invoking process's environment. Example values are `pid-acp` and `agy acp`. There is no default command. If the variable is unset, blank, or malformed, WAAP must report how to correct `WAAP_ACP_COMMAND` before claiming the turn, leaving the agent's status and any saved `session_id` unchanged. Other backends do not use this variable.

WAAP must split the command using shell-style quoting and escaping, then execute the program and arguments directly without a shell or shell expansion. A trusted wrapper executable can perform any needed environment setup. The server inherits WAAP's environment and runs with the user's privileges.

### Turns and session resume

```text
Prompt + record → Claim turn → Launch server → initialize
                                                 ├─ New → session/new → Save ID ─────┐
                                                 └─ Saved → Check resume support     │
                                                             └─ session/resume ──────┤
                                                                                     ↓
                               Settle turn and reap child ← Stream output ← session/prompt
```

1. Accept `--delivery=start` and the start path of `asap` for a `ready` ACP agent without a saved session ID, or for a `completed` or `aborted` ACP agent with a nonempty saved `session_id`. Claim `running` under the shared state lock while retaining any saved `session_id`, then launch one child in the [execution checkout root](spec.md#execution-directory). The child belongs to this invocation only.
2. Send newline-delimited ACP JSON-RPC over the child's stdin and read protocol messages from its stdout. Keep stderr separate from protocol traffic. Negotiate ACP v1 with `initialize`:
   - When the record has no saved session ID (`ready`), send `session/new` with the absolute execution directory as `cwd` and an empty `mcpServers` list. Persist the returned `sessionId` before sending `session/prompt` with the supplied text as a text content block.
   - When the record has a saved `session_id` (`completed` or `aborted`), require `agentCapabilities.sessionCapabilities.resume` in the `initialize` result (an empty object `{}` counts as advertised support). Send `session/resume` with the saved `sessionId`, the absolute execution directory as `cwd`, and an empty `mcpServers` list before sending `session/prompt`. Keep the saved `session_id` unchanged in WAAP state. Never use `session/load` or create a new session with `session/new` on a follow-up turn.
3. Stream assistant text from matching `session/update` notifications during `session/prompt` through WAAP's normal prompt output. Wait for the matching `session/prompt` response to settle the turn; streamed text alone does not indicate success. The ACP client must not advertise filesystem or terminal capabilities. If the server requests permission, reply with the ACP `cancelled` outcome rather than approving or blocking on user input.
4. Apply the shared lifecycle: a normal prompt result completes the turn; a cancelled result or handled owner signal during `session/prompt` aborts it. Missing `sessionCapabilities.resume`, `session/resume` failures (including a mismatched returned `sessionId`), spawn errors, incompatible protocol versions, RPC errors, malformed messages, or EOF before the prompt response fail the turn while retaining any saved `session_id`. Report which backend and stage failed. Do not retry or create a replacement session. Close the transport and reap the child after settlement, including on errors and handled interruption; terminate it if closing stdin does not make it exit promptly.

Explicit steering, `asap` on an active ACP turn, prompts on `completed` or `aborted` ACP records without a saved session ID, prompts on `ready` ACP records with a pre-existing session ID, and prompts on `failed` ACP records must return an error without starting another server, sending another prompt, or altering the record. Stopping a `ready` ACP agent uses the shared transition and leaves no session ID to resume. Active ACP turns can be interrupted at the owning invocation; when an ACP agent's control socket is live, `agent stop` must report active ACP stop as unsupported rather than marking the turn aborted. When a running ACP agent's expected control socket is absent (`ENOENT`), `agent stop` marks the record `aborted` via the existing metadata check without requiring `WAAP_ACP_COMMAND` (tradeoff: an absent socket can occur during startup, and updating metadata does not terminate any process). Stale existing sockets and invalid runtime configuration fail without changing state.

## Verification

- Verify that registration stores `acp` without a session ID or child process, even with `WAAP_ACP_COMMAND` unset. Test that unset, blank, and malformed values fail before a turn is claimed or a child is spawned on both initial and follow-up turns. Check quoted arguments and literal shell metacharacters, and verify that existing backends and the `pi` default are unchanged.
- Use a fake stdio server to assert message order, execution directory, exact prompt text, session ID persistence before first submission, and assistant text streamed before the final response. Exercise cancellation, permission requests, protocol errors, early EOF, and child cleanup.
- Verify follow-up prompts on `completed` and `aborted` ACP agents with a saved session ID using both `--delivery=start` and `asap`, including when launched from a different checkout or linked worktree. Verify `initialize` checks `agentCapabilities.sessionCapabilities.resume` (`{}` counts), sends `session/resume` with `sessionId`, `cwd`, and `mcpServers: []` before `session/prompt`, and retains the saved `session_id`.
- Verify negative resume paths: missing, `null`, `false`, or `loadSession`-only capabilities fail clearly before sending `session/resume`; `session/resume` RPC errors, malformed or non-object results, mismatched returned `sessionId`, early EOF, bind failures, and startup interrupts fail the turn, reap the child, retain the saved `session_id`, and never call `session/new`, `session/load`, or `session/prompt`.
- Verify steering, stopping an active ACP turn, sessionless `completed` or `aborted` follow-ups, `ready` records with a session ID, and `failed` records with a saved session ID fail without changing state or starting another server.

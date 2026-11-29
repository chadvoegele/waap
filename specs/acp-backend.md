+++
status = "draft"
created = 2026-11-28
last_update = 2026-11-29
+++

# ACP backend

## Purpose

Run local Agent Client Protocol (ACP) servers through WAAP's `acp` backend. The first cut lets a user register an agent, send its first prompt, and stream output from either `pid-acp` or Antigravity's `agy acp`.

## Context

This draft builds on [agent prompt delivery](agent-turns.md). The `acp` backend initially supports only the first-turn path; existing backends are unchanged.

## Goals

- Select `acp` and set its launch command through `WAAP_ACP_COMMAND`.
- Launch the command, create a fresh session over stdio, and stream one prompt turn.

## Non-goals

- Configuration files and custom backend names.
- Session load or resume, follow-up prompts, live steering, queueing, or ACP cancellation.
- Remote transports, pooled servers, or WAAP-managed authentication, model selection, or MCP configuration for ACP.
- Interactive permissions or WAAP-provided filesystem and terminal capabilities.

## Specification

### Backend selection and launch command

`waap agent new --system acp` must store `acp` as the agent's `system`. Registration does not require a launch command, start a server, or assign a session ID. The default backend remains `pi`.

For the first `agent prompt`, the `acp` backend must read `WAAP_ACP_COMMAND` from the invoking process's environment. Example values are `pid-acp` and `agy acp`. There is no default command. If the variable is unset, blank, or malformed, WAAP must report how to correct `WAAP_ACP_COMMAND` before claiming the turn. Other backends do not use this variable.

WAAP must split the command using shell-style quoting and escaping, then execute the program and arguments directly without a shell or shell expansion. A trusted wrapper executable can perform any needed environment setup. The server inherits WAAP's environment and runs with the user's privileges.

### First turn

```text
Prompt CLI + Agent record → Turn owner → ACP client ⇄ Child server
                               ↓              ↑           stdio
                  Session ID, outcome,   WAAP_ACP_COMMAND
                   and streamed output
```

1. Accept `--delivery=start` and the start path of `asap` for a `ready` ACP agent. Claim the turn under the shared state lock, then launch one child in the [execution checkout root](spec.md#execution-directory). The child belongs to this invocation only.
2. Send newline-delimited ACP JSON-RPC over the child's stdin and read protocol messages from its stdout. Keep stderr separate from protocol traffic. Negotiate ACP v1 with `initialize`, then send `session/new` with the absolute execution directory as `cwd` and an empty `mcpServers` list. Persist the returned `sessionId` before sending `session/prompt` with the supplied text as a text content block.
3. Stream assistant text from matching `session/update` notifications through WAAP's normal prompt output. Wait for the matching `session/prompt` response to settle the turn; streamed text alone does not indicate success. The ACP client must not advertise filesystem or terminal capabilities. If the server requests permission, reply with the ACP `cancelled` outcome rather than approving or blocking on user input.
4. Apply the shared lifecycle: a normal prompt result completes the turn; a cancelled result aborts it. Spawn errors, incompatible protocol versions, RPC errors, malformed messages, or EOF before the prompt response fail the turn. Report which backend and stage failed. Do not retry or create a replacement session. Close the transport and reap the child after settlement, including on errors and handled interruption; terminate it if closing stdin does not make it exit promptly.

Explicit steering, `asap` on an active ACP turn, and prompts against ACP records with an earlier turn must return an unsupported-operation error without starting another server, sending another prompt, or altering the record. The saved session ID identifies the completed or attempted session; it does not imply resume support. Stopping a `ready` ACP agent uses the shared transition. Active ACP turns can be interrupted at the owning invocation; `agent stop` must report active ACP stop as unsupported rather than marking a still-running turn aborted.

## Verification

- Verify that registration stores `acp` without a session ID or child process, even with `WAAP_ACP_COMMAND` unset. Test that unset, blank, and malformed values fail before a turn is claimed or a child is spawned. Check quoted arguments and literal shell metacharacters, and verify that existing backends and the `pi` default are unchanged.
- Use a fake stdio server to assert message order, execution directory, exact prompt text, session ID persistence before submission, and assistant text streamed before the final response. Exercise cancellation, permission requests, protocol errors, early EOF, and child cleanup.
- Verify steering, follow-ups, and stopping an active ACP turn fail without changing state or starting another server.
- Register a fresh `acp` agent for each server. Prompt one with `WAAP_ACP_COMMAND=pid-acp` and the other with `WAAP_ACP_COMMAND='agy acp'`. Confirm that each answer streams and each record reaches `completed` with the server-issued session ID. Use a prompt that needs no tools or permissions.

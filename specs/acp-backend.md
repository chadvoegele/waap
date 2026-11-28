+++
status = "draft"
created = 2026-11-28
last_update = 2026-11-28
+++

# ACP server backends

## Purpose

Run local Agent Client Protocol (ACP) servers as named WAAP backends. The first cut lets a user register an agent, send its first prompt, and see streamed output from either `pid-acp` or Antigravity's `agy acp` through the same adapter.

## Context

This draft builds on [agent prompt delivery](agent-turns.md). ACP backends initially support only the first-turn path; built-in backend behavior is unchanged.

## Goals

- Select a named ACP backend from a user configuration file.
- Launch the configured command, create a fresh session over stdio, and stream one prompt turn.

## Non-goals

- Session load or resume, follow-up prompts, live steering, queueing, or ACP cancellation.
- Remote transports, pooled servers, or WAAP-managed authentication, model selection, or MCP configuration for ACP backends.
- Interactive permissions or WAAP-provided filesystem and terminal capabilities.

## Specification

### Configuration and selection

WAAP must read user configuration from `$XDG_CONFIG_HOME/waap/config.toml`, falling back to `~/.config/waap/config.toml` when `XDG_CONFIG_HOME` is unset or empty. A missing file is equivalent to an empty backend list. Existing built-in names and the default of `pi` remain available without configuration.

```toml
[[backends]]
name = "pid-acp"
type = "acp"
command = "pid-acp"

[[backends]]
name = "agy"
type = "acp"
command = "agy acp"
```

Each ACP entry must have a unique nonempty name that does not collide with a built-in name, `type = "acp"`, and a nonblank `command` string. WAAP must split the command using shell-style quoting and escaping, then execute the program and arguments directly without shell expansion. Users who need environment setup can configure a trusted wrapper executable. The server inherits WAAP's environment and runs with the user's privileges; WAAP must not load executable backend configuration from the application checkout.

`waap agent new --system pid-acp` must validate and store the backend name as `system`, without starting the server or assigning a session ID. On the first `agent prompt`, WAAP must resolve that name from the current configuration. An unknown backend or invalid configuration must produce an actionable error before claiming a turn. Removing or renaming an entry must not make existing records unreadable, and prompting such a record must not silently fall back to a different backend.

### First turn

```text
User config → Backend registry ← Agent record
                    ↓                ↑ session ID / outcome
Prompt CLI ───→ Turn owner ───→ ACP client ⇄ Child server
                    ↓                 stdio
              Streamed output
```

1. Accept `--delivery=start` and the start path of `asap` for a `ready` ACP agent. Claim the turn under the shared state lock, then launch one child in the [execution checkout root](spec.md#execution-directory). The child belongs to this invocation only.
2. Send newline-delimited ACP JSON-RPC over the child's stdin and read protocol messages from its stdout. Keep stderr separate from protocol traffic. Negotiate ACP v1 with `initialize`, then send `session/new` with the absolute execution directory as `cwd` and an empty `mcpServers` list. Persist the returned `sessionId` before sending `session/prompt` with the supplied text as a text content block.
3. Stream assistant text from matching `session/update` notifications through WAAP's normal prompt output. Wait for the matching `session/prompt` response to settle the turn; streamed text alone does not indicate success. The ACP client must not advertise filesystem or terminal capabilities. If the server requests permission, reply with the ACP `cancelled` outcome rather than approving or blocking on user input.
4. Apply the shared lifecycle: a normal prompt result completes the turn; a cancelled result aborts it. Spawn errors, incompatible protocol versions, RPC errors, malformed messages, or EOF before the prompt response fail the turn. Report which backend and stage failed. Do not retry or create a replacement session. Close the transport and reap the child after settlement, including on errors and handled interruption; terminate it if closing stdin does not make it exit promptly.

Explicit steering, `asap` on an active ACP turn, and prompts against ACP records with an earlier turn must return an unsupported-operation error without starting another server, sending another prompt, or altering the record. The saved session ID identifies the completed or attempted session; it does not imply resume support. Stopping a `ready` ACP agent uses the shared transition. Active ACP turns can be interrupted at the owning invocation; `agent stop` must report active ACP stop as unsupported rather than marking a still-running turn aborted.

## Verification

- Test config discovery, absent config and built-in defaults, duplicate or reserved names, removed entries, malformed commands, and quoted arguments. Invalid configuration and registration must not spawn a server.
- Use a fake stdio server to assert message order, execution directory, exact prompt text, session ID persistence before submission, and assistant text streamed before the final response. Exercise cancellation, permission requests, protocol errors, early EOF, and child cleanup.
- Verify steering, follow-ups, and stopping an active ACP turn fail without changing state or starting another server.
- With each server installed and configured independently, register a fresh agent and send one text prompt using `pid-acp` and `agy acp`. Confirm the answer streams and the record reaches `completed` with the server-issued session ID. Use a prompt that needs no tools or permissions.

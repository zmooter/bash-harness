# bash-harness

A Linux ACP v2 server for the OpenAI Responses API. The model has one tool: `bash(command, timeout_sec?, max_inline_bytes?, compact_after?)`. See [the design](DESIGN.md) for the protocol and storage model.

**Run only in a trusted environment.** Commands run as the server user with the inherited environment, filesystem and network access. There is no permission check or sandbox. If isolation is needed, run the entire server inside a VM or container. Rewind does not undo shell actions.

## Run

Build with a current stable Rust toolchain and Bash on `PATH`:

```sh
cargo build --release --locked
```

Configure an ACP v2 client to launch `target/release/bash-harness` with the environment below. Set `OPENAI_API_KEY` through the client's secret or environment settings. In server mode, standard input and output are exclusively newline-delimited JSON-RPC 2.0. The same executable provides the session's `mcp` command; there is no agent REPL.

| Environment | Default | Meaning |
| --- | --- | --- |
| `OPENAI_BASE_URL` | `https://api.openai.com/v1` | API root; `/responses` is appended. A bare origin uses `/v1/responses`. |
| `OPENAI_API_KEY` | unset | Bearer token. May be omitted for a local server that does not require authentication. |
| `AGENT_STATE_DIR` | `$HOME/.local/state/bash-harness` | Private storage for sessions, scratch, shared media and spill logs. |
| `AGENT_PROJECT_INSTRUCTIONS` | `1` | Set to `0` to skip project `AGENTS.md` discovery for new sessions. Global guidance still applies. |
| `AGENT_MODELS` | required | Nonempty JSON list, even for one model. Set each `context_window` to match the endpoint. |
| `AGENT_MEDIA_BYTES` | `20971520` | Maximum decoded size per attachment. |
| `AGENT_MCP_ALLOW` | unset (all) | Comma-separated exact MCP server names. An empty value disables all servers. |

Example model list for a compatible endpoint:

```sh
export AGENT_MODELS='[{"id":"vision","context_window":128000,"modalities":["image"],"efforts":["medium","low","high"]},{"id":"text","context_window":64000,"efforts":["high","none"]}]'
```

New sessions select the first model and its first effort. Each model can specify a nonempty `efforts` list (default: `low`, `medium`, `high`). Switching models keeps the current effort if supported, otherwise it selects the new model's first effort. Resumed sessions use their saved configuration.

Text is always enabled. Only declare media supported by the endpoint for both prompt input and function outputs. Images use PNG, JPEG, GIF or WebP. Before storage, the harness checks that it can decode the image in the declared format with a 128 MiB decoder allocation budget. Invalid prompt images are rejected locally. Invalid files in `$AGENT_MEDIA` produce inline errors without blocking valid attachments.

Optional `audio` uses WAV or MP3 (`input_audio`), and `video` uses MP4 or WebM (`input_video` with `video_url`). Video is an extension to the ACP v2 preview and requires a compatible client and provider. Audio and video are checked by type, file signature and size, not fully decoded. Documents are not media blocks.

HTTPS uses the operating system's trusted roots. Use separate `AGENT_STATE_DIR` values to keep sessions and media isolated across endpoints.

## Session instructions (`AGENTS.md`)

At `session/new`, the harness reads these files in order and adds their contents and source paths to the model's instructions:

1. **Global:** `$XDG_CONFIG_HOME/bash-harness/AGENTS.md`, defaulting to `~/.config/bash-harness/AGENTS.md`.
2. **Project:** `AGENTS.md` directly in the session working directory (`cwd`).

Project guidance takes precedence over global guidance. For example, starting in `repo/backend` loads the global file and `repo/backend/AGENTS.md`, never `repo/AGENTS.md`. The harness does not inspect Git metadata or search parent directories or subdirectories. Changing directories in Bash does not trigger discovery.

**Start a new session to pick up edits.** The ledger saves the complete system prompt, Bash tool schema and prompt cache key at session creation. Resume, rewind, fork (even with a different `cwd`) and full compaction preserve them. Forks get a new session ID but share the original cache key. Historical context footers are also saved verbatim.

Ledgers created before the full prompt was stored cannot be resumed or forked. The harness does not guess missing instructions.

Only open trusted projects: the harness sends guidance to the model and Bash runs without a sandbox. Keep secrets out of these files. Missing files are skipped. Files must be regular UTF-8 files totaling at most 64 KiB, and project symlinks must resolve within the session working directory. Invalid guidance fails session creation rather than silently dropping instructions.

### Optional workflows

You can list skills in `AGENTS.md` without a plugin or special syntax. For example:

```markdown
## Skills

Read `~/.agents/skills/<skill-name>/SKILL.md` when the skill applies.

- `web-search`: Search the web with the TinyFish API.
- `council`: Confer with other models only when I explicitly ask to use the council skill.
```

The harness does not scan skill directories. The model reads the referenced files on demand through Bash, so only the index is part of the snapshot.

## Bash output and compaction

Calls in a batch run sequentially in submission order. Each runs a fresh `bash -c` in the session working directory with a **120-second timeout**. Set `timeout_sec` to any positive duration in seconds, including fractions, to override it for one call. For example, `{"command":"cargo test","timeout_sec":600}` allows ten minutes. On timeout, the harness terminates the process group and returns partial output. Workspace files inherit the launcher's umask; the harness creates private state directories and logs separately.

Background jobs started with `&` can outlive the call without `nohup` or `setsid`. When Bash exits on its own, the harness waits up to 200 ms for the output pipe to close, then stops reading without killing background jobs. Redirect stdout and stderr for long-lived jobs, save their PIDs, and stop them when finished. Use `wait` for work that must finish within the call. Timeout and cancellation still terminate the active process group.

`max_inline_bytes` limits the combined stdout and stderr shown to both the model and the ACP terminal (default 32 KiB). The terminal receives the finalized text once when the command finishes, not a live stream. Start and cancellation events remain live. There is no fixed upper limit on the inline budget, so choose a value that fits available memory and context.

On overflow, the harness shows roughly 25% head and 75% tail, the displayed and total byte counts, and a private spill log path. Each spill file stores at most the **first 32 MiB** of raw output. Beyond that, the harness marks the log as partial and continues draining the pipe so the command can finish and the inline tail reflects the actual end of the output. Set the budget to `0` to suppress inline output while retaining diagnostics, the spill path for nonempty output, and telemetry. Displayed text escapes NUL as `\0` and replaces invalid UTF-8.

A **step** is one user prompt or one model response together with all its tool results. A single user turn can span many steps. Each command gets an exit status and duration (`[exit=0 | 0.4s]`). When the model gets control, it sees one context line (`[step=2 | ctx=42100/200000 (21%)]`) after the prompt, the last tool result in a batch, or a compaction handoff. Terminal replay uses the same inline command text without reading spill files. Original user messages and final answers are not rewritten.

Omit `compact_after` for normal execution. To compact, print a handoff describing what to carry forward. For example, if step 1 is the user prompt and step 2 is a batch of exploratory commands:

```json
{"command":"cat \"$AGENT_SCRATCH/handoff.txt\"","compact_after":1,"max_inline_bytes":65536}
```

This keeps the original prompt **through step 1 inclusive** and replaces the exploration with combined stdout and stderr plus any attachments in `$AGENT_MEDIA`. Use `2` to keep the whole batch too, or `0` to replace all active history, including the user request. Other values must name a completed, still-active step; invalid boundaries are rejected before Bash runs.

The combined output must fit the budget in full, the command must exit successfully, and the reseeded context must leave at least 10% headroom. To keep diagnostics out of the handoff, redirect them in Bash, e.g. `generate_handoff 2>"$AGENT_SCRATCH/warnings.log"`. Failure preserves history; success skips remaining calls in the batch. The original transcript remains available in `$AGENT_SESSION`.

## MCP from Bash

**Only accept sessions from trusted clients.** By default the client can supply executable commands and HTTP endpoints. `AGENT_MCP_ALLOW=docs,search` filters by name, not executable or URL. It is not a sandbox. Stdio servers run as the harness user in the session working directory. Their environment inherits the harness environment except `OPENAI_API_KEY` and `AGENT_MCP_SOCKET`, plus overrides from the client. Bash still inherits the harness environment.

Pass `mcpServers` on `session/new`, `session/resume` or `session/fork`. Supported transports are `stdio` (absolute executable path) and `http` (Streamable HTTP). Example session parameters:

```json
{
  "cwd": "/absolute/workspace",
  "mcpServers": [
    {"type":"stdio", "name":"docs", "command":"/opt/bin/docs-server", "args":["--stdio"], "env":[]},
    {"type":"http", "name":"search", "url":"https://example.org/mcp", "headers":[]}
  ]
}
```

When there are allowed servers, Bash receives an `mcp` command on `PATH` (equivalent to `bash-harness mcp`) and `AGENT_MCP_SOCKET`. Within a Bash call:

```sh
mcp list
mcp tools docs
mcp describe docs lookup
mcp call docs lookup '{"topic":"installation"}'
printf '%s' '{"query":"example"}' | mcp call search find -
```

Output is JSON. `call` takes an object (default `{}`) and prints the MCP result, including `content` and any `structuredContent`. A tool result with `isError: true` is printed with exit status 1. Connection and protocol errors go to stderr with a nonzero status. Bash's normal output limits, spill files and cancellation apply.

`list` does not connect. The first `tools`, `describe` or `call` initializes that server. Connections persist across Bash commands until the session closes or switches. Definitions and live connections are not stored in the ledger: supply them again on resume or fork. The system prompt always includes the same hint to check `$AGENT_MCP_SOCKET` before using `mcp`. Changing servers does not change the prompt or tool schema. Client prompt text passes through unchanged.

## ACP exchange

The wire format targets the ACP v2 preview in `agent-client-protocol-schema` 1.26.0. Example client lines, substituting an existing absolute working directory and the returned session ID:

```jsonl
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"example","version":"1"},"capabilities":{"session":{"rewind":{}}}}}
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/absolute/workspace"}}
{"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"SESSION_ID","configId":"effort","type":"id","value":"high"}}
{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"SESSION_ID","idempotencyKey":"submission-1","prompt":[{"type":"text","text":"Summarize this workspace."}]}}
```

Keep stdin open. A prompt returns a `messageId` without waiting for model execution. Consume `session/update` notifications through the idle `state_update`. Message chunks append; final message snapshots replace content for the same ID. Terminal chunks are independently base64 encoded. `session/cancel` is a notification; `terminal/cancel` and `tool_call/cancel` are requests targeting the currently executing command.

One session is active at a time. Opening or forking another session while idle switches to it. Configure `model` or `effort`, fork or rewind while idle. Close cancels the foreground turn; accepted FIFO entries are durable and run on resume. Use `session/resume` with `sessionId`, `cwd` and `"replayFrom":{"type":"start"}` for replay through `replay_complete`; omit `replayFrom` for no replay. Deleting a session removes its ledger and scratch, not shared media or spill logs.

Context telemetry uses provider usage when available and estimates newly appended items and media. After compaction, the harness adds the estimated handoff cost to the retained step's usage snapshot. It estimates the retained history from scratch only when there is no snapshot. A warning appears at 85% utilization. No hidden summarizer runs.

To receive `cursor_update` notifications for forking at a specific message, send `"capabilities":{"session":{"cursors":{}}}` during initialization. Advertising `rewind` as in the example also enables cursor notifications. Clients that advertise neither can still fork from the end of a session.

## Validate

```sh
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
```

Integration tests launch the actual server and use a local mock SSE endpoint, disposable state directories and real Bash processes. No provider credentials are needed.

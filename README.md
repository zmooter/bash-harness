# bash-harness

A Linux [ACP v2](https://agentclientprotocol.com/) server for the OpenAI Responses API. The model gets one tool, `bash`, and decides when to compact its own context. An ACP client manages the conversation; there is no REPL.

**Use only with trusted clients and projects.** Bash runs as the server user with the inherited environment, filesystem and network access. Clients can supply MCP executables and URLs. There are no permission prompts or sandbox. For isolation, run the whole server in a VM or container. Rewind changes history, not the workspace.

## Run

With stable Rust and Bash on `PATH`:

```sh
cargo build --release --locked
```

Point your ACP v2 client at the absolute path to `target/release/bash-harness`. Set `OPENAI_API_KEY` in the client's environment and `AGENT_MODELS` to a JSON array matching your endpoint. Example:

```sh
export AGENT_MODELS='[
  {"id":"vision","context_window":128000,"max_output_tokens":16384,"modalities":["image"],"efforts":["low","medium","high"],"default_effort":"medium"},
  {"id":"text","context_window":64000,"efforts":["high","none"]}
]'
```

New sessions use the first model and its `default_effort`. Set this optional field to any entry in the model's `efforts` list without changing the display order. If omitted, the first effort is used. `efforts` defaults to `["low","medium","high"]`.

Switching models keeps the current effort if supported, otherwise it selects the new model's default. Resume uses the saved configuration.

`max_output_tokens` is an optional positive integer per model. It limits **one response, including reasoning**, not the whole context window. If omitted, the endpoint chooses its default. If a model stops with `max_tokens` before answering or calling Bash, check that default and set a larger value supported by the endpoint.

| Variable | Default | Purpose |
| --- | --- | --- |
| `AGENT_MODELS` | required | Nonempty list of models with unique IDs and positive context windows in tokens. |
| `OPENAI_BASE_URL` | `https://api.openai.com/v1` | API root. The server appends `/responses`, or `/v1/responses` for a bare origin. |
| `OPENAI_API_KEY` | unset | Bearer token. Optional for endpoints without authentication. |
| `AGENT_STATE_DIR` | `$HOME/.local/state/bash-harness` | Sessions, scratch, shared media and output logs. Use separate directories for unrelated endpoints. |
| `AGENT_PROJECT_INSTRUCTIONS` | `1` | Set to `0` to skip project guidance. Global guidance still applies. |
| `AGENT_MEDIA_BYTES` | `20971520` | Maximum decoded file size per attachment. |

### Session guidance

`session/new` reads `$XDG_CONFIG_HOME/bash-harness/AGENTS.md` (default `~/.config/bash-harness/AGENTS.md`), then `AGENTS.md` directly in the session working directory. Project guidance takes precedence. There is no Git, parent directory or skills discovery. Reference additional files in the guidance for the model to read through Bash as needed.

The model receives this guidance as the first text block of **step 1’s user message**, before your prompt. It is not part of the system instructions or the ACP transcript. Keeping step 1 keeps the guidance. `compact_after: 0` drops it with the first prompt; include any still-relevant rules in the handoff.

Missing files are skipped. Existing files must be regular UTF-8 files totaling at most 64 KiB. Project symlinks must resolve inside the working directory. Fork and resume use the original snapshot, even when a fork changes directories. **Start a new session to pick up edits.**

### Media

Text is always enabled. Only declare modalities your endpoint accepts in both prompts and tool outputs. To inspect a file, copy it directly into `$AGENT_MEDIA` during a Bash call. This directory is separate from `$AGENT_SCRATCH` and is removed after the call. Invalid prompt attachments are rejected; invalid files from Bash produce inline errors alongside any valid files. Render document pages to images or extract text first.

| Modality | Formats | Validation |
| --- | --- | --- |
| `image` | PNG, JPEG, GIF, WebP | Decode in the declared format with a 128 MiB allocation budget. |
| `audio` | WAV, MP3 | File signature and size. |
| `video` | MP4, WebM | File signature and size. Requires client and provider support for this extension (`input_video` with `video_url`). |

## ACP exchange

Stdin and stdout carry newline-delimited JSON-RPC 2.0. The server targets the ACP v2 preview in `agent-client-protocol-schema` 1.26.0. Send these lines in order, substituting an existing directory and the returned session ID:

```jsonl
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"example","version":"1"},"capabilities":{"session":{"rewind":{}}}}}
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/absolute/workspace"}}
{"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"SESSION_ID","configId":"effort","type":"id","value":"high"}}
{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"SESSION_ID","idempotencyKey":"submission-1","prompt":[{"type":"text","text":"Summarize this workspace."}]}}
```

Keep stdin open. A prompt returns a `messageId` without waiting for generation. Retry with the same `idempotencyKey` to avoid duplicate submissions. Consume `session/update` notifications through the idle `state_update`. Message chunks append; final snapshots replace content for the same ID. Terminal output is base64 encoded.

- **Cancel:** `session/cancel` is a notification that cancels the foreground turn, not previously accepted prompts. `terminal/cancel` and `tool_call/cancel` are requests that stop just the matching command and let the model continue.
- **Switch:** One session is active at a time. Open, fork, rewind, or set `model` and `effort` while idle. `session/close` cancels the current turn. Queued prompts run in order on resume.
- **Resume:** Send `session/resume` with `sessionId` and `cwd`. Add `"replayFrom":{"type":"start"}` for full replay through `replay_complete`; omit for no replay. Either way, a `state_update` reports the current state before the response.
- **Branch:** Advertise `capabilities.session.cursors: {}` for a `cursor_update` anchored before each user message, or `rewind: {}` as above for both operations. Pass `cursorId` to `session/fork` or `session/rewind`. Without a cursor, fork copies through the end.
- **Manage:** `session/list`, `session/set_title` and `session/delete` work on stored sessions. Delete removes the ledger and scratch, not shared media or spill logs.

If a queued prompt cannot start, the server sends a `notice` and keeps the queue in order. Restore the missing attachment and resume, or select a configured model if the saved one is unavailable.

## Bash and compaction

`bash(command, timeout_sec?, max_inline_bytes?, compact_after?)` runs a fresh `bash -c` in the session working directory with stdin from `/dev/null`. Calls in a batch run in order. Use `$AGENT_SCRATCH` for persistent scripts and `$AGENT_SESSION` to read the JSONL transcript.

- **Timeout:** 120 seconds by default; positive fractions are allowed. Timeout and cancellation terminate the process group and preserve partial output. Background jobs can survive normal Bash exit. Redirect their output, save their PIDs and clean them up. Use `wait` for work that must finish within a call.
- **Output:** The model and terminal receive combined stdout and stderr at completion. Above `max_inline_bytes` (default 32 KiB), they see the head, tail, byte counts and a private log path. Logs contain at most the first 32 MiB of raw output. Both regular and compaction logs are marked partial after a timeout, cancellation, incomplete pipe read or log truncation. `0` suppresses the preview, not diagnostics or the log path. Displayed text escapes NUL and replaces invalid UTF-8.
- **Steps:** One prompt is a step. Each model response, including all its tool results, is another. The harness sends the meter as a separate `user` message after every step, including the final response. The model sees that final meter on the next request. The meter shows the last completed step and the last provider-reported `usage.input_tokens` against the current model's window. It starts at `[step=1 | last_ctx=0/200000 (0%)]` for a 200K window. Neither the response nor later tool results are added to the count. ACP `usage_update` reports only measured counts.
- **Compaction:** The instructions encourage compaction at natural task boundaries and require it before continuing work when `last_ctx` is 80% or higher. The harness does not enforce this threshold. The model is told to ignore the meter on a handoff because it still shows the pre-compaction reading, e.g. `[step=48 | last_ctx=176200/200000 (88%)]`. The next reported input count shows the effect of compaction. There is no automatic summary or repeated threshold warning.

To compact, print a handoff and name the last completed active step to **keep**. For example, after a prompt at step 1 and an exploratory batch at step 2:

```json
{"command":"cat \"$AGENT_SCRATCH/handoff.txt\"","compact_after":1,"max_inline_bytes":65536}
```

This retains the prompt and replaces the exploration with combined output and any media. Use `2` to retain the batch as well, or `0` to replace all active history, including the request. Invalid boundaries are rejected before Bash runs. The command must exit 0, its complete output must fit the inline budget, and the new context must leave at least 10% estimated headroom. Only this check uses a local estimate; it makes no extra API calls. Success skips the rest of the batch.

On failure, history is preserved. The tool reports the reason without inlining any command output or media. If the command produced output, the harness also tries to save the raw combined stdout and stderr to a private log (first 32 MiB) and returns its path. You can inspect or edit the log before retrying, or use `cat` with a larger inline budget to retry a complete handoff without regenerating it.

## MCP from Bash

Supply `mcpServers` on each new, resumed or forked session. Examples for stdio (absolute executable path) and Streamable HTTP:

```json
{
  "cwd": "/absolute/workspace",
  "mcpServers": [
    {"type":"stdio", "name":"docs", "command":"/opt/bin/docs-server", "args":["--stdio"], "env":[]},
    {"type":"http", "name":"search", "url":"https://example.org/mcp", "headers":[]}
  ]
}
```

All servers supplied by the client are available to the session. When at least one is configured, Bash receives `AGENT_MCP_SOCKET` and an `mcp` command on `PATH` (equivalent to `bash-harness mcp`):

```sh
mcp list
mcp tools docs
mcp describe docs lookup
mcp call docs lookup '{"topic":"installation"}'
mcp call --full docs lookup '{"topic":"installation"}'
printf '%s' '{"query":"example"}' | mcp call search find -
```

`list` does not connect. Other commands connect on first use and reuse the connection within the session. Stdio servers run in the session directory with the inherited environment minus `OPENAI_API_KEY` and `AGENT_MCP_SOCKET`, plus client overrides.

`mcp call [--full] SERVER TOOL [JSON|-]` takes a JSON object (default `{}`, `-` reads stdin). It prints `structuredContent` when non-null, otherwise the `content` array of blocks. Use `--full` to print the complete MCP result instead. Tool errors (`isError: true`) follow the same output rules on stdout and exit 1. Connection and protocol errors go to stderr and exit 2.

## Development

See [Design](DESIGN.md) for the turn loop, storage and recovery invariants. Tests use real Bash processes, disposable state directories and local mock endpoints. No provider credentials are needed.

```sh
cargo fmt --all -- --check
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
```

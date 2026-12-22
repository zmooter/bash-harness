# bash-harness

A Linux ACP v2 server for the OpenAI Responses API. The model has one tool: `bash(command, timeout_sec?)`. See [the design](DESIGN.md) for the protocol and storage model.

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
| `OPENAI_MODEL` | `gpt-5` | Single model, with text and image inputs. |
| `AGENT_CONTEXT_WINDOW` | `400000` | Context size for the single model. Set this to match the endpoint. |
| `AGENT_MODELS` | unset | JSON model list overriding the two single-model settings; first is the default. |
| `AGENT_EFFORT` | `medium` if supported, else first effort | Initial reasoning effort for the first model. |
| `AGENT_INLINE_BYTES` | `32768` | Per-command combined output preview size. Full overflow is saved under `spills/`. |
| `AGENT_MEDIA_BYTES` | `20971520` | Maximum decoded size per attachment. |
| `AGENT_MCP_ALLOW` | unset (all) | Comma-separated exact MCP server names. An empty value disables all servers. |

Example model list for a compatible endpoint:

```sh
export AGENT_MODELS='[{"id":"vision","context_window":128000,"modalities":["image"]},{"id":"text","context_window":64000,"efforts":["high","none"]}]'
```

Each model can specify a nonempty `efforts` list (default: `low`, `medium`, `high`). Switching models keeps the current effort if supported, otherwise it selects `medium` or the first listed effort.

Text is always enabled. Only declare media supported by the endpoint for both prompt input and function outputs. Images use PNG, JPEG, GIF or WebP. Optional `audio` uses WAV or MP3 (`input_audio`), and `video` uses MP4 or WebM (`input_video` with `video_url`). Video is an extension to the ACP v2 preview and requires a compatible client and provider. Media is checked by type, file signature and size, not fully decoded by the harness. Documents are not media blocks.

HTTPS uses the operating system's trusted roots. Use separate `AGENT_STATE_DIR` values to keep sessions and media isolated across endpoints.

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

`list` does not connect. The first `tools`, `describe` or `call` initializes that server. Connections persist across Bash commands until the session closes or switches. Definitions and live connections are not stored in the ledger: supply them again on resume or fork. The harness adds only a CLI discovery hint, not server instructions or schemas. Client prompt text passes through unchanged.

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

Context telemetry uses provider usage when available and estimates newly appended items and media. A warning appears at 85% utilization. Compaction requires a successful command and at least 10% estimated headroom after reseeding. No hidden summarizer runs.

## Validate

```sh
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
```

Integration tests launch the actual server and use a local mock SSE endpoint, disposable state directories and real Bash processes. No provider credentials are needed.

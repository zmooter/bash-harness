# bash-harness

A Linux [ACP v2](https://agentclientprotocol.com/) server for the OpenAI Responses API. The model gets one tool, `bash`, and decides when to compact its context. An ACP client drives the session over stdio. There is no REPL.

**Run only with trusted clients and projects.** Bash inherits the server user's environment (including credentials), filesystem and network access. Clients can supply MCP executables and URLs. The harness has no sandbox or permission prompts. For isolation, run the whole server in a VM or container. Rewind changes the transcript, not workspace files.

## Run

Build with stable Rust and put Bash on `PATH`. Session history uses Linux `memfd_create` and `/proc/self/fd`:

```sh
cargo build --release --locked
```

Configure your ACP client to launch the absolute path to `target/release/bash-harness`. In the client's environment, set `OPENAI_API_KEY` if needed and `AGENT_MODELS` to match your endpoint. Replace the example IDs and limits with real ones:

```sh
export AGENT_MODELS='[
  {"id":"vision","context_window":128000,"max_output_tokens":16384,"modalities":["image"],"default_effort":"medium"},
  {"id":"text","context_window":64000,"efforts":["high","none"]}
]'
```

- `AGENT_MODELS` must be a nonempty JSON array. Each model needs a unique `id` and a positive `context_window` in tokens. New sessions start with the first model.
- `efforts` defaults to `["low","medium","high"]`. `default_effort` selects an entry without changing the display order; it defaults to the first. Choosing a model before the first prompt keeps the current effort if supported, otherwise uses the new model’s default.
- `max_output_tokens` limits **one response, including reasoning**. Omit it to use the endpoint default. If a turn ends with `max_tokens` before an answer or tool call, check this limit.
- Text is always enabled. List only [modalities](#media) supported in both prompts and tool outputs.

| Other environment variables | Default | Purpose |
| --- | --- | --- |
| `OPENAI_BASE_URL` | `https://api.openai.com/v1` | API root. The harness appends `/responses` or, for a bare origin, `/v1/responses`. |
| `OPENAI_API_KEY` | unset | Optional bearer token. |
| `AGENT_STATE_DIR` | `$HOME/.local/state/bash-harness` | Sessions, scratch, shared media and output logs. Use separate directories for unrelated endpoints. |
| `AGENT_PROJECT_INSTRUCTIONS` | `1` | Set to `0` to disable project guidance, not global guidance. |
| `AGENT_MEDIA_BYTES` | `20971520` | Maximum decoded size per attachment in bytes. |
| `AGENT_MAX_RETRIES` | `2` | Retries per Responses API request, excluding the first attempt. `0` disables retries. |
| `AGENT_RETRY_INITIAL_DELAY_MS` | `500` | Initial backoff in milliseconds, before jitter. |
| `AGENT_RETRY_MAX_DELAY_MS` | `60000` | Maximum backoff and longest accepted `Retry-After` wait in milliseconds. |

**Request retries:** The harness retries transport failures, early disconnects and HTTP 408, 409, 429 or 5xx. Each wait is randomized between 50% and 100% of the current backoff, which doubles until capped. With the defaults, the two waits are 250–500 ms and 500–1,000 ms. A provider's `Retry-After` (seconds or HTTP date) overrides the wait. If it exceeds the configured maximum, the turn fails instead. The client gets an ACP `notice` before each retry. `session/cancel` interrupts the wait.

The harness reads these settings at startup, not from the session transcript. Use nonnegative integers for retry counts and positive integers for delays. The initial delay must not exceed the maximum.

Retries reuse the same request body and never rerun Bash commands. Once a text, refusal or reasoning chunk reaches the client, the harness reports a disconnect instead of retrying. A provider may still bill for an attempt that disconnected before returning output.

## ACP exchange

Stdin and stdout carry newline-delimited JSON-RPC 2.0 using the ACP v2 preview in `agent-client-protocol-schema` 1.26.0. Send these lines in order, substituting an existing directory and the returned session ID:

```jsonl
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"example","version":"1"},"capabilities":{"session":{"rewind":{}}}}}
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/absolute/workspace"}}
{"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"SESSION_ID","configId":"effort","type":"id","value":"high"}}
{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"SESSION_ID","idempotencyKey":"submission-1","prompt":[{"type":"text","text":"Summarize this workspace."}]}}
```

Keep stdin open. A prompt returns a `messageId` without waiting for generation. Retry with the same `idempotencyKey` to avoid duplicate submissions. Read `session/update` notifications through the idle `state_update`. Chunks append; final snapshots replace content for the same ID. Terminal output is base64 encoded.

One session is active at a time. While a turn runs, further prompts queue on disk in order. Open, fork or rewind while idle.

**Choose `model` and `effort` before the first prompt.** The first accepted prompt locks both to avoid replaying opaque reasoning with a different configuration. The client receives a `config_option_update` with just the selected values. Reasserting them is a no-op. Cancellation, compaction (even `compact_after: 0`), resume and forks with retained history do not unlock them. To choose again, start a new session or fork/rewind before the first prompt if its cursor is still active.

| Operation | Behavior |
| --- | --- |
| `session/cancel` | Notification. Stop the foreground turn and proceed to the next queued prompt. |
| `tool_call/cancel`, `terminal/cancel` | Requests. Stop only the matching command and let the model continue. |
| `session/close` | Cancel the turn and leave queued prompts for resume. |
| `session/resume` | Send `sessionId` and `cwd`. Include `"replayFrom":{"type":"start"}` for full history through `replay_complete`; omit for no replay. A `state_update` precedes the response. |
| `session/fork`, `session/rewind` | Pass `cursorId` to branch or rewind to just before a user message. Fork without a cursor copies through the end. Forks get fresh scratch and no queue, and can specify a different `cwd`. |
| `session/list`, `session/set_title`, `session/delete` | Manage stored sessions. Delete removes the ledger and scratch, not shared media or spill logs. |

Advertise `capabilities.session.cursors: {}` for `cursor_update` notifications with forkable positions, or `rewind: {}` as above for both operations. Compaction expires cursors in the replaced history.

**Rewind is an in-place fork.** It permanently removes the selected user message and all later turns from the session transcript. Step and turn numbers resume from the retained prefix. Rewinding to the first prompt starts again at step 1 with the original guidance. The session ID, title, model, effort, scratch directory and workspace are unchanged. Rewind requires an empty prompt queue. Use fork instead to keep both histories.

The first prompt also fixes the context window and supported input types. A larger window or additional input types on restart apply to new conversations, not existing ones. `max_output_tokens` remains adjustable at startup. If the saved model or effort is unavailable or its capabilities have shrunk, you can still replay the conversation. Generation fails rather than switching settings. A `notice` explains a paused queue. Restore the configuration or missing attachment and resume; queued prompts stay in order.

### Session guidance

`session/new` snapshots global `$XDG_CONFIG_HOME/bash-harness/AGENTS.md` (default `~/.config/bash-harness/AGENTS.md`), then `AGENTS.md` directly in the working directory. Project guidance takes precedence. There is no Git, parent-directory or skills discovery. Reference additional files for the model to read through Bash.

Missing files are skipped. Files must be regular UTF-8 files totaling at most 64 KiB. Project symlinks must resolve inside the working directory. Resume and fork reuse the snapshot, even if a fork changes directories. Start a new session to pick up edits.

Guidance appears only in the model's copy of step 1's user message, before the prompt. It is not a system instruction or part of ACP replay. `compact_after: 0` drops it with the first prompt; include any still-relevant rules in the handoff.

## Bash

`bash(command, timeout_sec?, max_inline_bytes?, compact_after?)` runs a fresh `bash -c` in the session directory with stdin from `/dev/null`. Calls in a batch run in order.

| Bash variable | Lifetime and use |
| --- | --- |
| `$AGENT_SESSION` | Read-only, in-memory JSONL history. One line per step before the current batch, including compacted steps. |
| `$AGENT_SCRATCH` | Session directory for persistent scripts and temporary files. |
| `$AGENT_MEDIA` | Per-call directory. Copy files here for the model to inspect. Removed after the call. |
| `$AGENT_MCP_SOCKET` | Set when the client supplies [MCP servers](#mcp-from-bash). |

**Timeout:** 120 seconds by default; positive fractions are allowed. Timeout and cancellation terminate the process group and preserve partial output. Background jobs can survive normal exit. Redirect their output, save their PIDs and clean them up. Use `wait` for work that must finish within a call.

**Output:** The model and terminal receive combined stdout and stderr at completion. Above `max_inline_bytes` (default 32 KiB), they see the head, tail, byte counts and a private log path. A failed log write is reported without stopping the command. `0` hides the preview, not diagnostics or the path. Displayed text escapes NUL and replaces invalid UTF-8. Logs contain at most the first 32 MiB of raw bytes and are marked partial after timeout, cancellation, incomplete pipe reads or log truncation.

### Reading history

`$AGENT_SESSION` is an inherited file descriptor path, not the on-disk ledger. Read it directly inside the call. Do not resolve it with `realpath` or pass the path alone to a process that closes inherited descriptors (such as Python `subprocess` by default). Line N is step N. For example:

```sh
sed -n '42p' "$AGENT_SESSION"
jq -r 'select(.role == "user") | .text' "$AGENT_SESSION"
jq -r '.calls[]? | .command' "$AGENT_SESSION"
```

```jsonl
{"step":1,"turn":1,"role":"user","text":"Check the tests."}
{"step":2,"turn":1,"role":"assistant","calls":[{"command":"cargo test","status":"completed","exit":0,"seconds":1.2,"output":"ok\n"}]}
{"step":3,"turn":1,"role":"assistant","text":"The tests passed.","stop_reason":"end_turn"}
```

`text`, visible `reasoning` summaries, `media` paths and `calls` are optional. Calls include inline output and a `spill_path` when available. A successful compaction puts its summary in `handoff` alongside `compact_after`, not in a second user message. The last step of a finished turn carries `stop_reason`. No queued prompts, encrypted reasoning, meters or current-batch results appear here.

An `interrupted: true` step was dropped from replay and model input during crash recovery. A call with `status: "unknown"` has no recorded result and **may have run**. Check the workspace before repeating it. This differs from `skipped` (not run) and `cancelled` (interrupted by cancellation).

### Media

Put files directly in `$AGENT_MEDIA`, not in subdirectories. Invalid Bash attachments produce inline errors alongside valid files. Invalid prompt attachments reject the prompt. Render document pages to images or extract text first.

| Modality | Formats | Validation |
| --- | --- | --- |
| `image` | PNG, JPEG, GIF, WebP | Decode in the declared format with a 128 MiB allocation budget. |
| `audio` | WAV, MP3 | File signature and size. |
| `video` | MP4, WebM | File signature and size. Requires client and provider support for `input_video` with `video_url`. |

### Context and compaction

A user prompt is one step. A model response with all its tool results is another. After each step the model receives a separate `user` message, for example `[step=1 | last_ctx=0/200000 (0%)]`. The final response's meter appears on the next request. `last_ctx` is the latest reported `usage.input_tokens`, not an estimate: it excludes that response and subsequent tool results. ACP `usage_update` also reports only measured counts.

The model is instructed to compact at natural boundaries and before continuing at 80% or higher. The harness does not enforce that threshold or summarize automatically. A handoff still shows the **pre-compaction** measurement; the next reported count reflects the cut.

To compact, print a handoff and name the last completed active step to **keep**. After a prompt at step 1 and an exploratory batch at step 2:

```json
{"command":"cat \"$AGENT_SCRATCH/handoff.txt\"","compact_after":1,"max_inline_bytes":65536}
```

This keeps the prompt and replaces the exploration with combined output and any media. Use `2` to keep the batch as well, or `0` to replace all active history, including the request. Invalid boundaries are rejected before Bash runs.

- **Success** requires exit 0, complete output within the inline budget and at least 10% estimated context headroom. The check is local. Success skips remaining calls in the batch.
- **Failure** preserves history and reports the reason without previewing output or media. If there was output, the tool tries to save a private raw log with the same 32 MiB cap. Inspect or edit the log, or `cat` a complete log with a larger inline budget to retry.

## MCP from Bash

Supply `mcpServers` on each new, resumed or forked session. All supplied servers are available. Example with stdio (absolute executable path) and Streamable HTTP:

```json
{
  "cwd": "/absolute/workspace",
  "mcpServers": [
    {"type":"stdio", "name":"docs", "command":"/opt/bin/docs-server", "args":["--stdio"], "env":[]},
    {"type":"http", "name":"search", "url":"https://example.org/mcp", "headers":[]}
  ]
}
```

With at least one server configured, Bash gets `mcp` on `PATH` (equivalent to `bash-harness mcp`):

```sh
mcp list
mcp tools docs
mcp describe docs lookup
mcp call docs lookup '{"topic":"installation"}'
mcp call --full docs lookup '{"topic":"installation"}'
printf '%s' '{"query":"example"}' | mcp call search find -
```

`list` does not connect. Other commands connect on first use and reuse the connection within the session. Stdio servers run in the session directory with the inherited environment minus `OPENAI_API_KEY` and `AGENT_MCP_SOCKET`, plus client overrides.

`mcp call [--full] SERVER TOOL [JSON|-]` accepts an object (default `{}`, `-` reads stdin). It prints non-null `structuredContent`, otherwise the `content` array. Use `--full` for the complete result. Tool errors (`isError: true`) follow the same stdout rules and exit 1. CLI, connection and protocol errors go to stderr and exit 2.

## Development

See [Design](DESIGN.md) for the turn loop, storage and recovery invariants. Tests use real Bash processes, disposable state directories and local mock endpoints. No provider credentials are needed.

```sh
cargo fmt --all -- --check
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
```

# bash-harness

A Linux [ACP v2](https://agentclientprotocol.com/) server for the OpenAI Responses API. Your ACP client drives the session over stdio. The model has one tool, `bash`, and decides when to compact its context.

[Run](#run) · [ACP exchange](#acp-exchange) · [Bash](#bash) · [Context and compaction](#context-and-compaction) · [Design](DESIGN.md)

**Use only with trusted clients and projects.** Bash inherits the server user's environment (including credentials), filesystem and network access. There is no sandbox or permission prompt. For isolation, run the whole server in a VM or container.

## Run

Build with stable Rust. You need Bash on `PATH` and Linux 6.9+ with process-group pidfd signaling, `memfd_create` and `/proc/self/fd`.

```sh
cargo build --release --locked
```

Set your ACP client's launch command to the absolute path to `target/release/bash-harness`. Set `OPENAI_API_KEY` in the launch environment if the endpoint requires a bearer token. The binary speaks JSON-RPC, not an interactive shell.

### Configuration

Create `~/.config/bash-harness/config.json`. Replace these example models and limits with your provider's values:

```json
{
  "models": [
    {"id":"vision","context_window":128000,"max_output_tokens":16384,"modalities":["image"],"default_effort":"medium"},
    {"id":"text","context_window":64000,"efforts":["high","none"]}
  ]
}
```

The server reads **one file at startup**: `AGENT_CONFIG` (must be absolute), otherwise `$XDG_CONFIG_HOME/bash-harness/config.json` if `XDG_CONFIG_HOME` is absolute, otherwise the path above. It never searches the project. Missing files, invalid settings and unknown fields stop startup. Restart to apply changes.

- `models` is required and must be a nonempty array. Each model needs a unique `id` and a positive `context_window` in tokens. The first model is the default.
- `efforts` defaults to `["low","medium","high"]`. `default_effort` selects an entry without reordering the list and defaults to the first. Switching models keeps the current effort if supported.
- `max_output_tokens` limits **one response, including reasoning**. Omit it for the endpoint default. Check this limit if a turn ends with `max_tokens` before an answer or tool call.
- Text is always enabled. List only [modalities](#media) supported in both prompts and tool outputs.

| Optional top-level field | Default | Purpose |
| --- | --- | --- |
| `base_url` | `https://api.openai.com/v1` | API root. The harness appends `/responses`, or `/v1/responses` for a bare origin. |
| `state_dir` | `$HOME/.local/state/bash-harness` | Absolute path for sessions, scratch, shared media and spill logs. Use separate directories for unrelated endpoints. |
| `project_instructions` | `true` | Set to `false` to disable project guidance, not global guidance. |
| `request_timeout_sec` | `600` | Time limit for each Responses API attempt, in positive whole seconds. |
| `read_timeout_sec` | `90` | Maximum wait for response headers or the next body read, in whole seconds. `0` disables this timeout. |
| `max_retries` | `10` | Retries per Responses request, in addition to the first attempt. `0` disables retries. |

### Timeouts and retries

Each attempt has two timers. The request deadline covers connection, upload and the entire response. The read timeout resets on incoming data, including SSE heartbeats. Raise or disable it if the provider goes quiet during reasoning. Neither timer includes Bash or retry delays.

Timeouts, disconnects and HTTP 408, 409, 429 or 5xx can trigger retries even after streaming starts. The harness retracts provisional output and resends the same request body. It never reruns Bash. A provider may still bill for a disconnected attempt.

Retries start at 1 second. The ceiling doubles to 60 seconds, with a random delay between half the ceiling and the ceiling (minimum 1 second). `Retry-After` in seconds or HTTP date overrides this delay. A wait above 60 seconds ends the turn rather than retrying early. Each retry sends a `notice`; `session/cancel` interrupts the wait.

## ACP exchange

Stdin and stdout carry newline-delimited JSON-RPC 2.0 using the ACP v2 preview in `agent-client-protocol-schema` 1.26.1. Send these lines in order, substituting an existing directory and the returned session ID:

```jsonl
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"example","version":"1"},"capabilities":{"session":{"rewind":{}}}}}
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/absolute/workspace"}}
{"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"SESSION_ID","configId":"effort","type":"id","value":"high"}}
{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"SESSION_ID","idempotencyKey":"submission-1","prompt":[{"type":"text","text":"Summarize this workspace."}]}}
```

Keep stdin open. Use strings or integers from `-9007199254740991` through `9007199254740991` as request IDs. Give each outstanding request its own ID. The harness negotiates v2 for clients requesting version 2 or higher; v1 alone is unsupported.

A prompt returns a `messageId` when inserted into the conversation, **not** when queued or when generation finishes. Keep reading `session/update` notifications and matching replies by ID while prompts are pending. On generation failure, the idle `state_update` carries `stopReason: "error"` and an `error` object.

Retry a submission with the same `idempotencyKey` and a fresh request ID. While held, all retries share its eventual outcome. Inserted keys are scoped to the session and survive restart as long as the message is retained. Rewinding removes the message, but retries still return its original ID until close or disconnect. Use a **new key** for an edit. Forks do not inherit submission keys.

No native MCP transports are advertised. Omit `mcpServers` or send `[]`. One deliberate exception: T3 Code sends a stdio list containing `t3-code` even without an advertised transport. When the bridge command matches `T3_ACP_MCP_NODE` in the launch environment, the harness ignores that list, never launches its entries, and leaves T3's separately supplied Bash bridge available.

### Rendering updates

| Preview | How to apply it | Final snapshot |
| --- | --- | --- |
| `agent_message_chunk`, `agent_thought_chunk` | Append by `messageId`. | `agent_message` or `agent_thought` replaces all chunks. Consecutive reasoning items form one thought, with blank lines between summaries. |
| `tool_call_update` | Replace `rawInput` by `toolCallId`. While `pending` it may be a partial JSON **string**. | Complete arguments replace the string. Only a saved response can start a command. `rawOutput` includes `output` and, when available, `exitCode`. |
| `terminal_output_chunk` | Base64-decode and append bytes by `terminalId`. | Decode `terminal_update.output.data` and **replace** the preview. |

On cancellation, failure or retry, empty snapshots clear provisional messages and abandoned tools become `cancelled`. Tool and terminal IDs are local to the harness, not provider call IDs. Use the terminal reference in the tool's `content` to associate them. Replay sends replacement snapshots, including current partial output if a turn is running.

### Session operations

One connection can have multiple active sessions. Each runs one foreground turn at a time and holds further prompts on disk in order. Closing stdin stops current work but leaves held prompts for resume. Explicit cancellation or close drops them instead.

| Method | Behavior |
| --- | --- |
| `session/cancel` | Notification. Stop the foreground turn and drop earlier held prompts (`-32800` for each request). Later submissions are unaffected. |
| `tool_call/cancel`, `terminal/cancel` | Requests. Stop just the matching command and let the model continue. |
| `session/close` | Cancel the turn, discard held prompts, stop session process groups and release the session. |
| `session/resume` | Send `sessionId` and the saved `cwd`. Include `"replayFrom":{"type":"start"}` for full history through `replay_complete`; omit for no replay. Resuming an active session does not restart or interrupt its turn. After replay, expect any recovery notices, the current title (if set), context usage and `state_update` before the response. |
| `session/fork` | Send `sessionId` and `cwd` (which may differ). Copy through the end or up to a `cursorId`, keeping the current settings, with fresh scratch and no queue. A running source requires a cursor and stays active. |
| `session/rewind` | Cancel foreground and held work, stop session process groups and permanently cut the transcript at `cursorId`. Keep the session ID, title, settings, cwd and scratch. **Workspace files are not rolled back.** |
| `session/list`, `session/set_title`, `session/delete` | Manage saved sessions. Delete removes the ledger and scratch, not shared media or spill logs. |

A cursor points **before** a user message. Forkable `cursor_update` positions require no client capability. Advertise `capabilities.session.rewind: {}` as above to enable rewind too. Compaction expires cursors in replaced history.

### Changing model or effort

Use `session/set_config_option` at any time. A change updates the selected options immediately and applies to the next turn, including held prompts. The current turn finishes with its original model and effort. Reasserting the current value is a no-op. A real change keeps the conversation, tool results, handoffs and guidance, with two differences:

- Earlier reasoning stays in ACP replay but is never sent to the provider again, even if you switch back. Pre-switch assistant messages and function calls are replayed as fresh Responses inputs without provider output IDs (keeping visible text, refusals, `phase` and `call_id`), system instructions update with the new model and effort, and a standalone notice is inserted at the switch boundary while pre-switch history remains active. `last_ctx` resets until the next measurement. A smaller window does not shorten the conversation automatically.
- Unsupported saved attachments in prompts, the queue, results and handoffs become text for the model, e.g. `[image/png, 12345 bytes: /path/to/file.png] (media omitted: unsupported by current model)`. Bash can still use the path. ACP keeps the originals, and switching back restores attachments still in context.

The window and input types are saved at the first prompt and on each switch. Restarting with a larger catalog entry does not expand them. `max_output_tokens` remains adjustable. If the saved selection is unavailable, replay still works but generation fails rather than silently switching models.

**Paused queue?** If a request cannot be prepared, a `notice` explains why. Restore the missing configuration or attachment and resume, change the selection to retry, or fork to continue without the queue.

### Session guidance

`session/new` snapshots global `$XDG_CONFIG_HOME/bash-harness/AGENTS.md` (default `~/.config/bash-harness/AGENTS.md`), then `AGENTS.md` directly in the working directory. Project guidance takes precedence. There is no parent-directory search. `AGENT_CONFIG` does not relocate global guidance.

Missing files are skipped. Files must be regular UTF-8 files totaling at most 64 KiB. Project symlinks must resolve inside the working directory. Resume, rewind and fork reuse the snapshot, even if a fork changes directories.

Guidance appears before the user's prompt in step 1 of model input and `$AGENT_SESSION`. It is not a system instruction or part of ACP replay. `compact_after: 0` drops it from active model input with the first prompt; include any still-relevant rules in the handoff.

## Bash

`bash(command, timeout_sec?, max_inline_bytes?, compact_after?)` runs a fresh `bash -c` in the session directory with stdin from `/dev/null`. Calls in a batch run in order.

| Bash variable | Lifetime and use |
| --- | --- |
| `$AGENT_SESSION` | Read-only, in-memory JSONL history. One line per step before the current batch, including compacted steps. |
| `$AGENT_SCRATCH` | Session directory for persistent scripts and temporary files. |
| `$AGENT_MEDIA` | Per-call directory. Copy files here for the model to inspect. Removed after the call. |

**Timeout:** 120 seconds by default; positive fractions are allowed. Timeout and cancellation terminate the process group and preserve partial output. Background jobs can survive normal Bash exit. Redirect their output, save their PIDs and clean them up. Close, delete, rewind and harness shutdown kill remaining processes in the session's Bash process groups. This is not containment: processes that leave the group (for example via `setsid`) can escape cleanup. Use `wait` for work that must finish within a call.

**Output:** `max_inline_bytes` limits combined stdout and stderr in raw bytes (default 32 KiB, maximum 32 MiB). Higher values are rejected before Bash runs. The terminal can preview a prefix within this budget, in batches of up to 32 KiB about every 100 ms. Short commands may finish before the first batch. `0` hides the preview, not diagnostics or the log path. Compaction calls never stream provisional output.

For ordinary calls, the model and terminal see the same command output and exit annotation. Above the budget they see the head, tail, byte counts and a private log path. The final text escapes NUL and replaces invalid UTF-8. Logs contain at most the first 32 MiB of raw bytes and are marked partial after timeout, cancellation, incomplete pipe reads or log truncation. A failed log write is reported without stopping the command.

### Reading history

Read `$AGENT_SESSION` directly inside the call. **Line N is step N.** The path names an inherited read-only file descriptor, not the on-disk ledger. Do not resolve it with `realpath` or pass just the path to a process that closes inherited descriptors (like Python `subprocess` by default).

```sh
sed -n '42p' "$AGENT_SESSION"
jq -r 'select(.role == "user") | .text' "$AGENT_SESSION"
jq -r '.calls[]? | .command' "$AGENT_SESSION"
```

```jsonl
{"step":1,"turn":1,"role":"user","text":"Check the tests."}
{"step":2,"turn":1,"role":"assistant","input_tokens":1250,"calls":[{"command":"cargo test","status":"completed","exit":0,"seconds":1.2,"output":"ok\n"}]}
{"step":3,"turn":1,"role":"assistant","input_tokens":1380,"text":"The tests passed.","stop_reason":"end_turn"}
```

Each command starts at offset zero. Background readers can see later appends and should ignore a partial last line. The file is not sealed; do not modify it.

On assistant steps, `input_tokens` measures the entire input **before** that response, excluding the response and its tool results. If the provider omits the count, the field is absent rather than carried forward from an earlier step.

`text`, `media` paths and `calls` are optional. Calls include inline `output`, separate harness `diagnostics` when present, and a `spill_path` when available. A successful compaction puts its summary in `handoff` alongside `compact_after`, not in a second user message. The last step of a finished turn carries `stop_reason`. No queued prompts, reasoning (including summaries), meters or current-batch results appear here.

An `interrupted: true` step was dropped from replay and model input during crash recovery. A call with `status: "unknown"` has no recorded result and **may have run**. Check the workspace before repeating it. This differs from `skipped` (not run) and `cancelled` (interrupted by cancellation).

### Media

Put files directly in `$AGENT_MEDIA`, not in subdirectories. Each attachment is limited to 20 MiB of decoded bytes. Invalid Bash attachments produce inline errors alongside valid files. New attachments must still match the selected model’s input types. Invalid prompt attachments reject the prompt. Render document pages to images or extract text first.

| Modality | Formats | Validation |
| --- | --- | --- |
| `image` | PNG, JPEG, GIF, WebP | Decode in the declared format with a 128 MiB allocation budget. |
| `audio` | WAV, MP3 | File signature and size. |
| `video` | MP4, WebM | File signature and size. Requires the ACP extension below for prompts and provider support for `input_video` with `video_url`. |

Video is not a standard ACP v2 block. When configured, the harness advertises `"io.github.zmooter.bash-harness/video": {}` under `capabilities.session.prompt._meta`. Send `type: "_io.github.zmooter.bash-harness/video"` with `mimeType` and base64 `data`. Image and audio use their standard ACP types. The selected model must support the submitted modality.

## Context and compaction

A user prompt is one step. A model response with all its tool results is another. After each step the model receives a separate `user` message, for example `[step=1 | last_ctx=0/200000 (0%)]`. The final response's meter appears on the next request. `last_ctx` is the latest `usage.input_tokens` reported since the last settings change, not an estimate: it excludes that response and subsequent tool results. Past meters keep their original values. ACP `usage_update` reports the current window as `size` and clears `used` with `null` when no applicable measurement exists, including after a compaction until the provider reports a new count.

The model is instructed to compact at natural boundaries and before continuing at 80% or higher. The harness does not enforce that threshold or summarize automatically. A handoff still shows the **pre-compaction** measurement; the next reported count reflects the cut.

To compact, print a handoff and name the last completed active step to **keep**. For example, suppose step 1 was the user's request and step 2 was an exploratory batch. At step 3 the model can call `bash` with:

```json
{"command":"echo 'Tests pass except the parser case. Next: inspect src/parser.rs.'","compact_after":1}
```

The next request contains step 1 and the handoff from step 3 (combined output and any media). Step 2 remains in ACP replay and Bash history. Use `2` to keep it in context as well, or `0` to replace all active history, including the user request. Invalid boundaries are rejected before Bash runs.

- **Success** requires exit 0 and complete output within the inline budget. Success skips remaining calls in the batch.
- **Failure** preserves history and reports the reason without previewing output or media. A rejected handoff counts as a failed tool call even if Bash exited `0`; `exitCode` still reports the actual process exit. If there was output, the tool tries to save a private raw log with the same 32 MiB cap. Inspect or edit the log, or `cat` a complete log with a larger inline budget to retry.

## Development

See [Design](DESIGN.md) for the turn loop, storage and recovery invariants. Session storage is internal and can change between builds; use a separate `state_dir` when testing. Tests use real Bash processes, disposable state directories and local mock endpoints. No provider credentials are needed.

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

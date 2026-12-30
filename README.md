# bash-harness

A Linux [ACP v2](https://agentclientprotocol.com/) server for the OpenAI Responses API. An ACP client drives the session over stdio. The model has one tool, `bash`, and decides when to compact its context. There is no REPL.

**Use only with trusted clients and projects.** Bash inherits the server user's environment (including credentials), filesystem and network access. There is no sandbox or permission prompt. For isolation, run the whole server in a VM or container.

## Run

Build with stable Rust. You need Bash on `PATH` and Linux with `memfd_create` and `/proc/self/fd`.

```sh
cargo build --release --locked
```

Configure your ACP client to launch the absolute path to `target/release/bash-harness`. If the endpoint requires a bearer token, set `OPENAI_API_KEY` in the launch environment, not in the file.

### Configuration

Create `~/.config/bash-harness/config.json` (or `$XDG_CONFIG_HOME/bash-harness/config.json` when `XDG_CONFIG_HOME` is an absolute path). Replace the example IDs and limits with real ones:

```json
{
  "models": [
    {"id":"vision","context_window":128000,"max_output_tokens":16384,"modalities":["image"],"default_effort":"medium"},
    {"id":"text","context_window":64000,"efforts":["high","none"]}
  ]
}
```

To use another file, set `AGENT_CONFIG` to its **absolute path** in the ACP client's launch environment. The harness reads exactly one file at startup. It never searches the project for configuration. A missing file, invalid setting or unknown field (including inside a model) stops startup. Restart the harness to pick up changes.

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

The request deadline covers connection setup, upload, waiting for headers and reading the entire response. Incoming data, including SSE heartbeats, resets the read timeout but never extends the request deadline. Raise or disable the read timeout if your provider routinely goes quiet during reasoning. Each attempt gets fresh timers. Backoff and Bash commands do not count toward them.

Timeouts, disconnects and other transport failures are retryable even after the provider has streamed partial output. HTTP 408, 409, 429 and 5xx are also retryable. Retries discard the failed attempt’s output, reuse the same request body and never rerun Bash. A provider may still bill for a disconnected attempt.

The first retry waits 1 second. The backoff ceiling doubles up to 60 seconds. Each wait is randomized between half the current ceiling and the ceiling, with a 1-second minimum. A provider's `Retry-After` (seconds or HTTP date) overrides backoff, subject to the same minimum. A request to wait longer than 60 seconds fails the turn rather than retrying early. The client gets a `notice` before each retry. `session/cancel` interrupts the wait.

## ACP exchange

Stdin and stdout carry newline-delimited JSON-RPC 2.0 using the ACP v2 preview in `agent-client-protocol-schema` 1.26.1. Send these lines in order, substituting an existing directory and the returned session ID:

```jsonl
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"example","version":"1"},"capabilities":{"session":{"rewind":{}}}}}
{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/absolute/workspace"}}
{"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"SESSION_ID","configId":"effort","type":"id","value":"high"}}
{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"SESSION_ID","idempotencyKey":"submission-1","prompt":[{"type":"text","text":"Summarize this workspace."}]}}
```

Keep stdin open. A prompt returns a `messageId` without waiting for generation. Retry with the same `idempotencyKey` to avoid duplicate submissions. Read `session/update` notifications through the idle `state_update`.

Assistant text, refusals and reasoning stream as chunks. Append them by `messageId`; `agent_message` and `agent_thought` snapshots replace the accumulated content. Within each response, consecutive reasoning items appear as one thought with blank lines between summaries. An assistant message or tool call ends the group.

A `pending` tool call can show a partial JSON **string** in `rawInput` before the complete arguments replace it. Only a saved response can start a command. On cancellation, failure or retry, the harness clears provisional messages with empty snapshots and marks abandoned tools `cancelled`.

Append base64-decoded `terminal_output_chunk` bytes by `terminalId`. At command completion, `terminal_update.output.data` **replaces** the preview with the final base64-encoded result. Replay sends the snapshots without the provisional chunks.

### Session settings

Change `model` or `effort` with `session/set_config_option` while idle, including between turns. Reasserting the current value is harmless even during a turn. A switch keeps the conversation, tool results, handoffs and original guidance.

If the new model cannot accept a saved attachment, it receives a text placeholder instead, for example `[image/png, 12345 bytes: /path/to/file.png] (media omitted: unsupported by current model)`. The path lets the model work with the file through Bash. This applies to saved and queued prompts, tool results and handoffs. ACP replay keeps the original attachments. Switching back restores any that are still in active context.

After either setting changes, the harness stops sending earlier reasoning to the provider, even if you switch back. ACP replay still shows the earlier thoughts. The next prompt uses the selected model's context window and starts with `last_ctx=0` until a new measurement arrives. Switching to a smaller window does not automatically shorten the conversation.

The harness snapshots the window and input types at the first prompt and on each change. Restarting with a larger catalog entry does not silently expand a saved selection. `max_output_tokens` remains adjustable. If the saved selection is unavailable, replay still works but generation fails rather than silently switching models. If a queued request cannot be prepared, the queue pauses with a `notice`. Changing the model or effort retries the queue. You can also restore the configuration or missing attachment and resume, or fork to continue without the queue.

### Session operations

Only one session is active. While a turn runs, further prompts queue on disk in order. Open, fork or rewind while idle.

| Method | Behavior |
| --- | --- |
| `session/cancel` | Notification. Stop the foreground turn and start the next queued prompt. |
| `tool_call/cancel`, `terminal/cancel` | Requests. Stop just the matching command and let the model continue. |
| `session/close` | Cancel the turn and leave queued prompts for resume. |
| `session/resume` | Send `sessionId` and the saved `cwd`. Include `"replayFrom":{"type":"start"}` for full history through `replay_complete`; omit for no replay. Current title (if set) and context usage, then `state_update`, precede the response. |
| `session/fork` | Send `sessionId` and `cwd` (which may differ). Copy through the end or up to a `cursorId`, keeping the current settings, with fresh scratch and no queue. |
| `session/rewind` | Permanently cut the transcript at `cursorId`. Requires an empty queue. Keep the session ID, title, settings, cwd and scratch. **Workspace files are not rolled back.** |
| `session/list`, `session/set_title`, `session/delete` | Manage saved sessions. Delete removes the ledger and scratch, not shared media or spill logs. |

A cursor points **before** a user message. Advertise `capabilities.session.cursors: {}` for forkable `cursor_update` positions or `rewind: {}` as above for both operations. Compaction expires cursors in replaced history.

### Session guidance

`session/new` snapshots global `$XDG_CONFIG_HOME/bash-harness/AGENTS.md` (default `~/.config/bash-harness/AGENTS.md`), then `AGENTS.md` directly in the working directory. Project guidance takes precedence. There is no Git, parent-directory or skills discovery. Reference additional files for the model to read through Bash.

Missing files are skipped. Files must be regular UTF-8 files totaling at most 64 KiB. Project symlinks must resolve inside the working directory. Resume, rewind and fork reuse the snapshot, even if a fork changes directories.

Guidance appears only in the model's copy of step 1's user message, before the prompt. It is not a system instruction or part of ACP replay. `compact_after: 0` drops it with the first prompt; include any still-relevant rules in the handoff.

## Bash

`bash(command, timeout_sec?, max_inline_bytes?, compact_after?)` runs a fresh `bash -c` in the session directory with stdin from `/dev/null`. Calls in a batch run in order.

| Bash variable | Lifetime and use |
| --- | --- |
| `$AGENT_SESSION` | Read-only, in-memory JSONL history. One line per step before the current batch, including compacted steps. |
| `$AGENT_SCRATCH` | Session directory for persistent scripts and temporary files. |
| `$AGENT_MEDIA` | Per-call directory. Copy files here for the model to inspect. Removed after the call. |

**Timeout:** 120 seconds by default; positive fractions are allowed. Timeout and cancellation terminate the process group and preserve partial output. Background jobs can survive normal exit. Redirect their output, save their PIDs and clean them up. Use `wait` for work that must finish within a call.

**Output:** `max_inline_bytes` limits combined stdout and stderr in raw bytes (default 32 KiB, maximum 32 MiB). Higher values are rejected before Bash runs. The terminal can preview a prefix within this budget, in batches of up to 32 KiB about every 100 ms. Short commands may finish before the first batch. `0` hides the preview, not diagnostics or the log path. Compaction calls never stream provisional output.

At completion the model and terminal get the same rendered result. Above the budget they see the head, tail, byte counts and a private log path. The final text escapes NUL and replaces invalid UTF-8. Logs contain at most the first 32 MiB of raw bytes and are marked partial after timeout, cancellation, incomplete pipe reads or log truncation. A failed log write is reported without stopping the command.

### Reading history

`$AGENT_SESSION` is an inherited file descriptor path, not the on-disk ledger. Read it directly inside the call. Do not resolve it with `realpath` or pass the path alone to a process that closes inherited descriptors (such as Python `subprocess` by default). Line N is step N. Each command starts at offset zero. The harness appends completed steps before the next batch, so background readers can see later history and should ignore a partial final line. The file is not sealed; do not modify it. For example:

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

On assistant steps, `input_tokens` measures the entire input **before** that response, excluding the response and its tool results. If the provider omits the count, the field is absent rather than carried forward from an earlier step.

`text`, `media` paths and `calls` are optional. Calls include inline `output`, separate harness `diagnostics` when present, and a `spill_path` when available. A successful compaction puts its summary in `handoff` alongside `compact_after`, not in a second user message. The last step of a finished turn carries `stop_reason`. No queued prompts, reasoning (including summaries), meters or current-batch results appear here.

An `interrupted: true` step was dropped from replay and model input during crash recovery. A call with `status: "unknown"` has no recorded result and **may have run**. Check the workspace before repeating it. This differs from `skipped` (not run) and `cancelled` (interrupted by cancellation).

### Media

Put files directly in `$AGENT_MEDIA`, not in subdirectories. Each attachment is limited to 20 MiB of decoded bytes. Invalid Bash attachments produce inline errors alongside valid files. New attachments must still match the selected model’s input types. Invalid prompt attachments reject the prompt. Render document pages to images or extract text first.

| Modality | Formats | Validation |
| --- | --- | --- |
| `image` | PNG, JPEG, GIF, WebP | Decode in the declared format with a 128 MiB allocation budget. |
| `audio` | WAV, MP3 | File signature and size. |
| `video` | MP4, WebM | File signature and size. Requires client and provider support for `input_video` with `video_url`. |

### Context and compaction

A user prompt is one step. A model response with all its tool results is another. After each step the model receives a separate `user` message, for example `[step=1 | last_ctx=0/200000 (0%)]`. The final response's meter appears on the next request. `last_ctx` is the latest `usage.input_tokens` reported since the last settings change, not an estimate: it excludes that response and subsequent tool results. Past meters keep their original values. ACP `usage_update` reports the current window as `size` and clears `used` with `null` when no applicable measurement exists.

The model is instructed to compact at natural boundaries and before continuing at 80% or higher. The harness does not enforce that threshold or summarize automatically. A handoff still shows the **pre-compaction** measurement; the next reported count reflects the cut.

To compact, print a handoff and name the last completed active step to **keep**. After a prompt at step 1 and an exploratory batch at step 2:

```json
{"command":"cat \"$AGENT_SCRATCH/handoff.txt\"","compact_after":1,"max_inline_bytes":65536}
```

This keeps the prompt and replaces the exploration with combined output and any media. Use `2` to keep the batch as well, or `0` to replace all active history, including the request. Invalid boundaries are rejected before Bash runs.

- **Success** requires exit 0, complete output within the inline budget and at least 10% estimated context headroom. The check is local. Success skips remaining calls in the batch.
- **Failure** preserves history and reports the reason without previewing output or media. If there was output, the tool tries to save a private raw log with the same 32 MiB cap. Inspect or edit the log, or `cat` a complete log with a larger inline budget to retry.

## Development

See [Design](DESIGN.md) for the turn loop, storage and recovery invariants. Tests use real Bash processes, disposable state directories and local mock endpoints. No provider credentials are needed.

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

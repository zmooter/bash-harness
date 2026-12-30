# Design

Give the model one tool, **Bash**. Linux already handles files, search, scripting and processes. The harness connects an ACP client to a model, persists the conversation and manages context and media. Isolation and orchestration belong outside it. See the [README](README.md) for configuration, wire examples and limits.

## One foreground turn

[main](src/main.rs) polls ACP input and the active turn on one Tokio thread. A separate thread reads blocking stdin. A [Session](src/session.rs) owns the locked ledger and an optional [Worker](src/turn.rs). **The worker owns the future** so a client request winning `select!` cannot drop a running command or model stream. Never hold a ledger borrow across an await.

A prompt starts a turn or joins a durable FIFO. Check its idempotency key against both queued and retained messages, including compacted ones. Prepare the ACP user message and first provider request before appending the prompt: either view can require a missing attachment. That single append also consumes the matching queue entry. Cancellation advances the queue; closing leaves it for resume.

1. Build a [request](src/input.rs) from the saved prefix and active records. Use `store: false` and request `reasoning.encrypted_content`; there is no provider session to restore.
2. [Stream](src/responses.rs) provisional messages and pending calls. On transport failure retry the serialized request with fresh timers and stream state. Never rebuild a step or rerun Bash to retry HTTP.
3. Save the whole response in provider order before publishing final snapshots or running commands. With no calls, end the turn. Otherwise run calls serially, saving a result for each (including skipped calls) before starting the next. Commit any handoff after the entire batch.
4. Continue until the model stops, the client cancels or an error ends generation. Persist the stop reason before announcing idle. Usage belongs to the response, or to `turn_end` if an incomplete response had no items. On a ledger write failure during generation, close for recovery instead of sealing a partial batch.

### Provisional and saved output

Each HTTP attempt owns its preview through the ledger write. Dropping it retracts provisional messages and cancels pending calls. Publication keeps only updates matched to saved items. Match text by output index **and** message kind. Throttle partial tool arguments because `rawInput` replaces rather than appends; parse only complete arguments.

[ACP](src/wire.rs) groups consecutive reasoning items into one thought. Separate visible summaries with paragraph breaks, skipping opaque items. Use final output order for publication and replay; never merge provider items. Link a tool to its terminal before sending output. Replay sends saved snapshots, never previews.

## One ledger, three views

[Ledger](src/ledger.rs) owns `<state_dir>/sessions/<id>.jsonl`. Append and sync before applying a record in memory. Opening a session folds records through the same transitions as live writes.

| Record | Effect |
| --- | --- |
| `meta` | Set cwd, initial selection and instructions, guidance snapshot, Bash schema and cache key. |
| `config` | Save a selection and instructions. Invalidate earlier reasoning and measurements for model input. |
| `title` | Update the session title. |
| `queued` | Accept a prompt for later insertion. |
| `prompt` | Begin a turn with prompt parts, message ID, cursor and optional idempotency key. |
| `response` | Begin an assistant step with ordered provider items, their ACP IDs and usage. |
| `result` | Save one tool outcome. |
| `compact` | Keep steps through `compact_after` and replace the active tail with a handoff. |
| `turn_end` | End at the last complete step, dropping any unfinished tail from ACP and model input. |

Store facts once. Keep command output, diagnostics, the frozen exit/time annotation and attachments separate. A handoff refers to its result by terminal ID, which survives branching and distinguishes skipped siblings. It uses the command output and media without diagnostics or annotation.

- **ACP history** indexes retained records, including compacted messages, tools, terminal output and summaries. Replay never needs spill logs.
- **Model input** indexes only active records. Compaction replaces a suffix of this view, not the ledger. The handoff takes its producing response's step number.
- **[Bash history](src/history.rs)** is a disposable memfd. Append a line for a step only once the next step starts: results, handoff and any `turn_end` are then final. Include interrupted steps without inventing results. Omit reasoning, meters and the entire current batch. Report only each response's own `input_tokens`.

The memfd writer is close-on-exec. Reopen it read-only via `/proc/self/fd` so each invocation starts at offset zero without copying history. Discard the cache on write failure, ledger replacement or a mismatch between file length and writer offset. This detects truncation and extra appends, not same-length edits.

### Recovery

A record needs its final newline. Reject corrupt complete lines; trim only an unterminated last line. For an interrupted turn append a cancelled `turn_end`, preserving interleaved queue and title records. Report repairs as live notices, after `replay_complete` if the client requested history. If resume fails, include any repairs in the RPC error instead.

A `footer` marks the last record of a complete step, independent of usage. An unfinished step stays in the ledger and keeps its number but disappears from replay and model input. Warn about possible side effects in the next prompt's footer. Never rerun commands.

### Fork and rewind

A cursor points just before an active user message. Expire cursors in a compacted tail. Copy the prefix before the cursor, excluding queue records so discarded prompts cannot reappear. If the cut excludes the latest `config`, append that record to the copy. Folding restores counters and the selection boundary even when record indices shift.

Fork can also copy through the end. It gets fresh scratch and can change cwd without changing the model prefix. Rewind requires an idle session with an empty queue and keeps its ID, cwd, scratch and latest title. Neither operation rolls back files.

Create, fork and rewind publish the same way: write, sync and fold a locked temporary ledger, then rename it into place. For replacement hold both locks across rename. Check the inode after acquiring a session lock to reject stale opens. After rename, directory sync failure is a warning: the new file is already authoritative.

## Stable model input

[Settings](src/config.rs) comes from one startup file, never project discovery: `base_url` controls where credentials and conversation data go. A session's `Config` snapshots only its selection. Keep the full catalog discoverable through ACP `configOptions`, including unavailable saved values required for `currentValue`. Reassertion is a no-op even while busy. A real change requires an idle session and retries a paused queue.

The last `meta` or `config` record is the selection boundary. Snapshot window and input types before the first prompt and on each switch; the output cap remains per-request. Regenerate instructions when model or input types change. Even an effort-only switch invalidates earlier reasoning and measurements. **Use record order, not equality of settings**: switching back must not resurrect them.

For provider caching, freeze the Bash schema and cache key in `meta`. Prepend the [guidance snapshot](src/guidance.rs) only to the model's copy of step 1, not to whichever item comes first after a cut. Save each rendered meter as the step's `footer` and send it as a standalone `user` message. Never reformat old meters.

[Media](src/media.rs) support depends on the selected model, not on record age. Store each attachment's label and content-addressed filename, not base64. Prompts, calls and forks share `media/<sha256>.<ext>`. Validate new media at ingestion. For unsupported saved media, render a labeled omission in place without reading the file. Keep text-only tool outputs as strings; use an ordered array when any attachment is supported. ACP and Bash history retain the original references.

### Measurement and compaction

`usage.input_tokens` measures the input **before** that response. `last_ctx` follows the latest measurement in history since the selection boundary. Missing usage leaves it unchanged. Compaction preserves it; rewind discards it with its turn. On switch, rewind and resume, send the applicable count and window to ACP. With no measurement, use `used: null` for ACP and zero in new meters.

To check 10% headroom, start at the nearest compatible measurement at or before the cut. The first discarded response can measure the retained prefix exactly. Estimate only uncovered items and the handoff: four visible bytes per token, eight tokens per item, 2,048 per attachment. Project the same guidance and media as a real request without reading attachment bytes. Count omission placeholders as text. Ignore transport metadata and encrypted reasoning. Without a compatible measurement count the instructions and tool schema too, even for `compact_after: 0`.

## Bash execution

[Shell](src/shell.rs) uses one process group and one combined output pipe per call. Validate arguments and any cut before execution. On cancellation or timeout send `SIGTERM`, then `SIGKILL`. Drain during cleanup; after exit allow 200 ms for inherited writers to close the pipe.

Capture bytes independently of compaction. Keep a rolling tail beyond the spill limit. Stream only a bounded prefix, never the moving tail or a provisional handoff. Check exit, completeness and overflow before collecting handoff media. Retain raw bytes until the headroom check succeeds: a rejected handoff may need a spill. Keep the process exit code separate from the tool status: a rejected handoff can follow exit 0. A spill failure must not stop a command or mask its result.

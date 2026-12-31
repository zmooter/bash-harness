# Design

Give the model one tool, **Bash**. Linux already handles files, search, scripting and processes. The harness connects an ACP client to a model, persists the conversation and manages context and media. Isolation and orchestration belong outside it. See the [README](README.md) for configuration, wire examples and limits.

## One foreground turn per active session

[main](src/main.rs) polls ACP input and all active sessions on one Tokio thread. A successful new, resume or fork keeps that session active until close, deletion or disconnect. A separate thread reads blocking stdin. A [Session](src/session.rs) owns the locked ledger and an optional [Worker](src/turn.rs). **The worker owns the future** so a client request winning `select!` cannot drop a running command or model stream. Never hold a ledger borrow across an await.

A prompt starts a turn or joins a durable FIFO. Check its idempotency key against the FIFO and the ledger’s insertion receipts, including compacted messages. Prepare the ACP user message and first provider request before appending the prompt: either view can require a missing attachment. That single append also consumes the matching queue entry. Only then acknowledge insertion. Keep outstanding RPC IDs in memory by held message ID; retries join the same waiters. Cancellation, explicit close and rewind clear earlier held submissions durably and answer each waiter with `-32800`. Disconnect leaves the queue for resume, not the connection's request IDs.

1. Build a [request](src/input.rs) from the saved prefix and active records. Use `store: false` and request `reasoning.encrypted_content`; there is no provider session to restore.
2. [Stream](src/responses.rs) provisional messages and pending calls. On transport failure retry the serialized request with fresh timers and stream state. Never rebuild a step or rerun Bash to retry HTTP.
3. Save the whole response in provider order before publishing final snapshots or running commands. With no calls, end the turn. Otherwise run calls serially, saving a result for each (including skipped calls) before starting the next. Commit any handoff after the entire batch.
4. Continue until the model stops, the client cancels or an error ends generation. Persist the stop reason before announcing idle. Usage belongs to the response, or to `turn_end` if an incomplete response had no items. On a ledger write failure during generation, close for recovery instead of sealing a partial batch.

### Provisional and saved output

Each HTTP attempt owns a preview guard through the ledger write. Streaming, replay and final publication use the same message and tool drafts, including their IDs and first-appearance order. Match text by output index **and** message kind. On publication remove matched drafts; dropping the guard retracts everything left. Throttle `rawInput` replacements, keeping unsent deltas separate from the last published input. Replay must not expose that buffered suffix. Parse only complete arguments.

[ACP](src/wire.rs) groups consecutive reasoning items into one thought. Separate visible summaries with paragraph breaks, skipping opaque items. The first preview fixes timeline order; publish remaining entities in final provider order and preserve that first-appearance order in replay. Never merge provider items. A local UUID identifies each invocation's tool call and terminal, independent of the provider call ID. Link a tool to its terminal before sending output. The same live terminal holds both its cancellation token and the output prefix used for replay. Save the working directory with each response so a fork can change cwd without moving historical commands.

Replay is synchronous between worker polls. Concurrent requests wait in input order. Reuse the active session, including its worker and held requests. After saved history, send replacement snapshots of the current provider attempt or bounded terminal prefix. Send `replay_complete` only for a finished replay, then synchronize state before responding. Failed replay leaves the session's prior active/inactive status unchanged. The worker resumes polling only after the error or success response.

## One ledger, three views

[Ledger](src/ledger.rs) owns `<state_dir>/sessions/<id>.jsonl`. Append and sync before applying a record in memory. Opening a session folds records through the same transitions as live writes.

| Record | Effect |
| --- | --- |
| `meta` | Set cwd, initial selection and instructions, guidance snapshot, Bash schema and cache key. |
| `config` | Save a selection and instructions. Invalidate earlier reasoning and measurements for model input. |
| `title` | Update the session title. |
| `queued` | Hold a prompt for later insertion without acknowledging it. |
| `queue_cleared` | Drop all still-held submissions up to this point. |
| `prompt` | Begin a turn with prompt parts, message ID, cursor and optional idempotency key. |
| `response` | Begin an assistant step with ordered provider items, their ACP IDs and usage. |
| `result` | Save one tool outcome. |
| `compact` | Keep steps through `compact_after` and replace the active tail with a handoff. |
| `turn_end` | End at the last complete step, dropping any unfinished tail from ACP and model input. |

Fold queue transitions directly into the FIFO, not into the in-memory history. Only a committed `prompt` creates an insertion receipt. Rewind keeps the active receipt index; reopening rebuilds it from retained prompts. Share immutable submissions, response items and results between the worker and ledger so executing a batch or copying a branch need not duplicate large payloads.

Keep command output, diagnostics, the frozen exit/time annotation and attachments separate. A handoff refers to its result by terminal ID, which survives branching and distinguishes skipped siblings. It uses the command output and media without diagnostics or annotation.

- **ACP history** indexes retained records, including compacted messages, tools, terminal output and summaries. Replay never needs spill logs.
- **Model input** indexes only active records. Compaction replaces a suffix of this view, not the ledger. The handoff takes its producing response's step number.
- **[Bash history](src/history.rs)** is a disposable memfd. Append a line for a step only once the next step starts: results, handoff and any `turn_end` are then final. Include step 1's guidance snapshot and interrupted steps without inventing results. Omit reasoning, meters and the entire current batch. Report only each response's own `input_tokens`.

The memfd writer is close-on-exec. Reopen it read-only via `/proc/self/fd` so each invocation starts at offset zero without copying history. Discard the cache on write failure, ledger replacement or a mismatch between file length and writer offset. This detects truncation and extra appends, not same-length edits.

### Recovery

A record needs its final newline. Reject corrupt complete lines; trim only an unterminated last line. For an interrupted turn append a cancelled `turn_end`, preserving interleaved queue and title records. Report repairs as live notices, after `replay_complete` if the client requested history. If resume fails, include any repairs in the RPC error instead.

A `footer` marks the last record of a complete step, independent of usage. An unfinished step stays in the ledger and keeps its number but disappears from replay and model input. Warn about possible side effects in the next prompt's footer. Never rerun commands.

### Fork and rewind

A cursor points just before an active user message. Expire cursors in a compacted tail. Copy the prefix before the cursor. Queue transitions are already excluded, so discarded prompts cannot reappear. If the cut excludes the latest `config`, append that record to the copy. Folding restores counters and the selection boundary.

An idle source can also fork through the end. Fork clears inherited submission keys and gets fresh scratch. It can change cwd without changing the model prefix. Validate cursors against the session's stored history, not a connection-local list of announcements. Rewind validates the cut, cancels work without advancing the queue, then replaces the ledger. It keeps its ID, cwd, scratch and latest title, plus connection-local retry receipts for removed prompts until close. Neither operation rolls back files.

Create, fork and rewind publish the same way: write, sync and fold a locked temporary ledger, then rename it into place. For replacement hold both locks across rename. Check the inode after acquiring a session lock to reject stale opens. After rename, directory sync failure is a warning: the new file is already authoritative.

## Stable model input

[Settings](src/config.rs) comes from one startup file, never project discovery: `base_url` controls where credentials and conversation data go. A session's `Config` snapshots only its selection. Keep the full catalog discoverable through ACP `configOptions`, including unavailable saved values required for `currentValue`. Reassertion is a no-op even while busy. A real change selects the next turn’s settings immediately and retries an idle, paused queue. The running worker continues with the selection that started its turn.

An idle selection takes effect at its `meta` or `config` record. For selections made during a turn, the latest takes effect at `turn_end`, including recovery. That effective boundary separates model histories. Snapshot window and input types before the first prompt and on each switch; the output cap remains per-request. Instructions include the active model, reasoning effort and supported media types, and regenerate on every `config` record. Even an effort-only switch invalidates earlier reasoning and measurements, rebuilds pre-switch assistant messages and function calls as fresh Responses inputs without provider output IDs (keeping visible text, refusals, message `phase` and `call_id`), and inserts one standalone switch notice at the boundary whenever pre-switch active records remain. **Use record order, not equality of settings**: switching back must not resurrect earlier reasoning or measurements.

For provider caching, freeze the Bash schema and cache key in `meta`. Prepend the [guidance snapshot](src/guidance.rs) only to step 1 in model input and Bash history, not to whichever item comes first after a cut. Save each rendered meter as the step's `footer` and send it as a standalone `user` message. Never reformat old meters.

[Media](src/media.rs) support depends on the selected model, not on record age. Store each attachment's label and content-addressed filename, not base64. Prompts, calls and forks share `media/<sha256>.<ext>`. Validate new media at ingestion. For unsupported saved media, render a labeled omission in place without reading the file. Keep text-only tool outputs as strings; use an ordered array when any attachment is supported. ACP and Bash history retain the original references.

### Measurement and compaction

`usage.input_tokens` measures the input **before** that response. `last_ctx` follows the latest measurement in history since the selection boundary. Missing usage leaves it unchanged. Compaction preserves it for model meters but clears the ACP context count until a new measurement; rewind discards it with its turn. On switch, rewind and resume, send the applicable count and window to ACP. With no measurement, use `used: null` for ACP and zero in new meters. Compaction validates the boundary and command capture without client-side token estimation.

## Bash execution

[Shell](src/shell.rs) uses one process group and one combined output pipe per call. Validate arguments and any cut before execution. On cancellation or timeout send `SIGTERM`, then `SIGKILL`. Drain during cleanup; after exit allow 200 ms for inherited writers to close the pipe. Open a pidfd before reaping the group leader. Keep a guard for each surviving group in the live ledger, never a bare numeric PGID that could be reused. Dropping or replacing the ledger kills the groups, including on close, deletion or rewind. A fork inherits none. This uses Linux 6.9's `PIDFD_SIGNAL_PROCESS_GROUP`, not a sandbox.

Capture bytes independently of compaction. Keep a rolling tail beyond the spill limit. Stream only a bounded prefix, never the moving tail or a provisional handoff. Check exit, completeness and overflow before rendering output and collecting handoff media so a rejected handoff can spill raw bytes. Keep the process exit code separate from the tool status: a rejected handoff can follow exit 0. A spill failure must not stop a command or mask its result.

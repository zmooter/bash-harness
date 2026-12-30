# Design

Give the model one tool, **Bash**. Linux already handles files, search, scripting and processes. The harness connects an ACP client to a model, persists their conversation and manages context and media. Isolation and multi-agent orchestration belong outside it. See the [README](README.md) for setup and wire examples.

## Startup configuration

Read a single JSON file before accepting ACP requests. `AGENT_CONFIG` selects a file instead of the XDG default; it does not relocate global guidance. Never discover settings in the project: `base_url` decides where the harness sends `OPENAI_API_KEY` and conversation data. Validate the file and build process-wide `Settings` once. Session `Config` is a separate snapshot of the model selection, not a copy of the startup file.

## One foreground turn

`main` polls ACP input and the turn on a single Tokio thread. A separate thread reads blocking stdin. A `Session` owns the locked ledger and an optional `Worker`. The worker owns the turn future: when a client request wins `select!`, the running command or model stream must survive. Never hold a ledger borrow across an await.

A prompt starts a turn or joins a durable FIFO. Look up its idempotency key in both the queue and retained history, including compacted messages. Prepare the ACP user message and first request before insertion so a missing attachment required by either view cannot consume a queued prompt. The prompt record itself consumes a matching queue entry, so a crash cannot separate those writes. Cancellation advances the queue; closing leaves it for resume.

1. Build a Responses request from the saved prefix and active items. Use `store: false` and request `reasoning.encrypted_content`; there is no provider session to restore.
2. Stream provisional messages and pending calls to ACP. Retry transport failures at any point with the same serialized request and fresh stream state. Each attempt has an absolute deadline and a read timeout; heartbeats reset only the latter. Backoff is separate. Save the entire response in one record before publishing final snapshots or running commands, preserving provider order and opaque reasoning. A response without calls ends the turn.
3. Run calls serially. Announce each tool and linked terminal before terminal output. Record a result for every call, including skipped ones. Commit any handoff after the whole batch, then request the next response.

Each HTTP attempt owns its provisional ACP updates through the ledger write. Match deltas to snapshots by output index and message kind. Throttle partial tool input because `rawInput` replaces rather than appends. Only parse complete arguments. Dropping a failed or cancelled attempt clears provisional messages and cancels pending calls before retry or idle. Publishing a saved response keeps only matching updates; no provisional output enters replay.

Consecutive reasoning items in one response share one ACP thought ID. Stream a paragraph break between visible summaries, skipping opaque items. Use the final output order to group snapshots for both publication and replay; never merge the provider items themselves.

Persist the stop reason before announcing idle. Usage belongs to the response, or to `turn_end` if an incomplete response had no items. A failed write during generation closes the session for recovery. Never seal an incomplete batch with a normal turn end.

## One ledger, three views

`<state_dir>/sessions/<id>.jsonl` is authoritative. Publish new ledgers atomically. Append and sync each record before applying it in memory. Opening a session folds records through the same transitions as live writes.

| Record | Effect |
| --- | --- |
| `meta` | Set the working directory, initial selection and instructions, guidance snapshot, Bash schema and cache key. |
| `config` | Save a new selection and its instructions. Invalidate earlier provider reasoning and measurements for model input. |
| `title` | Update the session title. |
| `queued` | Accept a prompt for later insertion. |
| `prompt` | Begin a turn with the original prompt parts, message ID, cursor and optional idempotency key. |
| `response` | Begin an assistant step with the ordered provider items, their ACP IDs and usage. |
| `result` | Save one tool outcome, including skipped calls. Sync it before starting the next call. |
| `compact` | Keep steps through `compact_after` and replace the active tail with a handoff. |
| `turn_end` | End a turn at its last complete step, dropping any unfinished tail from ACP and model input. |

Store facts once and render each view from them. Keep command text, diagnostics, the frozen exit/time annotation and attachments separate. A handoff references its result by terminal ID, so it uses the exact command output and media, never the diagnostics or annotation. A model-only attachment label belongs to the attachment, not to the surrounding user text.

**ACP history** and **model input** are ordered indices into the same records. ACP retains compacted messages, tools, terminal output and compaction summaries. Replay never needs spill logs. Model input contains only active items and handoffs, omitting reasoning from before the last configuration change.

**Bash history** is a disposable projection, not another durable log. Lazily allocate one Linux memfd per open ledger. Before each command, append one JSONL line per new earlier step, ignoring configuration, queue and title records. By then results, handoffs and any `turn_end` are final. Never project reasoning items, including their summaries or text content. Include `input_tokens` only on assistant steps whose own response reported it, never the rendered meter. Include interrupted steps without inventing results. Even the last call cannot see the current batch. Discard the cache on a write error; fork, reopen and ledger replacement also start with an empty cache.

The writer is close-on-exec. Each invocation inherits its own read-only descriptor at offset zero as `$AGENT_SESSION` via `/proc/self/fd`. The file is not sealed. Rebuild if the file length differs from the writer’s offset. This catches truncation or extra appends, not same-length edits. Background readers can see later appends and may encounter a partial last line during an append. No transcript bytes are copied between batches.

### Recovery

A record needs its final newline. Reject corrupt complete lines; trim only an unterminated last line. For an interrupted turn, append a cancelled `turn_end`. This preserves interleaved queue and title records without rewriting the transcript. Report repairs as live notices.

A `footer` marks the last record of a complete step, independent of provider usage. An unfinished step stays in the ledger and keeps its number but disappears from replay and model input. The next prompt's footer warns the model about possible side effects. Never rerun commands.

### Fork and rewind

Cursors point immediately before user messages. Advertise only active cursors; compaction expires those in the discarded tail. Fork and rewind copy the prefix before a cursor, excluding queue records so discarded prompts cannot reappear. Both keep the current selection. If the cut excludes the latest `config` record, append that record to the copied prefix. Folding then restores the views and counters, and only reasoning and measurements after the boundary are eligible, regardless of how many queue records were removed.

- **Fork** can also copy through the end. It gets fresh scratch and can change directories without changing the prefix sent to the model.
- **Rewind** requires an idle session with an empty queue. Keep the session ID, cwd, scratch, selected configuration and latest title. Workspace files are untouched.

Creation and replacement use the same publication path. Write, sync and fold a locked temporary file before renaming it into place. For replacements, hold both locks across the rename and check the inode after acquiring a session lock to reject stale opens. Once the rename succeeds, a directory sync error is a warning, not a failed operation.

## Stable model input

**Discovery and selection are separate.** Clients may cache ACP `configOptions` to discover models for other sessions. Always list the catalog and the selected model's efforts. Include any missing saved value because ACP requires `currentValue` to appear in the list. Do not publish a narrower catalog when a prompt starts.

**Switch only between turns.** Reasserting a saved value is a no-op, even when busy or unavailable. Reject a real change during an open turn. Do not inspect or rewrite saved attachments on a switch. After a successful switch retry a paused queue. Check catalog availability and prepare the request before consuming the head.

Snapshot the window and input types from the catalog before the first prompt and on each selection change. Use that snapshot for instructions, media checks, meters and compaction. Keep the output cap a per-request limit.

**The last `meta` or `config` record defines the current model input.** Append one `config` record rather than rewriting history. Regenerate the system instructions if the model or supported inputs change. An effort change alone can reuse the instructions but still invalidates reasoning and measurements. Use record order, not equality of model and effort: switching back must not resurrect incompatible items. Preserve provider responses verbatim for ACP replay. Omit earlier `reasoning` items in the shared request and headroom projection; keep messages, calls and outputs in order.

**Media support depends on the current model, not the switch boundary.** Validate new attachments at ingestion. For saved prompts (including queued ones), tool outputs and handoffs, replace each unsupported attachment in place with its saved label and a model-only omission notice. Keep the path available for Bash without loading the bytes. This preserves media-only user messages. When no supported media remain in a tool result, append the placeholders as separate lines to its string output; otherwise keep the ordered content array. Retain all attachment references for ACP, Bash history and later switches to a model that accepts them.

Keep the rest of the prompt byte-stable for provider caching:

- Freeze the Bash schema and cache key in `meta`. Save rendered `AGENTS.md` guidance separately. Prepend it only to the model's copy of step 1, not to whichever item comes first after a cut.
- Save the rendered meter as `footer` on the prompt, response without calls, last tool result or handoff. Send it as a standalone `user` message. It neither creates a step nor appears in ACP terminal output. Never reformat old meters on resume or configuration changes.

### Measurement and compaction

**What was last measured?** The response’s `usage.input_tokens` measures everything *before* the response. `last_ctx` starts at zero and follows the latest measurement in history since the last configuration change. Missing usage leaves it unchanged. Compaction preserves measurements; rewind discards them with their turns. On switch, rewind and resume, publish the selected window and the applicable count to ACP. Use `used: null` to clear a stale measurement, not an estimated count or a fabricated zero.

**Will a cut leave 10% headroom?** Start with the closest measurement at or before the cut from the current selection only. The first discarded response can measure the retained prefix exactly. Estimate only uncovered items and the handoff: four visible bytes per token, eight tokens per item, 2,048 per attachment. Use the same guidance and media projection as the request. Count omission placeholders as text, not attachments. Skip transport metadata and encrypted reasoning. Without a compatible measurement, count the current instructions and tool schema too. Even `compact_after: 0` retains them. The handoff takes its producing response's step number.

## Process and storage boundaries

- **Bash:** Parse and validate arguments and any cut before running the command. One process group and one combined pipe per call. On cancellation or timeout send `SIGTERM`, then `SIGKILL`. Allow 200 ms after exit for inherited writers to close the pipe. Capture raw output independently of compaction. Check exit, completeness and overflow before collecting handoff media. Only after the headroom check can raw bytes be discarded: a rejected handoff may need a spill. The inline budget and the raw log in `spills/` each have a 32 MiB ceiling. Keep the rolling tail independent of the log so it includes output beyond that limit. Stream only the bounded prefix in rate-limited chunks, never a moving tail or a provisional handoff. Replace terminal output with the saved result on completion and replay. A spill failure must not interrupt the command or mask its result.
- **Media:** Prompts and calls share `media/<sha256>.<ext>` across forks. Store `media://` references in the ledger, not base64. Load bytes for provider requests and ACP user messages.

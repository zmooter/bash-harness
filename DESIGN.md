# Design

Give the model one tool, **Bash**. Linux already handles files, search, scripting and processes. The server connects a client to a model, persists their conversation and manages context and media. Isolation and multi-agent orchestration belong outside it. See the [README](README.md) for setup and wire examples.

## One foreground turn

`main` polls ACP input and the turn on a single Tokio thread. Only the blocking stdin reader needs its own thread. A `Session` owns the locked ledger, optional MCP broker and optional `Worker`. The worker owns the turn future: if a client request wins `select!`, the running command or model stream must survive the poll. Never hold a ledger borrow across an await.

A prompt starts a turn or joins a durable FIFO. A retry matches the idempotency key against the queue and retained history, including compacted messages. Validate the model, effort and prompt attachments before insertion. The user item itself consumes the matching queue entry, so a crash cannot separate those two writes. Cancelling advances the queue; closing leaves it for resume.

A turn repeats the following until the model stops or the client cancels:

1. Build a Responses request from the saved prefix and active items. Use `store: false` and request `reasoning.encrypted_content`; there is no provider session to restore.
2. Stream text and thought deltas to ACP. Record the completed response in provider order, including opaque reasoning. A response without calls ends the turn.
3. Run calls serially. Announce each tool and linked terminal before terminal output. Record a result for every call, including skipped ones. Commit compaction only after the whole batch is recorded.

Persist the stop reason and usage before announcing idle. A failed ledger write instead closes the session for recovery. Never seal an incomplete batch with a normal turn end.

## One ledger, three views

`$AGENT_STATE_DIR/sessions/<id>.jsonl` is authoritative. Publish new ledgers atomically. Append and sync each record before applying it in memory. Opening a session folds records through the same transitions as live writes.

| Record | Effect |
| --- | --- |
| `meta` | Set the working directory, model, effort and frozen prompt prefix. |
| `title` | Update the session title. |
| `queued` | Accept a prompt for later insertion. |
| `item` | Record a Responses item with turn, step and any ACP identifiers, request usage or step boundary. |
| `compact` | Keep steps through `compact_after` and replace the active tail with a handoff. |
| `turn_end` | End a turn at its last complete step, dropping any unfinished tail from ACP and model input. |

Two views index the same records. **ACP history** retains compacted messages, tools, terminal output and compaction summaries. Replay does not need spill logs. **Model input** contains only active items and handoffs.

**Bash history** is a disposable projection of the ledger, not another durable log. On the first Bash call of each batch, copy the previous rendered prefix into a fresh Linux memfd and append one JSONL line per new earlier step. This copies the rendered bytes once per batch, without repeatedly serializing old records. Waiting for the next step means results, any handoff and any `turn_end` are final. Ignore interleaved queue/title records. Include incomplete steps from recovered turns, flagged as interrupted, without inventing results. The entire current batch stays invisible, even to its last call.

Seal the snapshot against writes, growth and truncation. The writer is close-on-exec. Reopen a read-only descriptor for each invocation and inherit only that reader as `$AGENT_SESSION` via `/proc/self/fd`. Fork, reopen and ledger replacement start with an empty cache. No projection files to sync or repair. Background jobs can hold references after the session closes, but cannot see later batches.

Cursors point immediately before user messages. Only active cursors are advertised; a cut expires those in the discarded tail. Fork and rewind both copy the ledger prefix before a cursor, excluding queue entries so discarded prompts cannot reappear on resume. Folding that prefix restores both views, turn and step counters, and usage. Fork can also copy through the end. It gets fresh scratch and can change directories without changing the prefix sent to the model.

Rewind requires an idle session with an empty queue. Keep the session ID, cwd, scratch directory, selected configuration and any later title changes. Write, sync and fold a locked replacement ledger before atomically renaming it over the original. Hold both locks across the rename and check the inode after acquiring a session lock to reject stale opens. The discarded turns are no longer in `$AGENT_SESSION`; workspace files are not rolled back.

**Recovery:** A record needs its final newline. Reject corrupt complete lines rather than silently deleting them. Trim an unterminated final line and append a cancelled `turn_end` for an interrupted turn. ACP replay and active input discard the unfinished step; its records and step number remain in the ledger. The next prompt’s stored footer warns the model about possible side effects. This preserves interleaved queue and title records without rewriting the transcript. Step boundaries do not depend on provider usage. Report repairs as live notices. Never rerun commands: they may already have changed the workspace.

## Stable model input

Before the first prompt, changing configuration atomically replaces `meta` and regenerates the instructions with the selected model and effort, without rereading guidance. The lock follows the retained turns, not active context. While `turn > 0` only the saved values are advertised and changes are rejected. Do not transfer provider reasoning across configurations. Rewinding or forking to an empty prefix restores selection. Refresh window and input types from the catalog before accepting the first prompt, then use that same snapshot for instructions, media checks, meters and compaction. Validate availability before consuming queued prompts. The output cap remains a per-request limit.

Keep the prompt byte-stable for provider caching and encrypted reasoning:

- Freeze the instructions, Bash schema and cache key in `meta`. Save rendered `AGENTS.md` guidance separately. Prepend it only to the model's copy of the step 1 prompt, not to whatever item comes first. A handoff replacing step 1 does not inherit guidance.
- Store the rendered meter as `footer` on the last record of a step: prompt, final response, last tool result or handoff. Send it as a standalone `user` message. It neither creates a step nor appears in ACP terminal output. Do not reformat old meters on resume.

The context meter and the compaction check answer different questions:

- **What was last measured?** Save `usage.input_tokens` on the first response item. The count measures everything *before* that item. Derive `last_ctx` from the latest measurement in history, starting at zero. Missing usage leaves it unchanged. Compaction preserves measurements; rewind removes them with the discarded turns. Only measured counts produce ACP usage updates.
- **Will a cut leave 10% headroom?** Start with the closest measurement at or before the cut. The first discarded item can measure the retained prefix exactly. Estimate only the uncovered items and handoff: four visible bytes per token, eight tokens per item, 2,048 per attachment. Use the same guidance projection as the real request. Skip transport metadata and encrypted reasoning. Without a measurement, count the frozen instructions and tool schema too. Even `compact_after: 0` retains them. The handoff takes its producing response's step number.

## Process and storage boundaries

- **Bash:** One process group and one combined pipe per call. On cancellation or timeout send `SIGTERM`, then `SIGKILL`. After normal exit allow 200 ms for inherited writers to close the pipe. Never compact a partial read. Keep the rolling tail independent of the capped raw log in `spills/`. Logging is best-effort: a spill failure must not interrupt the command or mask its result.
- **Media:** Prompt attachments and per-call files share `media/<sha256>.<ext>` across forks. Store `media://` references in the ledger, not base64. Load bytes for provider requests and ACP user messages.
- **MCP:** A session broker listens on a private Unix socket. `rmcp` manages connections. The broker selects the requested JSON and the short-lived `mcp` CLI copies it to Bash. Server definitions, instructions and schemas are neither injected into the prompt nor saved as session configuration.

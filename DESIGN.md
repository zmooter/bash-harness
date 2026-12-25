# Design

Give the model one tool, **Bash**. Linux already provides file operations, search, scripting and process management. The harness handles only what requires a connection to the model or client: ACP, the Responses turn loop, context management and media. Isolation and multi-agent orchestration belong outside the server. See the [README](README.md) for the wire examples and runtime settings.

## One session, one foreground turn

The server polls ACP input and the foreground turn on the same Tokio thread. Blocking stdin reads run on a separate thread. The session owns the locked ledger, optional MCP broker and optional turn worker. The turn future stays alive between polls; receiving a client request must not drop a running process or model stream. Never hold a ledger borrow across an await.

A prompt starts a turn or joins a durable FIFO. The server records the user message before requesting a model response. Inserting a queued message consumes the queue entry with the same message ID. Duplicate detection covers queued prompts and retained conversation history, including compacted messages. Cancellation ends the foreground turn and proceeds to the next entry. Closing cancels the turn but leaves the queue for resume.

The worker repeats this sequence:

1. Build the request from the saved prefix and active ledger items. Send `store: false`, stream events and request `reasoning.encrypted_content`. There is no provider-side session to restore.
2. Stream text and thought deltas to ACP. Record the completed response in provider order, including opaque reasoning items. A response without calls ends the turn.
3. Execute calls serially. Announce the tool and its linked terminal before sending terminal output. Even skipped calls get matching results. Only after the entire batch is recorded can a compaction commit.
4. At turn end, persist the stop reason and usage before announcing idle.

## One transcript, two views

`$AGENT_STATE_DIR/sessions/<id>.jsonl` is the source of truth. New ledgers are published atomically. Normal writes append a record and sync it before updating the in-memory view. Opening a session folds records using the same transitions as live writes.

| Record | Effect |
| --- | --- |
| `meta` | Fix the working directory, initial configuration, harness instructions, step 1 guidance, tool schema and prompt cache key. |
| `config`, `title` | Update session settings independently of conversation history. |
| `queued` | Persist an accepted prompt that has not started. |
| `item` | Wrap a Responses item with turn, step, ACP identifiers, request usage or a step end. |
| `compact` | Keep steps through `compact_after` and append a handoff in place of the discarded tail. |
| `rewind` | Remove turns starting at a user cursor from both views. |
| `turn_end` | Mark a finished turn. |

**ACP history** retains the conversation across compactions. Replay reconstructs messages, tools, terminal output and compaction summaries, but advertises only active cursors. Spill logs are not required for replay. **Model input** contains only the active items and handoffs. Both views index the same records; neither edits previously recorded messages.

A cursor is anchored immediately before a user message. Compaction expires cursors in the discarded tail. Rewind appends a record; it never rolls back files or recycles step numbers. Fork copies the ledger prefix before a cursor (or through the end), excluding queue entries. It gets a fresh `scratch/<id>/` and can change working directory without changing the original instructions or cache key.

## Stable model input

Preserve the exact prefix for provider caching and encrypted reasoning. Snapshot the harness instructions and Bash schema once, not on every request. Save rendered `AGENTS.md` guidance separately in `meta`. Prepend it only to the model's copy of the step 1 user prompt, not to the first item of every request. Compaction estimates use the same projection. A handoff replacing step 1 does not inherit the guidance.

Store the rendered context footer separately from the original message and send it as a standalone `user` message after every completed step: the user prompt, final response, last tool result or handoff. It does not create a step or appear in ACP terminal output. Never reformat an old footer on resume.

Store the model and `usage.input_tokens` on the first response item when reported. This measures everything **before** that item, not the response or the subsequent tool results. Derive `last_ctx` from the latest measurement in history, starting at zero. Compaction preserves that history, so a handoff shows the pre-compaction measurement. Rewind removes measurements along with the discarded turns. Missing usage leaves the meter unchanged. Only measured counts produce ACP usage updates.

For the 10% compaction headroom check, start with the closest matching measurement at or before the cut. The first discarded item may measure the retained prefix exactly. Estimate only the remaining items and the handoff, allowing four bytes per token for visible text, eight tokens per item and 2,048 per attachment. Skip transport metadata and encrypted reasoning. Without a measurement, include the saved instructions and tool schema. The handoff takes the producing response's step number. Even `compact_after: 0` leaves the fixed prefix intact.

## Process and storage boundaries

- **Bash:** One process group and one combined output pipe per call. On cancellation or timeout, send `SIGTERM` then `SIGKILL`. On normal exit, allow up to 200 ms for inherited writers to close the pipe. Never compact a partial read. Keep the rolling tail independent of the capped raw log in `spills/`.
- **Media:** Both prompt attachments and files from the per-call drop directory use `media/<sha256>.<ext>`. The ledger stores `media://` references, not base64. Load bytes only when building provider requests or replaying user content. Forks share blobs.
- **MCP:** The session broker listens on a private Unix socket. The short-lived `mcp` CLI talks to it; `rmcp` owns the provider connections. Server definitions, instructions and schemas are not injected into the prompt or persisted as configuration. Discovery and results travel through ordinary Bash output.
- **Recovery:** Repair a torn final line and close interrupted turns as cancelled. The last record of each complete step carries a `StepEnd` marker, independent of provider usage. Discard unfinished work after that boundary without replaying commands or losing interleaved queue and title records. Report repairs to the client as live notices. A command may already have changed the workspace.

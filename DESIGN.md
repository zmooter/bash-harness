# Bash-Only Agent Harness — High-Level Design

## 1. Overview & Philosophy

This project is a **Linux-native ACP v2 agent server** where the LLM has **exactly one tool: `bash`**, paired with model-driven context management, bidirectional multimodal I/O, and first-class session history (`resume`, `fork`, `rewind`).

Six principles guide the architecture:

1. **Lean on Linux and bash; never reimplement the OS.**
   Reading, editing, searching, building, scripting, and process management already exist in Linux. The harness exposes `bash` directly rather than wrapping OS operations in bespoke LLM tools.
2. **Add harness mechanisms *only* at the LLM and ACP boundaries.**
   Only introduce primitives where bash cannot reach the LLM API or the client: speaking **ACP v2**, running the model turn loop, compacting the active prompt (`compact_after`), and injecting non-text media into model perception (`$AGENT_MEDIA/` and ACP prompt blocks).
3. **Respect model & provider physics; no unannounced magic.**
   Prompt prefixes stay strictly append-only to preserve KV caches and encrypted reasoning state. The model receives transparent context telemetry and decides when to compact. Any automatic recovery (such as trimming a crashed turn) emits a visible ACP `notice`.
4. **Trusted, single-user tool—no internal governance or sandboxing.**
   Isolation, if desired, wraps the server externally (VM or container). The harness does not enforce permission prompts, token budgets, or credential proxies.
5. **Minimal concepts, mechanically sound.**
   Fewer abstractions, with clean OS primitives where correctness matters (session file locking, atomic writes, process-group cleanup).
6. **Transcript + filesystem = complete state.**
   No critical session state lives only in process memory. Resume, fork, rewind, and compaction all derive directly from disk state.

---

## 2. Scope & Non-Goals

- **Interface**: ACP v2 over stdio (`NDJSON`) is the agent interface. ACP v1, interactive REPLs, and standalone agent CLI modes are out of scope. The same binary provides a session-local MCP client for Bash.
- **Model API**: OpenAI **Responses API** only (configurable `base_url` for any Responses-compatible endpoint). Multi-provider translation layers are out of scope.
- **Single-session server**: Subagent spawning and multi-agent orchestration are intentionally left to a higher-level ACP client or orchestrator.
- **No permission prompts or MCP hosting**: No `session/request_permission` prompts, client `fs/*`, client-executed terminals, or MCP server hosting. Clients are trusted to supply MCP server definitions.

---

## 3. Architecture & Core Primitives

```text
ACP v2 Client / Orchestrator
      │  JSON-RPC 2.0 (stdio)
      ▼
┌───────────────────────────────────────────┐
│        bash-harness (ACP v2 Server)       │
│                                           │
│  Session Manager ──▶ Responses-Native     │
│        │             JSONL Ledger         │
│        ▼                                  │
│    Turn Loop ──────▶ Responses API Client │
│        │                                  │
│        ▼                                  │
│  Stateless bash -c                        │
│  ($AGENT_SCRATCH, $AGENT_MEDIA,           │
│   $AGENT_SESSION)                         │
└───────────────────────────────────────────┘
```

| Primitive | Role |
|---|---|
| **ACP v2 Server** | Sole external interface for session lifecycle, streaming updates, and cancellation |
| **`bash` Tool** | Single LLM tool running stateless commands anchored at session `cwd` |
| **Session Ledger** | One append-only Responses-native JSONL file per session |
| **`$AGENT_SCRATCH`** | Persistent per-session directory for temp files and model-authored scripts |
| **`$AGENT_MEDIA/`** | Per-call drop directory for injecting non-text media into the model's context |
| **`$AGENT_SESSION`** | Path to the session ledger for inspecting prior history |

---

## 4. ACP v2 Interface

The server speaks **ACP v2** exclusively (rejecting v1 handshakes) and maps harness activity directly onto ACP v2's entity-based update model:

- **Session lifecycle**: `session/new`, `session/list`, `session/resume` (with optional full history replay ending in `replay_complete`), `session/close`, `session/delete`, and `session/set_title`.
- **Prompt lifecycle**: Non-blocking `session/prompt` acceptance returning a `messageId` (with `idempotencyKey` deduplication and FIFO queueing if a turn is already running), paired with `state_update` transitions (`running` → `idle` with stop reason).
- **Streaming updates**:
  - Model output streams as `agent_thought` / `agent_message` updates.
  - Each `bash` invocation announces a `tool_call_update` (`kind: "execute"`) referencing a display-only agent-owned terminal **before** its initial `terminal_update`. At completion, the harness sends a single `terminal_output_chunk` containing the finalized inline text, followed by terminal and tool completion updates. Replay follows the same path without reading spill files.
  - Context usage emits `usage_update`; compactions emit `compaction_update`; recovery/diagnostic warnings emit live-only `notice`s.
- **Cancellation**:
  - `session/cancel` aborts the active foreground turn (LLM stream or running `bash` process group).
  - `tool_call/cancel` and `terminal/cancel` terminate only the targeted `bash` command and return a cancelled tool result to the model so the turn can continue.
- **Configuration**: `AGENT_MODELS` defines the available models, their context windows, modalities and efforts. New sessions use the first model and its first effort. `session/set_config_option` changes the model or effort; switching preserves a supported effort, otherwise it selects the new model's first effort.
- **History branching & rewind**:
  - Each user message anchors a cursor (`before` the message). Only clients advertising `capabilities.session.cursors` or `capabilities.session.rewind` receive `cursor_update` notifications, including replay and compaction invalidations.
  - `session/fork` copies a session's history up to an optional cursor into a new session with a fresh scratch directory.
  - `session/rewind` (enabled on cursors when the client advertises rewind support) permanently truncates session history back to a cursor, emits `session_rewound`, and leaves workspace files untouched.

---

## 5. The `bash` Tool & Execution Model

The LLM sees a single function tool: `bash(command, timeout_sec?, max_inline_bytes?, compact_after?)`.

When the client supplies allowed MCP servers, the harness sets `AGENT_MCP_SOCKET` and puts `mcp` on the shell's `PATH`. This changes the Bash environment, not the prompt. The `mcp-cli` crate handles CLI requests over a private Unix socket and uses `rmcp` to connect lazily over stdio or Streamable HTTP. The session owns the broker, not any individual Bash process. Closing or switching sessions drops its connections. Server definitions are supplied anew on resume and fork, never copied to the ledger. MCP schemas and server instructions are not added to the model's prompt; discovery and results flow through ordinary Bash output.

- **Pure stateless execution**: Each call runs a fresh `bash -c <command>` in the session's `cwd` with `/dev/null` on stdin and its own process group. There is no persistent shell—what appears in the tool call is literally what runs. If the model wants reusable environment setup, it can keep a script in `$AGENT_SCRATCH` and source it explicitly.
- **Serial execution**: Multiple `bash` tool calls in a batch run in submission order. If an earlier call commits compaction or triggers turn cancellation, remaining calls are skipped and marked cancelled in ACP. Each command has a 120-second deadline by default, overridable with a positive `timeout_sec`.
- **Process lifecycle**: When Bash exits on its own, including a nonzero exit, the harness reaps it without killing its background jobs. An inherited output pipe can delay completion by at most 200 ms. Timeouts and cancellations send `SIGTERM` then `SIGKILL` to the active process group and preserve partial output.
- **Output capture**: Each command uses one stdout/stderr pipe to preserve write order. Compaction changes how the output enters context, not how Bash executes. The model and ACP terminal share the same inline text and `max_inline_bytes` budget (32 KiB default, no fixed ceiling). NUL is escaped and invalid UTF-8 replaced in displayed text.
- **Large outputs & telemetry**: On overflow, save the first 32 MiB of raw output to a private log and mark the log as partial if more bytes arrive. Keep draining the pipe and maintain a rolling tail independently of the file. Show approximately 25% head and 75% tail, adjusting for UTF-8 and nearby line boundaries, with displayed/total byte counts and the path. Zero suppresses the preview. Each command reports its own exit status and duration (`[exit=0 | 0.4s]`). Context telemetry is separate and reported once per step.
- **Injected environment**:
  - `AGENT_SESSION` — path to the session's JSONL transcript (for inspecting pre-compaction history via standard tools like `jq`/`rg`)
  - `AGENT_SCRATCH` — persistent per-session scratch directory
  - `AGENT_MEDIA` — per-call temp directory for non-text media attachments

---

## 6. Bidirectional Multimodal I/O

Media support is scoped to **real non-text modalities** supported by the active model (images, audio, and—where supported—video). Plain text files and documents like PDFs are intentionally excluded; bash tools can inspect text directly or render document pages to images when needed.

- **Validation**: Check size and model support before storage. Decode images in their declared format with a 128 MiB allocation budget; check audio/video signatures. Hydration and ACP replay use the stored bytes directly.
- **Inbound (Client → Model)**: Media blocks sent in ACP `session/prompt` are validated against the active model's capabilities, stored content-addressed under `$AGENT_STATE_DIR/media/`, and passed to the model both natively and with a metadata/path tag so bash tools can inspect or transform the original file.
- **Outbound (Agent → Model)**: Place supported files directly in `$AGENT_MEDIA/` during a `bash` call. The harness ingests them into the same content-addressed store and attaches them to that call's `function_call_output`. It does not traverse subdirectories. Errors identify the entry by name, not by its temporary path.

---

## 7. Model-Driven Context Management (`compact_after`)

Because modern reasoning models bind encrypted reasoning state to an exact prefix—and providers rely on prefix KV caching—the active prompt is **strictly append-only**. Compaction is pure tail truncation plus reseeding:

- **Steps vs. turns**: An ACP turn starts when a prompt leaves the queue and runs until the agent stops. The prompt is a step of its own. Each model response is another step, including all reasoning items, messages, calls, and matching results. A final answer counts as a step. A successful compaction handoff takes the step ID of the response that produced it. Step numbers increase across turns and are not recycled on compaction or rewind.
- **Reporting**: At each model invocation, the last new input carries one `[step=7 | ctx=42100/200000 (21%)]` line, after the user prompt, last tool result, or handoff. Each usage snapshot stores the exact rendered footer, including any warning, separately from the original user or provider message. Replay never reformats historical footers. Live ACP usage updates are independent.
- **Mechanism**: Omit `compact_after` for an ordinary command. Supply an integer to replace the active tail with merged stdout and stderr and optional `$AGENT_MEDIA/` attachments. `0` keeps no history; a positive number keeps the prefix **through** that completed active step. The current response, future steps, and missing or discarded steps are rejected before spawning Bash. A batch cannot be split.
- **Safety invariants**: Compaction requires exit code `0`, complete combined output no larger than `max_inline_bytes`, and at least 10% context headroom after reseeding. The headroom check and footer use the retained step's usage snapshot plus the estimated handoff cost. Only estimate the prefix from serialized history if no snapshot exists, since opaque reasoning data can inflate that estimate. Never seed from a truncated preview. On failure retain history and return a short preview plus an error. Committed compactions emit ACP `compaction_update` and invalidate cursors inside the collapsed range.
- **Compaction guardrail**: Rather than invoking a hidden summarizer LLM, the harness appends a prominent warning to the telemetry footer (and an ACP `notice`) when context approaches the window limit, while still allowing the model to finish with a normal final answer.

---

## 8. Session Storage & Responses-Native JSONL

All persistent state lives under `$AGENT_STATE_DIR`:

```text
$AGENT_STATE_DIR/
├── sessions/<session-id>.jsonl   # Append-only ledger (exclusively locked while active)
├── scratch/<session-id>/         # Persistent per-session scratch dir ($AGENT_SCRATCH)
├── media/<sha256>.<ext>          # Content-addressed binary media blobs
└── spills/<uuid>.log             # Lazy overflow logs for large bash outputs
```

### Ledger Format
Because the harness targets the OpenAI Responses API exclusively, `session.jsonl` stores **verbatim Responses API items** wrapped in a thin metadata envelope, alongside a small set of session control records:

- **`item` records**: Wrap a Responses API item (`message`, `reasoning`, `function_call`, `function_call_output`) with `turn` and `step` IDs, a `context` snapshot at completed boundaries, and ACP metadata (`message_id`, `cursor_id`, `idempotency_key`, `terminal_id`, `exit_code`, `spill_path`). Binary media parts reference `media://<sha256>.<ext>` rather than embedding base64 inline, keeping the JSONL small and greppable.
- **Control records**: `meta` (session config, `cwd`, complete `instructions`, `tools` and `prompt_cache_key`), `title`, `config` (model/effort changes), `compact` (step ID, usage snapshot, cut-point and replacement seed `message`), `rewind` (permanent cursor truncation), and `turn_end` (stop reason and token usage).

### Folding, Fork, Rewind & Recovery
A single linear fold over `session.jsonl` produces both:
1. **Active LLM `input`**: Append `item` records; on `compact`, retain the recorded `keep` items through `compact_after` and append the seed `message`; on `rewind`, drop turns at or after the target cursor; hydrate `media://` references to base64 on the wire.
2. **ACP Replay Stream**: Reconstructs retained user/agent messages, thoughts, tool calls, terminals, compactions, and active cursors for `session/resume`, omitting permanently rewound entries.

Because the ledger is strictly append-only and self-contained:
- **`session/fork`** copies the ledger prefix prior to a cursor into a new session file, preserving byte-identical KV-cache prefixes and sharing content-addressed media blobs without duplication.
- **`session/rewind`** appends a `rewind` record without touching workspace files.
- **Crash recovery** simply trims a torn trailing JSON line or unanswered trailing `function_call` turn on load and emits a live `notice`.

---

## 9. LLM Integration (Responses API)

The harness communicates directly with a single stateless **Responses API** client:

- Calls `POST /v1/responses` with `store: false`, streaming enabled, `include: ["reasoning.encrypted_content"]`, and `prompt_cache_key` set to the original session ID and inherited by all forks. Omits `parallel_tool_calls` for maximum model/endpoint compatibility; if a response emits multiple tool calls, the harness executes them serially.
- Replays `reasoning` items verbatim so encrypted reasoning state and KV caches remain valid across turns.
- Sends `$AGENT_MEDIA/` attachments natively inside `function_call_output` arrays.
- Supports configurable `base_url`, API key, model list, and reasoning `effort` so any Responses-compatible endpoint works out of the box.

---

## 10. System Prompt and Tool Schema

The system prompt explains the session environment, the `step=` and `ctx=` signals, and what to preserve during compaction: outstanding requests, relevant findings, decisions, and remaining work. It always explains how to check `$AGENT_MCP_SOCKET` and discover tools using `mcp list`.

At `session/new`, the harness appends the global `AGENTS.md` and then the one directly in the session `cwd` to the built-in instructions. The session `cwd` defines the project scope regardless of Git. The harness writes the complete Responses API instructions (including source paths), Bash tool schema and cache key to `meta`, outside the active step list. Every request takes these fields directly from the ledger, including after resume, fork, rewind or `compact_after: 0`. Only new sessions use the current templates. Context estimates use the saved instructions and schema when no retained usage snapshot is available. Referenced workflows are ordinary files read through Bash, not additional tools or automatically loaded prompt content.

The Bash tool description explains the execution environment. Argument descriptions cover timeouts, inline output, and compaction semantics. The schema supplies numeric constraints and defaults directly from the runtime settings rather than repeating them in prose.

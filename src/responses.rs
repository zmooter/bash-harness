use crate::{
    config::{Model, Settings},
    id,
    ledger::{Item, Ledger, PromptPrefix, Record, StepUsage},
    media,
    shell::{DEFAULT_INLINE_BYTES, DEFAULT_TIMEOUT, SPILL_LIMIT_MIB},
    wire::Events,
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use std::{collections::BTreeMap, io};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::io::StreamReader;

const INSTRUCTIONS: &str = r#"Your only tool is bash.

Environment:
- "$AGENT_SESSION": Session transcript, including history before compaction.
- "$AGENT_SCRATCH": Persistent session directory for temporary files and reusable scripts.
- "$AGENT_MEDIA": Copy supported media here to inspect it. Extract text or render document pages as images first.
- If "$AGENT_MCP_SOCKET" is set, access host-provided MCP tools through the `mcp` CLI in Bash. Use `mcp list` and `mcp --help` to discover and invoke them.

Monitor step= and ctx=. Each user message and each model response including all its tool results is one step. When compacting, preserve outstanding requests, relevant findings, decisions, and remaining work."#;

pub const CONTEXT_WARNING: &str =
    "CONTEXT NEAR LIMIT: use compact_after now or finish with a final answer.";

impl StepUsage {
    // Store the rendered footer once so upgrades cannot change historical input.
    pub fn with_footer(step: u64, used: usize, size: usize) -> Self {
        let mut context = Self {
            used: used.saturating_add(32),
            size,
            footer: None,
        };
        let mut text = format!(
            "[step={step} | ctx={}/{} ({}%)]",
            context.used,
            size,
            context.percent()
        );
        if context.near_limit() {
            text = format!("{CONTEXT_WARNING}\n{text}");
        }
        context.footer = Some(text);
        context
    }

    fn percent(&self) -> usize {
        self.used.saturating_mul(100) / self.size
    }

    pub fn near_limit(&self) -> bool {
        self.percent() >= 85
    }
}

// Project the stored snapshot without changing the original user or provider messages.
pub fn model_input(record: &Record) -> Value {
    let mut item = record.input().clone();
    let Some(footer) = record.context().and_then(|c| c.footer.as_deref()) else {
        return item;
    };
    let field = if item["role"] == "user" {
        "content"
    } else if item["type"] == "function_call_output" {
        "output"
    } else {
        return item;
    };
    match &mut item[field] {
        Value::String(text) => {
            text.push('\n');
            text.push_str(footer);
        }
        Value::Array(parts) => parts.push(json!({"type":"input_text","text":footer})),
        _ => unreachable!("expected message content or tool output"),
    }
    item
}

impl PromptPrefix {
    pub fn new(sid: &str, guidance: &str) -> Self {
        Self {
            instructions: format!("{INSTRUCTIONS}{guidance}"),
            tools: vec![bash_tool()],
            prompt_cache_key: sid.to_owned(),
        }
    }
}

fn bash_tool() -> Value {
    json!({"type":"function","name":"bash","strict":false,
            "description":"Run a fresh bash -c in the session working directory with stdin from /dev/null. Calls in a batch run sequentially. Background jobs can outlive the call; redirect their output and clean them up when done.",
            "parameters":{"type":"object","properties":{
                "command":{"type":"string","description":"Bash command to execute."},
                "timeout_sec":{"type":"number","exclusiveMinimum":0,"default":DEFAULT_TIMEOUT.as_secs(),
                    "description":"Time limit in seconds. A timeout terminates the process group and returns partial output."},
                "max_inline_bytes":{"type":"integer","minimum":0,"default":DEFAULT_INLINE_BYTES,
                    "description":format!("Maximum combined stdout and stderr bytes returned inline. On overflow, return the head, tail, and path to a log containing up to the first {SPILL_LIMIT_MIB} MiB. Zero suppresses inline output.")},
                "compact_after":{"type":"integer","minimum":0,
                    "description":"Keep history through this completed active step (0 keeps none). Replace the rest with combined output and media. Requires exit 0 and complete output within max_inline_bytes. Success skips remaining calls in this batch."}
            },"required":["command"],"additionalProperties":false}})
}

pub fn request(settings: &Settings, log: &Ledger) -> Result<Value> {
    let prefix = log.prefix();
    let model = settings.model(&log.config)?;
    let input = log
        .active
        .iter()
        .map(|&i| media::hydrate(settings, model, model_input(&log.records[i])))
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "model":model.id,"stream":true,"store":false,"include":["reasoning.encrypted_content"],
        "prompt_cache_key":prefix.prompt_cache_key,"reasoning":{"effort":log.config.effort,"summary":"auto"},
        "instructions":prefix.instructions,"input":input,
        "tools":prefix.tools,
    }))
}

// Until the provider reports usage, reserve room for instructions, tool schema and native media.
pub fn estimate(settings: &Settings, item: &Value) -> usize {
    let mut tokens = item.to_string().len().div_ceil(3) + 8;
    for field in ["content", "output"] {
        for part in item[field].as_array().into_iter().flatten() {
            match part["type"].as_str() {
                Some("input_image") => tokens += 2048,
                Some("input_audio" | "input_video") => {
                    let uri = part["video_url"]
                        .as_str()
                        .or_else(|| part["input_audio"]["data"].as_str())
                        .unwrap_or_default();
                    let bytes = settings
                        .root
                        .join("media")
                        .join(uri.trim_start_matches("media://"))
                        .metadata()
                        .map_or(0, |m| m.len() as usize);
                    tokens += 2048 + bytes.div_ceil(256);
                }
                _ => {}
            }
        }
    }
    tokens
}

pub fn compact_boundary(log: &Ledger, after: &Value) -> Result<(u64, usize)> {
    let step = after
        .as_u64()
        .context("compact_after must be a nonnegative integer")?;
    if step == 0 {
        return Ok((0, 0));
    }
    ensure!(
        step < log.step,
        "compact_after must name a completed step before step {} or be 0",
        log.step
    );
    let last = log
        .active
        .iter()
        .rposition(|&i| {
            let record = &log.records[i];
            record.step() == Some(step) && record.context().is_some()
        })
        .context("compact_after must name a completed active step or be 0")?;
    Ok((step, last + 1))
}

fn prefix_usage(settings: &Settings, log: &Ledger, prefix: &[usize]) -> usize {
    // Re-estimating serialized history counts opaque reasoning blobs as text.
    if let Some(context) = prefix.last().and_then(|&i| log.records[i].context()) {
        return context.used;
    }
    let prompt = log.prefix();
    let tool_bytes: usize = prompt.tools.iter().map(|tool| tool.to_string().len()).sum();
    let overhead = (prompt.instructions.len() + tool_bytes).div_ceil(3);
    prefix.iter().fold(overhead, |used, &i| {
        used.saturating_add(estimate(settings, &model_input(&log.records[i])))
    })
}

pub fn prompt_usage(settings: &Settings, model: &Model, log: &Ledger, item: &Value) -> StepUsage {
    StepUsage::with_footer(
        log.step + 1,
        prefix_usage(settings, log, &log.active).saturating_add(estimate(settings, item)),
        model.context_window,
    )
}

pub fn seed(
    settings: &Settings,
    model: &Model,
    log: &Ledger,
    keep: usize,
    summary: &str,
    attachments: &[Value],
) -> Result<(Value, StepUsage)> {
    let mut content = vec![
        json!({"type":"input_text","text":format!("Handoff from step {}:\n{summary}",log.step)}),
    ];
    content.extend_from_slice(attachments);
    let seed = json!({"type":"message","role":"user","content":content});
    let used =
        prefix_usage(settings, log, &log.active[..keep]).saturating_add(estimate(settings, &seed));
    let context = StepUsage::with_footer(log.step, used, model.context_window);
    ensure!(
        context.used <= model.context_window - model.context_window.div_ceil(10),
        "prefix and handoff too large; use an earlier cut or shorter summary"
    );
    Ok((seed, context))
}

pub struct Response {
    pub items: Vec<Item>,
    pub usage: Value,
    pub reason: &'static str,
}

#[derive(Default)]
struct Stream {
    ids: BTreeMap<usize, String>,
    done: BTreeMap<usize, Value>,
}

impl Stream {
    fn event(&mut self, data: &str, events: &Events) -> Result<Option<Response>> {
        if data == "[DONE]" {
            bail!("stream ended before response.completed");
        }
        let event: Value = serde_json::from_str(data)?;
        let index = event["output_index"].as_u64().unwrap_or_default() as usize;
        let kind = event["type"].as_str().unwrap_or_default();
        match kind {
            "response.output_text.delta"
            | "response.refusal.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta" => {
                if let Some(delta) = event["delta"].as_str() {
                    let mid = self.ids.entry(index).or_insert_with(id);
                    events.delta(mid, kind.contains("reasoning"), delta);
                }
            }
            "response.output_item.done" => {
                self.done.insert(index, event["item"].clone());
            }
            "error" | "response.failed" => bail!(
                "Responses API: {}",
                event["response"]["error"]["message"]
                    .as_str()
                    .or(event["message"].as_str())
                    .unwrap_or("stream failed")
            ),
            "response.completed" | "response.incomplete" => {
                let r = &event["response"];
                let mut output = r["output"].as_array().cloned().unwrap_or_default();
                if output.is_empty() {
                    output = std::mem::take(&mut self.done).into_values().collect();
                }
                let mut reason = if kind == "response.incomplete" {
                    "max_tokens"
                } else {
                    "end_turn"
                };
                ensure!(
                    !output.is_empty() || reason == "max_tokens",
                    "empty model response"
                );
                let mut items = Vec::new();
                for (i, item) in output.into_iter().enumerate() {
                    let mut data = Item::default();
                    match item["type"].as_str() {
                        Some("function_call") => {
                            ensure!(item["call_id"].is_string(), "missing call_id");
                            data.terminal_id = Some(id());
                        }
                        Some("message" | "reasoning") => {
                            if item["content"]
                                .as_array()
                                .is_some_and(|a| a.iter().any(|p| p["type"] == "refusal"))
                            {
                                reason = "refusal";
                            }
                            data.message_id = Some(self.ids.remove(&i).unwrap_or_else(id));
                        }
                        other => bail!("unsupported Responses output: {other:?}"),
                    }
                    data.item = item;
                    items.push(data);
                }
                return Ok(Some(Response {
                    items,
                    usage: r["usage"].clone(),
                    reason,
                }));
            }
            _ => {}
        }
        Ok(None)
    }
}

pub async fn stream(settings: &Settings, body: Value, events: &Events) -> Result<Response> {
    let mut req = settings.http.post(&settings.endpoint).json(&body);
    if let Some(key) = &settings.api_key {
        req = req.bearer_auth(key);
    }
    let response = req.send().await?;
    if !response.status().is_success() {
        let status = response.status();
        let error = response.json::<Value>().await.unwrap_or_default();
        bail!(
            "Responses HTTP {status}: {}",
            error["error"]["message"]
                .as_str()
                .unwrap_or("request failed")
        );
    }
    let reader = StreamReader::new(response.bytes_stream().map_err(io::Error::other));
    let mut lines = BufReader::new(reader).lines();
    let mut data = String::new();
    let mut stream = Stream::default();
    while let Some(line) = lines.next_line().await? {
        if let Some(value) = line.strip_prefix("data:") {
            data.push_str(value.trim_start());
            data.push('\n');
        } else if line.is_empty() && !data.is_empty() {
            if let Some(done) = stream.event(data.trim_end(), events)? {
                return Ok(done);
            }
            data.clear();
        }
    }
    if !data.is_empty()
        && let Some(done) = stream.event(data.trim_end(), events)?
    {
        return Ok(done);
    }
    bail!("Responses stream disconnected before completion")
}

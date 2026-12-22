use crate::{
    config::{Model, Settings},
    id,
    ledger::{Item, Ledger, Record},
    media,
    wire::Events,
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use std::{collections::BTreeMap, io};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::io::StreamReader;

const INSTRUCTIONS: &str = r#"Your only tool is bash. Each bash -c runs fresh in the session working directory with /dev/null stdin. Use "$AGENT_SCRATCH" for persistent temporary files and reusable setup scripts. Large outputs are truncated with a path to the full log; slice or filter it.
Context is append-only. Watch turn=tN and ctx= in tool results. To compact, print your handoff summary to stdout and exit 0 in the same call as: touch "$AGENT_COMPACT" (clear all active history) or echo tN > "$AGENT_COMPACT" (keep turns before tN). The handoff replaces the removed tail; remaining calls are skipped. Prior history is readable at "$AGENT_SESSION".
Copy supported images, audio or video to "$AGENT_MEDIA/" to inspect them. For documents such as PDFs extract text or render pages to images with bash tools first."#;

pub fn request(settings: &Settings, log: &Ledger, mcp: bool) -> Result<Value> {
    let mut instructions = INSTRUCTIONS.to_owned();
    if mcp {
        instructions
            .push_str("\nUse `mcp list` and `mcp --help` in Bash to discover and call MCP tools.");
    }
    let model = settings.model(&log.config)?;
    let input = log
        .active
        .iter()
        .map(|&i| media::hydrate(settings, model, log.records[i].input().clone()))
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "model":model.id,"stream":true,"store":false,"include":["reasoning.encrypted_content"],
        "prompt_cache_key":log.id,"reasoning":{"effort":log.config.effort,"summary":"auto"},
        "instructions":instructions,"input":input,
        "tools":[{"type":"function","name":"bash","description":"Execute a fresh bash -c command.","strict":false,
            "parameters":{"type":"object","properties":{"command":{"type":"string"},"timeout_sec":{"type":"number","exclusiveMinimum":0}},"required":["command"],"additionalProperties":false}}]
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

pub fn seed(
    settings: &Settings,
    model: &Model,
    log: &Ledger,
    cut: &str,
    summary: &str,
    attachments: &[Value],
) -> Result<(usize, Value, usize)> {
    let keep = match cut {
        "" => 0,
        _ => {
            let turn: u64 = cut
                .strip_prefix('t')
                .context("expected tN or an empty file")?
                .parse()?;
            log.active
                .iter()
                .position(|&i| log.records[i].turn() == Some(turn))
                .context("cut must name an active turn")?
        }
    };
    let mut content =
        vec![json!({"type":"input_text","text":format!("Handoff from t{}:\n{summary}",log.turn)})];
    content.extend_from_slice(attachments);
    let seed = json!({"type":"message","role":"user","content":content});
    let prefix = &log.active[..keep];
    let estimated = 512
        + prefix
            .iter()
            .map(|&i| estimate(settings, log.records[i].input()))
            .sum::<usize>();
    // A cut at a turn boundary can reuse the provider's measurement of that exact prefix.
    let measured = prefix
        .last()
        .and_then(|&last| {
            let end = log.active.get(keep).copied().unwrap_or(log.records.len());
            log.records[last + 1..end].iter().find_map(|r| match r {
                Record::TurnEnd { turn, usage, .. } if Some(*turn) == log.records[last].turn() => {
                    usage["total_tokens"].as_u64()
                }
                _ => None,
            })
        })
        .unwrap_or_default() as usize;
    let used = estimated
        .max(measured)
        .saturating_add(estimate(settings, &seed));
    ensure!(
        used <= model.context_window - model.context_window.div_ceil(10),
        "prefix and handoff too large; use an earlier cut or shorter summary"
    );
    Ok((keep, seed, used))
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

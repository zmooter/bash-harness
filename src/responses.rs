use crate::{
    config::{Model, Settings},
    id,
    ledger::{Handoff, Item, Ledger, PromptPrefix, Record},
    media,
    shell::{DEFAULT_INLINE_BYTES, DEFAULT_TIMEOUT, Output, SPILL_LIMIT_MIB},
    wire::Events,
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use std::{borrow::Cow, collections::BTreeMap, io};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::io::StreamReader;

const INSTRUCTIONS: &str = r#"Your only tool is bash.

Environment:
- "$AGENT_SESSION": Session transcript, including history before compaction.
- "$AGENT_SCRATCH": Persistent session directory for temporary files and reusable scripts.
- "$AGENT_MEDIA": Copy supported media here to inspect it. Extract text or render document pages as images first.
- If "$AGENT_MCP_SOCKET" is set, access host-provided MCP tools through the `mcp` CLI in Bash. Use `mcp list` and `mcp --help` to discover and invoke them.

Each user prompt is one step. Each model response, including all its tool results, is another. The harness adds [step=… | last_ctx=…] after each step. last_ctx is the last reported input token count.

Consider compacting at natural task boundaries to keep your context lean and focused. If last_ctx is 80% or higher, you must compact before continuing work. Ignore last_ctx immediately after compaction: it still reflects pre-compaction usage."#;

pub fn step_footer(model: &Model, step: u64, tokens: usize) -> String {
    let size = model.context_window;
    let percent = tokens.saturating_mul(100) / size;
    format!("[step={step} | last_ctx={tokens}/{size} ({percent}%)]")
}

impl PromptPrefix {
    pub fn new(sid: &str, step_one_guidance: String) -> Self {
        Self {
            instructions: INSTRUCTIONS.to_owned(),
            step_one_guidance,
            tools: vec![bash_tool()],
            prompt_cache_key: sid.to_owned(),
        }
    }

    // Use the original step number, not the first active item: a handoff must
    // never bring discarded guidance back. ACP reads the unmodified record.
    fn model_input<'a>(&self, record: &'a Record) -> Cow<'a, Value> {
        let mut item = Cow::Borrowed(record.input());
        if record.step() == Some(1) && !self.step_one_guidance.is_empty() {
            let content = item.to_mut()["content"]
                .as_array_mut()
                .expect("step 1 is a user prompt");
            content.insert(0, input_text(&self.step_one_guidance));
        }
        item
    }
}

fn input_text(text: &str) -> Value {
    json!({"type":"input_text", "text":text})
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
                    "description":"Keep history through this completed active step (0 keeps none). Replace the rest with a handoff consisting of the command's combined output and media. Requires exit 0 and complete output within max_inline_bytes. Failure returns the reason and a log path for any captured output when available, never a preview. Success skips remaining calls in this batch."}
            },"required":["command"],"additionalProperties":false}})
}

pub fn request(settings: &Settings, model: &Model, log: &Ledger) -> Result<Value> {
    let prefix = log.prefix();
    let mut input = Vec::with_capacity(log.active.len());
    for &i in &log.active {
        let record = &log.records[i];
        input.push(media::hydrate(
            settings,
            prefix.model_input(record).into_owned(),
        )?);
        if let Some(footer) = record.footer() {
            input.push(json!({"type":"message", "role":"user", "content":[input_text(footer)]}));
        }
    }
    let mut body = json!({
        "model":model.id,"stream":true,"store":false,"include":["reasoning.encrypted_content"],
        "prompt_cache_key":prefix.prompt_cache_key,"reasoning":{"effort":log.config.effort,"summary":"auto"},
        "instructions":prefix.instructions,"tools":prefix.tools,
    });
    // Hydrated input can include many base64 attachments. Move it, don't
    // recursively serialize a second copy through json!.
    body["input"] = Value::Array(input);
    if let Some(limit) = model.max_output_tokens {
        body["max_output_tokens"] = limit.get().into();
    }
    Ok(body)
}

// Only used to validate compaction. Count visible text, not JSON escaping,
// call IDs, encrypted reasoning, or base64 attachments.
fn estimate(item: &Value, footer: Option<&str>) -> usize {
    fn bytes(value: &Value) -> usize {
        match value {
            Value::String(text) => text.len(),
            Value::Array(parts) => parts.iter().map(bytes).sum(),
            Value::Object(fields) => [
                "content",
                "output",
                "summary",
                "text",
                "refusal",
                "name",
                "arguments",
            ]
            .iter()
            .filter_map(|key| fields.get(*key))
            .map(bytes)
            .sum(),
            _ => 0,
        }
    }
    let message = |len: usize| len.div_ceil(4) + 8;
    message(bytes(item))
        + footer.map_or(0, |text| message(text.len()))
        + 2048 * media::references(item).count()
}

pub fn compact_boundary(log: &Ledger, after: &Value) -> Result<u64> {
    let step = after
        .as_u64()
        .context("compact_after must be a nonnegative integer")?;
    if step == 0 {
        return Ok(0);
    }
    ensure!(
        step < log.step,
        "compact_after must name a completed step before step {} or be 0",
        log.step
    );
    ensure!(
        log.through(step).last().is_some_and(|&i| {
            let record = &log.records[i];
            record.step() == Some(step) && record.footer().is_some()
        }),
        "compact_after must name a completed active step or be 0"
    );
    Ok(step)
}

fn prefix_usage(log: &Ledger, model: &Model, after: u64) -> usize {
    // The first discarded item can measure the retained prefix exactly. Otherwise
    // walk back to the nearest matching measurement, estimating the uncovered tail.
    let prompt = log.prefix();
    let keep = log.through(after).len();
    let mut tail = 0usize;
    for (pos, &i) in log.active.iter().take(keep + 1).enumerate().rev() {
        let record = &log.records[i];
        if pos < keep {
            let footer = record.footer();
            tail = tail.saturating_add(estimate(&prompt.model_input(record), footer));
        }
        if let Record::Item { data, .. } = record
            && let Some(request) = &data.request
            && request.model == model.id
        {
            return request.input_tokens.saturating_add(tail);
        }
    }
    let tool_bytes: usize = prompt.tools.iter().map(|tool| tool.to_string().len()).sum();
    tail.saturating_add((prompt.instructions.len() + tool_bytes).div_ceil(4))
}

pub fn handoff(model: &Model, log: &Ledger, compact_after: u64, out: &Output) -> Result<Handoff> {
    let summary = out.handoff()?;
    let mut content = vec![input_text(&format!(
        "Handoff from step {}:\n{summary}",
        log.step
    ))];
    content.extend_from_slice(&out.media);
    let seed = json!({"type":"message","role":"user","content":content});
    let footer = step_footer(model, log.step, log.last_input_tokens());
    let used =
        prefix_usage(log, model, compact_after).saturating_add(estimate(&seed, Some(&footer)));
    ensure!(
        used <= model.context_window - model.context_window.div_ceil(10),
        "prefix and handoff too large; use an earlier cut or shorter summary"
    );
    Ok(Handoff {
        compact_after,
        compaction_id: id(),
        seed,
        footer,
    })
}

pub struct Response {
    pub items: Vec<Item>,
    pub usage: Value,
    pub reason: &'static str,
}

#[derive(Default)]
struct Stream {
    // Keyed by output_index, so live deltas and the final item share a message ID.
    ids: BTreeMap<usize, String>,
    done: BTreeMap<usize, Value>,
}

impl Stream {
    fn event(&mut self, data: &str, events: &Events) -> Result<Option<Response>> {
        ensure!(data != "[DONE]", "stream ended before response.completed");
        let mut event: Value = serde_json::from_str(data).context("invalid Responses event")?;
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
                Ok(None)
            }
            "response.output_item.done" => {
                self.done.insert(index, event["item"].take());
                Ok(None)
            }
            "error" | "response.failed" => bail!(
                "Responses API: {}",
                error_message(&event["response"])
                    .or_else(|| error_message(&event))
                    .or(event["message"].as_str())
                    .unwrap_or("stream failed")
            ),
            "response.completed" | "response.incomplete" => {
                let incomplete = kind == "response.incomplete";
                self.finish(event["response"].take(), incomplete).map(Some)
            }
            _ => Ok(None),
        }
    }

    // Take the final response by value: its output can carry large encrypted reasoning.
    fn finish(&mut self, mut response: Value, incomplete: bool) -> Result<Response> {
        ensure!(response.is_object(), "invalid final Responses payload");
        // Some providers stream items but omit them from the final output.
        let output: Vec<(usize, Value)> = match response["output"].take() {
            Value::Array(output) if !output.is_empty() => output.into_iter().enumerate().collect(),
            _ => std::mem::take(&mut self.done).into_iter().collect(),
        };
        ensure!(incomplete || !output.is_empty(), "empty model response");
        let mut refused = false;
        let mut items = Vec::with_capacity(output.len());
        for (index, item) in output {
            let mut data = Item::default();
            match item["type"].as_str() {
                Some("function_call") => {
                    ensure!(item["call_id"].is_string(), "missing call_id");
                    data.terminal_id = Some(id());
                }
                Some("message" | "reasoning") => {
                    refused |= item["content"]
                        .as_array()
                        .is_some_and(|parts| parts.iter().any(|p| p["type"] == "refusal"));
                    data.message_id = Some(self.ids.remove(&index).unwrap_or_else(id));
                }
                other => bail!("unsupported Responses output: {other:?}"),
            }
            data.item = item;
            items.push(data);
        }
        let reason = if refused
            || (incomplete && response["incomplete_details"]["reason"] == "content_filter")
        {
            "refusal"
        } else if incomplete {
            "max_tokens"
        } else {
            "end_turn"
        };
        Ok(Response {
            items,
            usage: response["usage"].take(),
            reason,
        })
    }
}

fn error_message(value: &Value) -> Option<&str> {
    value["error"]["message"].as_str()
}

pub async fn stream(settings: &Settings, body: Value, events: &Events) -> Result<Response> {
    let mut req = settings.http.post(&settings.endpoint).json(&body);
    drop(body);
    if let Some(key) = &settings.api_key {
        req = req.bearer_auth(key);
    }
    let response = req.send().await.context("Responses request failed")?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        let error = serde_json::from_str::<Value>(&text).unwrap_or_default();
        let message = match error_message(&error) {
            Some(message) => message,
            None if text.trim().is_empty() => "request failed",
            None => text.trim(),
        };
        bail!("Responses HTTP {status}: {message}");
    }
    let reader = StreamReader::new(response.bytes_stream().map_err(io::Error::other));
    let mut lines = BufReader::new(reader).lines();
    let mut data = String::new();
    let mut stream = Stream::default();
    // A blank line or end of stream dispatches the buffered SSE event.
    loop {
        let line = lines.next_line().await?;
        match line.as_deref() {
            Some(line) if line.starts_with("data:") => {
                data.push_str(line["data:".len()..].trim_start());
                data.push('\n');
            }
            Some("") | None if !data.is_empty() => {
                if let Some(done) = stream.event(data.trim_end(), events)? {
                    return Ok(done);
                }
                data.clear();
            }
            None => bail!("Responses stream disconnected before completion"),
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events() -> Events {
        Events {
            sid: "test".into(),
            cursors: false,
            rewind: false,
        }
    }

    fn feed(event: Value) -> Result<Response> {
        Stream::default()
            .event(&event.to_string(), &events())?
            .context("no final response")
    }

    #[test]
    fn empty_output_falls_back_to_done_items_at_their_original_indices() {
        let mut stream = Stream::default();
        // Index 2 already sent deltas. Don't renumber it when index 1 is absent.
        stream.ids.insert(2, "streamed".into());
        let sink = events();
        for (index, kind) in [(2, "message"), (0, "reasoning")] {
            let done = json!({"type":"response.output_item.done","output_index":index,
                "item":{"type":kind,"content":[]}});
            stream.event(&done.to_string(), &sink).unwrap();
        }
        let response = stream.finish(json!({"output":[]}), false).unwrap();
        assert_eq!(response.items[0].item["type"], "reasoning");
        assert_eq!(response.items[1].message_id.as_deref(), Some("streamed"));
    }

    #[test]
    fn stop_reasons() {
        let reason = |event: Value| feed(event).unwrap().reason;
        assert_eq!(
            reason(json!({"type":"response.incomplete","response":{
                "incomplete_details":{"reason":"max_output_tokens"}}})),
            "max_tokens"
        );
        assert_eq!(
            reason(json!({"type":"response.incomplete","response":{
                "incomplete_details":{"reason":"content_filter"}}})),
            "refusal"
        );
        assert_eq!(
            reason(json!({"type":"response.completed","response":{"output":[
                {"type":"message","content":[{"type":"refusal","refusal":"no"}]}]}})),
            "refusal"
        );
    }

    #[test]
    fn stream_errors() {
        let error = |event: Value| feed(event).err().unwrap().to_string();
        assert_eq!(
            error(json!({"type":"error","message":"boom"})),
            "Responses API: boom"
        );
        assert_eq!(
            error(json!({"type":"error","error":{"message":"nested"}})),
            "Responses API: nested"
        );
        assert_eq!(
            error(json!({"type":"response.failed","response":{"error":{"message":"bad"}}})),
            "Responses API: bad"
        );
        assert_eq!(
            error(json!({"type":"response.completed","response":{"output":[]}})),
            "empty model response"
        );
        assert!(
            error(json!({"type":"response.completed","response":{"output":[
                {"type":"function_call"}]}}))
            .contains("call_id")
        );
        assert!(error(json!({"type":"response.completed","response":false})).contains("invalid"));
        assert!(Stream::default().event("[DONE]", &events()).is_err());
    }

    #[test]
    fn compaction_estimates_visible_bytes_and_media_not_wire_encoding() {
        let item = json!({"type":"reasoning", "id":"x".repeat(5000),
            "encrypted_content":"y".repeat(10000), "summary":[{"text":"\n\n\n\n"}]});
        assert_eq!(estimate(&item, None), 8 + 1);
        assert_eq!(estimate(&item, Some("abcd")), (8 + 1) + (8 + 1));
        let media = json!({"output":[{"type":"input_image", "image_url":"media://example.png"}]});
        assert_eq!(estimate(&media, None), 8 + 2048);
    }
}

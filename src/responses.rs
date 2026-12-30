use crate::{
    config::{Config, Settings},
    id,
    ledger::{Handoff, Ledger, PromptPrefix, Record, ResponseItem, arguments, input_tokens},
    media,
    shell::{DEFAULT_INLINE_BYTES, DEFAULT_TIMEOUT, OUTPUT_LIMIT, Output},
    wire::{Events, PREVIEW_INTERVAL},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs, io,
    time::{Duration, Instant, SystemTime},
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, Lines};
use tokio_util::io::StreamReader;

const ENV_INSTRUCTIONS: &str = r#"Environment:
- "$AGENT_SESSION": Read-only JSONL history of prior steps (including compacted ones), one step per line.
- "$AGENT_SCRATCH": Persistent session directory for temporary files and scripts."#;

const STEP_INSTRUCTIONS: &str = r#"Each user prompt is a step; each model response with its tool results is another, followed by [step=… | last_ctx=…]. last_ctx is the latest reported input token count (0 until measured after a model or effort change). It excludes the response that reported it, its tool outputs, later prompts and any subsequent compaction.

Consider compacting at natural task boundaries to keep your context lean and focused. If last_ctx is 80% or higher, you must compact before continuing (unless you just compacted)."#;

fn os_name() -> String {
    ["/etc/os-release", "/usr/lib/os-release"]
        .into_iter()
        .find_map(|path| fs::read_to_string(path).ok())
        .and_then(|text| parse_pretty_name(&text))
        .unwrap_or_else(|| "Linux".into())
}

fn parse_pretty_name(text: &str) -> Option<String> {
    let mut value = None;
    for line in text.lines() {
        let Some(raw) = line.trim().strip_prefix("PRETTY_NAME=") else {
            continue;
        };
        value = Some(unquote_os_release(raw));
    }
    value
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
}

fn unquote_os_release(raw: &str) -> String {
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return inner.to_owned();
    }
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\'
                && let Some(escaped) = chars.next()
            {
                out.push(escaped);
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    raw.to_owned()
}

pub fn step_footer(config: &Config, step: u64, tokens: Option<usize>) -> String {
    let tokens = tokens.unwrap_or(0);
    let size = config.context_window;
    let percent = tokens.saturating_mul(100) / size;
    format!("[step={step} | last_ctx={tokens}/{size} ({percent}%)]")
}

pub fn instructions(config: &Config) -> String {
    let os = os_name();
    let media = if config.modalities.is_empty() {
        String::new()
    } else {
        format!(
            "\n- \"$AGENT_MEDIA\": Copy media files here to inspect them (supported: {}).",
            config.modalities.join(", ")
        )
    };
    format!(
        "You are running as {} in bash-harness on {os} with no sandbox.\n\n{ENV_INSTRUCTIONS}{media}\n\n{STEP_INSTRUCTIONS}",
        config.model
    )
}

impl PromptPrefix {
    pub fn new(sid: &str, step_one_guidance: String) -> Self {
        Self {
            step_one_guidance,
            tools: vec![bash_tool()],
            prompt_cache_key: sid.to_owned(),
        }
    }
}

impl Ledger {
    // Requests and headroom estimates use exactly the same projection. Borrow
    // opaque provider items so estimates never clone encrypted reasoning.
    fn model_input<'a>(&self, index: usize, record: &'a Record) -> Result<Vec<Cow<'a, Value>>> {
        let mut items = Vec::new();
        match record {
            Record::Prompt { prompt, step, .. } => {
                let mut content = media::model_parts(self.config(), &prompt.parts)?;
                if *step == 1 && !self.prefix().step_one_guidance.is_empty() {
                    content.insert(0, input_text(&self.prefix().step_one_guidance));
                }
                items.push(Cow::Owned(message(content)));
            }
            Record::Response {
                items: response, ..
            } => {
                let current = self.in_current_config(index);
                items.extend(
                    response
                        .iter()
                        .filter(|data| current || data.item["type"] != "reasoning")
                        .map(|data| Cow::Borrowed(&data.item)),
                );
            }
            Record::Result { result, .. } => {
                let mut item = json!({"type":"function_call_output", "call_id":result.call_id});
                let mut content = media::model_parts(self.config(), &result.output.media)?;
                let mut text = result.text();
                item["output"] = if content.iter().all(|part| part["type"] == "input_text") {
                    for part in content {
                        text.push('\n');
                        text.push_str(part["text"].as_str().unwrap());
                    }
                    Value::String(text)
                } else {
                    content.insert(0, input_text(&text));
                    Value::Array(content)
                };
                items.push(Cow::Owned(item));
            }
            Record::Compact { handoff, .. } => {
                let out = handoff.source(&self.records[..index])?;
                items.push(Cow::Owned(seed(self.config(), handoff, out)?));
            }
            _ => unreachable!("only active records have model input"),
        }
        if let Some(footer) = record.footer() {
            items.push(Cow::Owned(footer_message(footer)));
        }
        Ok(items)
    }
}

fn message(content: Vec<Value>) -> Value {
    let mut item = json!({"type":"message", "role":"user"});
    item["content"] = Value::Array(content);
    item
}

fn footer_message(footer: &str) -> Value {
    message(vec![input_text(footer)])
}

fn seed(config: &Config, handoff: &Handoff, out: &Output) -> Result<Value> {
    let mut content = media::model_parts(config, &out.media)?;
    content.insert(0, input_text(&handoff.summary(out)));
    Ok(message(content))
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
                "max_inline_bytes":{"type":"integer","minimum":0,"maximum":OUTPUT_LIMIT,"default":DEFAULT_INLINE_BYTES,
                    "description":"Maximum combined stdout and stderr bytes returned inline. On overflow, return the head, tail, and path to a log file. Zero suppresses inline output."},
                "compact_after":{"type":"integer","minimum":0,
                    "description":"Keep history through this completed active step (0 keeps none). Replace the rest with a handoff consisting of the command's combined output and media. Requires exit 0 and complete output within max_inline_bytes. Success skips remaining calls in this batch."}
            },"required":["command"],"additionalProperties":false}})
}

pub fn request(
    settings: &Settings,
    log: &Ledger,
    pending: Option<&Record>,
) -> Result<reqwest::Request> {
    let prefix = log.prefix();
    let config = log.config();
    let mut input = Vec::with_capacity(log.active.len());
    let active = log.active.iter().map(|&i| (i, &log.records[i]));
    for (index, record) in active.chain(pending.map(|r| (log.records.len(), r))) {
        for item in log.model_input(index, record)? {
            input.push(match item {
                Cow::Borrowed(provider_item) => provider_item.clone(),
                Cow::Owned(item) => media::hydrate(settings, item)?,
            });
        }
    }
    let mut body = json!({
        "model":config.model,"stream":true,"store":false,"include":["reasoning.encrypted_content"],
        "prompt_cache_key":prefix.prompt_cache_key,"reasoning":{"effort":config.effort,"summary":"auto"},
        "instructions":log.instructions(),"tools":prefix.tools,
    });
    // Hydrated input can include many base64 attachments. Move it, don't
    // recursively serialize a second copy through json!.
    body["input"] = Value::Array(input);
    if let Some(limit) = settings.model(config)?.max_output_tokens {
        body["max_output_tokens"] = limit.get().into();
    }
    let mut request = settings.http.post(&settings.endpoint).json(&body);
    if let Some(key) = &settings.api_key {
        request = request.bearer_auth(key);
    }
    request.build().context("Responses request failed")
}

// Only used to validate compaction. Count visible text, not JSON escaping,
// call IDs, encrypted reasoning, or base64 attachments.
fn estimate(item: &Value) -> usize {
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
    bytes(item).div_ceil(4) + 8 + 2048 * media::references(item).count()
}

pub fn compact_boundary(log: &Ledger, step: u64) -> Result<()> {
    if step == 0 {
        return Ok(());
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
    Ok(())
}

fn prefix_usage(log: &Ledger, after: u64) -> Result<usize> {
    // The first discarded item can measure the retained prefix exactly. Otherwise
    // walk back to the nearest matching measurement, estimating the uncovered tail.
    let prompt = log.prefix();
    let keep = log.through(after).len();
    let mut tail = 0usize;
    for (pos, &i) in log.active.iter().take(keep + 1).enumerate().rev() {
        let record = &log.records[i];
        if pos < keep {
            for item in log.model_input(i, record)? {
                tail = tail.saturating_add(estimate(&item));
            }
        }
        if log.in_current_config(i)
            && let Record::Response { usage, .. } = record
            && let Some(tokens) = input_tokens(usage)
        {
            return Ok(tokens.saturating_add(tail));
        }
    }
    let tool_bytes: usize = prompt.tools.iter().map(|tool| tool.to_string().len()).sum();
    Ok(tail.saturating_add((log.instructions().len() + tool_bytes).div_ceil(4)))
}

pub fn handoff(
    log: &Ledger,
    compact_after: u64,
    terminal_id: &str,
    out: &Output,
) -> Result<Handoff> {
    let handoff = Handoff {
        compact_after,
        compaction_id: id(),
        terminal_id: terminal_id.into(),
        heading: format!("Handoff from step {}:\n", log.step),
        footer: step_footer(log.config(), log.step, log.last_input_tokens()),
    };
    let used = prefix_usage(log, compact_after)?
        .saturating_add(estimate(&seed(log.config(), &handoff, out)?))
        .saturating_add(estimate(&footer_message(&handoff.footer)));
    let window = log.config().context_window;
    ensure!(
        used <= window - window.div_ceil(10),
        "prefix and handoff too large; use an earlier cut or shorter summary"
    );
    Ok(handoff)
}

pub struct Response {
    pub items: Vec<ResponseItem>,
    pub usage: Value,
    pub reason: &'static str,
}

struct PendingCall {
    id: String,
    name: String,
    partial: Option<String>,
    last_update: Option<Instant>,
}

impl PendingCall {
    // Both function_call_arguments.done and output_item.done can finalize the
    // same input. Publish it once and release the accumulated string.
    fn ready(&mut self, events: &Events, item: &Value) {
        if self.partial.take().is_some() {
            events.pending_tool(&self.id, &self.name, &arguments(item));
        }
    }
}

// One attempt owns its provisional ACP updates through the response ledger write.
// Dropping a cancelled future must clean them up just like a failed read.
pub struct Preview {
    events: Events,
    messages: BTreeMap<(usize, bool), String>,
    calls: BTreeMap<usize, PendingCall>,
}

impl Drop for Preview {
    fn drop(&mut self) {
        for (&(_, thought), mid) in &self.messages {
            self.events.message(mid, thought, vec![]);
        }
        for call in self.calls.values() {
            self.events.abandon_tool(&call.id);
        }
    }
}

impl Preview {
    // Unmatched deltas (including those omitted from an incomplete response)
    // are still provisional. Drop clears them, not the committed snapshots.
    pub fn publish(mut self, items: &[ResponseItem]) {
        for group in ResponseItem::groups(items) {
            let data = &group[0];
            if data.is_call() {
                self.calls.retain(|_, call| data.item["call_id"] != call.id);
            } else if self.events.agent(group) {
                self.messages.retain(|_, mid| *mid != data.acp_id);
            }
        }
    }

    fn delta(&mut self, index: usize, thought: bool, text: &str) {
        let mid = self.messages.entry((index, thought)).or_insert_with(id);
        self.events.delta(mid, thought, text);
    }

    fn tool(&mut self, index: usize, item: &Value, done: bool) {
        let Some(call_id) = item["call_id"].as_str() else {
            return;
        };
        let name = item["name"].as_str().unwrap_or("bash");
        let call = self.calls.entry(index).or_insert_with(|| PendingCall {
            id: call_id.to_owned(),
            name: name.to_owned(),
            partial: Some(item["arguments"].as_str().unwrap_or_default().to_owned()),
            last_update: None,
        });
        if done {
            call.ready(&self.events, item);
        } else {
            self.events
                .pending_tool(&call.id, &call.name, &item["arguments"]);
        }
    }

    fn arguments(&mut self, index: usize, event: &Value) {
        let Some(call) = self.calls.get_mut(&index) else {
            return;
        };
        if event.get("arguments").is_some() {
            call.ready(&self.events, event);
        } else if let (Some(raw), Some(delta)) = (&mut call.partial, event["delta"].as_str()) {
            // rawInput replaces rather than appends. Never parse partial JSON.
            raw.push_str(delta);
            if call
                .last_update
                .is_none_or(|t| t.elapsed() >= PREVIEW_INTERVAL)
            {
                self.events.pending_tool(&call.id, &call.name, raw);
                call.last_update = Some(Instant::now());
            }
        }
    }
}

// A reasoning item can have many deltas or just an encrypted payload.
struct ThoughtItem {
    start: usize,
    last_part: Option<u64>,
}

struct Stream {
    thoughts: BTreeMap<usize, ThoughtItem>,
    preview: Preview,
    done: BTreeMap<usize, Value>,
}

impl Stream {
    fn new(events: &Events) -> Self {
        Self {
            thoughts: BTreeMap::new(),
            preview: Preview {
                events: events.clone(),
                messages: BTreeMap::new(),
                calls: BTreeMap::new(),
            },
            done: BTreeMap::new(),
        }
    }

    fn thought(&mut self, index: usize) -> &mut ThoughtItem {
        let start = index
            .checked_sub(1)
            .and_then(|prev| self.thoughts.get(&prev))
            .map_or(index, |prev| prev.start);
        self.thoughts.entry(index).or_insert(ThoughtItem {
            start,
            last_part: None,
        })
    }

    fn thought_delta(&mut self, index: usize, event: &Value) {
        let thought = self.thought(index);
        let Some(text) = event["delta"].as_str().filter(|t| !t.is_empty()) else {
            return;
        };
        let part = event["summary_index"]
            .as_u64()
            .or_else(|| event["content_index"].as_u64())
            .unwrap_or_default();
        let start = thought.start;
        let new_part = thought.last_part.replace(part) != Some(part);
        if new_part && self.preview.messages.contains_key(&(start, true)) {
            self.preview.delta(start, true, &format!("\n\n{text}"));
        } else {
            self.preview.delta(start, true, text);
        }
    }

    fn event(&mut self, data: &str) -> Result<Option<Response>> {
        let data = data.trim_end();
        ensure!(data != "[DONE]", "stream ended before response.completed");
        let mut event: Value = serde_json::from_str(data).context("invalid Responses event")?;
        let kind = event["type"].as_str().unwrap_or_default();
        let index = event["output_index"].as_u64().unwrap_or_default() as usize;
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(text) = event["delta"].as_str() {
                    self.preview.delta(index, false, text);
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.thought_delta(index, &event)
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                self.preview.arguments(index, &event)
            }
            "response.output_item.added" | "response.output_item.done" => {
                let done = kind == "response.output_item.done";
                if event["item"]["type"] == "reasoning" {
                    self.thought(index);
                } else if event["item"]["type"] == "function_call" {
                    self.preview.tool(index, &event["item"], done);
                }
                if done {
                    self.done.insert(index, event["item"].take());
                }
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
                return self.finish(event["response"].take(), incomplete).map(Some);
            }
            _ => {}
        }
        Ok(None)
    }

    // Take the final response by value: its output can carry large encrypted reasoning.
    fn finish(&mut self, mut response: Value, incomplete: bool) -> Result<Response> {
        ensure!(response.is_object(), "invalid final Responses payload");
        // Some providers stream items but omit them from the final output.
        let mut output: Vec<(usize, Value)> = match response["output"].take() {
            Value::Array(output) if !output.is_empty() => output.into_iter().enumerate().collect(),
            _ => std::mem::take(&mut self.done).into_iter().collect(),
        };
        ensure!(incomplete || !output.is_empty(), "empty model response");
        let mut refused = false;
        let mut items = Vec::with_capacity(output.len());
        // The final output determines the groups. The first streamed item may
        // follow one or more items that had no deltas.
        for group in output.chunk_by_mut(|(_, a), (_, b)| ResponseItem::same_thought(a, b)) {
            let item = &group[0].1;
            let acp_id = match item["type"].as_str() {
                Some("function_call") => {
                    ensure!(item["call_id"].is_string(), "missing call_id");
                    id()
                }
                Some("message" | "reasoning") => {
                    refused |= group.iter().any(|(_, item)| {
                        item["content"]
                            .as_array()
                            .is_some_and(|parts| parts.iter().any(|p| p["type"] == "refusal"))
                    });
                    let thought = item["type"] == "reasoning";
                    group
                        .iter()
                        .find_map(|(index, _)| self.preview.messages.get(&(*index, thought)))
                        .cloned()
                        .unwrap_or_else(id)
                }
                other => bail!("unsupported Responses output: {other:?}"),
            };
            for (_, item) in group {
                items.push(ResponseItem {
                    acp_id: acp_id.clone(),
                    item: item.take(),
                });
            }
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

const TIMED_OUT: &str = "Responses request timed out";

fn stream_error(error: reqwest::Error) -> io::Error {
    if error.is_timeout() {
        io::Error::new(io::ErrorKind::TimedOut, TIMED_OUT)
    } else {
        io::Error::other(error)
    }
}

pub async fn stream(
    settings: &Settings,
    request: reqwest::Request,
    events: &Events,
) -> Result<(Response, Preview)> {
    // Cloning a buffered JSON request shares the serialized bytes, including
    // hydrated media. Never rebuild a step or rerun its tools on retry.
    let mut backoff = backoff(settings.max_retries);
    loop {
        let req = request
            .try_clone()
            .context("cannot clone Responses request")?;
        let (delay, reason) = match (backoff.next(), settings.http.execute(req).await) {
            (delay, Err(e)) if e.is_timeout() => (delay.context(TIMED_OUT)?, TIMED_OUT.to_owned()),
            (Some(delay), Err(e)) if e.is_request() => {
                (delay, "Responses request failed".to_owned())
            }
            (_, Err(e)) => return Err(e).context("Responses request failed"),
            (delay, Ok(response)) if !response.status().is_success() => {
                let Some(delay) = delay.and_then(|d| http_delay(&response, d)) else {
                    return Err(http_error(response).await);
                };
                (delay, format!("Responses HTTP {}", response.status()))
            }
            (delay, Ok(response)) => {
                let bytes = response.bytes_stream().map_err(stream_error);
                let mut lines = StreamReader::new(bytes).lines();
                let mut data = String::new();
                let mut stream = Stream::new(events);
                loop {
                    if let Err(e) = read_event(&mut lines, &mut data).await {
                        // Retry transport failures, not malformed SSE.
                        let Some(delay) = delay.filter(|_| e.kind() != io::ErrorKind::InvalidData)
                        else {
                            return Err(e.into());
                        };
                        let reason = if e.kind() == io::ErrorKind::TimedOut {
                            TIMED_OUT
                        } else {
                            "Responses stream disconnected"
                        };
                        break (delay, reason.to_owned());
                    }
                    if let Some(done) = stream.event(&data)? {
                        return Ok((done, stream.preview));
                    }
                }
            }
        };
        events.notice(&format!(
            "{reason}; retrying in {:.1}s",
            delay.as_secs_f64()
        ));
        tokio::time::sleep(delay).await;
    }
}

const MIN_DELAY_MS: u64 = 1_000;
const MAX_DELAY_MS: u64 = 60_000;

fn backoff(max_retries: usize) -> impl Iterator<Item = Duration> {
    let mut base = MIN_DELAY_MS;
    (0..max_retries).map(move |_| {
        let ms = fastrand::u64(MIN_DELAY_MS.max(base / 2)..=base);
        base = (base * 2).min(MAX_DELAY_MS);
        Duration::from_millis(ms)
    })
}

fn http_delay(response: &reqwest::Response, backoff: Duration) -> Option<Duration> {
    if !matches!(response.status().as_u16(), 408 | 409 | 429 | 500..=599) {
        return None;
    }
    let delay = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|value| retry_after(value, SystemTime::now()))
        .unwrap_or(backoff);
    // Don't retry earlier than requested or block the foreground turn indefinitely.
    (delay <= Duration::from_millis(MAX_DELAY_MS))
        .then_some(delay.max(Duration::from_millis(MIN_DELAY_MS)))
}

fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    httpdate::parse_http_date(value)
        .ok()?
        .duration_since(now)
        .ok()
}

async fn http_error(response: reqwest::Response) -> anyhow::Error {
    let status = response.status();
    let text = match response.text().await {
        Ok(text) => text,
        Err(e) if e.is_timeout() => {
            return anyhow!("Responses HTTP {status}: timed out reading error body");
        }
        Err(_) => String::new(),
    };
    let error = serde_json::from_str::<Value>(&text).unwrap_or_default();
    let message = match error_message(&error) {
        Some(message) => message,
        None if text.trim().is_empty() => "request failed",
        None => text.trim(),
    };
    anyhow!("Responses HTTP {status}: {message}")
}

// A blank line or EOF dispatches the buffered SSE event. Ignore other fields
// and keep-alives; the Responses event type is in the JSON data itself.
async fn read_event(
    lines: &mut Lines<impl AsyncBufRead + Unpin>,
    data: &mut String,
) -> io::Result<()> {
    data.clear();
    while let Some(line) = lines.next_line().await? {
        if let Some(value) = line.strip_prefix("data:") {
            data.push_str(value.trim_start());
            data.push('\n');
        } else if line.is_empty() && !data.is_empty() {
            break;
        }
    }
    if data.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Responses stream disconnected before completion",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_stream() -> Stream {
        Stream::new(&Events {
            sid: "test".into(),
            cursors: false,
            rewind: false,
        })
    }

    fn feed(event: Value) -> Result<Response> {
        test_stream()
            .event(&event.to_string())?
            .context("no final response")
    }

    #[tokio::test]
    async fn sse_skips_keepalives_and_joins_data_until_a_blank_line_or_eof() {
        let input = ": ping\r\n\r\nevent: response.created\r\ndata: first\r\ndata: second\r\n\r\ndata: [DONE]";
        let mut lines = input.as_bytes().lines();
        let mut data = String::new();
        read_event(&mut lines, &mut data).await.unwrap();
        assert_eq!(data.trim_end(), "first\nsecond");
        read_event(&mut lines, &mut data).await.unwrap();
        assert_eq!(data.trim_end(), "[DONE]");
    }

    #[test]
    fn backoff_doubles_before_jitter_and_stays_capped() {
        let mut delays = backoff(128);
        let ramp = [1_000, 2_000, 4_000, 8_000, 16_000, 32_000];
        for i in 0..128 {
            let base = ramp.get(i).copied().unwrap_or(60_000);
            let ms = delays.next().unwrap().as_millis();
            assert!(((base / 2).max(1_000)..=base).contains(&ms));
        }
        assert_eq!(delays.next(), None);
    }

    #[test]
    fn retry_after_accepts_seconds_or_a_future_http_date() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let wait = Duration::from_secs(15);
        assert_eq!(retry_after("15", now), Some(wait));
        assert_eq!(
            retry_after(&httpdate::fmt_http_date(now + wait), now),
            Some(wait)
        );
        assert_eq!(retry_after(&httpdate::fmt_http_date(now - wait), now), None);
        assert_eq!(retry_after("soon", now), None);
    }

    #[test]
    fn empty_output_falls_back_to_done_items_at_their_original_indices() {
        let mut stream = test_stream();
        // Preserve the message ID even with gaps in the provider's indices.
        stream
            .preview
            .messages
            .insert((2, false), "streamed".into());
        for (index, kind) in [(2, "message"), (0, "reasoning")] {
            let done = json!({"type":"response.output_item.done","output_index":index,
                "item":{"type":kind,"content":[]}});
            stream.event(&done.to_string()).unwrap();
        }
        let response = stream.finish(json!({"output":[]}), false).unwrap();
        assert_eq!(response.items[0].item["type"], "reasoning");
        assert_eq!(response.items[1].item["type"], "message");
        assert_eq!(response.items[1].acp_id, "streamed");
        stream.preview.messages.clear();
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
        assert!(test_stream().event("[DONE]").is_err());
    }

    #[test]
    fn compaction_estimates_visible_bytes_and_media_not_wire_encoding() {
        let item = json!({"type":"reasoning", "id":"x".repeat(5000),
            "encrypted_content":"y".repeat(10000), "summary":[{"text":"\n\n\n\n"}]});
        assert_eq!(estimate(&item), 8 + 1);
        let media = json!({"output":[{"type":"input_image", "image_url":"media://example.png"}]});
        assert_eq!(estimate(&media), 8 + 2048);
    }

    #[test]
    fn parses_os_release_pretty_name() {
        assert_eq!(
            parse_pretty_name("NAME=Fedora\nPRETTY_NAME=\"Fedora Linux 45 (WSL)\"\n").as_deref(),
            Some("Fedora Linux 45 (WSL)")
        );
        assert_eq!(
            parse_pretty_name("PRETTY_NAME='Debian \\ GNU/Linux'").as_deref(),
            Some("Debian \\ GNU/Linux")
        );
        assert_eq!(
            parse_pretty_name(r#"PRETTY_NAME="Custom \"OS\" \$1""#).as_deref(),
            Some(r#"Custom "OS" $1"#)
        );
        assert_eq!(
            parse_pretty_name("PRETTY_NAME=Alpine").as_deref(),
            Some("Alpine")
        );
        assert_eq!(
            parse_pretty_name("PRETTY_NAME=first\nPRETTY_NAME=second").as_deref(),
            Some("second")
        );
        assert_eq!(parse_pretty_name("NAME=Linux\n"), None);
        assert_eq!(parse_pretty_name("PRETTY_NAME=\"   \""), None);
        assert_eq!(parse_pretty_name("PRETTY_NAME=\"bad\x07name\""), None);
    }

    #[test]
    fn instructions_embed_supported_modalities_in_agent_media_bullet() {
        let config = |modalities: &[&str]| Config {
            model: "test-model".into(),
            effort: "medium".into(),
            context_window: 10_000,
            modalities: modalities.iter().map(|&s| s.into()).collect(),
        };

        let text_only = instructions(&config(&[]));
        assert!(!text_only.contains("AGENT_MEDIA"));
        assert!(!text_only.contains("Supported inputs:"));

        let multi = instructions(&config(&["image", "audio"]));
        assert!(multi.contains(
            r#"- "$AGENT_MEDIA": Copy media files here to inspect them (supported: image, audio)."#
        ));
        assert!(!multi.contains("Supported inputs:"));
    }
}

use crate::{
    config::{Config, Settings},
    id,
    ledger::{Handoff, Ledger, PromptPrefix, Record, ResponseItem, input_tokens},
    media,
    shell::{DEFAULT_INLINE_BYTES, DEFAULT_TIMEOUT, Output},
    wire::Events,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs, io,
    time::{Duration, SystemTime},
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, Lines};
use tokio_util::io::StreamReader;

const INSTRUCTIONS: &str = r#"Environment:
- "$AGENT_SESSION": Read-only JSONL history of prior steps (including compacted ones), one step per line.
- "$AGENT_SCRATCH": Persistent session directory for temporary files and scripts.
- "$AGENT_MEDIA": Copy supported media files here to inspect them.
- "$AGENT_MCP_SOCKET": When set, use `mcp list` and `mcp --help` for host MCP tools.

Each user prompt is a step; each model response with its tool results is another, followed by [step=… | last_ctx=…]. last_ctx is the input token count reported before the latest model response, so it does not yet include that response, its tool outputs, later prompts, or a just-completed compaction.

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

impl PromptPrefix {
    pub fn new(sid: &str, step_one_guidance: String, config: &Config) -> Self {
        let inputs = std::iter::once("text")
            .chain(config.modalities.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(", ");
        let os = os_name();
        Self {
            instructions: format!(
                "You are running as {} in bash-harness on {os} with no sandbox.\n\n{INSTRUCTIONS}\n\nSupported inputs: {inputs}",
                config.model
            ),
            step_one_guidance,
            tools: vec![bash_tool()],
            prompt_cache_key: sid.to_owned(),
        }
    }

    // Requests and headroom estimates use exactly the same projection. Borrow
    // opaque provider items so estimates never clone encrypted reasoning.
    fn model_input<'a>(&self, record: &'a Record, prior: &[Record]) -> Result<Vec<Cow<'a, Value>>> {
        let mut items = Vec::new();
        match record {
            Record::Prompt { prompt, step, .. } => {
                let mut content = media::model_parts(&prompt.parts);
                if *step == 1 && !self.step_one_guidance.is_empty() {
                    content.insert(0, input_text(&self.step_one_guidance));
                }
                items.push(Cow::Owned(message(content)));
            }
            Record::Response {
                items: response, ..
            } => {
                items.extend(response.iter().map(|data| Cow::Borrowed(&data.item)));
            }
            Record::Result { result, .. } => {
                let mut item = json!({"type":"function_call_output", "call_id":result.call_id});
                item["output"] = if result.output.media.is_empty() {
                    Value::String(result.text())
                } else {
                    Value::Array(with_media(result.text(), &result.output))
                };
                items.push(Cow::Owned(item));
            }
            Record::Compact { handoff, .. } => {
                items.push(Cow::Owned(seed(handoff, handoff.source(prior)?)))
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

fn with_media(text: String, out: &Output) -> Vec<Value> {
    let mut content = media::model_parts(&out.media);
    content.insert(0, input_text(&text));
    content
}

fn seed(handoff: &Handoff, out: &Output) -> Value {
    message(with_media(handoff.summary(out), out))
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
    let mut input = Vec::with_capacity(log.active.len());
    let active = log
        .active
        .iter()
        .map(|&i| (&log.records[i], &log.records[..i]));
    for (record, prior) in active.chain(pending.map(|r| (r, log.records.as_slice()))) {
        for item in prefix.model_input(record, prior)? {
            input.push(match item {
                Cow::Borrowed(provider_item) => provider_item.clone(),
                Cow::Owned(item) => media::hydrate(settings, item)?,
            });
        }
    }
    let mut body = json!({
        "model":log.config.model,"stream":true,"store":false,"include":["reasoning.encrypted_content"],
        "prompt_cache_key":prefix.prompt_cache_key,"reasoning":{"effort":log.config.effort,"summary":"auto"},
        "instructions":prefix.instructions,"tools":prefix.tools,
    });
    // Hydrated input can include many base64 attachments. Move it, don't
    // recursively serialize a second copy through json!.
    body["input"] = Value::Array(input);
    if let Some(limit) = settings.model(&log.config)?.max_output_tokens {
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
            for item in prompt.model_input(record, &log.records[..i])? {
                tail = tail.saturating_add(estimate(&item));
            }
        }
        if let Record::Response { usage, .. } = record
            && let Some(tokens) = input_tokens(usage)
        {
            return Ok(tokens.saturating_add(tail));
        }
    }
    let tool_bytes: usize = prompt.tools.iter().map(|tool| tool.to_string().len()).sum();
    Ok(tail.saturating_add((prompt.instructions.len() + tool_bytes).div_ceil(4)))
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
        footer: step_footer(&log.config, log.step, log.last_input_tokens()),
    };
    let used = prefix_usage(log, compact_after)?
        .saturating_add(estimate(&seed(&handoff, out)))
        .saturating_add(estimate(&footer_message(&handoff.footer)));
    ensure!(
        used <= log.config.context_window - log.config.context_window.div_ceil(10),
        "prefix and handoff too large; use an earlier cut or shorter summary"
    );
    Ok(handoff)
}

pub struct Response {
    pub items: Vec<ResponseItem>,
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
    fn can_retry(&self, error: &io::Error) -> bool {
        // ACP chunks append. Once a delta has been sent, a fresh stream could
        // duplicate visible output. Only retry transport errors, not bad SSE.
        self.ids.is_empty() && error.kind() != io::ErrorKind::InvalidData
    }

    fn event(&mut self, data: &str, events: &Events) -> Result<Option<Response>> {
        let data = data.trim_end();
        ensure!(data != "[DONE]", "stream ended before response.completed");
        let mut event: Value = serde_json::from_str(data).context("invalid Responses event")?;
        let index = event["output_index"].as_u64().unwrap_or_default() as usize;
        let kind = event["type"].as_str().unwrap_or_default();
        let mut delta = |thought| {
            if let Some(text) = event["delta"].as_str() {
                let mid = self.ids.entry(index).or_insert_with(id);
                events.delta(mid, thought, text);
            }
        };
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => delta(false),
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                delta(true)
            }
            "response.output_item.done" => {
                self.done.insert(index, event["item"].take());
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
        let output: Vec<(usize, Value)> = match response["output"].take() {
            Value::Array(output) if !output.is_empty() => output.into_iter().enumerate().collect(),
            _ => std::mem::take(&mut self.done).into_iter().collect(),
        };
        ensure!(incomplete || !output.is_empty(), "empty model response");
        let mut refused = false;
        let mut items = Vec::with_capacity(output.len());
        for (index, item) in output {
            let acp_id = match item["type"].as_str() {
                Some("function_call") => {
                    ensure!(item["call_id"].is_string(), "missing call_id");
                    id()
                }
                Some("message" | "reasoning") => {
                    refused |= item["content"]
                        .as_array()
                        .is_some_and(|parts| parts.iter().any(|p| p["type"] == "refusal"));
                    self.ids.remove(&index).unwrap_or_else(id)
                }
                other => bail!("unsupported Responses output: {other:?}"),
            };
            items.push(ResponseItem { acp_id, item });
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

pub async fn stream(
    settings: &Settings,
    request: reqwest::Request,
    events: &Events,
) -> Result<Response> {
    // Cloning a buffered JSON request shares the serialized bytes, including
    // hydrated media. Never rebuild a step or rerun its tools on retry.
    let mut backoff = backoff(settings.max_retries);
    loop {
        let req = request
            .try_clone()
            .context("cannot clone Responses request")?;
        let (delay, reason) = match (backoff.next(), settings.http.execute(req).await) {
            (Some(delay), Err(e)) if e.is_request() || e.is_timeout() => {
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
                let bytes = response.bytes_stream().map_err(io::Error::other);
                let mut lines = StreamReader::new(bytes).lines();
                let mut data = String::new();
                let mut stream = Stream::default();
                loop {
                    if let Err(e) = read_event(&mut lines, &mut data).await {
                        let Some(delay) = delay.filter(|_| stream.can_retry(&e)) else {
                            return Err(e.into());
                        };
                        break (delay, "Responses stream disconnected".to_owned());
                    }
                    if let Some(done) = stream.event(&data, events)? {
                        return Ok(done);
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

const MAX_DELAY_MS: u64 = 60_000;

fn backoff(max_retries: usize) -> impl Iterator<Item = Duration> {
    let mut base = 500u64;
    (0..max_retries).map(move |_| {
        let ms = fastrand::u64(base.div_ceil(2)..=base);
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
    (delay <= Duration::from_millis(MAX_DELAY_MS)).then_some(delay)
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
    let text = response.text().await.unwrap_or_default();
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
        let ramp = [500, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000];
        for i in 0..128 {
            let base = ramp.get(i).copied().unwrap_or(60_000);
            let ms = delays.next().unwrap().as_millis();
            assert!((base / 2..=base).contains(&ms));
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
        assert_eq!(response.items[1].acp_id, "streamed");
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
}

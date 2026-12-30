//! Responses transport, provisional ACP updates and final output.
use crate::{
    config::Settings,
    id,
    ledger::{ResponseItem, arguments},
    wire::{Events, PREVIEW_INTERVAL},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::TryStreamExt;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io,
    time::{Duration, Instant, SystemTime},
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, Lines};
use tokio_util::io::StreamReader;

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
        let refused = items.iter().any(|data| {
            data.item["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| part["type"] == "refusal"))
        });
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
    // inline attachments. Never rebuild a step or rerun its tools on retry.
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
                // Dropping this attempt's stream clears its preview before the retry notice.
                let mut stream = Stream::new(events);
                let error = loop {
                    if let Err(e) = read_event(&mut lines, &mut data).await {
                        break e;
                    }
                    if let Some(done) = stream.event(&data)? {
                        return Ok((done, stream.preview));
                    }
                };
                // Retry transport failures, not malformed SSE.
                let Some(delay) = delay.filter(|_| error.kind() != io::ErrorKind::InvalidData)
                else {
                    return Err(error.into());
                };
                let reason = if error.kind() == io::ErrorKind::TimedOut {
                    TIMED_OUT
                } else {
                    "Responses stream disconnected"
                };
                (delay, reason.to_owned())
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
    use serde_json::json;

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
}

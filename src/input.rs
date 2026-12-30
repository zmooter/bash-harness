//! Stable model input and compaction. Estimate the same items that requests send.
use crate::{
    config::{Config, Settings},
    id,
    ledger::{Handoff, Ledger, Record, input_tokens},
    media::{Attachments, input_text},
    shell::{DEFAULT_INLINE_BYTES, DEFAULT_TIMEOUT, OUTPUT_LIMIT, Output},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{borrow::Cow, fs};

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
    text.lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix("PRETTY_NAME="))
        .map(unquote_os_release)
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

// Requests and headroom estimates use exactly the same projection. Borrow
// opaque provider items so estimates never clone encrypted reasoning.
fn model_input<'a>(
    log: &Ledger,
    index: usize,
    record: &'a Record,
    attachments: Attachments<'_>,
) -> Result<Vec<Cow<'a, Value>>> {
    let mut items = Vec::new();
    match record {
        Record::Prompt { prompt, step, .. } => {
            let mut content = attachments.model_parts(log.config(), &prompt.parts)?;
            let guidance = &log.meta().step_one_guidance;
            if *step == 1 && !guidance.is_empty() {
                content.insert(0, input_text(guidance));
            }
            items.push(Cow::Owned(message(content)));
        }
        Record::Response {
            items: response, ..
        } => {
            let current = log.in_current_config(index);
            items.extend(
                response
                    .iter()
                    .filter(|data| current || data.item["type"] != "reasoning")
                    .map(|data| Cow::Borrowed(&data.item)),
            );
        }
        Record::Result { result, .. } => {
            let mut item = json!({"type":"function_call_output", "call_id":result.call_id});
            let mut content = attachments.model_parts(log.config(), &result.output.media)?;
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
            let out = handoff.source(&log.records[..index])?;
            items.push(Cow::Owned(seed(log.config(), handoff, out, attachments)?));
        }
        _ => unreachable!("only active records have model input"),
    }
    if let Some(footer) = record.footer() {
        items.push(Cow::Owned(footer_message(footer)));
    }
    Ok(items)
}

fn message(content: Vec<Value>) -> Value {
    let mut item = json!({"type":"message", "role":"user"});
    item["content"] = Value::Array(content);
    item
}

fn footer_message(footer: &str) -> Value {
    message(vec![input_text(footer)])
}

fn seed(
    config: &Config,
    handoff: &Handoff,
    out: &Output,
    attachments: Attachments<'_>,
) -> Result<Value> {
    let mut content = attachments.model_parts(config, &out.media)?;
    content.insert(0, input_text(&handoff.summary(out)));
    Ok(message(content))
}

pub fn bash_tool() -> Value {
    json!({
        "type": "function", "name": "bash", "strict": false,
        "description": "Run a fresh bash -c in the session working directory with stdin from /dev/null. \
            Calls in a batch run sequentially. Background jobs can outlive the call; \
            redirect their output and clean them up when done.",
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Bash command to execute."},
                "timeout_sec": {
                    "type": "number", "exclusiveMinimum": 0, "default": DEFAULT_TIMEOUT.as_secs(),
                    "description": "Time limit in seconds. A timeout terminates the process group \
                        and returns partial output."
                },
                "max_inline_bytes": {
                    "type": "integer", "minimum": 0, "maximum": OUTPUT_LIMIT, "default": DEFAULT_INLINE_BYTES,
                    "description": "Maximum combined stdout and stderr bytes returned inline. On overflow, \
                        return the head, tail, and path to a log file. Zero suppresses inline output."
                },
                "compact_after": {
                    "type": "integer", "minimum": 0,
                    "description": "Keep history through this completed active step (0 keeps none). \
                        Replace the rest with a handoff consisting of the command's combined output and media. \
                        Requires exit 0 and complete output within max_inline_bytes. \
                        Success skips remaining calls in this batch."
                }
            },
            "required": ["command"], "additionalProperties": false
        }
    })
}

pub fn request(
    settings: &Settings,
    log: &Ledger,
    pending: Option<&Record>,
) -> Result<reqwest::Request> {
    let meta = log.meta();
    let config = log.config();
    let mut input = Vec::with_capacity(log.active.len());
    let active = log.active.iter().map(|&i| (i, &log.records[i]));
    for (index, record) in active.chain(pending.map(|r| (log.records.len(), r))) {
        let items = model_input(log, index, record, Attachments::Inline(settings))?;
        input.extend(items.into_iter().map(Cow::into_owned));
    }
    let mut body = json!({
        "model": config.model, "stream": true, "store": false,
        "include": ["reasoning.encrypted_content"],
        "prompt_cache_key": meta.prompt_cache_key,
        "reasoning": {"effort": config.effort, "summary": "auto"},
        "instructions": log.instructions(), "tools": meta.tools,
    });
    // Input can include many base64 attachments. Move it, don't recursively
    // serialize a second copy through json!.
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
    let attachments = ["content", "output"]
        .into_iter()
        .filter_map(|field| item[field].as_array())
        .flatten()
        .filter(|part| {
            matches!(
                part["type"].as_str(),
                Some("input_image" | "input_audio" | "input_video")
            )
        })
        .count();
    bytes(item).div_ceil(4) + 8 + 2048 * attachments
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
    let keep = log.through(after).len();
    let mut tail = 0usize;
    for (pos, &i) in log.active.iter().take(keep + 1).enumerate().rev() {
        let record = &log.records[i];
        if pos < keep {
            for item in model_input(log, i, record, Attachments::Estimate)? {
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
    let tool_bytes: usize = log
        .meta()
        .tools
        .iter()
        .map(|tool| tool.to_string().len())
        .sum();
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
    let prefix = prefix_usage(log, compact_after)?;
    let summary = seed(log.config(), &handoff, out, Attachments::Estimate)?;
    let used = prefix
        .saturating_add(estimate(&summary))
        .saturating_add(estimate(&footer_message(&handoff.footer)));
    let window = log.config().context_window;
    ensure!(
        used <= window - window.div_ceil(10),
        "prefix and handoff too large; use an earlier cut or shorter summary"
    );
    Ok(handoff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_estimates_visible_bytes_and_media_not_wire_encoding() {
        let item = json!({"type":"reasoning", "id":"x".repeat(5000),
            "encrypted_content":"y".repeat(10000), "summary":[{"text":"\n\n\n\n"}]});
        assert_eq!(estimate(&item), 8 + 1);
        let media = json!({"output":[{"type":"input_image"}]});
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

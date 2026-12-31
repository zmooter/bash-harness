//! Stable model input and compaction.
use crate::{
    config::{Config, Settings},
    id,
    ledger::{Handoff, Ledger, Record, ResponseItem},
    media::{input_text, model_parts},
    shell::{DEFAULT_INLINE_BYTES, DEFAULT_TIMEOUT, OUTPUT_LIMIT, Output},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::fs;

const SWITCH_NOTICE: &str = "[Model or reasoning effort changed. Earlier reasoning was omitted, unsupported earlier attachments appear as placeholders, and earlier last_ctx meters reflect previous settings.]";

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
        "You are running as {} (effort: {}) in bash-harness on {os} with no sandbox.\n\n{ENV_INSTRUCTIONS}{media}\n\n{STEP_INSTRUCTIONS}",
        config.model, config.effort
    )
}

fn model_input(
    settings: &Settings,
    log: &Ledger,
    index: usize,
    record: &Record,
) -> Result<Vec<Value>> {
    let mut items = Vec::new();
    match record {
        Record::Prompt { prompt, step, .. } => {
            let mut content = model_parts(settings, log.config(), &prompt.parts)?;
            let guidance = &log.meta().step_one_guidance;
            if *step == 1 && !guidance.is_empty() {
                content.insert(0, input_text(guidance));
            }
            items.push(message(content));
        }
        Record::Response {
            items: response, ..
        } => {
            if log.in_current_config(index) {
                items.extend(response.iter().map(|data| data.item.clone()));
            } else {
                items.extend(response.iter().filter_map(previous_input));
            }
        }
        Record::Result { result, .. } => {
            let mut item = json!({"type":"function_call_output", "call_id":result.call_id});
            let mut content = model_parts(settings, log.config(), &result.output.media)?;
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
            items.push(item);
        }
        Record::Compact { handoff, .. } => {
            let out = handoff.source(&log.records[..index])?;
            items.push(seed(settings, log.config(), handoff, out)?);
        }
        _ => unreachable!("only active records have model input"),
    }
    if let Some(footer) = record.footer() {
        items.push(footer_message(footer));
    }
    Ok(items)
}

// Provider output IDs can require the original reasoning item. Replay older
// responses as fresh inputs, keeping only call_id to link calls and results.
fn previous_input(data: &ResponseItem) -> Option<Value> {
    let item = &data.item;
    match item["type"].as_str() {
        Some("reasoning") => None,
        Some("message") => {
            let text = data.message_text().collect::<Vec<_>>().join("\n");
            let mut msg = json!({"type":"message", "role":"assistant", "content":text});
            if let Some(phase) = item["phase"].as_str() {
                msg["phase"] = json!(phase);
            }
            Some(msg)
        }
        Some("function_call") => {
            let mut call =
                json!({"type":"function_call", "call_id":item["call_id"], "name":item["name"]});
            call["arguments"] = match &item["arguments"] {
                Value::String(_) => item["arguments"].clone(),
                args => Value::String(args.to_string()),
            };
            Some(call)
        }
        _ => unreachable!("validated Responses output"),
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

fn seed(settings: &Settings, config: &Config, handoff: &Handoff, out: &Output) -> Result<Value> {
    let mut content = model_parts(settings, config, &out.media)?;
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
    let split = log.active.partition_point(|&i| !log.in_current_config(i));
    for &index in &log.active[..split] {
        input.extend(model_input(settings, log, index, &log.records[index])?);
    }
    if split > 0 {
        input.push(footer_message(SWITCH_NOTICE));
    }
    let post = log.active[split..].iter().map(|&i| (i, &log.records[i]));
    for (index, record) in post.chain(pending.map(|r| (log.records.len(), r))) {
        input.extend(model_input(settings, log, index, record)?);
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

pub fn handoff(log: &Ledger, compact_after: u64, terminal_id: &str) -> Handoff {
    Handoff {
        compact_after,
        compaction_id: id(),
        terminal_id: terminal_id.into(),
        heading: format!("Handoff from step {}:\n", log.step),
        footer: step_footer(log.config(), log.step, log.last_input_tokens()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

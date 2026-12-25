use crate::{
    config::Settings,
    ledger::{Handoff, Item, Ledger, Record},
    media,
};
use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    io::{self, Write},
    path::Path,
};

pub fn send(msg: Value) {
    let mut stdout = io::stdout().lock();
    if writeln!(stdout, "{msg}")
        .and_then(|_| stdout.flush())
        .is_err()
    {
        eprintln!("ACP stdout closed");
    }
}

#[derive(Clone)]
pub struct Events {
    pub sid: String,
    pub cursors: bool,
    pub rewind: bool,
}

impl Events {
    pub fn update(&self, update: Value) {
        let mut msg =
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":self.sid}});
        msg["params"]["update"] = update;
        send(msg);
    }

    pub fn notice(&self, message: &str) {
        self.update(json!({"sessionUpdate":"notice","severity":"warning","title":message}));
    }

    // Recovery and ledger replacement can succeed with warnings.
    pub fn notices(&self, log: &mut Ledger) {
        for notice in log.notices.drain(..) {
            self.notice(&notice);
        }
    }

    pub fn title(&self, title: &str) {
        self.update(json!({"sessionUpdate":"session_info_update", "title":title}));
    }

    pub fn usage(&self, used: usize, size: usize) {
        self.update(json!({"sessionUpdate":"usage_update","used":used,"size":size}));
    }

    pub fn delta(&self, mid: &str, thought: bool, text: &str) {
        self.update(json!({
            "sessionUpdate": if thought { "agent_thought_chunk" } else { "agent_message_chunk" },
            "messageId": mid, "content": {"type":"text", "text":text}
        }));
    }

    pub fn user(&self, message_id: &str, cursor: Option<&str>, content: Vec<Value>) {
        let mut message = json!({"sessionUpdate":"user_message","messageId":message_id});
        message["content"] = Value::Array(content);
        self.update(message);
        if self.cursors
            && let Some(cursor_id) = cursor
        {
            let mut caps = json!({"fork":{}});
            if self.rewind {
                caps["rewind"] = json!({});
            }
            self.update(json!({
                "sessionUpdate": "cursor_update", "cursorId": cursor_id, "capabilities": caps,
                "anchor": {"type":"user_message", "messageId":message_id, "position":"before"}
            }));
        }
    }

    pub fn agent(&self, data: &Item) {
        let item = &data.item;
        let thought = item["type"] == "reasoning";
        let field = if thought && item["summary"].as_array().is_some_and(|s| !s.is_empty()) {
            "summary"
        } else {
            "content"
        };
        let parts: Vec<_> = item[field]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                let text = p["text"].as_str().or(p["refusal"].as_str())?;
                Some(json!({"type":"text","text":text}))
            })
            .collect();
        if !parts.is_empty() {
            self.update(json!({
                "sessionUpdate": if thought { "agent_thought" } else { "agent_message" },
                "messageId": data.message_id, "content": parts
            }));
        }
    }

    pub fn tool(&self, data: &Item, cwd: &Path, args: &Value, live: bool) {
        let caps = if live {
            json!({"cancel":{}})
        } else {
            json!({})
        };
        let command = args["command"].as_str().unwrap_or_default();
        // Link the terminal first so clients don't project it as a standalone command.
        self.update(json!({
            "sessionUpdate": "tool_call_update", "toolCallId": data.item["call_id"],
            "kind": "execute", "name": data.item["name"],
            "title": command.trim_start().lines().next().unwrap_or("bash"),
            "status": "in_progress", "rawInput": args, "capabilities": caps,
            "content": [{"type":"terminal", "terminalId":data.terminal_id}]
        }));
        self.update(json!({
            "sessionUpdate": "terminal_update", "terminalId": data.terminal_id,
            "command": command, "cwd": cwd, "capabilities": caps
        }));
    }

    pub fn finished(&self, data: &Item) -> Result<()> {
        let terminal = data
            .terminal_id
            .as_deref()
            .context("missing terminal ID in ledger")?;
        let text = match &data.item["output"] {
            Value::String(text) => Cow::Borrowed(text.as_str()),
            Value::Array(parts) => Cow::Owned(
                parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => anyhow::bail!("invalid command output in ledger"),
        };
        self.update(json!({
            "sessionUpdate": "terminal_output_chunk", "terminalId": terminal,
            "data": B64.encode(text.as_bytes())
        }));
        self.update(json!({
            "sessionUpdate": "terminal_update", "terminalId": terminal,
            "capabilities": null, "exitStatus": {"exitCode":data.exit_code}
        }));
        let status = match data.status.as_deref() {
            Some("skipped") => Some("cancelled"),
            status => status,
        };
        self.update(json!({
            "sessionUpdate": "tool_call_update", "toolCallId": data.item["call_id"],
            "status": status, "capabilities": null, "rawOutput": text
        }));
        Ok(())
    }

    pub fn resume(&self, settings: &Settings, log: &Ledger, replay: bool) -> Result<()> {
        if replay {
            self.replay(settings, log)?;
        }
        if let Some(title) = log.title() {
            self.title(title);
        }
        if let Some(used) = log.last_input_tokens() {
            self.usage(used, log.config.context_window);
        }
        Ok(())
    }

    fn replay(&self, settings: &Settings, log: &Ledger) -> Result<()> {
        for &i in &log.history {
            match &log.records[i] {
                Record::Item { data, .. } => match data.item["type"].as_str() {
                    Some("function_call") => self.tool(data, &log.cwd, &arguments(data), false),
                    Some("function_call_output") => self.finished(data)?,
                    _ if data.item["role"] == "user" => {
                        let mid = data.message_id.as_deref().context("missing message ID")?;
                        let cursor = data
                            .cursor_id
                            .as_deref()
                            .filter(|_| log.active.binary_search(&i).is_ok());
                        self.user(mid, cursor, media::replay(settings, &data.item)?);
                    }
                    _ => self.agent(data),
                },
                Record::Compact { handoff, .. } => self.update(compacted(handoff)),
                _ => {}
            }
        }
        self.update(json!({"sessionUpdate":"replay_complete"}));
        Ok(())
    }
}

pub fn compacted(handoff: &Handoff) -> Value {
    json!({"sessionUpdate":"compaction_update","compactionId":handoff.compaction_id,"status":"completed",
        "summary":[{"type":"text","text":handoff.seed["content"][0]["text"]}]})
}

pub fn arguments(call: &Item) -> Value {
    let raw = &call.item["arguments"];
    if let Some(s) = raw.as_str() {
        serde_json::from_str(s).unwrap_or_default()
    } else {
        raw.clone()
    }
}

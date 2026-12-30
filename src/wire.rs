use crate::{
    config::Settings,
    ledger::{CommandResult, Handoff, Ledger, Record, ResponseItem},
    media,
    shell::Status,
};
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::Path,
    time::Duration,
};

pub const PREVIEW_INTERVAL: Duration = Duration::from_millis(100);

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

    // ACP distinguishes null (clear a stale count) from an omitted field.
    pub fn context(&self, log: &Ledger) {
        self.update(json!({
            "sessionUpdate":"usage_update",
            "used":log.last_input_tokens(), "size":log.config().context_window
        }));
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

    pub fn message(&self, mid: &str, thought: bool, parts: Vec<Value>) {
        self.update(json!({
            "sessionUpdate": if thought { "agent_thought" } else { "agent_message" },
            "messageId": mid, "content": parts
        }));
    }

    pub fn agent(&self, group: &[ResponseItem]) -> bool {
        let thought = group[0].item["type"] == "reasoning";
        let texts = group.iter().flat_map(|data| {
            let item = &data.item;
            let field = if thought && item["summary"].as_array().is_some_and(|s| !s.is_empty()) {
                "summary"
            } else {
                "content"
            };
            item[field]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["text"].as_str().or(p["refusal"].as_str()))
        });
        let parts: Vec<_> = if thought {
            let text = texts
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            if text.is_empty() {
                return false;
            }
            vec![json!({"type":"text","text":text})]
        } else {
            texts
                .map(|text| json!({"type":"text","text":text}))
                .collect()
        };
        if parts.is_empty() {
            return false;
        }
        self.message(&group[0].acp_id, thought, parts);
        true
    }

    pub fn pending_tool(&self, call_id: &str, name: &str, args: &impl serde::Serialize) {
        self.update(json!({
            "sessionUpdate":"tool_call_update", "toolCallId":call_id,
            "name":name, "kind":"execute", "title":name, "status":"pending", "rawInput":args
        }));
    }

    pub fn abandon_tool(&self, call_id: &str) {
        self.update(json!({
            "sessionUpdate":"tool_call_update", "toolCallId":call_id,
            "status":"cancelled", "rawInput":null
        }));
    }

    pub fn tool(&self, data: &ResponseItem, cwd: &Path, args: &Value, live: bool) {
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
            "content": [{"type":"terminal", "terminalId":data.acp_id}]
        }));
        self.update(json!({
            "sessionUpdate": "terminal_update", "terminalId": data.acp_id,
            "command": command, "cwd": cwd, "capabilities": caps
        }));
    }

    pub fn terminal_chunk(&self, terminal: &str, bytes: &[u8]) {
        self.update(json!({
            "sessionUpdate":"terminal_output_chunk", "terminalId":terminal, "data":B64.encode(bytes)
        }));
    }

    pub fn finished(&self, result: &CommandResult) {
        let terminal = &result.terminal_id;
        let mut text = result.text();
        for part in &result.output.media {
            if let media::Part::Media { label, .. } = part {
                text.push('\n');
                text.push_str(label);
            }
        }
        // Replace the live prefix (if any) with the same rendered result as replay.
        let mut snapshot = json!({
            "sessionUpdate": "terminal_update", "terminalId": terminal,
            "output": {}, "capabilities": null, "exitStatus": {"exitCode":result.output.code}
        });
        snapshot["output"]["data"] = B64.encode(&text).into();
        self.update(snapshot);
        let status = match result.output.status {
            Status::Skipped => Status::Cancelled,
            status => status,
        };
        let mut update = json!({
            "sessionUpdate": "tool_call_update", "toolCallId": result.call_id,
            "status": status, "capabilities": null, "rawOutput": {}
        });
        // Move the potentially large output rather than copying it into nested json! calls.
        update["rawOutput"]["output"] = text.into();
        if let Some(code) = result.output.code {
            update["rawOutput"]["exitCode"] = code.into();
        }
        self.update(update);
    }

    pub fn resume(&self, settings: &Settings, log: &mut Ledger, replay: bool) -> Result<()> {
        if replay {
            self.replay(settings, log)?;
        }
        // Recovery notices are live updates, so they must follow replay_complete.
        self.notices(log);
        if let Some(title) = log.title() {
            self.title(title);
        }
        self.context(log);
        Ok(())
    }

    fn replay(&self, settings: &Settings, log: &Ledger) -> Result<()> {
        for &i in &log.history {
            match &log.records[i] {
                Record::Prompt { prompt, .. } => {
                    let cursor = log
                        .active
                        .binary_search(&i)
                        .is_ok()
                        .then_some(prompt.cursor_id.as_str());
                    self.user(
                        &prompt.message_id,
                        cursor,
                        media::replay(settings, &prompt.parts)?,
                    );
                }
                Record::Response { items, .. } => {
                    for group in ResponseItem::groups(items) {
                        let data = &group[0];
                        if data.is_call() {
                            self.tool(data, &log.meta().cwd, &data.arguments(), false);
                        } else {
                            self.agent(group);
                        }
                    }
                }
                Record::Result { result, .. } => self.finished(result),
                Record::Compact { handoff, .. } => {
                    self.update(compacted(handoff, &log.records[..i])?)
                }
                _ => {}
            }
        }
        self.update(json!({"sessionUpdate":"replay_complete"}));
        Ok(())
    }
}

pub fn compacted(handoff: &Handoff, prior: &[Record]) -> Result<Value> {
    let summary = handoff.summary(handoff.source(prior)?);
    Ok(
        json!({"sessionUpdate":"compaction_update","compactionId":handoff.compaction_id,"status":"completed",
        "summary":[{"type":"text","text":summary}]}),
    )
}

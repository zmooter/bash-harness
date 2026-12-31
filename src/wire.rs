use crate::{
    config::Settings,
    ledger::{CommandResult, Handoff, Ledger, Record, ResponseItem},
    media,
    responses::Drafts,
    shell::Status,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::HashSet,
    io::{self, Write},
    path::Path,
    rc::Rc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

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

pub struct Events {
    sid: String,
    pub rewind: bool,
    pub drafts: RefCell<Drafts>,
    terminal: RefCell<Option<Terminal>>,
}

// Only the running command can be cancelled or have a live prefix.
struct Terminal {
    id: String,
    cancel: CancellationToken,
    prefix: Vec<u8>,
}

impl Events {
    pub fn new(sid: String, rewind: bool) -> Rc<Self> {
        Rc::new(Self {
            sid,
            rewind,
            drafts: RefCell::default(),
            terminal: RefCell::default(),
        })
    }

    pub fn cancel_call(&self, id: &str) -> Result<()> {
        let active = self.terminal.borrow();
        let target = active
            .as_ref()
            .filter(|t| t.id == id)
            .context("no matching running command")?;
        target.cancel.cancel();
        Ok(())
    }

    pub fn update(&self, update: Value) {
        let mut msg =
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":self.sid}});
        msg["params"]["update"] = update;
        send(msg);
    }

    pub fn running(&self) {
        self.update(json!({"sessionUpdate":"state_update","state":"running"}));
    }

    pub fn idle(&self, reason: Option<&str>, error: Option<acp::v2::Error>) {
        let mut update = json!({"sessionUpdate":"state_update","state":"idle"});
        if let Some(reason) = reason {
            update["stopReason"] = reason.into();
        }
        if let Some(error) = error {
            update["error"] = json!(error);
        }
        self.update(update);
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
            "used":log.context_tokens(), "size":log.selected().context_window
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
        if let Some(cursor_id) = cursor {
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

    pub fn agent(&self, group: &[ResponseItem]) -> bool {
        let thought = group[0].item["type"] == "reasoning";
        let texts = group.iter().flat_map(ResponseItem::message_text);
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
        self.update(message(&group[0].acp_id, thought, parts));
        true
    }

    pub fn saved_tool(&self, data: &ResponseItem) {
        self.update(pending(
            &data.acp_id,
            data.item["name"].as_str().unwrap_or("bash"),
            &data.arguments(),
        ));
    }

    pub fn abandon_tool(&self, call_id: &str) {
        self.update(json!({
            "sessionUpdate":"tool_call_update", "toolCallId":call_id,
            "status":"cancelled", "rawInput":null
        }));
    }

    // The process exited but its result couldn't be committed. Do not leave
    // a cancellable terminal or an in-progress tool on a failed turn.
    pub fn unsaved_tool(&self, id: &str) {
        self.terminal.take();
        self.update(json!({"sessionUpdate":"terminal_update", "terminalId":id,
            "exitStatus":{}, "capabilities":null}));
        self.update(json!({"sessionUpdate":"tool_call_update", "toolCallId":id,
            "status":"failed", "capabilities":null}));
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
            "sessionUpdate": "tool_call_update", "toolCallId": data.acp_id,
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

    pub fn start_terminal(&self, id: &str, cancel: CancellationToken) {
        self.terminal.replace(Some(Terminal {
            id: id.into(),
            cancel,
            prefix: Vec::new(),
        }));
    }

    pub fn terminal_chunk(&self, bytes: &[u8]) {
        let mut current = self.terminal.borrow_mut();
        let terminal = current.as_mut().expect("output from a running terminal");
        terminal.prefix.extend_from_slice(bytes);
        self.update(json!({
            "sessionUpdate":"terminal_output_chunk", "terminalId":terminal.id, "data":B64.encode(bytes)
        }));
    }

    pub fn finished(&self, result: &CommandResult) {
        self.terminal.take();
        self.result_snapshot(result);
    }

    fn result_snapshot(&self, result: &CommandResult) {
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
            "sessionUpdate": "tool_call_update", "toolCallId": result.terminal_id,
            "status": status, "capabilities": null, "rawOutput": {}
        });
        // Move the potentially large output rather than copying it into nested json! calls.
        update["rawOutput"]["output"] = text.into();
        if let Some(code) = result.output.code {
            update["rawOutput"]["exitCode"] = code.into();
        }
        self.update(update);
    }

    pub fn resume(
        &self,
        settings: &Settings,
        log: &mut Ledger,
        cwd: &Path,
        replay: bool,
    ) -> Result<()> {
        ensure!(cwd == log.meta().cwd, "resume cwd must match saved session");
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
        let current = self.terminal.borrow();
        let finished: HashSet<_> = log
            .history
            .iter()
            .filter_map(|&i| match &log.records[i] {
                Record::Result { result, .. } => Some(&result.terminal_id),
                _ => None,
            })
            .collect();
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
                Record::Response { items, cwd, .. } => {
                    // First appearance fixes timeline order, not the arrival of final snapshots.
                    let mut groups: Vec<_> = ResponseItem::groups(items).collect();
                    groups.sort_by_key(|g| g[0].preview_order.unwrap_or(usize::MAX));
                    for group in groups {
                        let data = &group[0];
                        if !data.is_call() {
                            self.agent(group);
                        } else if finished.contains(&data.acp_id) {
                            self.tool(data, cwd, &data.arguments(), false);
                        } else if let Some(terminal) = current.as_ref()
                            && terminal.id == data.acp_id
                        {
                            self.tool(data, cwd, &data.arguments(), true);
                            self.update(json!({"sessionUpdate":"terminal_update","terminalId":terminal.id,"output":{"data":B64.encode(&terminal.prefix)}}));
                        } else {
                            self.saved_tool(data);
                        }
                    }
                }
                Record::Result { result, .. } => self.result_snapshot(result),
                Record::Compact { handoff, .. } => {
                    self.update(compacted(handoff, &log.records[..i])?)
                }
                _ => {}
            }
        }
        self.drafts.borrow().replay(self);
        self.update(json!({"sessionUpdate":"replay_complete"}));
        Ok(())
    }
}

pub fn message(mid: &str, thought: bool, parts: Vec<Value>) -> Value {
    json!({
        "sessionUpdate": if thought { "agent_thought" } else { "agent_message" },
        "messageId": mid, "content": parts
    })
}

pub fn pending(call_id: &str, name: &str, args: &Value) -> Value {
    json!({"sessionUpdate":"tool_call_update", "toolCallId":call_id,
        "name":name, "kind":"execute", "title":name, "status":"pending", "rawInput":args})
}

pub fn compacted(handoff: &Handoff, prior: &[Record]) -> Result<Value> {
    let summary = handoff.summary(handoff.source(prior)?);
    Ok(
        json!({"sessionUpdate":"compaction_update","compactionId":handoff.compaction_id,"status":"completed",
        "summary":[{"type":"text","text":summary}]}),
    )
}

use crate::{
    config::Settings,
    ledger::{Item, Ledger, Record},
    media,
};
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, Read, Write},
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
        send(
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":self.sid,"update":update}}),
        );
    }

    pub fn notice(&self, message: &str) {
        self.update(json!({"sessionUpdate":"notice","severity":"warning","title":message}));
    }

    pub fn usage(&self, used: usize, size: usize) {
        self.update(json!({"sessionUpdate":"usage_update","used":used,"size":size}));
    }

    pub fn delta(&self, mid: &str, thought: bool, text: &str) {
        self.update(
            json!({"sessionUpdate":if thought {"agent_thought_chunk"} else {"agent_message_chunk"},
            "messageId":mid,"content":{"type":"text","text":text}}),
        );
    }

    pub fn message(&self, settings: &Settings, data: &Item, cursor: bool) -> Result<()> {
        let item = &data.item;
        if item["role"] == "user" {
            let parts = match &item["content"] {
                Value::Array(parts) => media::replay(settings, parts)?,
                Value::String(text) => vec![json!({"type":"text","text":text})],
                _ => anyhow::bail!("invalid user message in ledger"),
            };
            self.update(
                json!({"sessionUpdate":"user_message","messageId":data.message_id,"content":parts}),
            );
            if self.cursors && cursor {
                let mut caps = json!({"fork":{}});
                if self.rewind {
                    caps["rewind"] = json!({});
                }
                self.update(json!({"sessionUpdate":"cursor_update","cursorId":data.cursor_id,"capabilities":caps,
                    "anchor":{"type":"user_message","messageId":data.message_id,"position":"before"}}));
            }
        } else {
            let thought = item["type"] == "reasoning";
            let field = if thought && item["summary"].is_array() {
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
                self.update(json!({"sessionUpdate":if thought {"agent_thought"} else {"agent_message"},"messageId":data.message_id,"content":parts}));
            }
        }
        Ok(())
    }

    pub fn tool(&self, data: &Item, cwd: &Path, args: &Value, live: bool) {
        let caps = if live {
            json!({"cancel":{}})
        } else {
            json!({})
        };
        let command = args["command"].as_str().unwrap_or_default();
        // Link the terminal first so clients don't project it as a standalone command.
        self.update(
            json!({"sessionUpdate":"tool_call_update","toolCallId":data.item["call_id"],
            "kind":"execute","name":"bash","title":command,"status":"in_progress","rawInput":args,
            "content":[{"type":"terminal","terminalId":data.terminal_id}],"capabilities":caps}),
        );
        self.update(
            json!({"sessionUpdate":"terminal_update","terminalId":data.terminal_id,
            "command":command,"cwd":cwd,"capabilities":caps}),
        );
    }

    pub fn chunk(&self, terminal: &str, bytes: &[u8]) {
        self.update(json!({"sessionUpdate":"terminal_output_chunk","terminalId":terminal,"data":B64.encode(bytes)}));
    }

    pub fn finished(&self, data: &Item, replay: bool) -> Result<()> {
        let Some(terminal) = data.terminal_id.as_deref() else {
            anyhow::bail!("missing terminal ID in ledger")
        };
        let output = &data.item["output"];
        let text = output
            .as_str()
            .or_else(|| output.get(0)?["text"].as_str())
            .unwrap_or_default();
        if replay {
            if let Some(path) = &data.spill_path
                && let Ok(mut file) = File::open(path)
            {
                let mut buf = [0; 8192];
                loop {
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    self.chunk(terminal, &buf[..n]);
                }
            } else if let Some(encoded) = &data.terminal_data {
                self.update(json!({"sessionUpdate":"terminal_output_chunk","terminalId":terminal,"data":encoded}));
            } else if let Some(n) = data.output_bytes
                && n > 0
            {
                self.chunk(terminal, &text.as_bytes()[..n.min(text.len())]);
            }
        }
        self.update(
            json!({"sessionUpdate":"terminal_update","terminalId":terminal,"capabilities":null,
            "exitStatus":{"exitCode":data.exit_code}}),
        );
        self.update(
            json!({"sessionUpdate":"tool_call_update","toolCallId":data.item["call_id"],
            "status":data.status,"capabilities":null,"rawOutput":text}),
        );
        Ok(())
    }

    pub fn compact(&self, cid: &str, seed: &Value) {
        self.update(
            json!({"sessionUpdate":"compaction_update","compactionId":cid,"status":"completed",
            "summary":[{"type":"text","text":seed["content"][0]["text"]}]}),
        );
    }

    pub fn replay(&self, settings: &Settings, log: &Ledger) -> Result<()> {
        for &i in &log.history {
            match &log.records[i] {
                Record::Item { data, .. } => match data.item["type"].as_str() {
                    Some("function_call") => self.tool(data, &log.cwd, &arguments(data), false),
                    Some("function_call_output") => self.finished(data, true)?,
                    _ => self.message(settings, data, log.active.binary_search(&i).is_ok())?,
                },
                Record::Compact {
                    compaction_id,
                    seed,
                    ..
                } => self.compact(compaction_id, seed),
                _ => {}
            }
        }
        self.update(json!({"sessionUpdate":"replay_complete"}));
        Ok(())
    }
}

pub fn arguments(call: &Item) -> Value {
    let raw = &call.item["arguments"];
    if let Some(s) = raw.as_str() {
        serde_json::from_str(s).unwrap_or_default()
    } else {
        raw.clone()
    }
}

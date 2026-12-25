//! Disposable Bash view. Only publish a step once the next step has started:
//! then its results, handoff and any turn_end are all known.
use crate::{
    ledger::{Record, input_tokens},
    media::Part,
    shell::Status,
};
use anyhow::{Context, Result};
use nix::sys::memfd::{MFdFlags, memfd_create};
use serde_json::{Value, json};
use std::{
    fs::{File, Permissions},
    io::{BufWriter, Seek, Write},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::Path,
};

pub struct Transcript {
    file: File,
    next: usize,
}

impl Transcript {
    pub fn new() -> Result<Self> {
        let file = File::from(memfd_create("session.jsonl", MFdFlags::MFD_CLOEXEC)?);
        file.set_permissions(Permissions::from_mode(0o400))?;
        Ok(Self { file, next: 0 })
    }

    pub fn reader(&mut self, records: &[Record], current: u64, root: &Path) -> Result<File> {
        // Only our writer advances this offset. Don't append at a stale position
        // if a command reopened the unsealed memfd and changed its length.
        if self.file.stream_position()? != self.file.metadata()?.len() {
            *self = Self::new()?;
        }
        let mut writer = BufWriter::new(&self.file);
        while self.next < records.len() {
            let (Record::Prompt { step, turn, .. } | Record::Response { step, turn, .. }) =
                &records[self.next]
            else {
                self.next += 1;
                continue;
            };
            if *step == current {
                break;
            }
            let start = self.next;
            while self.next < records.len() && records[self.next].step().is_none_or(|n| n == *step)
            {
                self.next += 1;
            }
            let line = render(*step, *turn, &records[start..self.next], root)?;
            serde_json::to_writer(&mut writer, &line)?;
            writer.write_all(b"\n")?;
        }
        writer.flush()?;
        // Reopening (not dup) gives each invocation a read-only fd at offset 0.
        Ok(File::open(format!(
            "/proc/self/fd/{}",
            self.file.as_raw_fd()
        ))?)
    }
}

fn attachments(target: &mut Value, parts: &[Part], root: &Path) {
    let paths: Vec<_> = parts
        .iter()
        .filter_map(Part::name)
        .map(|name| root.join("media").join(name))
        .collect();
    if !paths.is_empty() {
        target["media"] = json!(paths);
    }
}

fn render(step: u64, turn: u64, records: &[Record], root: &Path) -> Result<Value> {
    let mut line = json!({"step":step, "turn":turn, "role":"assistant"});
    let mut calls = Vec::new();
    let mut text = Vec::new();
    let mut reasoning = Vec::new();
    let mut results = 0;
    let mut complete = false;
    let handoff = records.iter().find_map(|r| match r {
        Record::Compact { handoff, .. } => Some(handoff),
        _ => None,
    });
    for record in records {
        complete |= record.footer().is_some();
        match record {
            Record::Prompt { prompt, .. } => {
                line["role"] = json!("user");
                for part in &prompt.parts {
                    if let Part::Text(s) = part {
                        text.push(s.as_str());
                    }
                }
                attachments(&mut line, &prompt.parts, root);
            }
            Record::Response { items, usage, .. } => {
                if let Some(tokens) = input_tokens(usage) {
                    line["input_tokens"] = json!(tokens);
                }
                for data in items {
                    let item = &data.item;
                    if data.is_call() {
                        calls.push(
                            json!({"command":data.arguments()["command"],"status":"unknown"}),
                        );
                    } else if item["type"] == "reasoning" {
                        if let Some(summary) = item["summary"].as_array() {
                            reasoning.extend(summary.iter().filter_map(|p| p["text"].as_str()));
                        }
                    } else if let Some(parts) = item["content"].as_array() {
                        text.extend(
                            parts.iter().filter_map(|p| {
                                p["text"].as_str().or_else(|| p["refusal"].as_str())
                            }),
                        );
                    }
                }
            }
            Record::Result { result, .. } => {
                // Results are serial, even for skipped calls. A missing suffix
                // means the harness was interrupted; leave those calls unknown.
                let call = calls.get_mut(results).context("unmatched tool result")?;
                results += 1;
                let out = &result.output;
                call["status"] = json!(out.status);
                if let Some(code) = out.code {
                    call["exit"] = json!(code);
                }
                if out.status != Status::Skipped {
                    call["seconds"] = json!(out.seconds);
                }
                if let Some(path) = &out.spill_path {
                    call["spill_path"] = json!(path);
                }
                if handoff.is_none_or(|h| h.terminal_id != result.terminal_id) {
                    call["output"] = json!(out.text);
                }
                if !out.diagnostics.is_empty() {
                    call["diagnostics"] = json!(out.diagnostics);
                }
                attachments(call, &out.media, root);
            }
            Record::Compact { handoff, .. } => {
                line["compact_after"] = json!(handoff.compact_after);
                line["handoff"] = json!(handoff.source(records)?.text);
            }
            Record::TurnEnd { stop_reason, .. } => line["stop_reason"] = json!(stop_reason),
            _ => {}
        }
    }
    if !complete {
        line["interrupted"] = json!(true);
    }
    if !text.is_empty() {
        line["text"] = Value::String(text.join("\n"));
    }
    if !reasoning.is_empty() {
        line["reasoning"] = Value::String(reasoning.join("\n"));
    }
    if !calls.is_empty() {
        line["calls"] = Value::Array(calls);
    }
    Ok(line)
}

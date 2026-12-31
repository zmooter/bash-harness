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
        let guidance = match records.first() {
            Some(Record::Meta(meta)) => meta.step_one_guidance.as_str(),
            _ => "",
        };
        let mut writer = BufWriter::new(&self.file);
        // A prompt or response starts a step. Every record before the next
        // one belongs to it or, like queue and title records, is ignored.
        let starts_step =
            |record: &Record| matches!(record, Record::Prompt { .. } | Record::Response { .. });
        for group in records[self.next..].chunk_by(|_, next| !starts_step(next)) {
            if let Record::Prompt { step, turn, .. } | Record::Response { step, turn, .. } =
                &group[0]
            {
                if *step == current {
                    break;
                }
                serde_json::to_writer(&mut writer, &render(*step, *turn, group, guidance, root)?)?;
                writer.write_all(b"\n")?;
            }
            self.next += group.len();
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

fn render(step: u64, turn: u64, records: &[Record], guidance: &str, root: &Path) -> Result<Value> {
    let mut line = json!({"step":step, "turn":turn, "role":"assistant"});
    let mut calls = Vec::new();
    let mut text = Vec::new();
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
                    } else if item["type"] == "message" {
                        text.extend(data.message_text());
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
    if step == 1 && !guidance.is_empty() {
        line["text"] = Value::String(format!("{guidance}{}", text.join("\n")));
    } else if !text.is_empty() {
        line["text"] = Value::String(text.join("\n"));
    }
    if !calls.is_empty() {
        line["calls"] = Value::Array(calls);
    }
    Ok(line)
}

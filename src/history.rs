//! Disposable Bash view. Only publish a step once the next step has started:
//! then its results, handoff and any turn_end are all known.
use crate::{
    ledger::{Item, Record},
    media,
    wire::arguments,
};
use anyhow::{Context, Result};
use nix::{
    fcntl::{FcntlArg, SealFlag, fcntl},
    sys::memfd::{MFdFlags, memfd_create},
};
use serde_json::{Value, json};
use std::{
    fs::{File, Permissions},
    io::{self, BufWriter, Seek, Write},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::Path,
};

#[derive(Default)]
pub struct Transcript {
    // Index of the first record not yet rendered. Replacing the ledger also
    // replaces this cache, so a rewind can never expose an old suffix.
    cache: Option<(File, usize)>,
}

impl Transcript {
    pub fn reader(&mut self, records: &[Record], current: u64, root: &Path) -> Result<File> {
        // All commands in a batch see the same sealed snapshot. Reopen rather
        // than dup to give each child its own offset and read-only access.
        let reopen = |file: &File| File::open(format!("/proc/self/fd/{}", file.as_raw_fd()));
        if let Some((previous, start)) = &self.cache
            && records.get(*start).and_then(Record::step) == Some(current)
        {
            return Ok(reopen(previous)?);
        }
        let mut file = File::from(memfd_create(
            "session.jsonl",
            MFdFlags::MFD_CLOEXEC | MFdFlags::MFD_ALLOW_SEALING,
        )?);
        let mut next = 0;
        if let Some((previous, start)) = &mut self.cache {
            // Seals cannot be undone. Copy the rendered prefix, not the raw
            // ledger; old background readers must not see later prompts.
            previous.rewind()?;
            io::copy(previous, &mut file)?;
            next = *start;
        }
        let mut writer = BufWriter::new(&mut file);
        while next < records.len() {
            let Record::Item { step, turn, .. } = &records[next] else {
                next += 1;
                continue;
            };
            if *step == current {
                break;
            }
            let start = next;
            while next < records.len() && records[next].step().is_none_or(|n| n == *step) {
                next += 1;
            }
            let line = render(*step, *turn, &records[start..next], root)?;
            serde_json::to_writer(&mut writer, &line)?;
            writer.write_all(b"\n")?;
        }
        writer.flush()?;
        drop(writer);
        file.set_permissions(Permissions::from_mode(0o400))?;
        let seals = SealFlag::F_SEAL_WRITE
            | SealFlag::F_SEAL_GROW
            | SealFlag::F_SEAL_SHRINK
            | SealFlag::F_SEAL_SEAL;
        fcntl(&file, FcntlArg::F_ADD_SEALS(seals))?;
        let reader = reopen(&file)?;
        self.cache = Some((file, next));
        Ok(reader)
    }
}

fn attachments(target: &mut Value, item: &Value, root: &Path) {
    let paths: Vec<_> = media::references(item)
        .map(|(_, name)| root.join("media").join(name))
        .collect();
    if !paths.is_empty() {
        target["media"] = json!(paths);
    }
}

fn result(call: &mut Value, data: &Item, root: &Path) {
    call["status"] = json!(data.status);
    if let Some(code) = data.exit_code {
        call["exit"] = json!(code);
    }
    if let Some(seconds) = data.seconds {
        call["seconds"] = json!(seconds);
    }
    if let Some(path) = &data.spill_path {
        call["spill_path"] = json!(path);
    }
    let output = &data.item["output"];
    let text = output
        .as_str()
        .or_else(|| output[0]["text"].as_str())
        .unwrap_or_default();
    // The last line is the harness's exit/time annotation, not command output.
    call["output"] = json!(text.rsplit_once('\n').map_or(text, |(body, _)| body));
    attachments(call, &data.item, root);
}

fn render(step: u64, turn: u64, records: &[Record], root: &Path) -> Result<Value> {
    let mut line = json!({"step":step, "turn":turn, "role":"assistant"});
    let mut calls = Vec::new();
    let mut text = Vec::new();
    let mut reasoning = Vec::new();
    let mut results = 0;
    let mut complete = false;
    for record in records {
        complete |= record.footer().is_some();
        match record {
            Record::Item { data, .. } => {
                let item = &data.item;
                match item["type"].as_str() {
                    Some("function_call") => {
                        let args = arguments(data);
                        calls.push(json!({"command":args["command"],"status":"unknown"}));
                    }
                    Some("function_call_output") => {
                        // The harness executes the batch serially, recording a
                        // result even for skipped calls. Missing suffix = crash.
                        let call = calls.get_mut(results).context("unmatched tool result")?;
                        result(call, data, root);
                        results += 1;
                    }
                    Some("reasoning") => {
                        if let Some(summary) = item["summary"].as_array() {
                            reasoning.extend(summary.iter().filter_map(|p| p["text"].as_str()));
                        }
                    }
                    _ if item["role"] == "user" => {
                        line["role"] = json!("user");
                        text.extend(media::prompt_text(item));
                        attachments(&mut line, item, root);
                    }
                    _ => {
                        if let Some(parts) = item["content"].as_array() {
                            text.extend(parts.iter().filter_map(|p| {
                                p["text"].as_str().or_else(|| p["refusal"].as_str())
                            }));
                        }
                    }
                }
            }
            Record::Compact { handoff, .. } => {
                line["compact_after"] = json!(handoff.compact_after);
                // The compacting command was the last non-skipped call. Show
                // its output once, under handoff rather than as user content.
                let call = calls
                    .iter_mut()
                    .rev()
                    .find(|c| c["status"] != "skipped")
                    .context("missing compaction call")?;
                line["handoff"] = call
                    .as_object_mut()
                    .unwrap()
                    .shift_remove("output")
                    .context("missing handoff")?;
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

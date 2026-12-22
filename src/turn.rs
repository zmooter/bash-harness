use crate::{
    config::{Model, Settings},
    id,
    ledger::{Item, Ledger, Record},
    responses,
    shell::{Invocation, Output},
    wire::{Events, arguments},
};
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use futures_util::{FutureExt, future::LocalBoxFuture};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc};
use tokio_util::sync::CancellationToken;

pub type SharedLog = Rc<RefCell<Ledger>>;

struct Target {
    call: String,
    terminal: String,
    cancel: CancellationToken,
}

#[derive(Default, Clone)]
pub struct Control {
    pub cancel: CancellationToken,
    target: Rc<RefCell<Option<Target>>>,
}

impl Control {
    pub fn cancel_call(&self, id: &str, terminal: bool) -> Result<()> {
        let active = self.target.borrow();
        let target = active.as_ref().filter(|t| {
            if terminal {
                t.terminal == id
            } else {
                t.call == id
            }
        });
        let Some(target) = target else {
            anyhow::bail!("no matching running command")
        };
        target.cancel.cancel();
        Ok(())
    }
}

pub struct Worker {
    pub control: Control,
    pub done: LocalBoxFuture<'static, Result<()>>,
}

impl Worker {
    pub fn start(
        settings: Rc<Settings>,
        log: SharedLog,
        events: Events,
        mcp: Option<mcp_cli::Environment>,
    ) -> Self {
        let control = Control::default();
        let handle = control.clone();
        let done = async move {
            let mut turn = Turn {
                settings: &settings,
                log: &log,
                events: &events,
                mcp,
                control: handle,
                usage: Value::Null,
                used: 0,
            };
            events.update(json!({"sessionUpdate":"state_update","state":"running"}));
            let reason = match turn.run().await {
                Ok(reason) => reason,
                Err(e) if turn.control.cancel.is_cancelled() => {
                    events.notice(&e.to_string());
                    "cancelled"
                }
                Err(e) => {
                    events.notice(&format!("{e:#}"));
                    "error"
                }
            };
            let n = log.borrow().turn;
            log.borrow_mut().append(Record::TurnEnd {
                turn: n,
                stop_reason: reason.into(),
                usage: turn.usage,
            })?;
            events
                .update(json!({"sessionUpdate":"state_update","state":"idle","stopReason":reason}));
            Ok(())
        }
        .boxed_local();
        Self { control, done }
    }
}

struct Turn<'a> {
    settings: &'a Settings,
    log: &'a SharedLog,
    events: &'a Events,
    mcp: Option<mcp_cli::Environment>,
    control: Control,
    usage: Value,
    used: usize,
}

impl Turn<'_> {
    async fn run(&mut self) -> Result<&'static str> {
        let config = self.log.borrow().config.clone();
        let model = self.settings.model(&config)?;
        let turn = self.log.borrow().turn;
        loop {
            let body = responses::request(self.settings, &self.log.borrow(), self.mcp.is_some())?;
            let response = tokio::select! {
                biased;
                _ = self.control.cancel.cancelled() => return Ok("cancelled"),
                result = responses::stream(self.settings,body,self.events) => result?,
            };
            let mut calls = vec![];
            {
                let mut log = self.log.borrow_mut();
                for data in response.items {
                    if data.item["type"] == "function_call" {
                        calls.push(data.clone());
                    } else {
                        self.events.message(self.settings, &data, false)?;
                    }
                    log.append(Record::Item { turn, data })?;
                }
                self.usage = response.usage;
                self.used = self.usage["total_tokens"]
                    .as_u64()
                    .map(|n| n as usize)
                    .unwrap_or_else(|| {
                        512 + log
                            .active
                            .iter()
                            .map(|&i| responses::estimate(self.settings, log.records[i].input()))
                            .sum::<usize>()
                    });
                self.events.usage(self.used, model.context_window);
            }
            if calls.is_empty() {
                return Ok(response.reason);
            }
            let mut compact = None;
            for call in calls {
                let skip = compact.is_some()
                    || self.control.cancel.is_cancelled()
                    || response.reason != "end_turn";
                let args = arguments(&call);
                self.events
                    .tool(&call, &self.log.borrow().cwd, &args, !skip);
                let mut boundary = None;
                let mut out = if skip {
                    Output {
                        cancelled: true,
                        ..Output::error("Skipped: batch stopped".into())
                    }
                } else if call.item["name"] != "bash" {
                    Output::error("Only bash is supported".into())
                } else {
                    boundary = args
                        .get("compact_after")
                        .map(|after| responses::compact_boundary(&self.log.borrow(), after));
                    if matches!(boundary, Some(Err(_))) {
                        Output::default()
                    } else {
                        self.execute(model, &call, args).await
                    }
                };
                if let Some(boundary) = boundary {
                    let cid = id();
                    let result = (|| {
                        let (after, keep) = boundary?;
                        ensure!(out.code == Some(0) && !out.cancelled, "command must exit 0");
                        let log = self.log.borrow();
                        let (seed, used) = responses::seed(
                            self.settings,
                            model,
                            &log,
                            keep,
                            &out.handoff()?,
                            &out.media,
                        )?;
                        Ok::<_, anyhow::Error>((
                            Record::Compact {
                                turn,
                                keep,
                                compact_after: after,
                                compaction_id: cid.clone(),
                                seed,
                            },
                            used,
                        ))
                    })();
                    match result {
                        Ok(commit) => compact = Some(commit),
                        Err(e) => {
                            let msg = format!("Compaction aborted: {e}");
                            self.events.update(json!({"sessionUpdate":"compaction_update","compactionId":cid,"status":"failed","error":msg}));
                            out.text.truncate(out.text.floor_char_boundary(256));
                            out.text.push_str(&format!("\n{msg}"));
                            out.media.clear();
                        }
                    }
                }
                self.finish_call(model, call, out, compact.is_none())?;
            }
            if let Some((rec, used)) = compact {
                let mut log = self.log.borrow_mut();
                let old: Vec<_> = if self.events.cursors {
                    log.cursors().map(|(_, c)| c.to_owned()).collect()
                } else {
                    Vec::new()
                };
                log.append(rec)?;
                if let Some(Record::Compact {
                    compaction_id,
                    seed,
                    ..
                }) = log.records.last()
                {
                    self.events.compact(compaction_id, seed);
                }
                for cursor in old {
                    if log.cursor(&cursor).is_err() {
                        self.events.update(json!({"sessionUpdate":"cursor_update","cursorId":cursor,"capabilities":null}));
                    }
                }
                self.events.usage(used, model.context_window);
            }
            if self.control.cancel.is_cancelled() {
                return Ok("cancelled");
            }
            if response.reason != "end_turn" {
                return Ok(response.reason);
            }
        }
    }

    async fn execute(&self, model: &Model, call: &Item, args: Value) -> Output {
        let terminal = call.terminal_id.clone().unwrap();
        let cancel = self.control.cancel.child_token();
        *self.control.target.borrow_mut() = Some(Target {
            call: call.item["call_id"].as_str().unwrap().into(),
            terminal: terminal.clone(),
            cancel: cancel.clone(),
        });
        let invocation = {
            let log = self.log.borrow();
            Invocation {
                cwd: log.cwd.clone(),
                scratch: log.scratch.clone(),
                transcript: log.path.clone(),
                terminal,
                cancel,
            }
        };
        let result = invocation
            .run(self.settings, model, args, self.events, self.mcp.as_ref())
            .await;
        *self.control.target.borrow_mut() = None;
        result.unwrap_or_else(|e| Output::error(format!("bash error: {e}")))
    }

    fn finish_call(&mut self, model: &Model, call: Item, out: Output, warn: bool) -> Result<()> {
        let mut log = self.log.borrow_mut();
        let turn = log.turn;
        let status = if out.cancelled {
            "cancelled"
        } else if out.code == Some(0) {
            "completed"
        } else {
            "failed"
        };
        let exit = out
            .code
            .map_or_else(|| status.to_owned(), |code| code.to_string());
        let mut parts = vec![json!({"type":"input_text","text":out.text})];
        parts.extend(out.media);
        let mut item =
            json!({"type":"function_call_output","call_id":call.item["call_id"],"output":parts});
        self.used = self
            .used
            .saturating_add(responses::estimate(self.settings, &item) + 32);
        let pct = self.used.saturating_mul(100) / model.context_window;
        let warning = if warn && pct >= 85 {
            let message =
                "CONTEXT NEAR LIMIT: use compact_after now or finish with a final answer.";
            self.events.notice(message);
            message
        } else {
            ""
        };
        let footer = format!(
            "\n[exit={exit} | {:.1}s | turn={turn} | ctx={}/{} ({pct}%)]",
            out.seconds, self.used, model.context_window
        );
        let text = if warning.is_empty() {
            format!("{}{footer}", out.text)
        } else {
            format!("{}\n{warning}{footer}", out.text)
        };
        if parts.len() == 1 {
            item["output"] = text.into();
        } else {
            item["output"][0]["text"] = text.into();
        }
        let data = Item {
            item,
            terminal_id: call.terminal_id,
            exit_code: out.code,
            spill_path: out.spill.map(|spill| spill.path),
            status: Some(status.into()),
            output_bytes: Some(out.preview.len()),
            terminal_data: (!out.text.as_bytes().starts_with(&out.preview))
                .then(|| B64.encode(out.preview)),
            ..Item::default()
        };
        log.append(Record::Item {
            turn,
            data: data.clone(),
        })?;
        self.events.finished(&data, false)
    }
}

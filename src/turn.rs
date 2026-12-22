use crate::{
    config::{Model, Settings},
    id,
    ledger::{Handoff, Item, Ledger, Record, StepUsage},
    responses,
    shell::{Invocation, Output},
    wire::{Events, arguments, compacted},
};
use anyhow::{Context, Result};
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
        let target = active
            .as_ref()
            .filter(|t| (if terminal { &t.terminal } else { &t.call }) == id)
            .context("no matching running command")?;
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
                model: settings.model(&log.borrow().config)?,
                log: &log,
                events: &events,
                mcp,
                control: handle,
                usage: Value::Null,
                used: 0,
            };
            // Only close a turn on disk if the entire step was saved. A failed
            // append must leave it open for recovery, not seal a partial batch.
            let result = turn.run().await.and_then(|reason| {
                let mut log = log.borrow_mut();
                let turn_id = log.turn;
                log.append(Record::TurnEnd {
                    turn: turn_id,
                    stop_reason: reason.into(),
                    usage: turn.usage,
                })?;
                Ok(reason)
            });
            let reason = match &result {
                Ok(reason) => *reason,
                Err(e) => {
                    events.notice(&format!("Cannot save turn; closing session: {e:#}"));
                    "error"
                }
            };
            if reason == "max_tokens" {
                events.notice("The model reached its output limit, including reasoning tokens. Check max_output_tokens in AGENT_MODELS and the endpoint limit.");
            }
            events.update(json!({"sessionUpdate":"state_update","state":"idle","stopReason":reason}));
            result.map(|_| ())
        }
        .boxed_local();
        Self { control, done }
    }
}

struct Turn<'a> {
    settings: &'a Settings,
    model: &'a Model,
    log: &'a SharedLog,
    events: &'a Events,
    mcp: Option<mcp_cli::Environment>,
    control: Control,
    usage: Value,
    used: usize,
}

impl Turn<'_> {
    async fn run(&mut self) -> Result<&'static str> {
        let cancel = self.control.cancel.clone();
        loop {
            let response = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok("cancelled"),
                result = self.request() => match result {
                    Ok(response) => response,
                    Err(e) => {
                        self.events.notice(&format!("{e:#}"));
                        return Ok("error");
                    }
                },
            };
            let reason = response.reason;
            let calls = self.record_response(response)?;
            if calls.is_empty() {
                return Ok(reason);
            }
            self.batch(calls, reason != "end_turn").await?;
            if cancel.is_cancelled() {
                return Ok("cancelled");
            }
            if reason != "end_turn" {
                return Ok(reason);
            }
        }
    }

    async fn request(&mut self) -> Result<responses::Response> {
        let body = {
            let log = self.log.borrow();
            if let Some(context) = log.active.last().and_then(|&i| log.records[i].context()) {
                self.used = context.used;
                self.events.usage(context.used, context.size);
                if context.near_limit() {
                    self.events.notice(responses::CONTEXT_WARNING);
                }
            }
            responses::request(self.settings, self.model, &log)?
        };
        responses::stream(self.settings, body, self.events).await
    }

    // Save the entire provider response before running any of its calls.
    fn record_response(&mut self, response: responses::Response) -> Result<Vec<Item>> {
        let mut log = self.log.borrow_mut();
        let turn = log.turn;
        let step = log.step + 1;
        self.usage = response.usage;
        self.used = self.usage["total_tokens"]
            .as_u64()
            .map(|n| n as usize)
            .unwrap_or_else(|| {
                response.items.iter().fold(self.used, |used, data| {
                    used.saturating_add(responses::estimate(self.settings, &data.item))
                })
            });
        let mut calls = Vec::new();
        let mut items = response.items.into_iter();
        while let Some(mut data) = items.next() {
            if data.item["type"] == "function_call" {
                calls.push(data.clone());
            } else {
                self.events.agent(&data);
                if items.len() == 0 && calls.is_empty() {
                    data.context = Some(StepUsage {
                        used: self.used,
                        size: self.model.context_window,
                        footer: None,
                    });
                }
            }
            log.append(Record::Item { turn, step, data })?;
        }
        self.events.usage(self.used, self.model.context_window);
        Ok(calls)
    }

    async fn batch(&mut self, calls: Vec<Item>, stopped: bool) -> Result<()> {
        // Even skipped calls need matching outputs. Commit a handoff only after
        // the last result, so replay and recovery see one complete batch.
        let mut compact = None;
        let mut calls = calls.into_iter();
        while let Some(call) = calls.next() {
            let skip = stopped || compact.is_some() || self.control.cancel.is_cancelled();
            let args = arguments(&call);
            self.events
                .tool(&call, &self.log.borrow().cwd, &args, !skip);
            let out = if skip {
                Output {
                    cancelled: true,
                    ..Output::error("Skipped: batch stopped".into())
                }
            } else if call.item["name"] != "bash" {
                Output::error("Only bash is supported".into())
            } else if let Some(after) = args.get("compact_after") {
                let boundary = responses::compact_boundary(&self.log.borrow(), after);
                let mut out = if boundary.is_ok() {
                    self.execute(&call, args).await
                } else {
                    Output::default()
                };
                match boundary.and_then(|after| {
                    responses::handoff(self.settings, self.model, &self.log.borrow(), after, &out)
                }) {
                    Ok(handoff) => compact = Some(handoff),
                    Err(e) => {
                        let msg = format!("Compaction aborted: {e}");
                        self.events.update(json!({"sessionUpdate":"compaction_update","compactionId":id(),"status":"failed","error":msg}));
                        out.text.truncate(out.text.floor_char_boundary(256));
                        out.text.push_str(&format!("\n{msg}"));
                        out.media.clear();
                    }
                }
                out
            } else {
                self.execute(&call, args).await
            };
            self.finish_call(call, out, calls.len() == 0 && compact.is_none())?;
        }
        if let Some(handoff) = compact {
            self.commit(handoff)?;
        }
        Ok(())
    }

    fn commit(&self, handoff: Handoff) -> Result<()> {
        let mut log = self.log.borrow_mut();
        let expired = if self.events.cursors {
            let keep = log.through(handoff.compact_after).len();
            log.cursors_from(keep).map(|(_, c)| c.to_owned()).collect()
        } else {
            Vec::new()
        };
        let update = compacted(&handoff);
        let turn = log.turn;
        let step = log.step;
        log.append(Record::Compact {
            turn,
            step,
            handoff,
        })?;
        self.events.update(update);
        for cursor in expired {
            self.events.update(
                json!({"sessionUpdate":"cursor_update","cursorId":cursor,"capabilities":null}),
            );
        }
        Ok(())
    }

    async fn execute(&self, call: &Item, args: Value) -> Output {
        let cancel = self.control.cancel.child_token();
        *self.control.target.borrow_mut() = Some(Target {
            call: call.item["call_id"].as_str().unwrap().into(),
            terminal: call.terminal_id.clone().unwrap(),
            cancel: cancel.clone(),
        });
        let invocation = {
            let log = self.log.borrow();
            Invocation {
                cwd: log.cwd.clone(),
                scratch: log.scratch.clone(),
                transcript: log.path.clone(),
                cancel,
            }
        };
        let result = invocation
            .run(self.settings, self.model, args, self.mcp.as_ref())
            .await;
        *self.control.target.borrow_mut() = None;
        result.unwrap_or_else(|e| Output::error(format!("bash error: {e}")))
    }

    fn finish_call(&mut self, call: Item, out: Output, last: bool) -> Result<()> {
        let mut log = self.log.borrow_mut();
        let turn = log.turn;
        let step = log.step;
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
        let text = format!("{}\n[exit={exit} | {:.1}s]", out.text, out.seconds);
        let output = if out.media.is_empty() {
            Value::String(text)
        } else {
            let mut parts = vec![json!({"type":"input_text","text":text})];
            parts.extend(out.media);
            Value::Array(parts)
        };
        let item =
            json!({"type":"function_call_output","call_id":call.item["call_id"],"output":output});
        self.used = self
            .used
            .saturating_add(responses::estimate(self.settings, &item));
        if !last {
            self.events.usage(self.used, self.model.context_window);
        }
        let data = Item {
            item,
            context: last
                .then(|| StepUsage::with_footer(step, self.used, self.model.context_window)),
            terminal_id: call.terminal_id,
            exit_code: out.code,
            spill_path: out.spill.map(|spill| spill.path),
            status: Some(status.into()),
            ..Item::default()
        };
        log.append(Record::Item { turn, step, data })?;
        self.events.finished(log.records.last().unwrap())
    }
}

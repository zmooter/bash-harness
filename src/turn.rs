use crate::{
    config::Settings,
    id,
    ledger::{Handoff, Item, Ledger, Record, input_tokens},
    responses,
    shell::{Invocation, Output},
    wire::{Events, arguments, compacted},
};
use anyhow::{Context, Result};
use futures_util::{FutureExt, future::LocalBoxFuture};
use serde_json::{Value, json};
use std::{cell::RefCell, fmt::Write, rc::Rc};
use tokio_util::sync::CancellationToken;

pub type SharedLog = Rc<RefCell<Ledger>>;

struct Target {
    call: String,
    terminal: String,
    cancel: CancellationToken,
}

#[derive(Default)]
struct Control {
    cancel: CancellationToken,
    target: RefCell<Option<Target>>,
}

pub struct Worker {
    control: Rc<Control>,
    pub done: LocalBoxFuture<'static, Result<()>>,
}

impl Worker {
    pub fn cancel(&self) {
        self.control.cancel.cancel();
    }

    pub fn cancel_call(&self, id: &str, terminal: bool) -> Result<()> {
        let active = self.control.target.borrow();
        let target = active
            .as_ref()
            .filter(|t| (if terminal { &t.terminal } else { &t.call }) == id)
            .context("no matching running command")?;
        target.cancel.cancel();
        Ok(())
    }

    pub fn start(
        settings: Rc<Settings>,
        log: SharedLog,
        events: Events,
        mcp: Option<mcp_cli::Environment>,
        first_request: reqwest::Request,
    ) -> Self {
        let control = Rc::new(Control::default());
        let turn = Turn {
            settings,
            log,
            events,
            mcp,
            control: control.clone(),
            usage: Value::Null,
        };
        Self {
            control,
            done: turn.run(first_request).boxed_local(),
        }
    }
}

struct Turn {
    settings: Rc<Settings>,
    log: SharedLog,
    events: Events,
    mcp: Option<mcp_cli::Environment>,
    control: Rc<Control>,
    usage: Value,
}

impl Turn {
    async fn run(mut self, first_request: reqwest::Request) -> Result<()> {
        // Leave a failed step open for recovery rather than sealing a partial batch.
        let result = self.generate(first_request).await.and_then(|reason| {
            self.log.borrow_mut().finish_turn(reason, self.usage)?;
            Ok(reason)
        });
        let reason = match &result {
            Ok(reason) => *reason,
            Err(e) => {
                self.events
                    .notice(&format!("Cannot save turn; closing session: {e:#}"));
                "error"
            }
        };
        if reason == "max_tokens" {
            self.events.notice("The model reached its output limit, including reasoning tokens. Check max_output_tokens in AGENT_MODELS and the endpoint limit.");
        }
        self.events
            .update(json!({"sessionUpdate":"state_update","state":"idle","stopReason":reason}));
        result.map(|_| ())
    }

    async fn generate(&mut self, first_request: reqwest::Request) -> Result<&'static str> {
        let mut request = Ok(first_request);
        let cancel = self.control.cancel.clone();
        loop {
            let response = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok("cancelled"),
                result = async { responses::stream(&self.settings, request?, &self.events).await } => match result {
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
            request = responses::request(&self.settings, &self.log.borrow(), None);
        }
    }

    // Save the entire provider response before running any of its calls.
    fn record_response(&mut self, response: responses::Response) -> Result<Vec<Item>> {
        let mut log = self.log.borrow_mut();
        let step = log.step + 1;
        self.usage = response.usage;
        let measured = input_tokens(&self.usage);
        let mut items = response.items;
        if let Some(first) = items.first_mut() {
            first.input_tokens = measured;
        }
        let mut calls = Vec::new();
        let mut items = items.into_iter();
        while let Some(mut data) = items.next() {
            let is_call = data.item["type"] == "function_call";
            if !is_call && calls.is_empty() && items.len() == 0 {
                let tokens = measured.or_else(|| log.last_input_tokens());
                data.footer = Some(responses::step_footer(&log.config, step, tokens));
            }
            let saved = log.record_item(step, data)?;
            if is_call {
                calls.push(saved.clone());
            } else {
                self.events.agent(saved);
            }
        }
        if let Some(tokens) = measured {
            self.events.usage(tokens, log.config.context_window);
        }
        Ok(calls)
    }

    async fn batch(&self, calls: Vec<Item>, stopped: bool) -> Result<()> {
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
                Output::skipped()
            } else {
                let (output, handoff) = self.call(&call, args).await;
                compact = handoff;
                output
            };
            self.finish_call(call, out, skip, calls.len() == 0 && compact.is_none())?;
        }
        if let Some(handoff) = compact {
            self.commit(handoff)?;
        }
        Ok(())
    }

    async fn call(&self, call: &Item, args: Value) -> (Output, Option<Handoff>) {
        if call.item["name"] != "bash" {
            return (Output::error("Only bash is supported".into()), None);
        }
        let Some(after) = args.get("compact_after") else {
            return (self.execute(call, args).await, None);
        };

        // Reject invalid cuts before running a potentially destructive command.
        // All compaction failures share the same no-preview, save-for-retry path.
        let boundary = responses::compact_boundary(&self.log.borrow(), after);
        let mut out = Output::default();
        let result = match boundary {
            Ok(step) => {
                out = self.execute(call, args).await;
                responses::handoff(&self.log.borrow(), step, &out)
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(handoff) => (out, Some(handoff)),
            Err(error) => {
                out.abort_compaction(&self.settings, &error);
                self.events.update(json!({
                    "sessionUpdate":"compaction_update", "compactionId":id(),
                    "status":"failed", "error":out.text
                }));
                (out, None)
            }
        }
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
        let invocation = {
            let mut log = self.log.borrow_mut();
            Invocation {
                config: log.config.clone(),
                cwd: log.cwd.clone(),
                scratch: log.scratch.clone(),
                transcript: match log.transcript(&self.settings) {
                    Ok(file) => file,
                    Err(e) => {
                        return Output::error(format!("Cannot prepare session history: {e:#}"));
                    }
                },
                cancel: cancel.clone(),
            }
        };
        *self.control.target.borrow_mut() = Some(Target {
            call: call.item["call_id"].as_str().unwrap().into(),
            terminal: call.terminal_id.clone().unwrap(),
            cancel,
        });
        let result = invocation
            .run(&self.settings, args, self.mcp.as_ref())
            .await;
        *self.control.target.borrow_mut() = None;
        result.unwrap_or_else(|e| Output::error(format!("bash error: {e}")))
    }

    fn finish_call(&self, call: Item, out: Output, skipped: bool, last: bool) -> Result<()> {
        let mut log = self.log.borrow_mut();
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
        let mut text = out.text;
        write!(text, "\n[exit={exit} | {:.1}s]", out.seconds)?;
        let output = if out.media.is_empty() {
            Value::String(text)
        } else {
            let mut parts = out.media;
            parts.insert(0, json!({"type":"input_text","text":text}));
            Value::Array(parts)
        };
        let mut item = json!({"type":"function_call_output","call_id":call.item["call_id"]});
        item["output"] = output;
        let data = Item {
            item,
            footer: last
                .then(|| responses::step_footer(&log.config, step, log.last_input_tokens())),
            terminal_id: call.terminal_id,
            exit_code: out.code,
            spill_path: out.spill_path,
            status: Some(if skipped { "skipped" } else { status }.into()),
            seconds: (!skipped).then_some(out.seconds),
            ..Item::default()
        };
        self.events.finished(log.record_item(step, data)?)
    }
}

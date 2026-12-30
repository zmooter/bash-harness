use crate::{
    config::Settings,
    id, input,
    ledger::{CommandResult, Handoff, Ledger, Record, ResponseItem, input_tokens},
    responses,
    shell::{BashArgs, Capture, Invocation, Output},
    wire::{Events, compacted},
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

pub struct Worker {
    turn: Rc<Turn>,
    pub done: LocalBoxFuture<'static, Result<()>>,
}

impl Worker {
    pub fn cancel(&self) {
        self.turn.cancel.cancel();
    }

    pub fn cancel_call(&self, id: &str, terminal: bool) -> Result<()> {
        let active = self.turn.target.borrow();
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
        first_request: reqwest::Request,
    ) -> Self {
        let turn = Rc::new(Turn {
            settings,
            log,
            events,
            cancel: CancellationToken::new(),
            target: RefCell::new(None),
        });
        Self {
            done: turn.clone().run(first_request).boxed_local(),
            turn,
        }
    }
}

struct Turn {
    settings: Rc<Settings>,
    log: SharedLog,
    events: Events,
    cancel: CancellationToken,
    target: RefCell<Option<Target>>,
}

impl Turn {
    async fn run(self: Rc<Self>, first_request: reqwest::Request) -> Result<()> {
        let result = self.generate(first_request).await;
        let reason = match &result {
            Ok(reason) => *reason,
            Err(e) => {
                self.events
                    .notice(&format!("Cannot save turn; closing session: {e:#}"));
                "error"
            }
        };
        if reason == "max_tokens" {
            self.events.notice("The model reached its output limit, including reasoning tokens. Check max_output_tokens in the model catalog and the endpoint limit.");
        }
        self.events
            .update(json!({"sessionUpdate":"state_update","state":"idle","stopReason":reason}));
        result.map(|_| ())
    }

    // Provider failures end the turn normally. A failed ledger write instead
    // propagates out of the loop, leaving the turn open for recovery.
    async fn generate(&self, first_request: reqwest::Request) -> Result<&'static str> {
        let mut request = Ok(first_request);
        let mut end_usage = Value::Null;
        let reason = loop {
            let (response, preview) = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => break "cancelled",
                result = async { responses::stream(&self.settings, request?, &self.events).await } => match result {
                    Ok(response) => response,
                    Err(e) => {
                        self.events.notice(&format!("{e:#}"));
                        break "error";
                    }
                },
            };
            let reason = response.reason;
            if response.items.is_empty() {
                // An incomplete response can report usage without creating a step.
                end_usage = response.usage;
                break reason;
            }
            let calls = self.record_response(response, preview)?;
            if calls.is_empty() {
                break reason;
            }
            self.batch(calls, reason != "end_turn").await?;
            if self.cancel.is_cancelled() {
                break "cancelled";
            }
            if reason != "end_turn" {
                break reason;
            }
            request = input::request(&self.settings, &self.log.borrow(), None);
        };
        let mut log = self.log.borrow_mut();
        let measured = input_tokens(&end_usage);
        log.finish_turn(reason, end_usage)?;
        if measured.is_some() {
            self.events.context(&log);
        }
        Ok(reason)
    }

    // Save the entire provider response before publishing it or running any calls.
    fn record_response(
        &self,
        response: responses::Response,
        preview: responses::Preview,
    ) -> Result<Vec<ResponseItem>> {
        let mut log = self.log.borrow_mut();
        let step = log.step + 1;
        let turn = log.turn;
        let measured = input_tokens(&response.usage);
        let calls: Vec<_> = response
            .items
            .iter()
            .filter(|item| item.is_call())
            .cloned()
            .collect();
        let footer = calls.is_empty().then(|| {
            input::step_footer(
                log.config(),
                step,
                measured.or_else(|| log.last_input_tokens()),
            )
        });
        log.append(Record::Response {
            turn,
            step,
            items: response.items,
            usage: response.usage,
            footer,
        })?;
        let Some(Record::Response { items, .. }) = log.records.last() else {
            unreachable!()
        };
        preview.publish(items);
        if measured.is_some() {
            self.events.context(&log);
        }
        Ok(calls)
    }

    async fn batch(&self, calls: Vec<ResponseItem>, stopped: bool) -> Result<()> {
        // Even skipped calls need matching outputs. Commit a handoff only after
        // the last result, so replay and recovery see one complete batch.
        let mut compact = None;
        let mut calls = calls.into_iter();
        while let Some(call) = calls.next() {
            let skip = stopped || compact.is_some() || self.cancel.is_cancelled();
            let args = call.arguments();
            self.events
                .tool(&call, &self.log.borrow().meta().cwd, &args, !skip);
            let out = if skip {
                Output::skipped()
            } else {
                let (output, handoff) = self.call(&call, &args).await;
                compact = handoff;
                output
            };
            self.finish_call(call, out, calls.len() == 0 && compact.is_none())?;
        }
        if let Some(handoff) = compact {
            self.commit(handoff)?;
        }
        Ok(())
    }

    async fn call(&self, call: &ResponseItem, raw: &Value) -> (Output, Option<Handoff>) {
        if call.item["name"] != "bash" {
            return (Output::error("Only bash is supported".into()), None);
        }
        let mut capture = Capture::default();
        let result = async {
            let args = BashArgs::parse(raw)?;
            let after = args.compact_after;
            if let Some(step) = after {
                // Reject invalid cuts before a potentially destructive command.
                input::compact_boundary(&self.log.borrow(), step)?;
            }
            capture = self.execute(call, args).await?;
            let log = self.log.borrow();
            if after.is_some() {
                capture.check_handoff()?;
            }
            // The selection is fixed throughout the turn.
            let out = capture.render(&self.settings, log.config());
            let handoff = after
                .map(|step| input::handoff(&log, step, &call.acp_id, &out))
                .transpose()?;
            Ok::<_, anyhow::Error>((out, handoff))
        }
        .await;
        match result {
            Ok(success) => success,
            Err(error) if raw.get("compact_after").is_some() => {
                let out = capture.rejected(&self.settings, &error);
                self.events.update(json!({
                    "sessionUpdate":"compaction_update", "compactionId":id(),
                    "status":"failed", "error":out.text
                }));
                (out, None)
            }
            Err(e) => (Output::error(format!("bash error: {e:#}")), None),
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
        let update = compacted(&handoff, &log.records)?;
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

    async fn execute(&self, call: &ResponseItem, args: BashArgs<'_>) -> Result<Capture> {
        let cancel = self.cancel.child_token();
        let invocation = {
            let mut log = self.log.borrow_mut();
            Invocation {
                cwd: log.meta().cwd.clone(),
                scratch: log.scratch.clone(),
                transcript: log
                    .transcript(&self.settings)
                    .context("Cannot prepare session history")?,
                cancel: cancel.clone(),
            }
        };
        *self.target.borrow_mut() = Some(Target {
            call: call.item["call_id"].as_str().unwrap().into(),
            terminal: call.acp_id.clone(),
            cancel,
        });
        let result = invocation
            .run(&self.settings, args, |bytes| {
                self.events.terminal_chunk(&call.acp_id, bytes);
            })
            .await;
        *self.target.borrow_mut() = None;
        result
    }

    fn finish_call(&self, call: ResponseItem, output: Output, last: bool) -> Result<()> {
        let mut log = self.log.borrow_mut();
        let step = log.step;
        let turn = log.turn;
        let result = CommandResult {
            call_id: call.item["call_id"].as_str().unwrap().into(),
            terminal_id: call.acp_id,
            annotation: output.annotation(),
            output,
        };
        let footer = last.then(|| input::step_footer(log.config(), step, log.last_input_tokens()));
        log.append(Record::Result {
            turn,
            step,
            result,
            footer,
        })?;
        let Some(Record::Result { result, .. }) = log.records.last() else {
            unreachable!()
        };
        self.events.finished(result);
        Ok(())
    }
}

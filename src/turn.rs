use crate::{
    config::Settings,
    id, input,
    ledger::{CommandResult, Handoff, Ledger, Record, ResponseItem, input_tokens},
    responses,
    shell::{BashArgs, Capture, Invocation, Output},
    wire::{Events, compacted},
};
use acp::v2;
use anyhow::{Context, Result};
use futures_util::future::LocalBoxFuture;
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc};
use tokio_util::sync::CancellationToken;

pub type SharedLog = Rc<RefCell<Ledger>>;

pub struct Worker {
    pub token: CancellationToken,
    pub done: LocalBoxFuture<'static, Result<()>>,
}

impl Worker {
    pub fn start(
        settings: Rc<Settings>,
        log: SharedLog,
        events: Rc<Events>,
        first_request: reqwest::Request,
    ) -> Self {
        let cancel = CancellationToken::new();
        let turn = Turn {
            settings,
            log,
            events,
            cancel: cancel.clone(),
        };
        Self {
            token: cancel,
            done: Box::pin(turn.run(first_request)),
        }
    }
}

struct Turn {
    settings: Rc<Settings>,
    log: SharedLog,
    events: Rc<Events>,
    cancel: CancellationToken,
}

impl Turn {
    async fn run(self, first_request: reqwest::Request) -> Result<()> {
        let result = self.generate(first_request).await;
        let (reason, error) = match result {
            Ok(outcome) => outcome,
            Err(e) => {
                let message = format!("Cannot save turn; closing session: {e:#}");
                self.events
                    .idle(Some("error"), Some(v2::Error::new(-32603, message)));
                return Err(e);
            }
        };
        if reason == "max_tokens" {
            self.events.notice("The model reached its output limit, including reasoning tokens. Check max_output_tokens in the model catalog and the endpoint limit.");
        }
        self.events.idle(Some(reason), error);
        Ok(())
    }

    // Provider failures end the turn normally. A failed ledger write instead
    // propagates out of the loop, leaving the turn open for recovery.
    async fn generate(
        &self,
        first_request: reqwest::Request,
    ) -> Result<(&'static str, Option<v2::Error>)> {
        let mut request = Ok(first_request);
        let mut end_usage = Value::Null;
        let mut error = None;
        let reason = loop {
            let (response, preview) = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => break "cancelled",
                result = async { responses::stream(&self.settings, request?, &self.events).await } => match result {
                    Ok(response) => response,
                    Err(e) => {
                        let message = format!("{e:#}");
                        self.events.notice(&message);
                        error = Some(e.downcast::<v2::Error>().unwrap_or_else(|_| v2::Error::new(-32603, message)));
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
            let Some(items) = self.record_response(response, preview)? else {
                break reason;
            };
            self.batch(&items, reason != "end_turn").await?;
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
        Ok((reason, error))
    }

    // Save the entire provider response before publishing it or running any calls.
    fn record_response(
        &self,
        response: responses::Response,
        preview: responses::Preview,
    ) -> Result<Option<Rc<[ResponseItem]>>> {
        // Share immutable items with the ledger without borrowing it across execution.
        let items: Rc<[ResponseItem]> = response.items.into();
        let complete = !items.iter().any(ResponseItem::is_call);
        let usage = response.usage;
        let mut log = self.log.borrow_mut();
        let step = log.step + 1;
        let measured = input_tokens(&usage);
        let response = Record::Response {
            cwd: log.meta().cwd.clone(),
            turn: log.turn,
            step,
            items: items.clone(),
            usage,
            footer: complete.then(|| {
                input::step_footer(
                    log.config(),
                    step,
                    measured.or_else(|| log.last_input_tokens()),
                )
            }),
        };
        log.append(response)?;
        preview.publish(&items);
        if measured.is_some() {
            self.events.context(&log);
        }
        Ok((!complete).then_some(items))
    }

    async fn batch(&self, items: &[ResponseItem], stopped: bool) -> Result<()> {
        // Even skipped calls need matching outputs. Commit a handoff only after
        // the last result, so replay and recovery see one complete batch.
        let mut compact = None;
        let mut calls = items.iter().filter(|item| item.is_call()).peekable();
        while let Some(call) = calls.next() {
            let skip = stopped || compact.is_some() || self.cancel.is_cancelled();
            let args = call.arguments();
            self.events
                .tool(call, &self.log.borrow().meta().cwd, &args, !skip);
            let out = if skip {
                Output::skipped()
            } else {
                let (output, handoff) = self.call(call, &args).await;
                compact = handoff;
                output
            };
            if let Err(e) = self.finish_call(call, out, calls.peek().is_none() && compact.is_none())
            {
                self.events.unsaved_tool(&call.acp_id);
                for pending in calls {
                    self.events.abandon_tool(&pending.acp_id);
                }
                return Err(e);
            }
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
            let handoff = after.map(|step| input::handoff(&log, step, &call.acp_id));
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
        let expired: Vec<_> = {
            let keep = log.through(handoff.compact_after).len();
            log.cursors_from(keep).map(|(_, c)| c.to_owned()).collect()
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
        self.events.context(&log);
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
        self.events.start_terminal(&call.acp_id, cancel);
        let (capture, group) = invocation
            .run(&self.settings, args, |bytes| {
                self.events.terminal_chunk(bytes)
            })
            .await?;
        let mut log = self.log.borrow_mut();
        log.jobs.retain(|job| job.alive());
        if group.alive() {
            log.jobs.push(group);
        }
        Ok(capture)
    }

    fn finish_call(&self, call: &ResponseItem, output: Output, last: bool) -> Result<()> {
        let mut log = self.log.borrow_mut();
        let step = log.step;
        let turn = log.turn;
        let result = Rc::new(CommandResult {
            call_id: call.item["call_id"].as_str().unwrap().into(),
            terminal_id: call.acp_id.clone(),
            annotation: output.annotation(),
            output,
        });
        let footer = last.then(|| input::step_footer(log.config(), step, log.last_input_tokens()));
        log.append(Record::Result {
            turn,
            step,
            result: result.clone(),
            footer,
        })?;
        self.events.finished(&result);
        Ok(())
    }
}

use crate::{
    config::{Model, Settings},
    id,
    ledger::{Ledger, Record, Submission},
    media, responses,
    turn::{SharedLog, Worker},
    wire::Events,
};
use acp::v2;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::rc::Rc;

// One owner for everything that must stop when the client switches sessions.
pub struct Session {
    pub log: SharedLog,
    pub events: Events,
    pub worker: Option<Worker>,
    pub broker: Option<mcp_cli::Broker>,
    pub settings: Rc<Settings>,
}

// A model's modalities may change between restarts even if its ID doesn't.
// Check the full input before consuming a prompt, not at provider request time.
fn check_media<'a>(
    log: &'a Ledger,
    model: &Model,
    pending: impl IntoIterator<Item = &'a Submission>,
) -> Result<()> {
    let active = log.active.iter().map(|&i| log.records[i].input());
    let pending = pending.into_iter().map(|p| &p.item);
    for (kind, _) in active.chain(pending).flat_map(media::references) {
        ensure!(
            model.supports(kind),
            "model does not support retained {kind}"
        );
    }
    Ok(())
}

impl Session {
    pub async fn close(self) -> Result<()> {
        let result = match self.worker {
            Some(worker) => {
                worker.cancel();
                worker.done.await
            }
            None => Ok(()),
        };
        if let Some(broker) = self.broker {
            broker.shutdown().await;
        }
        result
    }

    pub fn prompt(&mut self, p: &Value) -> Result<Value> {
        let key: Option<v2::IdempotencyKey> =
            serde::Deserialize::deserialize(&p["idempotencyKey"])?;
        if let Some(k) = &key
            && let Some(mid) = self.log.borrow().duplicate(k.as_ref())
        {
            return Ok(json!({"messageId":mid}));
        }
        let model = self.settings.model(&self.log.borrow().config)?;
        let item = media::prompt(
            &self.settings,
            model,
            p["prompt"].as_array().context("expected prompt blocks")?,
        )?;
        let prompt = Submission {
            message_id: id(),
            cursor_id: id(),
            idempotency_key: key.map(|k| k.as_ref().to_owned()),
            item,
        };
        let result = json!({"messageId":prompt.message_id});
        if self.worker.is_some() || !self.log.borrow().queue.is_empty() {
            self.log.borrow_mut().append(Record::Queued { prompt })?;
            self.dequeue();
        } else {
            self.start(prompt)?;
        }
        Ok(result)
    }

    // Failure leaves the head in place. The client can repair the session and
    // retry by resuming or selecting a different model, without losing the FIFO.
    pub fn dequeue(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let next = self.log.borrow().queue.front().cloned();
        if let Some(prompt) = next
            && let Err(e) = self.start(prompt)
        {
            self.events.notice(&format!("Prompt queue paused: {e:#}"));
        }
    }

    fn start(&mut self, prompt: Submission) -> Result<()> {
        let mut log = self.log.borrow_mut();
        let model = self.settings.model(&log.config)?;
        check_media(&log, model, [&prompt])?;
        let footer = responses::step_footer(model, log.step + 1, log.last_input_tokens());
        // Fail before consuming the queue entry if an attachment cannot be read.
        let content = media::replay(&self.settings, &prompt.item)?;
        let mid = prompt.message_id.clone();
        let cursor = prompt.cursor_id.clone();
        log.insert(prompt, footer)?;
        self.events
            .update(json!({"sessionUpdate":"state_update","state":"running"}));
        self.events.user(&mid, Some(&cursor), content);
        self.worker = Some(Worker::start(
            self.settings.clone(),
            model.clone(),
            self.log.clone(),
            self.events.clone(),
            self.broker.as_ref().map(mcp_cli::Broker::environment),
        ));
        Ok(())
    }

    fn idle(&self) -> Result<std::cell::RefMut<'_, Ledger>> {
        ensure!(self.worker.is_none(), "session busy");
        Ok(self.log.borrow_mut())
    }

    pub fn configure(&mut self, p: &Value) -> Result<Value> {
        let mut log = self.idle()?;
        let req: v2::SetSessionConfigOptionRequest = serde::Deserialize::deserialize(p)?;
        let v2::SessionConfigOptionValue::Id { value } = req.value else {
            bail!("expected id value")
        };
        let config = self
            .settings
            .select(&log.config, &req.config_id.0, &value.0)?;
        if config.model != log.config.model {
            check_media(&log, self.settings.model(&config)?, &log.queue)?;
        }
        log.append(Record::Config { config })?;
        let options = self.settings.options(&log.config);
        drop(log);
        self.events
            .update(json!({"sessionUpdate":"config_option_update","configOptions":options}));
        self.dequeue();
        Ok(json!({"configOptions":options}))
    }

    pub fn rewind(&self, cursor: &str) -> Result<()> {
        ensure!(
            self.events.rewind,
            "client did not advertise rewind support"
        );
        let mut log = self.idle()?;
        log.rewind(&self.settings, cursor)?;
        for notice in log.notices.drain(..) {
            self.events.notice(&notice);
        }
        self.events
            .update(json!({"sessionUpdate":"session_rewound","cursorId":cursor}));
        Ok(())
    }
}

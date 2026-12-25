use crate::{
    config::Settings,
    id,
    ledger::{Record, Submission},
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
        let mut log = self.log.borrow_mut();
        let model = self.settings.model(&log.config)?;
        if log.turn == 0 {
            // An empty session can outlive a change to the model catalog.
            let selection = model.selection(&log.config.effort);
            if selection != log.config {
                log.configure(&self.settings, selection)?;
                self.events.notices(&mut log);
            }
        }
        let parts = media::prompt(
            &self.settings,
            &log.config,
            p["prompt"].as_array().context("expected prompt blocks")?,
        )?;
        let prompt = Submission {
            message_id: id(),
            cursor_id: id(),
            idempotency_key: key.map(|k| k.as_ref().to_owned()),
            parts,
        };
        let result = json!({"messageId":prompt.message_id});
        if self.worker.is_some() || !log.queue.is_empty() {
            log.append(Record::Queued { prompt })?;
            drop(log);
            self.dequeue();
        } else {
            drop(log);
            self.start(prompt)?;
        }
        Ok(result)
    }

    // Failure leaves the head in place. The client can repair the session and
    // retry by resuming with the original settings, without losing the FIFO.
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
        // Check availability before consuming the FIFO. A larger catalog entry
        // must not silently expand the window or input types in a frozen prefix.
        ensure!(
            model.context_window >= log.config.context_window
                && log
                    .config
                    .modalities
                    .iter()
                    .all(|kind| model.modalities.contains(kind)),
            "model {} no longer supports the saved context window or input types",
            model.id
        );
        // Prepare both views before consuming the queue entry. Even a text
        // prompt can depend on an unavailable attachment in the active prefix.
        let content = media::replay(&self.settings, &prompt.parts)?;
        let mid = prompt.message_id.clone();
        let cursor = prompt.cursor_id.clone();
        let user = log.user_record(prompt);
        let request = responses::request(&self.settings, &log, Some(&user))?;
        log.append(user)?;
        self.events
            .update(json!({"sessionUpdate":"state_update","state":"running"}));
        self.events.user(&mid, Some(&cursor), content);
        self.worker = Some(Worker::start(
            self.settings.clone(),
            self.log.clone(),
            self.events.clone(),
            self.broker.as_ref().map(mcp_cli::Broker::environment),
            request,
        ));
        Ok(())
    }

    pub fn configure(&self, p: &Value) -> Result<Value> {
        let req: v2::SetSessionConfigOptionRequest = serde::Deserialize::deserialize(p)?;
        let v2::SessionConfigOptionValue::Id { value } = req.value else {
            bail!("expected id value")
        };
        let mut log = self.log.borrow_mut();
        if let Some(config) = self
            .settings
            .select(&log.config, &req.config_id.0, &value.0)?
        {
            log.configure(&self.settings, config)?;
            self.events.notices(&mut log);
        }
        Ok(json!({"configOptions":self.settings.options(&log.config)}))
    }

    pub fn rewind(&self, cursor: &str) -> Result<()> {
        ensure!(
            self.events.rewind,
            "client did not advertise rewind support"
        );
        ensure!(self.worker.is_none(), "session busy");
        let mut log = self.log.borrow_mut();
        log.rewind(&self.settings, cursor)?;
        self.events.notices(&mut log);
        self.events
            .update(json!({"sessionUpdate":"session_rewound","cursorId":cursor}));
        Ok(())
    }
}

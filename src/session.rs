use crate::{
    config::Settings,
    id, input,
    ledger::{Record, Submission},
    media,
    turn::{SharedLog, Worker},
    wire::Events,
};
use acp::v2;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{path::Path, rc::Rc};

pub struct Session {
    pub log: SharedLog,
    pub events: Events,
    pub worker: Option<Worker>,
    pub settings: Rc<Settings>,
}

impl Session {
    pub fn options(&self) -> Value {
        json!({"configOptions":self.settings.options(self.log.borrow().config())})
    }

    pub fn resume(&mut self, cwd: &Path, replay: bool) -> Result<()> {
        ensure!(
            cwd == self.log.borrow().meta().cwd,
            "resume cwd must match saved session"
        );
        self.events
            .resume(&self.settings, &mut self.log.borrow_mut(), replay)?;
        self.dequeue();
        if self.worker.is_none() {
            self.events
                .update(json!({"sessionUpdate":"state_update","state":"idle"}));
        }
        Ok(())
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
        let model = self.settings.model(log.config())?;
        if log.turn == 0 {
            // An empty session can outlive a change to the model catalog.
            let selection = model.selection(&log.config().effort);
            if &selection != log.config() {
                log.configure(selection)?;
                self.events.context(&log);
            }
        }
        let parts = media::prompt(
            &self.settings,
            log.config(),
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

    // Failure leaves the head in place for resume or a configuration change.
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
        let config = log.config();
        let model = self.settings.model(config)?;
        // Check availability before consuming the FIFO. A larger catalog entry
        // must not silently expand the window or input types in the saved selection.
        ensure!(
            model.context_window >= config.context_window
                && config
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
        let request = input::request(&self.settings, &log, Some(&user))?;
        log.append(user)?;
        self.events
            .update(json!({"sessionUpdate":"state_update","state":"running"}));
        self.events.user(&mid, Some(&cursor), content);
        self.worker = Some(Worker::start(
            self.settings.clone(),
            self.log.clone(),
            self.events.clone(),
            request,
        ));
        Ok(())
    }

    pub fn configure(&mut self, p: &Value) -> Result<Value> {
        let req: v2::SetSessionConfigOptionRequest = serde::Deserialize::deserialize(p)?;
        let v2::SessionConfigOptionValue::Id { value } = req.value else {
            bail!("expected id value")
        };
        let selection =
            self.settings
                .select(self.log.borrow().config(), &req.config_id.0, &value.0)?;
        if let Some(config) = selection {
            let mut log = self.log.borrow_mut();
            log.configure(config)?;
            self.events.context(&log);
            drop(log);
            // An explicit selection can repair a queue paused by a catalog change.
            self.dequeue();
        }
        Ok(self.options())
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
        self.events.context(&log);
        Ok(())
    }
}

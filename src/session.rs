use crate::{
    config::Settings,
    id, input,
    ledger::{Ledger, Record, Submission},
    media,
    turn::{SharedLog, Worker},
    wire::Events,
};
use acp::v2;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::HashMap, path::Path, rc::Rc};

pub struct Session {
    pub log: SharedLog,
    pub events: Rc<Events>,
    pub worker: Option<Worker>,
    settings: Rc<Settings>,
    // RPC ids are connection-local, unlike the durable FIFO and retained keys.
    waiters: HashMap<String, Vec<Value>>,
}

impl Session {
    pub fn new(settings: Rc<Settings>, log: Ledger, rewind: bool) -> Self {
        Self {
            events: Events::new(log.id.clone(), rewind),
            settings,
            log: Rc::new(RefCell::new(log)),
            worker: None,
            waiters: HashMap::new(),
        }
    }

    pub fn options(&self) -> Value {
        json!({"configOptions":self.settings.options(self.log.borrow().selected())})
    }

    pub fn resume(&mut self, cwd: &Path, replay: bool) -> Result<Value> {
        let mut log = self.log.borrow_mut();
        self.events
            .resume(&self.settings, &mut log, cwd, replay)
            .map_err(|e| {
                // Repairs are already durable. If replay failed they cannot be
                // sent as live updates before the error response.
                let mut error = crate::rpc_error(e);
                for notice in &log.notices {
                    error.message.push_str("; ");
                    error.message.push_str(notice);
                }
                error
            })?;
        drop(log);
        // Starting a held prompt already publishes its running state.
        if self.worker.is_some() {
            self.events.running();
        } else {
            self.dequeue();
            if self.worker.is_none() {
                self.events.idle(None, None);
            }
        }
        Ok(self.options())
    }

    pub fn prompt(&mut self, p: &Value, rid: &Value) -> Result<Option<Value>> {
        let key: Option<v2::IdempotencyKey> =
            serde::Deserialize::deserialize(&p["idempotencyKey"])?;
        let mut log = self.log.borrow_mut();
        if let Some(k) = &key {
            let k = k.as_ref();
            if let Some(mid) = log.receipts.get(k) {
                return Ok(Some(json!({"messageId":mid})));
            }
            if let Some(held) = log
                .queue
                .iter()
                .find(|p| p.idempotency_key.as_deref() == Some(k))
            {
                self.waiters
                    .entry(held.message_id.clone())
                    .or_default()
                    .push(rid.clone());
                return Ok(None);
            }
        }
        let model = self.settings.model(log.selected())?;
        if log.turn == 0 {
            // An empty session can outlive a change to the model catalog.
            let selection = model.selection(&log.selected().effort);
            if &selection != log.selected() {
                log.configure(selection)?;
                self.events.context(&log);
            }
        }
        let parts = media::prompt(
            &self.settings,
            log.selected(),
            p["prompt"].as_array().context("expected prompt blocks")?,
        )?;
        let prompt = Rc::new(Submission {
            message_id: id(),
            cursor_id: id(),
            idempotency_key: key.map(|k| k.as_ref().to_owned()),
            parts,
        });
        if self.worker.is_some() || !log.queue.is_empty() {
            log.append(Record::Queued {
                prompt: prompt.clone(),
            })?;
            self.waiters
                .insert(prompt.message_id.clone(), vec![rid.clone()]);
            drop(log);
            self.dequeue();
            Ok(None)
        } else {
            drop(log);
            self.start(&prompt)?;
            Ok(Some(json!({"messageId":prompt.message_id})))
        }
    }

    // Failure leaves the head in place for resume or a configuration change.
    pub fn dequeue(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let next = self.log.borrow().queue.front().cloned();
        if let Some(prompt) = next {
            if let Err(e) = self.start(&prompt) {
                self.events.notice(&format!("Prompt queue paused: {e:#}"));
            } else if let Some(ids) = self.waiters.remove(&prompt.message_id) {
                for rid in ids {
                    crate::success(&rid, json!({"messageId":prompt.message_id}));
                }
            }
        }
    }

    pub fn cancel(&mut self) -> Result<()> {
        if let Some(worker) = &self.worker {
            worker.token.cancel();
        }
        self.clear_queue()
    }

    fn clear_queue(&mut self) -> Result<()> {
        if self.log.borrow().queue.is_empty() {
            return Ok(());
        }
        let cleared = self.log.borrow_mut().append(Record::QueueCleared);
        let error = if cleared.is_ok() {
            v2::Error::request_cancelled()
        } else {
            v2::Error::new(
                -32603,
                "Could not persist cancellation; the held prompt may remain on disk",
            )
        };
        for rid in self.waiters.drain().flat_map(|(_, ids)| ids) {
            crate::error(rid, error.clone());
        }
        cleared
    }

    pub async fn stop_worker(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            worker.token.cancel();
            worker.done.await?;
        }
        Ok(())
    }

    pub async fn stop(&mut self) -> Result<()> {
        let result = self.clear_queue();
        self.stop_worker().await?;
        result
    }

    fn start(&mut self, prompt: &Rc<Submission>) -> Result<()> {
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
        let user = log.user_record(prompt.clone());
        let request = input::request(&self.settings, &log, Some(&user))?;
        log.append(user)?;
        self.events.running();
        self.events
            .user(&prompt.message_id, Some(&prompt.cursor_id), content);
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
                .select(self.log.borrow().selected(), &req.config_id.0, &value.0)?;
        let Some(config) = selection else {
            return Ok(self.options());
        };
        self.log.borrow_mut().configure(config)?;
        let options = self.options();
        self.events.update(json!({
            "sessionUpdate":"config_option_update", "configOptions":options["configOptions"]
        }));
        self.events.context(&self.log.borrow());
        // An explicit selection can repair a queue paused by a catalog change.
        self.dequeue();
        Ok(options)
    }

    pub async fn rewind(&mut self, cursor: &str) -> Result<()> {
        ensure!(
            self.events.rewind,
            "client did not advertise rewind support"
        );
        // Validate first. Cancellation can append records but cannot move the cut.
        let end = self.log.borrow().cursor(cursor)?;
        self.stop().await?;
        let mut log = self.log.borrow_mut();
        log.rewind(&self.settings, end)?;
        self.events.notices(&mut log);
        self.events
            .update(json!({"sessionUpdate":"session_rewound","cursorId":cursor}));
        self.events.context(&log);
        Ok(())
    }
}

mod config;
mod guidance;
mod ledger;
mod mcp;
mod media;
mod responses;
mod shell;
mod turn;
mod wire;

use acp::v2;
use anyhow::{Context, Result, bail, ensure};
use config::Settings;
use ledger::{Ledger, Record, Submission};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    io::{self, BufRead},
    path::PathBuf,
    rc::Rc,
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc,
};
use turn::{SharedLog, Worker};
use wire::{Events, send};

fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

struct Server {
    settings: Rc<Settings>,
    initialized: bool,
    cursors: bool,
    rewind: bool,
    session: Option<SharedLog>,
    broker: Option<mcp_cli::Broker>,
    worker: Option<Worker>,
}

fn string<'a>(p: &'a Value, key: &str) -> Result<&'a str> {
    p[key]
        .as_str()
        .with_context(|| format!("expected string {key}"))
}

fn directory(p: &Value) -> Result<PathBuf> {
    let cwd = PathBuf::from(string(p, "cwd")?);
    ensure!(
        cwd.is_absolute() && cwd.is_dir(),
        "cwd must be an existing absolute directory"
    );
    Ok(cwd)
}

impl Server {
    fn events(&self, log: &Ledger) -> Events {
        Events {
            sid: log.id.clone(),
            cursors: self.cursors,
            rewind: self.rewind,
        }
    }

    fn active(&self, p: &Value) -> Result<SharedLog> {
        let sid = string(p, "sessionId")?;
        self.session
            .clone()
            .filter(|s| s.borrow().id == sid)
            .ok_or_else(|| v2::Error::session_not_found(sid).into())
    }

    async fn open(&mut self, method: &str, p: &Value) -> Result<Value> {
        ensure!(self.worker.is_none(), "session busy");
        let servers = mcp::servers(&p["mcpServers"])?;
        ensure!(
            ["additionalDirectories", "configOptions"]
                .iter()
                .all(|&key| p[key].is_null() || p[key].as_array().is_some_and(Vec::is_empty))
                && p["systemPrompt"].is_null(),
            "unsupported session options"
        );
        let settings = &self.settings;
        let mut log = match method {
            "session/new" => Ledger::create(settings, directory(p)?, None)?,
            "session/resume" => {
                ensure!(
                    p["replayFrom"].is_null() || p["replayFrom"]["type"] == "start",
                    "unsupported replayFrom"
                );
                let log = Ledger::open(settings, string(p, "sessionId")?)?;
                if !p["cwd"].is_null() {
                    ensure!(
                        directory(p)? == log.cwd,
                        "resume cwd must match saved session"
                    );
                }
                log
            }
            "session/fork" => {
                let sid = string(p, "sessionId")?;
                let source = match self.session.as_ref().filter(|l| l.borrow().id == sid) {
                    Some(l) => l.clone(),
                    None => Rc::new(RefCell::new(Ledger::open(settings, sid)?)),
                };
                let source = source.borrow();
                let cwd = if p["cwd"].is_null() {
                    source.cwd.clone()
                } else {
                    directory(p)?
                };
                let cursor = if p["cursorId"].is_null() {
                    None
                } else {
                    Some(string(p, "cursorId")?)
                };
                for warning in &source.notices {
                    self.events(&source).notice(warning);
                }
                Ledger::create(settings, cwd, Some((&source, cursor)))?
            }
            _ => unreachable!(),
        };
        let broker = if servers.is_empty() {
            None
        } else {
            Some(mcp_cli::Broker::start(
                servers,
                &log.cwd,
                &std::env::current_exe()?,
            )?)
        };
        let events = self.events(&log);
        for notice in log.notices.drain(..) {
            events.notice(&notice);
        }
        if method == "session/resume" && !p["replayFrom"].is_null() {
            events.replay(settings, &log)?;
        }
        let mut result = json!({"configOptions":settings.options(&log.config)});
        if method != "session/resume" {
            result["sessionId"] = log.id.clone().into();
        }
        self.close().await?;
        self.broker = broker;
        self.session = Some(Rc::new(RefCell::new(log)));
        Ok(result)
    }

    fn start(&mut self, log: SharedLog, prompt: Submission) -> Result<()> {
        let events = {
            let mut log = log.borrow_mut();
            let model = self.settings.model(&log.config)?;
            let context = responses::prompt_usage(&self.settings, model, &log, &prompt.item);
            log.insert(prompt, context)?;
            let events = self.events(&log);
            if let Some(Record::Item { data, .. }) = log.records.last() {
                events.message(&self.settings, data, true)?;
            }
            events
        };
        let mcp = self.broker.as_ref().map(mcp_cli::Broker::environment);
        self.worker = Some(Worker::start(self.settings.clone(), log, events, mcp));
        Ok(())
    }

    fn dequeue(&mut self) -> Result<()> {
        if self.worker.is_none()
            && let Some(log) = self.session.clone()
        {
            let pending = log.borrow().queue.front().cloned();
            if let Some(prompt) = pending {
                self.start(log, prompt)?;
            }
        }
        Ok(())
    }

    fn prompt(&mut self, log: SharedLog, p: &Value) -> Result<Value> {
        let key: Option<v2::IdempotencyKey> = serde_json::from_value(p["idempotencyKey"].clone())?;
        if let Some(k) = &key
            && let Some(mid) = log.borrow().duplicate(k.as_ref())
        {
            return Ok(json!({"messageId":mid}));
        }
        let model = self.settings.model(&log.borrow().config)?;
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
        if self.worker.is_some() {
            log.borrow_mut().append(Record::Queued { prompt })?;
        } else {
            self.start(log, prompt)?;
        }
        Ok(result)
    }

    async fn close(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            worker.control.cancel.cancel();
            worker.done.await?;
        }
        if let Some(broker) = self.broker.take() {
            broker.shutdown().await;
        }
        self.session = None;
        Ok(())
    }

    async fn dispatch(&mut self, method: &str, p: &Value) -> Result<Value> {
        if method == "initialize" {
            ensure!(!self.initialized, "already initialized");
            let session = &p["capabilities"]["session"];
            self.rewind = session["rewind"].is_object();
            self.cursors = self.rewind || session["cursors"].is_object();
            self.initialized = true;
            let mut caps = json!({});
            for kind in ["image", "audio", "video"] {
                if self.settings.models.iter().any(|m| m.supports(kind)) {
                    caps[kind] = json!({});
                }
            }
            return Ok(
                json!({"protocolVersion":2,"info":{"name":"bash-harness","version":env!("CARGO_PKG_VERSION")},
                "capabilities":{"session":{"prompt":caps,"delete":{},"fork":{},"title":{},
                    "mcp":{"stdio":{},"http":{}}}}}),
            );
        }
        ensure!(self.initialized, "initialize ACP v2 first");
        match method {
            "session/new" | "session/fork" | "session/resume" => return self.open(method, p).await,
            "session/list" => {
                let filter: v2::ListSessionsRequest = serde_json::from_value(p.clone())?;
                return Ledger::list(
                    &self.settings.root,
                    filter.cwd.as_ref().map(|d| d.0.as_path()),
                );
            }
            "session/delete" => {
                let sid = string(p, "sessionId")?;
                if self.active(p).is_ok() {
                    self.close().await?;
                }
                Ledger::delete(&self.settings.root, sid)?;
                return Ok(json!({}));
            }
            "session/close" => {
                string(p, "sessionId")?;
                if self.active(p).is_ok() {
                    self.close().await?;
                }
                return Ok(json!({}));
            }
            "session/set_title" => {
                let sid = string(p, "sessionId")?;
                let title = string(p, "title")?.trim().to_owned();
                ensure!(!title.is_empty(), "empty session title");
                let record = Record::Title {
                    title: title.clone(),
                };
                if let Ok(session) = self.active(p) {
                    let mut log = session.borrow_mut();
                    log.append(record)?;
                    self.events(&log)
                        .update(json!({"sessionUpdate":"session_info_update","title":title}));
                } else {
                    let mut log = Ledger::open(&self.settings, sid)?;
                    for notice in &log.notices {
                        self.events(&log).notice(notice);
                    }
                    log.append(record)?;
                }
                return Ok(json!({"title":title}));
            }
            "session/prompt"
            | "session/cancel"
            | "tool_call/cancel"
            | "terminal/cancel"
            | "session/set_config_option"
            | "session/rewind" => {}
            _ => return Err(v2::Error::method_not_found().into()),
        }
        let session = self.active(p)?;
        if method == "session/prompt" {
            return self.prompt(session, p);
        }
        let mut log = session.borrow_mut();
        let events = self.events(&log);
        match method {
            "session/cancel" => {
                if let Some(worker) = &self.worker {
                    worker.control.cancel.cancel();
                }
            }
            "tool_call/cancel" | "terminal/cancel" => {
                let terminal = method == "terminal/cancel";
                let target = string(p, if terminal { "terminalId" } else { "toolCallId" })?;
                self.worker
                    .as_ref()
                    .context("no foreground turn")?
                    .control
                    .cancel_call(target, terminal)?;
            }
            "session/set_config_option" => {
                ensure!(self.worker.is_none(), "session busy");
                let req: v2::SetSessionConfigOptionRequest = serde_json::from_value(p.clone())?;
                let v2::SessionConfigOptionValue::Id { value } = req.value else {
                    bail!("expected id value")
                };
                let mut config = log.config.clone();
                self.settings.set(&mut config, &req.config_id.0, &value.0)?;
                if config.model != log.config.model {
                    let model = self.settings.model(&config)?;
                    for &i in &log.active {
                        media::check_model(model, log.records[i].input())?;
                    }
                }
                log.append(Record::Config { config })?;
                let options = self.settings.options(&log.config);
                events.update(
                    json!({"sessionUpdate":"config_option_update","configOptions":options}),
                );
                return Ok(json!({"configOptions":options}));
            }
            "session/rewind" => {
                ensure!(self.rewind, "client did not advertise rewind support");
                ensure!(self.worker.is_none(), "session busy");
                let cursor_id = string(p, "cursorId")?.to_owned();
                let turn = log.records[log.cursor(&cursor_id)?].turn().unwrap();
                log.append(Record::Rewind {
                    turn,
                    cursor_id: cursor_id.clone(),
                })?;
                events.update(json!({"sessionUpdate":"session_rewound","cursorId":cursor_id}));
            }
            _ => unreachable!(),
        }
        Ok(json!({}))
    }

    async fn receive(&mut self, line: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            return error(Value::Null, v2::Error::parse_error());
        };
        let rid = msg["id"].clone();
        let method = msg["method"].as_str().unwrap_or_default();
        if msg["jsonrpc"] != "2.0"
            || method.is_empty()
            || !(rid.is_null() || rid.is_i64() || rid.is_string())
        {
            return error(Value::Null, v2::Error::invalid_request());
        }
        let notify = msg.get("id").is_none();
        if notify && method != "session/cancel" {
            return;
        }
        let empty = json!({});
        let p = msg.get("params").unwrap_or(&empty);
        if !p.is_object() {
            if !notify {
                error(rid, v2::Error::invalid_params());
            }
            return;
        }
        if method == "initialize" && p["protocolVersion"] != 2 {
            let Ok(version) = serde_json::from_value(p["protocolVersion"].clone()) else {
                return error(rid, v2::Error::invalid_params());
            };
            return error(
                rid,
                v2::Error::unsupported_protocol_version(version, &[acp::ProtocolVersion::V2]),
            );
        }
        match self.dispatch(method, p).await {
            _ if notify => {}
            Ok(result) => send(json!({"jsonrpc":"2.0","id":rid,"result":result})),
            Err(e) => {
                let failure = if let Some(rpc) = e.downcast_ref::<v2::Error>() {
                    rpc.clone()
                } else if let Some(io) = e.downcast_ref::<io::Error>() {
                    if io.kind() == io::ErrorKind::NotFound {
                        v2::Error::resource_not_found()
                    } else {
                        v2::Error::new(-32603, format!("{e:#}"))
                    }
                } else {
                    v2::Error::new(-32602, format!("{e:#}"))
                };
                error(rid, failure);
            }
        }
    }
}

fn error(id: Value, error: v2::Error) {
    send(json!({"jsonrpc":"2.0","id":id,"error":error}));
}

fn main() -> Result<std::process::ExitCode> {
    let mut args = std::env::args();
    let executable = PathBuf::from(args.next().unwrap_or_default());
    if executable.file_name().is_some_and(|s| s == "mcp") || args.next().as_deref() == Some("mcp") {
        return mcp_cli::cli(&args.collect::<Vec<_>>());
    }
    serve()?;
    Ok(std::process::ExitCode::SUCCESS)
}

#[tokio::main(flavor = "current_thread")]
async fn serve() -> Result<()> {
    let mut server = Server {
        settings: Rc::new(Settings::load()?),
        initialized: false,
        cursors: false,
        rewind: false,
        session: None,
        broker: None,
        worker: None,
    };
    let (tx, mut rx) = mpsc::channel(32);
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if tx.blocking_send(line).is_err() {
                break;
            }
        }
    });
    let mut term = signal(SignalKind::terminate())?;
    loop {
        tokio::select! {
            line = rx.recv() => match line { Some(line)=>server.receive(&line).await, None=>break },
            result = async { (&mut server.worker.as_mut().unwrap().done).await }, if server.worker.is_some() => {
                server.worker = None;
                result?;
            }
            _ = tokio::signal::ctrl_c() => break,
            _ = term.recv() => break,
        }
        server.dequeue()?;
    }
    server.close().await
}

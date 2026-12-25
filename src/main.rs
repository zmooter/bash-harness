mod config;
mod guidance;
mod history;
mod ledger;
mod mcp;
mod media;
mod responses;
mod session;
mod shell;
mod turn;
mod wire;

use acp::v2;
use anyhow::{Context, Result, ensure};
use config::Settings;
use ledger::{Ledger, Record};
use serde_json::{Value, json};
use session::Session;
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
use turn::SharedLog;
use wire::{Events, send};

fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

struct Server {
    settings: Rc<Settings>,
    initialized: bool,
    cursors: bool,
    rewind: bool,
    session: Option<Session>,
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

    fn active(&mut self, p: &Value) -> Result<&mut Session> {
        let sid = string(p, "sessionId")?;
        self.session
            .as_mut()
            .filter(|s| s.events.sid == sid)
            .ok_or_else(|| v2::Error::session_not_found(sid).into())
    }

    // Reuse the active ledger rather than trying to lock the same file twice.
    fn load(&self, sid: &str) -> Result<SharedLog> {
        if let Some(session) = &self.session
            && session.events.sid == sid
        {
            return Ok(session.log.clone());
        }
        let mut log = Ledger::open(&self.settings, sid)?;
        let events = self.events(&log);
        for notice in log.notices.drain(..) {
            events.notice(&notice);
        }
        Ok(RefCell::new(log).into())
    }

    fn open_log(&self, method: &str, p: &Value) -> Result<SharedLog> {
        let settings = &self.settings;
        match method {
            "session/new" => {
                Ok(RefCell::new(Ledger::create(settings, directory(p)?, None)?).into())
            }
            "session/resume" => {
                ensure!(
                    p["replayFrom"].is_null() || p["replayFrom"]["type"] == "start",
                    "unsupported replayFrom"
                );
                let log = self.load(string(p, "sessionId")?)?;
                if !p["cwd"].is_null() {
                    ensure!(
                        directory(p)? == log.borrow().cwd,
                        "resume cwd must match saved session"
                    );
                }
                Ok(log)
            }
            "session/fork" => {
                let source = self.load(string(p, "sessionId")?)?;
                let source = source.borrow();
                let cwd = if p["cwd"].is_null() {
                    source.cwd.clone()
                } else {
                    directory(p)?
                };
                let cursor: Option<&str> = serde::Deserialize::deserialize(&p["cursorId"])?;
                let fork = Ledger::create(settings, cwd, Some((&source, cursor)))?;
                Ok(RefCell::new(fork).into())
            }
            _ => unreachable!(),
        }
    }

    async fn open(&mut self, method: &str, p: &Value) -> Result<Value> {
        ensure!(
            self.session.as_ref().is_none_or(|s| s.worker.is_none()),
            "session busy"
        );
        let servers = mcp::servers(&p["mcpServers"])?;
        ensure!(
            ["additionalDirectories", "configOptions"]
                .iter()
                .all(|&key| p[key].is_null() || p[key].as_array().is_some_and(Vec::is_empty))
                && p["systemPrompt"].is_null(),
            "unsupported session options"
        );
        let log = self.open_log(method, p)?;
        let settings = &self.settings;
        let resume = method == "session/resume";
        let events = self.events(&log.borrow());
        let broker = if servers.is_empty() {
            None
        } else {
            Some(mcp_cli::Broker::start(
                servers,
                &log.borrow().cwd,
                &std::env::current_exe()?,
            )?)
        };
        if resume && !p["replayFrom"].is_null() {
            events.replay(settings, &log.borrow())?;
        }
        let mut result = json!({"configOptions":log.borrow().options(settings)});
        if !resume {
            result["sessionId"] = events.sid.clone().into();
        }
        let mut session = Session {
            settings: settings.clone(),
            log,
            events,
            broker,
            worker: None,
        };
        self.close().await?;
        if resume {
            session.dequeue();
            if session.worker.is_none() {
                session
                    .events
                    .update(json!({"sessionUpdate":"state_update","state":"idle"}));
            }
        }
        self.session = Some(session);
        Ok(result)
    }

    async fn close(&mut self) -> Result<()> {
        if let Some(session) = self.session.take() {
            session.close().await?;
        }
        Ok(())
    }

    async fn run_turn(&mut self) -> Result<()> {
        // The worker stays in the session when an incoming request wins select!.
        if let Some(session) = &mut self.session
            && let Some(worker) = &mut session.worker
        {
            let result = (&mut worker.done).await;
            session.worker = None;
            result?;
            session.dequeue();
            Ok(())
        } else {
            std::future::pending().await
        }
    }

    fn initialize(&mut self, p: &Value) -> Result<Value> {
        let version: acp::ProtocolVersion = serde::Deserialize::deserialize(&p["protocolVersion"])?;
        if version != acp::ProtocolVersion::V2 {
            return Err(v2::Error::unsupported_protocol_version(
                version,
                &[acp::ProtocolVersion::V2],
            )
            .into());
        }
        ensure!(!self.initialized, "already initialized");
        let session = &p["capabilities"]["session"];
        self.rewind = session["rewind"].is_object();
        self.cursors = self.rewind || session["cursors"].is_object();
        self.initialized = true;
        let mut prompt = json!({});
        for model in &self.settings.models {
            for kind in &model.modalities {
                prompt[kind] = json!({});
            }
        }
        Ok(json!({
            "protocolVersion": 2,
            "info": {"name":"bash-harness", "version":env!("CARGO_PKG_VERSION")},
            "capabilities": {"session": {
                "prompt":prompt, "delete":{}, "fork":{}, "title":{},
                "mcp":{"stdio":{}, "http":{}}
            }}
        }))
    }

    async fn dispatch(&mut self, method: &str, p: &Value) -> Result<Value> {
        if method == "initialize" {
            return self.initialize(p);
        }
        ensure!(self.initialized, "initialize ACP v2 first");
        match method {
            "session/new" | "session/fork" | "session/resume" => return self.open(method, p).await,
            "session/list" => {
                let filter: v2::ListSessionsRequest = serde::Deserialize::deserialize(p)?;
                return Ledger::list(
                    &self.settings.root,
                    filter.cwd.as_ref().map(|d| d.0.as_path()),
                );
            }
            "session/delete" | "session/close" => {
                let sid = string(p, "sessionId")?;
                if self.session.as_ref().is_some_and(|s| s.events.sid == sid) {
                    self.close().await?;
                }
                if method == "session/delete" {
                    Ledger::delete(&self.settings.root, sid)?;
                }
            }
            "session/set_title" => {
                let title = string(p, "title")?.trim();
                ensure!(!title.is_empty(), "empty session title");
                self.load(string(p, "sessionId")?)?
                    .borrow_mut()
                    .append(Record::Title {
                        title: title.into(),
                    })?;
                if let Ok(session) = self.active(p) {
                    session
                        .events
                        .update(json!({"sessionUpdate":"session_info_update","title":title}));
                }
                return Ok(json!({"title":title}));
            }
            "session/prompt" => return self.active(p)?.prompt(p),
            "session/set_config_option" => return self.active(p)?.configure(p),
            "session/rewind" => self.active(p)?.rewind(string(p, "cursorId")?)?,
            "tool_call/cancel" | "terminal/cancel" => {
                let terminal = method == "terminal/cancel";
                let target = string(p, if terminal { "terminalId" } else { "toolCallId" })?;
                self.active(p)?
                    .worker
                    .as_ref()
                    .context("no foreground turn")?
                    .cancel_call(target, terminal)?;
            }
            _ => return Err(v2::Error::method_not_found().into()),
        }
        Ok(json!({}))
    }

    async fn receive(&mut self, line: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            return error(Value::Null, v2::Error::parse_error());
        };
        let method = msg["method"].as_str().unwrap_or_default();
        if msg["jsonrpc"] != "2.0" || method.is_empty() {
            return error(Value::Null, v2::Error::invalid_request());
        }
        let empty = json!({});
        let p = msg.get("params").unwrap_or(&empty);
        let Some(rid) = msg.get("id") else {
            if method == "session/cancel"
                && let Ok(session) = self.active(p)
                && let Some(worker) = &session.worker
            {
                worker.cancel();
            }
            return;
        };
        if !rid.is_i64() && !rid.is_string() {
            return error(Value::Null, v2::Error::invalid_request());
        }
        if !p.is_object() {
            return error(rid.clone(), v2::Error::invalid_params());
        }
        match self.dispatch(method, p).await {
            Ok(result) => send(json!({"jsonrpc":"2.0","id":rid,"result":result})),
            Err(e) => error(rid.clone(), rpc_error(e)),
        }
    }
}

fn rpc_error(e: anyhow::Error) -> v2::Error {
    if let Some(rpc) = e.downcast_ref::<v2::Error>() {
        return rpc.clone();
    }
    match e.downcast_ref::<io::Error>().map(io::Error::kind) {
        Some(io::ErrorKind::NotFound) => v2::Error::resource_not_found(),
        Some(_) => v2::Error::new(-32603, format!("{e:#}")),
        None => v2::Error::new(-32602, format!("{e:#}")),
    }
}

fn error(id: Value, error: v2::Error) {
    send(json!({"jsonrpc":"2.0","id":id,"error":error}));
}

fn main() -> Result<std::process::ExitCode> {
    let mut args = std::env::args();
    let executable = PathBuf::from(args.next().unwrap_or_default());
    if executable.file_name().is_some_and(|s| s == "mcp") || args.next().as_deref() == Some("mcp") {
        return Ok(mcp_cli::cli(&args.collect::<Vec<_>>()));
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
            line = rx.recv() => match line {
                Some(line) => server.receive(&line).await,
                None => break,
            },
            result = server.run_turn() => {
                if let Err(e) = result {
                    // A failed ledger write requires recovery before accepting more work.
                    eprintln!("Closing session: {e:#}");
                    server.close().await?;
                }
            }
            _ = tokio::signal::ctrl_c() => break,
            _ = term.recv() => break,
        }
    }
    server.close().await
}

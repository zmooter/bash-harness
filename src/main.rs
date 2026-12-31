mod config;
mod guidance;
mod history;
mod input;
mod ledger;
mod media;
mod responses;
mod session;
mod shell;
mod turn;
mod wire;

use acp::v2;
use anyhow::{Context, Result, ensure};
use config::Settings;
use futures_util::future::join_all;
use ledger::{Ledger, Record};
use serde_json::{Value, json};
use session::Session;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    future::poll_fn,
    io::{self, BufRead},
    path::PathBuf,
    rc::Rc,
    task::Poll,
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc,
};
use turn::SharedLog;
use wire::send;

fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

// ACP permits renegotiation until the first non-initialize request.
#[derive(PartialEq)]
enum Phase {
    New,
    Initialized,
    Active,
}

struct Server {
    settings: Rc<Settings>,
    phase: Phase,
    rewind: bool,
    sessions: HashMap<String, Session>,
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

// No native MCP transports. T3 Code still sends a stdio bridge even when
// session.mcp is absent. Its tools are invoked separately through Bash.
fn check_mcp(servers: &Value) -> Result<()> {
    if servers.is_null() {
        return Ok(());
    }
    let servers = servers.as_array().context("expected mcpServers array")?;
    let mut names = HashSet::new();
    let mut t3_bridge = false;
    for server in servers {
        ensure!(server["type"] == "stdio", "unsupported MCP transport");
        let server: v2::McpServerStdio =
            serde::Deserialize::deserialize(server).map_err(|_| v2::Error::invalid_params())?;
        if server.name == "t3-code" {
            t3_bridge =
                std::env::var_os("T3_ACP_MCP_NODE").is_some_and(|node| server.command.0 == node);
        }
        ensure!(names.insert(server.name), "duplicate MCP server name");
        ensure!(server.command.0.is_absolute(), "unsupported MCP server");
    }
    ensure!(
        servers.is_empty() || t3_bridge,
        "MCP servers are not supported"
    );
    Ok(())
}

impl Server {
    fn active(&mut self, p: &Value) -> Result<&mut Session> {
        let sid = string(p, "sessionId")?;
        self.sessions
            .get_mut(sid)
            .ok_or_else(|| v2::Error::session_not_found(sid).into())
    }

    // Title changes and forks don't activate their source or send it live events.
    fn load(&self, sid: &str) -> Result<SharedLog> {
        if let Some(session) = self.sessions.get(sid) {
            return Ok(session.log.clone());
        }
        let log = Ledger::open(&self.settings, sid)?;
        for notice in &log.notices {
            eprintln!("Session {sid}: {notice}");
        }
        Ok(RefCell::new(log).into())
    }

    fn open(&mut self, method: &str, p: &Value) -> Result<Value> {
        ensure!(
            (p["configOptions"].is_null()
                || p["configOptions"].as_array().is_some_and(Vec::is_empty))
                && p["systemPrompt"].is_null(),
            "unsupported session options"
        );
        check_mcp(&p["mcpServers"])?;
        let cwd = directory(p)?;
        if method == "session/resume" {
            let replay = !p["replayFrom"].is_null();
            ensure!(
                !replay || p["replayFrom"]["type"] == "start",
                "unsupported replayFrom"
            );
            let sid = string(p, "sessionId")?;
            // Never replace an active worker. A new attachment only becomes
            // active once its replay and state synchronization succeed.
            if let Some(session) = self.sessions.get_mut(sid) {
                return session.resume(&cwd, replay);
            }
            let log = Ledger::open(&self.settings, sid)?;
            let mut session = Session::new(self.settings.clone(), log, self.rewind);
            let result = session.resume(&cwd, replay)?;
            self.sessions.insert(sid.to_owned(), session);
            return Ok(result);
        }
        let log = if method == "session/fork" {
            let cursor = serde::Deserialize::deserialize(&p["cursorId"])?;
            let source = self.load(string(p, "sessionId")?)?;
            source.borrow().fork(&self.settings, cwd, cursor)?
        } else {
            Ledger::create(&self.settings, cwd)?
        };
        let sid = log.id.clone();
        let session = Session::new(self.settings.clone(), log, self.rewind);
        session.events.notices(&mut session.log.borrow_mut());
        let mut result = session.options();
        result["sessionId"] = sid.clone().into();
        self.sessions.insert(sid, session);
        Ok(result)
    }

    async fn shutdown(&mut self) -> Result<()> {
        // EOF is not session/close. Stop all workers but retain the durable queues.
        let stops = self.sessions.values_mut().map(Session::stop_worker);
        join_all(stops).await.into_iter().collect()
    }

    // Each session owns its future across select! iterations. Replay and input
    // handling run synchronously between polls; live updates cannot interleave.
    async fn run_turn(&mut self) {
        let failed = poll_fn(|cx| {
            for (sid, session) in &mut self.sessions {
                let Some(worker) = &mut session.worker else {
                    continue;
                };
                let Poll::Ready(result) = worker.done.as_mut().poll(cx) else {
                    continue;
                };
                session.worker = None;
                if let Err(e) = result {
                    eprintln!("Closing session {sid}: {e:#}");
                    if let Err(e) = session.cancel() {
                        eprintln!("Cannot clear held prompts: {e:#}");
                    }
                    return Poll::Ready(Some(sid.clone()));
                }
                session.dequeue();
                return Poll::Ready(None);
            }
            Poll::Pending
        })
        .await;
        if let Some(sid) = failed {
            self.sessions.remove(&sid);
        }
    }

    fn initialize(&mut self, p: &Value) -> Result<Value> {
        let version: acp::ProtocolVersion = serde::Deserialize::deserialize(&p["protocolVersion"])?;
        if version < acp::ProtocolVersion::V2 {
            return Err(v2::Error::unsupported_protocol_version(
                version,
                &[acp::ProtocolVersion::V2],
            )
            .into());
        }
        // A newer client's initialization may use a different info shape.
        if version == acp::ProtocolVersion::V2 {
            ensure!(p["info"].is_object(), "expected client info");
            let _: v2::Implementation = serde::Deserialize::deserialize(&p["info"])?;
        }
        let session = &p["capabilities"]["session"];
        self.rewind = session["rewind"].is_object();
        self.phase = Phase::Initialized;
        let mut prompt = json!({});
        for model in &self.settings.models {
            for kind in &model.modalities {
                if kind == "video" {
                    prompt["_meta"][media::VIDEO_CAPABILITY] = json!({});
                } else {
                    prompt[kind] = json!({});
                }
            }
        }
        Ok(json!({
            "protocolVersion": 2,
            "info": {"name":"bash-harness", "version":env!("CARGO_PKG_VERSION")},
            "capabilities": {"session": {
                "prompt":prompt, "delete":{}, "fork":{}, "title":{}
            }}
        }))
    }

    async fn dispatch(&mut self, method: &str, p: &Value) -> Result<Value> {
        match method {
            "initialize" => return self.initialize(p),
            "session/new" | "session/fork" | "session/resume" => return self.open(method, p),
            "session/list" => {
                let filter: v2::ListSessionsRequest = serde::Deserialize::deserialize(p)?;
                ensure!(filter.cursor.is_none(), "unknown session list cursor");
                ensure!(
                    filter.cwd.as_ref().is_none_or(|d| d.0.is_absolute()),
                    "cwd must be absolute"
                );
                return Ledger::list(
                    &self.settings.root,
                    filter.cwd.as_ref().map(|d| d.0.as_path()),
                );
            }
            "session/delete" | "session/close" => {
                let sid = string(p, "sessionId")?;
                if let Some(mut session) = self.sessions.remove(sid) {
                    session.stop().await?;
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
                    session.events.title(title);
                }
                return Ok(json!({"title":title}));
            }
            "session/set_config_option" => return self.active(p)?.configure(p),
            "session/rewind" => self.active(p)?.rewind(string(p, "cursorId")?).await?,
            "tool_call/cancel" | "terminal/cancel" => {
                let terminal = method == "terminal/cancel";
                let target = string(p, if terminal { "terminalId" } else { "toolCallId" })?;
                self.active(p)?.events.cancel_call(target)?;
            }
            _ => return Err(v2::Error::method_not_found().into()),
        }
        Ok(json!({}))
    }

    async fn receive(&mut self, line: &[u8]) {
        let Ok(msg) = serde_json::from_slice::<Value>(line) else {
            return error(Value::Null, v2::Error::parse_error());
        };
        // A response (including an unsolicited one) never gets a response.
        if msg.get("method").is_none()
            && (msg.get("result").is_some() || msg.get("error").is_some())
        {
            return;
        }
        // ACP v2 limits numeric IDs to JSON safe integers; strings are opaque.
        let rid = msg
            .get("id")
            .filter(|v| v.is_string() || v.as_i64().is_some_and(|n| n.unsigned_abs() < (1 << 53)));
        let Some(method) = msg["method"]
            .as_str()
            .filter(|m| !m.is_empty() && msg["jsonrpc"] == "2.0")
        else {
            return error(
                rid.cloned().unwrap_or(Value::Null),
                v2::Error::invalid_request(),
            );
        };
        let empty = json!({});
        let p = msg.get("params").filter(|v| !v.is_null()).unwrap_or(&empty);
        if msg.get("id").is_none() {
            if method == "session/cancel"
                && let Some(sid) = p["sessionId"].as_str()
                && let Some(session) = self.sessions.get_mut(sid)
                && let Err(e) = session.cancel()
            {
                // Do not advance the FIFO if cancellation couldn't be saved.
                eprintln!("Cannot cancel queued prompts; closing session: {e:#}");
                let _ = session.stop_worker().await;
                self.sessions.remove(sid);
            }
            return;
        }
        let Some(rid) = rid else {
            return error(Value::Null, v2::Error::invalid_request());
        };
        match (method, &self.phase) {
            ("initialize", Phase::Active) => {
                return error(rid.clone(), v2::Error::invalid_request());
            }
            ("initialize", _) => (),
            (_, Phase::New) => return error(rid.clone(), v2::Error::invalid_request()),
            _ => self.phase = Phase::Active,
        }
        if !p.is_object() {
            return error(rid.clone(), v2::Error::invalid_params());
        }
        let result = if method == "session/prompt" {
            self.active(p).and_then(|s| s.prompt(p, rid))
        } else {
            self.dispatch(method, p).await.map(Some)
        };
        match result {
            Ok(None) => (), // held for insertion
            Ok(Some(result)) => success(rid, result),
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

fn success(id: &Value, result: Value) {
    let mut reply = json!({"jsonrpc":"2.0","id":id});
    reply["result"] = result;
    send(reply);
}

fn error(id: Value, error: v2::Error) {
    send(json!({"jsonrpc":"2.0","id":id,"error":error}));
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut server = Server {
        settings: Rc::new(Settings::load()?),
        phase: Phase::New,
        rewind: false,
        sessions: HashMap::new(),
    };
    shell::check_support()?;
    let (tx, mut rx) = mpsc::channel(32);
    std::thread::spawn(move || {
        // Decode each JSON frame independently. Invalid UTF-8 is a parse
        // error for that frame, not the end of the client connection.
        for line in io::stdin().lock().split(b'\n') {
            if tx.blocking_send(line).is_err() {
                break;
            }
        }
    });
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    loop {
        tokio::select! {
            line = rx.recv() => match line {
                Some(Ok(line)) => server.receive(&line).await,
                Some(Err(error)) => {
                    server.shutdown().await?;
                    return Err(error).context("reading ACP stdin");
                }
                None => break,
            },
            _ = server.run_turn() => {}
            _ = interrupt.recv() => break,
            _ = term.recv() => break,
        }
    }
    server.shutdown().await
}

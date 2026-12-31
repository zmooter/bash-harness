//! One integration binary, with a shared ACP client and local mock Responses endpoint.

mod acp;
mod compaction;
mod config;
mod guidance;
mod history;
mod responses;
mod session;
mod shell;

use ::acp::v2;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

const WAIT: Duration = Duration::from_secs(6);
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

fn read_post(listener: &TcpListener) -> (TcpStream, Value) {
    listener.set_nonblocking(true).unwrap();
    let start = Instant::now();
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    start.elapsed() < WAIT,
                    "timed out waiting for POST /v1/responses"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accepting POST /v1/responses: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut reader = BufReader::new(&mut stream);
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    assert!(first.starts_with("POST /v1/responses "), "{first}");
    let headers: Vec<_> = reader
        .by_ref()
        .lines()
        .map(|line| line.unwrap().to_lowercase())
        .take_while(|line| !line.is_empty())
        .collect();
    let len = headers
        .iter()
        .find_map(|s| s.strip_prefix("content-length: "))
        .unwrap()
        .parse()
        .unwrap();
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).unwrap();
    (stream, serde_json::from_slice(&bytes).unwrap())
}

struct Harness {
    child: Child,
    lines: Receiver<String>,
    provider: TcpListener,
    updates: Vec<Value>,
    next_id: u64,
    replies: std::collections::HashMap<u64, Value>,
    sid: Value,
    cwd: Value,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.child.stdin.take();
        let status = self.child.wait().unwrap();
        if !thread::panicking() {
            assert!(status.success(), "harness exited with {status}");
        }
    }
}

impl Harness {
    fn command(root: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_bash-harness"));
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", root);
        cmd
    }

    fn spawn(root: &Path, options: Value, env: &[(&str, &str)]) -> Self {
        let provider = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut settings = json!({
            "state_dir": root,
            "base_url": format!("http://{}", provider.local_addr().unwrap()),
            "models": [
                {"id":"vision","modalities":["image"],"context_window":10000,"max_output_tokens":8192},
                {"id":"text","context_window":10000,"efforts":["high","none"]}
            ]
        });
        settings
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        let path = root.join("test-config.json");
        fs::write(&path, settings.to_string()).unwrap();
        let mut child = Self::command(root)
            .env("AGENT_CONFIG", path)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            lines,
            provider,
            updates: vec![],
            next_id: 0,
            replies: Default::default(),
            sid: Value::Null,
            cwd: json!(root),
        }
    }

    fn initialize(&mut self, session: Value) -> v2::InitializeResponse {
        let init = self.rpc(
            "initialize",
            json!({"protocolVersion":2,"info":{"name":"test","version":"1"},"capabilities":{"session":session}}),
        );
        serde_json::from_value(init).unwrap()
    }

    fn launch(root: &Path, options: Value) -> Self {
        let mut h = Self::spawn(root, options, &[]);
        h.initialize(json!({"rewind":{}}));
        h
    }

    fn new(root: &Path) -> Self {
        Self::with_config(root, json!({}))
    }

    fn with_config(root: &Path, options: Value) -> Self {
        let mut h = Self::launch(root, options);
        h.rpc("session/new", json!({"cwd":root}));
        h
    }

    fn read(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(WAIT)
            .unwrap_or_else(|err| panic!("ACP: {err}; last update: {:?}", self.updates.last()));
        let msg: Value = serde_json::from_str(&line).unwrap();
        if msg["method"] == "session/update" {
            let _: v2::UpdateSessionNotification =
                serde::Deserialize::deserialize(&msg["params"]).unwrap();
            self.updates.push(msg["params"]["update"].clone());
        } else if let Some(id) = msg["id"].as_u64() {
            assert!(
                self.replies.insert(id, msg.clone()).is_none(),
                "duplicate response {id}"
            );
        }
        msg
    }

    fn send(&mut self, method: &str, mut p: Value) -> u64 {
        if !matches!(method, "session/new" | "session/list")
            && !self.sid.is_null()
            && p["sessionId"].is_null()
        {
            p["sessionId"] = self.sid.clone();
        }
        if matches!(method, "session/fork" | "session/resume") && p["cwd"].is_null() {
            p["cwd"] = self.cwd.clone();
        }
        self.next_id += 1;
        let msg = json!({"jsonrpc":"2.0","id":self.next_id,"method":method,"params":p});
        writeln!(self.child.stdin.as_mut().unwrap(), "{msg}").unwrap();
        self.next_id
    }

    fn reply(&mut self, id: u64) -> Value {
        loop {
            if let Some(reply) = self.replies.remove(&id) {
                return reply;
            }
            self.read();
        }
    }

    fn raw(&mut self, method: &str, p: Value) -> Value {
        let id = self.send(method, p);
        self.reply(id)
    }

    fn submit(&mut self, text: &str) -> u64 {
        self.send(
            "session/prompt",
            json!({"prompt":[{"type":"text","text":text}],"idempotencyKey":text}),
        )
    }

    fn rpc(&mut self, method: &str, p: Value) -> Value {
        if matches!(method, "session/new" | "session/fork") && !p["cwd"].is_null() {
            self.cwd = p["cwd"].clone();
        }
        let mut reply = self.raw(method, p);
        assert!(reply.get("result").is_some(), "{method}: {reply}");
        let result = reply["result"].take();
        if matches!(method, "session/new" | "session/fork") {
            self.sid = result["sessionId"].clone();
        }
        result
    }

    fn ledger_path(&self, root: &Path) -> PathBuf {
        root.join(format!("sessions/{}.jsonl", self.sid.as_str().unwrap()))
    }

    fn replay(&mut self) {
        self.rpc("session/close", json!({}));
        self.updates.clear();
        self.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
    }

    fn cursor(&self) -> Value {
        let update = self.updates.last().unwrap();
        assert_eq!(update["sessionUpdate"], "cursor_update");
        update["cursorId"].clone()
    }

    fn cancel(&mut self) {
        let notification =
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.sid}});
        writeln!(self.child.stdin.as_mut().unwrap(), "{notification}").unwrap();
    }

    fn terminal_outputs(&self) -> Vec<String> {
        self.updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "terminal_update" && u["exitStatus"].is_object())
            .map(|u| {
                String::from_utf8(B64.decode(u["output"]["data"].as_str().unwrap()).unwrap())
                    .unwrap()
            })
            .collect()
    }

    fn prompt(&mut self, text: &str) -> Value {
        self.rpc(
            "session/prompt",
            json!({"prompt":[{"type":"text","text":text}],"idempotencyKey":text}),
        )["messageId"]
            .clone()
    }

    fn prompt_image(&mut self) {
        self.rpc(
            "session/prompt",
            json!({"prompt":[{"type":"image","mimeType":"image/png","data":PNG}]}),
        );
    }

    fn until(&mut self, field: &str, value: &str) -> Value {
        loop {
            let update = &self.read()["params"]["update"];
            if update[field] == value {
                return update.clone();
            }
        }
    }

    fn respond(&self, output: &[Value]) -> Value {
        self.respond_with_usage(
            output,
            json!({"input_tokens":8600,"output_tokens":500,"total_tokens":9100}),
        )
    }

    fn respond_with_usage(&self, output: &[Value], usage: Value) -> Value {
        let mut events = String::new();
        for (i, item) in output.iter().enumerate() {
            let kind = match item["type"].as_str().unwrap() {
                "message" => "response.output_text.delta",
                "reasoning" => "response.reasoning_summary_text.delta",
                _ => continue,
            };
            let delta = json!({"type":kind,"delta":"partial","output_index":i});
            events.push_str(&format!("event: {kind}\r\ndata: {delta}\r\n\r\n"));
        }
        let event = json!({"type":"response.completed","response":{"output":output,"usage":usage}});
        events.push_str(&format!("data: {event}\n\n"));
        self.send_events(&events)
    }

    fn send_events(&self, events: &str) -> Value {
        let (mut stream, body) = read_post(&self.provider);
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{events}", events.len()).unwrap();
        body
    }

    fn http_error(&self, status: u16, retry_after: &str, message: &str) -> Value {
        let (mut stream, body) = read_post(&self.provider);
        let error = json!({"error":{"message":message}}).to_string();
        write!(stream, "HTTP/1.1 {status} Error\r\nRetry-After: {retry_after}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{error}", error.len()).unwrap();
        body
    }

    fn end(&mut self) -> Value {
        let body = self.respond(&[json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]})]);
        assert_eq!(self.until("state", "idle")["stopReason"], "end_turn");
        body
    }
}

fn omitted(label: &Value) -> String {
    format!(
        "{} (media omitted: unsupported by current model)",
        label["text"].as_str().unwrap()
    )
}

fn meter(item: &Value) -> &str {
    assert_eq!(item["type"], "message");
    assert_eq!(item["role"], "user");
    assert_eq!(item["content"].as_array().unwrap().len(), 1);
    assert_eq!(item["content"][0]["type"], "input_text");
    item["content"][0]["text"].as_str().unwrap()
}

fn tool_text<'a>(body: &'a Value, call_id: &str) -> &'a str {
    let result = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call_id)
        .unwrap();
    result["output"].as_str().unwrap()
}

fn history_lines(body: &Value, id: &str) -> Vec<Value> {
    let output = tool_text(body, id);
    let (lines, exit) = output.rsplit_once('\n').unwrap();
    assert!(exit.starts_with("[exit=0 |"), "{output}");
    let history: Vec<Value> = lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (i, step) in history.iter().enumerate() {
        assert_eq!(step["step"], i + 1);
    }
    history
}

fn call(name: &str, command: &str) -> Value {
    call_with(name, json!({"command":command}))
}

fn call_with(name: &str, args: Value) -> Value {
    json!({"type":"function_call","call_id":name,"name":"bash","arguments":args.to_string()})
}

fn compact(name: &str, command: &str, after: u64) -> Value {
    call_with(name, json!({"command":command, "compact_after":after}))
}

fn spill_path<'a>(output: &'a str, label: &str) -> &'a Path {
    let (_, rest) = output.split_once(&format!("{label}: ")).unwrap();
    Path::new(rest.split_once(']').unwrap().0)
}

fn assert_same_prefix(original: &Value, replay: &Value) {
    for key in ["instructions", "tools", "prompt_cache_key"] {
        // Also check tool property order, which JSON object equality ignores.
        assert_eq!(original[key].to_string(), replay[key].to_string(), "{key}");
    }
}

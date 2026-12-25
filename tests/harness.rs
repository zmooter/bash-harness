use acp::v2;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

const WAIT: Duration = Duration::from_secs(6);
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

fn read_post(listener: &TcpListener, path: &str) -> (TcpStream, Vec<String>, Value) {
    listener.set_nonblocking(true).unwrap();
    let start = Instant::now();
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(start.elapsed() < WAIT, "timed out waiting for POST {path}");
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accepting POST {path}: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut reader = BufReader::new(&mut stream);
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    assert!(first.starts_with(&format!("POST {path} ")), "{first}");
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
    (stream, headers, serde_json::from_slice(&bytes).unwrap())
}

struct Harness {
    child: Child,
    lines: Receiver<String>,
    provider: TcpListener,
    updates: Vec<Value>,
    sid: Value,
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
    fn spawn(root: &Path, env: &[(&str, &str)]) -> Self {
        let provider = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_bash-harness"))
            .env("HOME", root)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("AGENT_PROJECT_INSTRUCTIONS")
            .env("AGENT_STATE_DIR", root)
            .env(
                "OPENAI_BASE_URL",
                format!("http://{}", provider.local_addr().unwrap()),
            )
            .env("AGENT_MODELS", r#"[{"id":"vision","modalities":["image"],"context_window":10000,"max_output_tokens":8192},{"id":"text","context_window":10000,"efforts":["high","none"]}]"#)
            .env_remove("OPENAI_API_KEY")
            .env_remove("AGENT_MEDIA_BYTES")
            .env_remove("AGENT_MAX_RETRIES")
            .env_remove("AGENT_RETRY_INITIAL_DELAY_MS")
            .env_remove("AGENT_RETRY_MAX_DELAY_MS")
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
            sid: Value::Null,
        }
    }

    fn initialize(&mut self, session: Value) -> v2::InitializeResponse {
        let init = self.rpc(
            "initialize",
            json!({"protocolVersion":2,"info":{"name":"test","version":"1"},"capabilities":{"session":session}}),
        );
        serde_json::from_value(init).unwrap()
    }

    fn launch(root: &Path, env: &[(&str, &str)]) -> Self {
        let mut h = Self::spawn(root, env);
        h.initialize(json!({"rewind":{}}));
        h
    }

    fn new(root: &Path) -> Self {
        let mut h = Self::launch(root, &[]);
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
                serde_json::from_value(msg["params"].clone()).unwrap();
            self.updates.push(msg["params"]["update"].clone());
        }
        msg
    }

    fn raw(&mut self, method: &str, mut p: Value) -> Value {
        if !matches!(method, "session/new" | "session/list")
            && !self.sid.is_null()
            && p["sessionId"].is_null()
        {
            p["sessionId"] = self.sid.clone();
        }
        let msg = json!({"jsonrpc":"2.0","id":1,"method":method,"params":p});
        writeln!(self.child.stdin.as_mut().unwrap(), "{msg}").unwrap();
        loop {
            let reply = self.read();
            if reply["id"] == 1 {
                return reply;
            }
        }
    }

    fn rpc(&mut self, method: &str, p: Value) -> Value {
        let mut reply = self.raw(method, p);
        assert!(reply.get("result").is_some(), "{method}: {reply}");
        let result = reply["result"].take();
        if matches!(method, "session/new" | "session/fork") {
            self.sid = result["sessionId"].clone();
        }
        result
    }

    fn cancel(&mut self) {
        let notification =
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.sid}});
        writeln!(self.child.stdin.as_mut().unwrap(), "{notification}").unwrap();
    }

    fn terminal_outputs(&self) -> Vec<String> {
        self.updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "terminal_output_chunk")
            .map(|u| String::from_utf8(B64.decode(u["data"].as_str().unwrap()).unwrap()).unwrap())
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
        let (mut stream, _, body) = read_post(&self.provider, "/v1/responses");
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{events}", events.len()).unwrap();
        body
    }

    fn http_error(&self, status: u16, retry_after: &str, message: &str) -> Value {
        let (mut stream, _, body) = read_post(&self.provider, "/v1/responses");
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

#[test]
fn transient_http_errors_retry_only_the_current_request() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt_image();
    h.respond(&[call("write", "echo once >> runs")]);
    let body = h.http_error(429, "0", "rate limited");
    // Retrying must not even need to rehydrate the attachment.
    fs::remove_dir_all(root.path().join("media")).unwrap();
    assert_eq!(h.http_error(503, "0", "unavailable"), body);
    assert_eq!(h.end(), body);
    assert_eq!(
        fs::read_to_string(root.path().join("runs")).unwrap(),
        "once\n"
    );
    assert_eq!(
        h.updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "usage_update")
            .count(),
        2
    );
}

#[test]
fn early_disconnects_retry_with_fresh_stream_state() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("start");
    let (connection, _, body) = read_post(&h.provider, "/v1/responses");
    drop(connection);
    let abandoned = json!({"type":"response.output_item.done", "output_index":1,
        "item":call("abandoned", "touch unexpected")});
    assert_eq!(h.send_events(&format!("data: {abandoned}\n\n")), body);
    let item = json!({"type":"response.output_item.done", "output_index":0,
        "item":{"type":"message","role":"assistant","content":[]}});
    let done = json!({"type":"response.completed","response":{}});
    assert_eq!(
        h.send_events(&format!("data: {item}\n\ndata: {done}\n\n")),
        body
    );
    assert_eq!(h.until("state", "idle")["stopReason"], "end_turn");
    assert!(!root.path().join("unexpected").exists());
}

#[test]
fn retries_are_bounded_and_report_the_final_error() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("temporary");
    for status in [408, 409] {
        h.http_error(status, "0", "temporary");
        let notice = h.until("sessionUpdate", "notice");
        assert!(notice["title"].as_str().unwrap().contains("retrying"));
    }
    h.http_error(502, "0", "still unavailable");
    assert_eq!(
        h.until("sessionUpdate", "notice")["title"],
        "Responses HTTP 502 Bad Gateway: still unavailable"
    );
    assert_eq!(h.until("state", "idle")["stopReason"], "error");

    for (status, delay) in [(401, "0"), (429, "3600")] {
        h.prompt(&status.to_string());
        h.http_error(status, delay, "stop");
        let notice = h.until("sessionUpdate", "notice");
        assert!(notice["title"].as_str().unwrap().ends_with(": stop"));
        assert_eq!(h.until("state", "idle")["stopReason"], "error");
    }
}

#[test]
fn retry_settings_control_the_budget_and_provider_wait_limit() {
    let root = tempdir().unwrap();
    let mut h = Harness::launch(
        root.path(),
        &[
            ("AGENT_MAX_RETRIES", "3"),
            ("AGENT_RETRY_INITIAL_DELAY_MS", "1"),
            ("AGENT_RETRY_MAX_DELAY_MS", "10"),
        ],
    );
    h.rpc("session/new", json!({"cwd":root.path()}));
    h.prompt("custom");
    for _ in 0..3 {
        h.http_error(503, "invalid", "busy");
    }
    h.end();
    h.prompt("too long");
    h.http_error(429, "1", "wait");
    assert_eq!(h.until("state", "idle")["stopReason"], "error");

    let sid = h.sid.clone();
    drop(h);
    let mut h = Harness::launch(root.path(), &[("AGENT_MAX_RETRIES", "0")]);
    h.sid = sid;
    h.rpc("session/resume", json!({}));
    h.prompt("disabled");
    h.http_error(503, "0", "busy");
    assert_eq!(h.until("state", "idle")["stopReason"], "error");
}

#[test]
fn invalid_retry_settings_are_rejected_at_startup() {
    let root = tempdir().unwrap();
    for (name, value) in [
        ("AGENT_MAX_RETRIES", "-1"),
        ("AGENT_RETRY_INITIAL_DELAY_MS", "0"),
        ("AGENT_RETRY_MAX_DELAY_MS", "invalid"),
        ("AGENT_RETRY_MAX_DELAY_MS", "499"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_bash-harness"))
            .env("AGENT_STATE_DIR", root.path())
            .env("AGENT_MODELS", r#"[{"id":"test","context_window":10000}]"#)
            .env_remove("AGENT_MAX_RETRIES")
            .env_remove("AGENT_RETRY_INITIAL_DELAY_MS")
            .env_remove("AGENT_RETRY_MAX_DELAY_MS")
            .env(name, value)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(name));
    }
}

#[test]
fn no_retry_after_visible_output_or_protocol_errors() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    for event in [
        r#"{"type":"response.output_text.delta","delta":"part"}"#,
        r#"{"type":"response.reasoning_text.delta","delta":"part"}"#,
        r#"{"type":"response.failed","response":{"error":{"message":"bad"}}}"#,
        "invalid json",
    ] {
        h.prompt(event);
        h.send_events(&format!("data: {event}\n\n"));
        let notice = h.until("sessionUpdate", "notice");
        assert!(!notice["title"].as_str().unwrap().contains("retrying"));
        assert_eq!(h.until("state", "idle")["stopReason"], "error");
    }
}

#[test]
fn cancellation_interrupts_retry_after_and_advances_queue() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("first");
    h.prompt("queued");
    h.http_error(429, "30", "busy");
    let notice = h.until("sessionUpdate", "notice");
    assert!(notice["title"].as_str().unwrap().contains("30.0s"));
    h.cancel();
    assert_eq!(h.until("state", "idle")["stopReason"], "cancelled");
    assert_eq!(h.end()["input"][2]["content"][0]["text"], "queued");
}

#[test]
fn reasoning_only_output_limit_reports_the_cause_and_replays_the_snapshot() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("think");
    let delta = json!({"type":"response.reasoning_text.delta","output_index":0,"delta":"part"});
    let item = json!({"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"partial"}]});
    let event = json!({"type":"response.incomplete","response":{
        "output":[item], "incomplete_details":{"reason":"max_output_tokens"}, "usage":{"output_tokens":8192}
    }});
    // EOF may terminate the final SSE event without a blank line.
    let body = h.send_events(&format!("data: {delta}\n\ndata: {event}"));
    assert_eq!(body["max_output_tokens"], 8192);
    let mid = h.until("sessionUpdate", "agent_thought_chunk")["messageId"].clone();
    let snapshot = h.until("sessionUpdate", "agent_thought");
    assert_eq!(snapshot["messageId"], mid);
    assert_eq!(snapshot["content"][0]["text"], "partial");
    assert!(
        h.until("sessionUpdate", "notice")["title"]
            .as_str()
            .unwrap()
            .contains("max_output_tokens")
    );
    assert_eq!(h.until("state", "idle")["stopReason"], "max_tokens");
    h.updates.clear();
    h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
    assert!(h.updates.contains(&snapshot));
}

#[test]
fn resume_active_session_replays_without_relocking_or_interrupting_work() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    let id = h.prompt("first");
    let resume = json!({"cwd":root.path(), "replayFrom":{"type":"start"}});
    assert!(h.raw("session/resume", resume.clone())["error"].is_object());
    let first = h.end();
    h.updates.clear();
    h.rpc("session/resume", resume);
    assert_eq!(h.updates.first().unwrap()["messageId"], id);
    assert_eq!(
        h.updates[h.updates.len() - 2]["sessionUpdate"],
        "replay_complete"
    );
    let idle = json!({"sessionUpdate":"state_update","state":"idle"});
    assert_eq!(h.updates.last().unwrap(), &idle);
    h.updates.clear();
    h.rpc("session/resume", json!({"cwd":root.path()}));
    assert_eq!(h.updates, [idle]);
    assert_eq!(h.prompt("first"), id);
    h.prompt("second");
    let second = h.end();
    assert_eq!(second["input"][0], first["input"][0]);
    assert_eq!(second["input"][2]["role"], "assistant");
    assert_eq!(
        meter(&second["input"][3]),
        "[step=2 | last_ctx=8600/10000 (86%)]"
    );
    assert_eq!(second["input"][4]["content"][0]["text"], "second");
    assert_eq!(
        meter(&second["input"][5]),
        "[step=3 | last_ctx=8600/10000 (86%)]"
    );
}

#[test]
fn resume_and_fork_reuse_the_recorded_prefix_not_the_current_template() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut h = Harness::new(root);
    h.prompt("first");
    let first = h.end();
    let sid = h.sid.clone();
    drop(h);

    let path = root.join(format!("sessions/{}.jsonl", sid.as_str().unwrap()));
    let mut records: Vec<Value> = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_same_prefix(&first, &records[0]);
    assert_eq!(records[1]["footer"], meter(&first["input"][1]));

    // Simulate a ledger written by a build with different model-facing text.
    records[0]["instructions"] = json!("Original instructions.\n");
    records[0]["tools"][0]["description"] = json!("Original tool description.");
    records[1]["footer"] = json!("Original footer.");
    let mut file = fs::File::create(&path).unwrap();
    for record in &records {
        writeln!(file, "{record}").unwrap();
    }
    drop(file);

    let mut h = Harness::launch(root, &[]);
    h.sid = sid.clone();
    h.rpc("session/resume", json!({}));
    h.prompt("resume");
    let resumed = h.end();
    assert_same_prefix(&records[0], &resumed);
    let history = resumed["input"].as_array().unwrap();
    assert_eq!(meter(&history[1]), "Original footer.");
    h.rpc("session/fork", json!({}));
    assert_ne!(h.sid, sid);
    h.prompt("fork");
    let fork = h.end();
    assert_same_prefix(&records[0], &fork);
    assert_eq!(&fork["input"].as_array().unwrap()[..history.len()], history);
}

#[test]
fn guidance_is_scoped_to_step_one_and_not_shown_in_acp() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let global = home.join(".config/bash-harness/AGENTS.md");
    let cwd = home.join("work");
    fs::create_dir_all(global.parent().unwrap()).unwrap();
    fs::create_dir_all(cwd.join("child")).unwrap();
    fs::write(&global, "personal defaults").unwrap();
    fs::write(home.join("AGENTS.md"), "parent rules").unwrap();
    fs::write(cwd.join("AGENTS.md"), "local rules").unwrap();
    fs::write(cwd.join("child/AGENTS.md"), "child rules").unwrap();

    let mut h = Harness::launch(home, &[]);
    h.rpc("session/new", json!({"cwd":cwd}));
    fs::remove_file(global).unwrap();
    fs::write(cwd.join("AGENTS.md"), "changed rules").unwrap();
    h.prompt("first");
    let first = h.end();
    let content = &first["input"][0]["content"];
    assert_eq!(content.as_array().unwrap().len(), 2);
    assert_eq!(content[0]["type"], "input_text");
    assert_eq!(content[1], json!({"type":"input_text", "text":"first"}));
    let guidance = content[0]["text"].as_str().unwrap();
    let (_, project) = guidance.split_once("personal defaults").unwrap();
    assert!(project.contains("local rules"));
    for text in ["parent rules", "child rules", "changed rules"] {
        assert!(!guidance.contains(text));
    }
    assert!(guidance.contains(cwd.join("AGENTS.md").to_str().unwrap()));
    let instructions = first["instructions"].as_str().unwrap();
    assert!(!instructions.contains("local rules") && !instructions.contains("personal defaults"));

    h.rpc("session/close", json!({}));
    h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
    let prompts: Vec<_> = h
        .updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "user_message")
        .collect();
    assert_eq!(prompts.len(), 2);
    for prompt in prompts {
        assert_eq!(prompt["content"], json!([{"type":"text", "text":"first"}]));
    }
    h.prompt("second");
    let resumed = h.end();
    assert_eq!(resumed["input"][0], first["input"][0]);
    assert_eq!(
        resumed["input"][4]["content"],
        json!([{"type":"input_text", "text":"second"}])
    );

    h.rpc("session/fork", json!({"cwd":home}));
    h.prompt("compact");
    let fork = h.respond(&[compact("retain", "echo findings", 1)]);
    assert_eq!(fork["input"][0], first["input"][0]);
    let retained = h.respond(&[compact("reset", "echo summary", 0)]);
    assert_eq!(retained["input"][0], first["input"][0]);
    let reset = h.end();
    assert_same_prefix(&first, &reset);
    assert!(!reset.to_string().contains("local rules"));
    assert!(!reset.to_string().contains("personal defaults"));
    h.rpc("session/close", json!({}));
    h.rpc("session/resume", json!({}));
    h.prompt("continue");
    let continued = h.end();
    assert_eq!(continued["input"][0], reset["input"][0]);

    h.rpc("session/new", json!({"cwd":cwd}));
    h.prompt("new session");
    let updated = h.end();
    let guidance = updated["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(guidance.contains("changed rules"));
    assert!(!guidance.contains("personal defaults"));

    // A missing local file must not cause fallback to a parent.
    fs::create_dir(home.join(".git")).unwrap();
    fs::remove_file(cwd.join("AGENTS.md")).unwrap();
    h.rpc("session/new", json!({"cwd":cwd}));
    h.prompt("no local guidance");
    let body = h.end();
    assert_eq!(
        body["input"][0]["content"],
        json!([{"type":"input_text", "text":"no local guidance"}])
    );
}

#[test]
fn disabling_project_guidance_still_loads_global_xdg_rules() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    fs::write(home.join("AGENTS.md"), "workspace rules").unwrap();
    let config = home.join("config");
    fs::create_dir_all(config.join("bash-harness")).unwrap();
    fs::write(config.join("bash-harness/AGENTS.md"), "global rules").unwrap();
    let mut h = Harness::launch(
        home,
        &[
            ("AGENT_PROJECT_INSTRUCTIONS", "0"),
            ("XDG_CONFIG_HOME", config.to_str().unwrap()),
        ],
    );
    h.rpc("session/new", json!({"cwd":home}));
    h.prompt("global only");
    let body = h.end();
    let instructions = body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(instructions.contains("global rules"));
    assert!(!instructions.contains("workspace rules"));
}

#[test]
fn guidance_counts_toward_compaction_headroom_only_when_step_one_is_kept() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("AGENTS.md"), "x".repeat(32_000)).unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("start");
    // No provider measurement: the estimate must include the retained guidance.
    h.respond_with_usage(&[compact("keep", "printf '%03000d' 0", 1)], Value::Null);
    let body = h.respond(&[compact("reset", "printf '%03000d' 0", 0)]);
    let output = tool_text(&body, "keep");
    assert!(output.contains("too large") && !output.contains("0000000000"));
    assert_eq!(
        fs::read(spill_path(output, "full output")).unwrap(),
        vec![b'0'; 3000]
    );
    let reset = h.end();
    assert_eq!(
        reset["input"][0]["content"][0]["text"],
        format!("Handoff from step 3:\n{}", "0".repeat(3000))
    );
}

#[test]
fn invalid_guidance_does_not_publish_a_partial_session() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let cwd = root.join("project");
    fs::create_dir(&cwd).unwrap();
    let path = cwd.join("AGENTS.md");
    let mut h = Harness::launch(root, &[]);
    for bytes in [vec![0xff], vec![b'x'; 65537]] {
        fs::write(&path, bytes).unwrap();
        let reply = h.raw("session/new", json!({"cwd":cwd}));
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("AGENTS.md")
        );
    }
    fs::remove_file(&path).unwrap();
    fs::write(root.join("outside"), "not project guidance").unwrap();
    std::os::unix::fs::symlink("../outside", path).unwrap();
    assert!(h.raw("session/new", json!({"cwd":cwd}))["error"].is_object());
    assert_eq!(h.rpc("session/list", json!({}))["sessions"], json!([]));
}

#[test]
fn model_and_effort_lock_on_first_prompt_and_follow_retained_history() {
    let root = tempdir().unwrap();
    let models = r#"[
        {"id":"first","context_window":10000,"default_effort":"medium","max_output_tokens":8192},
        {"id":"second","context_window":10000,"efforts":["none","high"],"default_effort":"high"}
    ]"#;
    let mut h = Harness::launch(root.path(), &[("AGENT_MODELS", models)]);
    let new = h.rpc("session/new", json!({"cwd":root.path()}));
    let _: v2::NewSessionResponse = serde_json::from_value(new.clone()).unwrap();
    let effort = &new["configOptions"][1];
    assert_eq!(effort["currentValue"], "medium");
    assert_eq!(effort["options"][0]["value"], "low");
    // A rejected prompt cannot lock the defaults.
    assert!(h.raw("session/prompt", json!({"prompt":[]}))["error"].is_object());
    let set = |id: &str, value: &str| json!({"type":"id","configId":id,"value":value});
    let method = "session/set_config_option";
    let second = h.rpc(method, set("model", "second"));
    let effort = &second["configOptions"][1];
    assert_eq!(effort["currentValue"], "high");
    assert_eq!(effort["options"].as_array().unwrap().len(), 2);
    assert_eq!(
        h.raw(method, set("effort", "medium"))["error"]["code"],
        -32602
    );
    h.rpc(method, set("effort", "none"));
    h.rpc(method, set("effort", "high"));
    let first = h.rpc(method, set("model", "first"));
    assert_eq!(first["configOptions"][1]["currentValue"], "high");
    h.rpc(method, set("model", "second"));
    h.rpc(method, set("effort", "none"));
    h.prompt("start");
    let cursor = h.updates.last().unwrap()["cursorId"].clone();
    let locked = h
        .updates
        .iter()
        .rev()
        .find(|u| u["sessionUpdate"] == "config_option_update")
        .unwrap()["configOptions"]
        .clone();
    for option in locked.as_array().unwrap() {
        assert_eq!(option["options"].as_array().unwrap().len(), 1);
        assert_eq!(option["currentValue"], option["options"][0]["value"]);
    }
    assert_eq!(
        h.rpc(method, set("model", "second"))["configOptions"],
        locked
    );
    assert_eq!(
        h.raw(method, set("effort", "high"))["error"]["code"],
        -32602
    );
    let body = h.end();
    assert_eq!(body["reasoning"]["effort"], "none");
    assert!(body.get("max_output_tokens").is_none());
    let instructions = body["instructions"].as_str().unwrap();
    assert!(instructions.contains("Configured model: second"));
    assert!(instructions.contains("Reasoning effort: none"));
    assert_eq!(
        h.raw(method, set("model", "first"))["error"]["code"],
        -32602
    );
    h.rpc("session/close", json!({}));
    let resumed = h.rpc("session/resume", json!({"cwd":root.path()}));
    assert_eq!(resumed["configOptions"], locked);
    assert_eq!(
        h.rpc(method, set("effort", "none"))["configOptions"],
        locked
    );
    assert_eq!(
        h.raw(method, set("effort", "high"))["error"]["code"],
        -32602
    );
    let branch = h.rpc("session/fork", json!({}));
    assert_eq!(branch["configOptions"], locked);
    h.prompt("follow-up");
    let later = h.updates.last().unwrap()["cursorId"].clone();
    assert_same_prefix(&body, &h.end());
    h.rpc("session/rewind", json!({"cursorId":later}));
    assert_eq!(
        h.raw(method, set("model", "first"))["error"]["code"],
        -32602
    );
    let empty = h.rpc("session/fork", json!({"cursorId":cursor}));
    assert_eq!(
        empty["configOptions"][0]["options"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    h.rpc(method, set("model", "first"));
    h.prompt("start");
    let fresh = h.end();
    assert_eq!(fresh["model"], "first");
    assert_eq!(fresh["reasoning"]["effort"], "medium");
    assert_eq!(fresh["max_output_tokens"], 8192);
    assert!(
        fresh["instructions"]
            .as_str()
            .unwrap()
            .contains("Configured model: first")
    );
}

#[test]
fn unsupported_default_effort_is_rejected_at_startup() {
    let root = tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bash-harness"))
        .env("AGENT_STATE_DIR", root.path())
        .env("AGENT_MODELS", r#"[{"id":"limited","context_window":10000,"efforts":["low"],"default_effort":"high"}]"#)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.contains("default_effort") && error.contains("limited"),
        "{error}"
    );
}

#[test]
fn mcp_stdio_is_lazy_reused_and_scoped_to_the_open_session() {
    let root = tempdir().unwrap();
    let mut h = Harness::launch(root.path(), &[]);
    let script = r#"
        echo $$ >> starts
        count=0
        while IFS= read -r line; do
            [[ $line =~ \"id\":([0-9]+) ]] || continue
            id=${BASH_REMATCH[1]}
            case "$line" in
              *'"initialize"'*) result='{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"demo","version":"1"},"instructions":"PRIVATE_GUIDANCE"}' ;;
              *'"tools/list"'*) result='{"tools":[{"name":"count","inputSchema":{"type":"object"}}]}' ;;
              *'"tools/call"'*)
                ((count++))
                case "$line" in
                  *'"fail":true'*) result='{"content":[{"type":"text","text":"failure"}],"structuredContent":{"code":42},"isError":true}' ;;
                  *'"plain":true'*) result='{"content":[{"type":"text","text":"plain"}],"structuredContent":null}' ;;
                  *) result=$(printf '{"content":[{"type":"text","text":"%s-%d"}],"structuredContent":{"count":%d}}' "$PREFIX" "$count" "$count") ;;
                esac ;;
              *) exit 2 ;;
            esac
            printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
        done
    "#;
    let options = json!({"cwd":root.path(),"mcpServers":[{
        "type":"stdio","name":"demo","command":"/bin/bash","args":["-c",script],
        "env":[{"name":"PREFIX","value":"seen"}]
    }]});
    h.rpc("session/new", options);
    h.prompt("discover");
    let body = h.respond(&[call("list", "mcp list; echo $AGENT_MCP_SOCKET > socket")]);
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(body["tools"][0]["name"], "bash");
    assert!(body["instructions"].as_str().unwrap().contains("mcp list"));
    assert!(!body.to_string().contains("PREFIX"));
    let list = h.end();
    assert!(tool_text(&list, "list").contains(r#"["demo"]"#));
    assert!(!root.path().join("starts").exists());
    let socket = fs::read_to_string(root.path().join("socket")).unwrap();
    h.prompt("use");
    h.respond(&[
        call("tools", "mcp tools demo && mcp describe demo count"),
        call("first", "mcp call demo count"),
        call("second", "echo '{}' | mcp call --full demo count -"),
        call("plain", r#"mcp call demo count '{"plain":true}'"#),
        call("error", r#"mcp call demo count '{"fail":true}'"#),
        call(
            "full-error",
            r#"mcp call --full demo count '{"fail":true}'"#,
        ),
    ]);
    let body = h.end();
    assert!(body.to_string().contains("inputSchema"));
    assert!(!body.to_string().contains("PRIVATE_GUIDANCE"));
    for (id, expected, status) in [
        ("first", json!({"count":1}), 0),
        (
            "second",
            json!({"content":[{"type":"text","text":"seen-2"}],"structuredContent":{"count":2}}),
            0,
        ),
        ("plain", json!([{"type":"text","text":"plain"}]), 0),
        ("error", json!({"code":42}), 1),
        (
            "full-error",
            json!({"content":[{"type":"text","text":"failure"}],"structuredContent":{"code":42},"isError":true}),
            1,
        ),
    ] {
        let output = tool_text(&body, id);
        assert_eq!(
            serde_json::from_str::<Value>(output.lines().next().unwrap()).unwrap(),
            expected
        );
        assert!(output.contains(&format!("[exit={status} |")), "{output}");
    }
    let pid = fs::read_to_string(root.path().join("starts")).unwrap();
    let process = format!("/proc/{}", pid.trim().parse::<u32>().unwrap());
    assert!(Path::new(&process).exists());
    h.rpc("session/close", json!({}));
    assert!(!Path::new(&process).exists());
    assert!(!Path::new(socket.trim()).exists());
    h.rpc("session/resume", json!({"cwd":root.path()}));
    h.prompt("no servers");
    let resumed = h.respond(&[call(
        "check",
        "[[ ! -v AGENT_MCP_SOCKET ]] && echo disconnected",
    )]);
    assert_same_prefix(&body, &resumed);
    h.end();
    assert!(
        h.terminal_outputs()
            .last()
            .unwrap()
            .starts_with("disconnected")
    );
}

#[test]
fn mcp_http_passes_headers_and_arguments_and_reports_tool_errors() {
    let root = tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let mut h = Harness::new(root.path());
    h.rpc("session/close", json!({}));
    h.rpc(
        "session/resume",
        json!({"cwd":root.path(), "mcpServers":[{
            "type":"http", "name":"local", "url":url,
            "headers":[{"name":"X-Example","value":"fixture"}]
        }]}),
    );
    h.prompt("lookup");
    h.respond(&[call("http", r#"mcp call local lookup '{"id":42}'"#)]);
    for method in ["initialize", "notifications/initialized", "tools/call"] {
        let (mut stream, headers, req) = read_post(&listener, "/mcp");
        assert!(headers.iter().any(|s| s == "x-example: fixture"));
        assert_eq!(req["method"], method);
        let result = match method {
            "initialize" => {
                json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"local","version":"1"}})
            }
            "notifications/initialized" => {
                write!(
                    stream,
                    "HTTP/1.1 202 Accepted\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                )
                .unwrap();
                continue;
            }
            _ => {
                assert_eq!(req["params"]["name"], "lookup");
                assert_eq!(req["params"]["arguments"], json!({"id":42}));
                json!({"content":[{"type":"text","text":"not found"}],"isError":true})
            }
        };
        let body = json!({"jsonrpc":"2.0","id":req["id"],"result":result}).to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    }
    let body = h.end();
    let output = tool_text(&body, "http");
    assert_eq!(
        serde_json::from_str::<Value>(output.lines().next().unwrap()).unwrap(),
        json!([{"type":"text","text":"not found"}])
    );
    assert!(output.contains("[exit=1 |"), "{output}");
}

#[test]
fn mcp_lists_all_configured_servers_and_rejects_invalid_definitions() {
    let root = tempdir().unwrap();
    let mut h = Harness::launch(root.path(), &[]);
    let remote = json!({"type":"http","name":"remote","url":"https://example.invalid/mcp"});
    for bad in [
        json!([remote, remote]),
        json!([{"type":"stdio","name":"remote","command":"relative"}]),
        json!([{"type":"unknown","name":"remote"}]),
    ] {
        assert_eq!(
            h.raw("session/new", json!({"cwd":root.path(),"mcpServers":bad}))["error"]["code"],
            -32602
        );
    }
    h.rpc(
        "session/new",
        json!({"cwd":root.path(),"mcpServers":[remote,
            {"type":"stdio","name":"local","command":"/bin/bash","args":["-c","touch started"]}
        ]}),
    );
    h.prompt("list");
    h.respond(&[
        call("check", "mcp list; mcp tools missing"),
        call("bad-args", "mcp call local test '[]'"),
    ]);
    let body = h.end();
    let output = tool_text(&body, "check");
    assert!(
        output.contains(r#"["local","remote"]"#) && output.contains("unknown MCP server"),
        "{output}"
    );
    assert!(output.contains("[exit=2 |"));
    assert!(tool_text(&body, "bad-args").contains("[exit=2 |"));
    assert!(!root.path().join("started").exists());
}

#[test]
fn terminal_and_replay_use_the_final_inline_result_for_each_command() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("preview");
    h.respond(&[
        call_with(
            "silent",
            json!({"command":r"printf 'out\0'; printf err >&2; printf end", "max_inline_bytes":0}),
        ),
        call_with(
            "preview",
            json!({"command":"printf 'abc🌍middle🌍123456789'", "max_inline_bytes":16}),
        ),
        call(
            "ordered",
            r"printf 'a\0'; printf b >&2; printf c; printf d >&2",
        ),
        call_with(
            "large",
            json!({"command":"printf '%0262145d' 1", "max_inline_bytes":262145}),
        ),
    ]);
    let body = h.end();
    let expected = ["silent", "preview", "ordered", "large"].map(|id| tool_text(&body, id));
    let [silent, preview, ordered, large] = expected;
    assert!(silent.contains("showed 0 of 10 bytes") && !silent.contains("errend"));
    assert!(
        preview.starts_with("abc\n[truncated: showed 12 of 26 bytes"),
        "{preview}"
    );
    assert!(preview.contains("]\n123456789") && !preview.contains('�'));
    assert!(ordered.starts_with(r"a\0bcd"));
    let large = large.lines().next().unwrap();
    assert_eq!(large.len(), 262145);
    assert!(large.ends_with('1'));
    let path = spill_path(silent, "full output");
    assert_eq!(fs::read(path).unwrap(), b"out\0errend");
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let check_terminal = |h: &Harness| {
        let tool = h
            .updates
            .iter()
            .position(|u| u["toolCallId"] == "silent")
            .unwrap();
        let terminal = &h.updates[tool]["content"][0]["terminalId"];
        let start = h
            .updates
            .iter()
            .position(|u| u["terminalId"] == *terminal)
            .unwrap();
        assert!(tool < start);
        assert_eq!(h.terminal_outputs(), expected);
    };
    check_terminal(&h);
    h.rpc("session/close", json!({}));
    h.updates.clear();
    h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
    check_terminal(&h);
}

#[test]
fn spill_limit_preserves_the_actual_tail_and_does_not_stop_the_command() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("lots of output");
    h.respond(&[call_with("overflow", json!({
        "command":"printf HEAD; head -c 40199993 /dev/zero | tr '\\0' x; printf END >&2; touch completed",
        "max_inline_bytes":300
    }))]);
    let body = h.end();
    let text = tool_text(&body, "overflow");
    assert!(dir.path().join("completed").exists());
    assert!(
        text.starts_with("HEAD") && text.contains("END\n[exit=0"),
        "{text}"
    );
    assert!(text.contains("showed 300 of 40200000 bytes"));
    assert_eq!(h.terminal_outputs(), [text]);
    let limit = 32 * 1024 * 1024;
    let file = spill_path(text, &format!("partial log (first {limit} bytes)"));
    assert_eq!(file.metadata().unwrap().len(), limit);
    let mut start = [0; 4];
    fs::File::open(file)
        .unwrap()
        .read_exact(&mut start)
        .unwrap();
    assert_eq!(&start, b"HEAD");
    fs::remove_file(file).unwrap();
    h.rpc("session/close", json!({}));
    h.updates.clear();
    h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
    assert_eq!(h.terminal_outputs(), [text]);
}

#[test]
fn clearing_scratch_preserves_media_until_the_call_ends() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt_image();
    let first = h.respond(&[call(
        "cleanup",
        r#"cp media/*.png "$AGENT_MEDIA/keep.png"
           find "$AGENT_SCRATCH" -mindepth 1 -delete
           echo "$AGENT_MEDIA" > drop-path"#,
    )]);
    let after = h.end();
    assert_eq!(
        after["input"][3]["output"][2],
        first["input"][0]["content"][1]
    );
    let path = fs::read_to_string(dir.path().join("drop-path")).unwrap();
    assert!(!Path::new(path.trim_end()).exists());
}

#[test]
fn malformed_images_are_rejected_before_entering_model_history() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut h = Harness::new(root);
    let broken = B64.encode(b"\x89PNG\r\n\x1a\nbroken");
    let invalid = h.raw(
        "session/prompt",
        json!({"prompt":[{"type":"image","mimeType":"image/png","data":broken}]}),
    );
    assert_eq!(invalid["error"]["code"], -32602);
    assert_eq!(fs::read_dir(root.join("media")).unwrap().count(), 0);
    h.prompt_image();
    let first = h.respond(&[call(
        "mixed",
        r#"
        cp media/*.png "$AGENT_MEDIA/good.png"
        printf '\211PNG\r\n\032\nbroken' > "$AGENT_MEDIA/corrupt.png"
    "#,
    )]);
    let after = h.end();
    let output = &after["input"][3]["output"];
    assert!(
        output[0]["text"]
            .as_str()
            .unwrap()
            .contains("Media error (corrupt.png)")
    );
    assert_eq!(output[2], first["input"][0]["content"][1]);
    assert!(!after.to_string().contains(&broken));
    assert_eq!(fs::read_dir(root.join("media")).unwrap().count(), 1);
}

#[test]
fn meter_always_shows_the_last_reported_input() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("start");
    h.respond_with_usage(
        &[
            call("large", "printf '%09000d' 0"),
            call("small", "echo ok"),
        ],
        json!({"input_tokens":8000,"output_tokens":900,"total_tokens":8900}),
    );
    let next = h.respond_with_usage(
        &[call("missing", "echo no-count")],
        json!({"total_tokens":9800}),
    );
    let result = tool_text(&next, "small");
    assert!(!result.contains("[step=") && !result.contains("CONTEXT NEAR LIMIT"));
    assert_eq!(
        meter(&next["input"][6]),
        "[step=2 | last_ctx=8000/10000 (80%)]"
    );
    let last = h.end();
    assert_eq!(
        meter(&last["input"][9]),
        "[step=3 | last_ctx=8000/10000 (80%)]"
    );
    let updates: Vec<_> = h
        .updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "usage_update")
        .map(|u| u["used"].as_u64().unwrap())
        .collect();
    assert_eq!(updates, [8000, 8600]);
    h.prompt("next turn");
    let changed = h.end();
    assert_eq!(
        meter(changed["input"].as_array().unwrap().last().unwrap()),
        "[step=5 | last_ctx=8600/10000 (86%)]"
    );
}

#[test]
fn streams_serial_tools_media_and_durable_fifo() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut h = Harness::new(root);
    let sid = h.sid.clone();
    let invalid = h.raw(
        "session/prompt",
        json!({"prompt":[{"type":"audio","mimeType":"audio/wav","data":"YQ=="}]}),
    );
    assert_eq!(invalid["error"]["code"], -32602);
    h.prompt_image();
    let queued = h.prompt("next");
    assert_eq!(h.prompt("next"), queued);
    let thought = json!({"type":"reasoning","id":"rs_1","encrypted_content":"opaque","summary":[{"type":"summary_text","text":"plan"}]});
    let first = h.respond(&[
        thought.clone(),
        call(
            "write",
            r#"test -f "$AGENT_SESSION" && echo ok > "$AGENT_SCRATCH/result"; cd /"#,
        ),
        call(
            "read",
            r#"
            cat "$AGENT_SCRATCH/result"
            cp media/*.png "$AGENT_MEDIA/test.png"
            touch "$AGENT_MEDIA/bad.pdf"
            mkdir "$AGENT_MEDIA/nested"
        "#,
        ),
    ]);
    assert_eq!(first["prompt_cache_key"], sid);
    assert!(first.get("parallel_tool_calls").is_none());
    let body = h.end();
    let input = &body["input"];
    assert_eq!(input[2], thought);
    assert!(
        input[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("[image/png, ")
    );
    let output = &input[6]["output"];
    let media_label = output[1]["text"].as_str().unwrap();
    assert!(media_label.starts_with("[test.png | image/png, ") && media_label.ends_with(".png]"));
    assert_eq!(output[2], first["input"][0]["content"][1]);
    let text = output[0]["text"].as_str().unwrap();
    assert!(text.starts_with("ok\n") && text.contains("[exit=0 |"));
    assert!(text.contains("Media error (bad.pdf): unsupported format"));
    assert!(text.contains("Media error (nested): directory; place files directly in $AGENT_MEDIA"));
    assert!(!text.contains(root.to_str().unwrap()));
    assert_eq!(h.end()["input"][10]["content"][0]["text"], "next");
    for update in [
        "agent_message_chunk",
        "agent_thought_chunk",
        "agent_thought",
    ] {
        assert!(
            h.updates.iter().any(|v| v["sessionUpdate"] == update),
            "{update}"
        );
    }
    let file = root.join(format!("sessions/{}.jsonl", sid.as_str().unwrap()));
    let ledger = fs::read_to_string(file).unwrap();
    assert!(ledger.contains("media://") && !ledger.contains(PNG));
    assert_eq!(fs::read_dir(root.join("media")).unwrap().count(), 1);
    let mut second = Harness::launch(root, &[]);
    assert!(
        second
            .raw("session/resume", json!({"sessionId":sid,"cwd":root}))
            .get("error")
            .is_some()
    );
    drop(h);
    second.sid = sid;
    second.rpc(
        "session/resume",
        json!({"cwd":root,"replayFrom":{"type":"start"}}),
    );
    assert_eq!(second.updates.last().unwrap()["state"], "idle");
    assert_eq!(second.updates[0]["content"][0]["data"], PNG);
    assert_eq!(second.prompt("next"), queued);
    let incompatible = second.raw(
        "session/set_config_option",
        json!({"configId":"model","type":"id","value":"text"}),
    );
    assert_eq!(incompatible["error"]["code"], -32602);
}

#[test]
fn cursor_updates_follow_client_capabilities_across_turns_and_replay() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut h = Harness::spawn(root, &[]);
    assert_eq!(
        h.raw("initialize", json!({"protocolVersion":1}))["error"]["code"],
        -32022
    );
    let init = h.initialize(json!({}));
    assert!(init.capabilities.session.unwrap().fork.is_some());
    h.rpc("session/new", json!({"cwd":root}));
    let first = h.prompt("first");
    h.end();
    h.prompt("second");
    h.respond(&[compact("cut", "echo handoff", 1)]);
    h.end();
    assert!(
        h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "compaction_update" && u["status"] == "completed")
    );
    let replay = json!({"sessionId":h.sid,"replayFrom":{"type":"start"}});
    h.rpc("session/close", json!({}));
    h.rpc("session/resume", replay.clone());
    assert!(
        h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "replay_complete")
    );
    assert!(
        !h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "cursor_update")
    );
    drop(h);

    let mut h = Harness::spawn(root, &[]);
    h.initialize(json!({"cursors":{}}));
    h.rpc("session/resume", replay);
    let cursor = h
        .updates
        .iter()
        .find(|u| u["sessionUpdate"] == "cursor_update")
        .unwrap();
    assert_eq!(cursor["anchor"]["messageId"], first);
    assert_eq!(cursor["capabilities"], json!({"fork":{}}));
}

#[test]
fn compaction_can_keep_a_whole_batch_or_just_the_prompt_in_the_same_turn() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    let mid = h.prompt("Investigate");
    // The measured prefix includes opaque reasoning, not 30 KB of visible text.
    let initial = h.respond(&[
        json!({"type":"reasoning", "encrypted_content":"x".repeat(30_000), "summary":[]}),
        call("a", "echo one"),
        call("b", "echo two"),
    ]);
    let batch = h.respond(&[compact("retain", "echo findings", 2)]);
    let retained = h.respond(&[compact("reset", "echo summary", 1)]);
    let reset = h.respond(&[compact("expired", "touch unexpected", 3)]);
    let last = h.end();

    let initial = initial["input"].as_array().unwrap();
    assert_eq!(initial.len(), 2);
    assert_eq!(
        initial[0]["content"],
        json!([{"type":"input_text", "text":"Investigate"}])
    );
    assert_eq!(meter(&initial[1]), "[step=1 | last_ctx=0/10000 (0%)]");
    let batch = batch["input"].as_array().unwrap();
    assert_eq!(meter(&batch[7]), "[step=2 | last_ctx=8600/10000 (86%)]");
    let retained = retained["input"].as_array().unwrap();
    assert_eq!(&retained[..batch.len()], batch);
    assert_eq!(
        retained[8]["content"][0]["text"],
        "Handoff from step 3:\nfindings\n"
    );
    assert_eq!(&reset["input"].as_array().unwrap()[..2], initial);
    assert_eq!(reset["input"].as_array().unwrap().len(), 4);
    assert_eq!(reset["input"][2]["role"], "user");
    assert_eq!(
        reset["input"][2]["content"][0]["text"],
        "Handoff from step 4:\nsummary\n"
    );
    assert_eq!(
        meter(&reset["input"][3]),
        "[step=4 | last_ctx=8600/10000 (86%)]"
    );
    assert!(!dir.path().join("unexpected").exists());
    assert!(tool_text(&last, "expired").contains("completed active step"));

    h.rpc("session/close", json!({}));
    h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
    let messages: Vec<_> = h.updates.iter().filter(|u| u["messageId"] == mid).collect();
    assert_eq!(messages.len(), 2);
    for msg in messages {
        assert_eq!(
            msg["content"],
            json!([{"type":"text","text":"Investigate"}])
        );
    }
    h.prompt("continue");
    let resumed = h.end();
    assert_eq!(
        &resumed["input"].as_array().unwrap()[..7],
        last["input"].as_array().unwrap()
    );
    assert!(meter(&resumed["input"][10]).contains("[step=7 | last_ctx=8600/10000 (86%)]"));
}

#[test]
fn full_handoff_shows_pre_compaction_usage_until_the_next_measurement() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("compress");
    h.respond(&[compact("reset", "echo done", 0)]);
    let reset = h.respond_with_usage(&[call("next", "echo ok")], json!({"input_tokens":1234}));
    assert_eq!(reset["input"].as_array().unwrap().len(), 2);
    assert_eq!(
        meter(&reset["input"][1]),
        "[step=2 | last_ctx=8600/10000 (86%)]"
    );
    let after = h.end();
    assert_eq!(
        meter(&after["input"][4]),
        "[step=3 | last_ctx=1234/10000 (12%)]"
    );
    assert!(!h.updates.iter().any(|u| u["sessionUpdate"] == "notice"));
}

#[test]
fn compaction_uses_the_measurement_for_the_cut_not_the_latest_response() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("keep this");
    h.respond_with_usage(
        &[call("inspect", "echo findings")],
        json!({"input_tokens":8999}),
    );
    h.respond(&[compact("cut", "echo handoff", 1)]);
    let after = h.end();
    assert!(tool_text(&after, "cut").contains("too large"));
}

#[test]
fn compaction_counts_unmeasured_tool_output_after_the_last_known_input() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("start");
    // 8,600 measured tokens + at least 500 in the retained tool result exceeds 90%.
    h.respond(&[call("large", "printf '%02000d' 0")]);
    h.respond_with_usage(&[compact("cut", "echo summary", 2)], Value::Null);
    let after = h.end();
    assert!(tool_text(&after, "cut").contains("too large"));
    assert_eq!(
        meter(&after["input"][7]),
        "[step=3 | last_ctx=8600/10000 (86%)]"
    );
}

#[test]
fn compaction_preserves_prefix_and_invalidates_only_collapsed_cursors() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("first");
    h.end();
    h.prompt("second");
    let cursor = h.updates.last().unwrap()["cursorId"].clone();
    let prefix = h.respond(&[compact(
        "fail",
        r"printf 'private\0\xff'; printf diagnostic >&2; exit 1",
        0,
    )]);
    let retry = h.respond(&[
        call_with(
            "cut",
            json!({
                "command":"echo handoff; echo stderr >&2; echo done", "compact_after":2, "max_inline_bytes":20
            })
        ),
        call("skip", "touch skipped")
    ]);
    let failed = tool_text(&retry, "fail");
    assert!(failed.starts_with("Compaction aborted: command exited with status 1\n"));
    assert!(failed.contains("\n[exit=1 |") && !failed.contains("diagnostic"));
    let file = spill_path(failed, "full output");
    assert_eq!(fs::read(file).unwrap(), b"private\0\xffdiagnostic");
    let after = h.end();
    assert_eq!(after["input"].as_array().unwrap().len(), 6);
    assert_eq!(
        after["input"].as_array().unwrap()[..4],
        prefix["input"].as_array().unwrap()[..4]
    );
    assert_eq!(
        after["input"][4]["content"][0]["text"],
        "Handoff from step 5:\nhandoff\nstderr\ndone\n"
    );
    assert!(!dir.path().join("skipped").exists());
    assert!(
        h.updates
            .iter()
            .any(|u| u["toolCallId"] == "skip" && u["status"] == "cancelled")
    );
    assert!(
        h.updates
            .iter()
            .any(|u| u["cursorId"] == cursor && u.get("capabilities") == Some(&Value::Null))
    );
    assert!(
        h.raw("session/rewind", json!({"cursorId":cursor}))
            .get("error")
            .is_some()
    );
}

#[test]
fn failed_compaction_saves_timeout_output_only_in_a_partial_log() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("keep this");
    h.respond(&[call_with(
        "timeout",
        json!({
            "command":"echo partial; echo diagnostic >&2; sleep 30",
            "timeout_sec":0.1, "compact_after":0
        }),
    )]);
    let body = h.end();
    let output = tool_text(&body, "timeout");
    assert!(output.starts_with("Compaction aborted: Command timed out after 0.1s\n"));
    assert!(output.contains("\n[exit=failed |") && !output.contains("diagnostic"));
    let file = spill_path(output, "partial log");
    assert_eq!(fs::read(file).unwrap(), b"partial\ndiagnostic\n");
    assert_eq!(h.terminal_outputs(), [output]);
    assert!(
        h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "compaction_update"
                && u["status"] == "failed"
                && u["error"] == output.split_once("\n[exit=").unwrap().0)
    );
}

#[test]
fn rejected_compactions_preserve_the_batch_and_allow_retry_from_the_spill() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("retain this");
    let original = h.respond(&[
        compact("current", "touch unexpected", 2),
        call_with("long", json!({
            "command":"printf '%020000d' 1; printf end >&2", "compact_after":0, "max_inline_bytes":20002
        })),
        call("next", "echo continued"),
    ]);
    let failed = h.end();
    assert!(!dir.path().join("unexpected").exists());
    assert_eq!(failed["input"][0], original["input"][0]);
    assert!(tool_text(&failed, "current").contains("completed step"));
    assert!(tool_text(&failed, "next").starts_with("continued"));
    let error = tool_text(&failed, "long");
    assert!(error.starts_with("Compaction aborted: handoff is 20003 bytes"));
    assert!(error.contains("max_inline_bytes=20002"));
    assert!(!error.contains("[truncated:"));
    let path = spill_path(error, "full output");

    h.prompt("retry");
    h.respond(&[call_with("retry", json!({
        "command":format!("cat '{}'", path.display()), "compact_after":0, "max_inline_bytes":20003
    }))]);
    let handoff = h.end();
    assert_eq!(handoff["input"].as_array().unwrap().len(), 2);
    assert_eq!(
        handoff["input"][0]["content"][0]["text"],
        format!("Handoff from step 5:\n{:020000}end", 1)
    );
    assert_eq!(fs::read_dir(dir.path().join("spills")).unwrap().count(), 1);
}

#[test]
fn spill_failure_does_not_interrupt_commands_or_hide_compaction_errors() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    fs::remove_dir(dir.path().join("spills")).unwrap();
    h.prompt("keep this");
    h.respond(&[
        compact("exit", "echo secret; exit 7", 0),
        call_with("overflow", json!({"command":"printf '%060000d' 1; touch completed", "compact_after":0, "max_inline_bytes":0})),
        compact("empty", "exit 2", 0),
        call_with("normal", json!({"command":"printf '%060000d' 1; echo done", "max_inline_bytes":16})),
    ]);
    let body = h.end();
    let normal = tool_text(&body, "normal");
    assert!(
        normal.contains("Could not save command output") && normal.contains("done\n\n[exit=0 |"),
        "{normal}"
    );
    let failed = tool_text(&body, "exit");
    assert!(failed.starts_with(
        "Compaction aborted: command exited with status 7\n[Could not save command output]"
    ));
    let long = tool_text(&body, "overflow");
    assert!(
        long.starts_with("Compaction aborted: handoff is 60000 bytes")
            && long.contains("[Could not save command output]")
    );
    assert!(dir.path().join("completed").exists());
    assert!(
        tool_text(&body, "empty")
            .starts_with("Compaction aborted: command exited with status 2\n[exit=2 |")
    );
}

#[test]
fn compaction_checks_headroom_and_reseeds_with_media() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt_image();
    let original = h.respond(&[compact(
        "oversize",
        r#"for n in 1 2 3 4 5; do cp media/*.png "$AGENT_MEDIA/$n.png"; done"#,
        0,
    )]);
    let retry = h.respond(&[call_with(
        "invalid",
        json!({"command":"touch unexpected", "compact_after":"all"}),
    )]);
    assert!(tool_text(&retry, "oversize").contains("too large"));
    let kept = h.respond(&[compact(
        "reset",
        r#"cp media/*.png "$AGENT_MEDIA/new.png"; echo fresh"#,
        0,
    )]);
    assert!(!dir.path().join("unexpected").exists());
    assert_eq!(kept["input"][0], original["input"][0]);
    assert!(tool_text(&kept, "invalid").contains("Compaction aborted"));
    let fresh = h.end();
    assert_eq!(fs::read_dir(dir.path().join("spills")).unwrap().count(), 0);
    assert_eq!(fresh["input"].as_array().unwrap().len(), 2);
    assert_eq!(
        fresh["input"][0]["content"][0]["text"],
        "Handoff from step 4:\nfresh\n"
    );
    assert!(
        fresh["input"][0]["content"][1]["text"]
            .as_str()
            .unwrap()
            .starts_with("[new.png | image/png, ")
    );
    assert_eq!(
        fresh["input"][0]["content"][2],
        original["input"][0]["content"][1]
    );
    h.rpc("session/close", json!({}));
    h.rpc("session/resume", json!({"cwd":dir.path()}));
    h.prompt("another");
    let resumed = h.end();
    assert_eq!(resumed["input"][0], fresh["input"][0]);
}

#[test]
fn unavailable_queued_media_pauses_the_fifo_until_resume() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut h = Harness::new(root);
    h.prompt("first");
    let cursor = h.updates.last().unwrap()["cursorId"].clone();
    let image = json!({"prompt":[{"type":"image","mimeType":"image/png","data":PNG}],"idempotencyKey":"image"});
    let queued = h.rpc("session/prompt", image.clone());
    let media = root.join("media");
    let missing = root.join("unmounted");
    fs::rename(&media, &missing).unwrap();
    h.end();
    let notice = h.until("sessionUpdate", "notice");
    assert!(notice["title"].as_str().unwrap().contains("queue paused"));
    let error = h.raw("session/rewind", json!({"cursorId":cursor}));
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("queued prompts")
    );
    let last = h.prompt("last");
    assert!(
        h.raw(
            "session/set_config_option",
            json!({"configId":"model","type":"id","value":"text"})
        )["error"]
            .is_object()
    );
    h.rpc("session/close", json!({}));
    fs::rename(missing, media).unwrap();
    h.updates.clear();
    h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
    let end = h
        .updates
        .iter()
        .position(|u| u["sessionUpdate"] == "replay_complete")
        .unwrap();
    assert_eq!(h.updates[end + 1]["state"], "running");
    assert_eq!(h.updates[end + 2]["messageId"], queued["messageId"]);
    assert_eq!(h.rpc("session/prompt", image), queued);
    assert_eq!(h.end()["input"][4]["content"][1]["type"], "input_image");
    assert_eq!(h.end()["input"][8]["content"][0]["text"], "last");
    assert_eq!(h.prompt("last"), last);
}

#[test]
fn unavailable_settings_pause_the_queue_until_restored() {
    let replacement =
        json!({"id":"new","context_window":10000,"efforts":["high"],"modalities":["image"]});
    let changed_efforts =
        json!({"id":"vision","context_window":10000,"efforts":["high"],"modalities":["image"]});
    let lost_images = json!({"id":"vision","context_window":10000});
    let smaller_window = json!({"id":"vision","context_window":5000,"modalities":["image"]});
    for (models, option, value) in [
        (json!([replacement]), "model", "new"),
        (json!([changed_efforts]), "effort", "high"),
        (json!([lost_images, replacement]), "model", "new"),
        (json!([smaller_window]), "effort", "high"),
    ] {
        let root = tempdir().unwrap();
        let mut h = Harness::new(root.path());
        h.prompt_image();
        let _held = read_post(&h.provider, "/v1/responses");
        let queued = h.prompt("queued");
        let sid = h.sid.clone();
        drop(h);

        let mut h = Harness::launch(root.path(), &[("AGENT_MODELS", &models.to_string())]);
        h.sid = sid.clone();
        let resumed = h.rpc(
            "session/resume",
            json!({"cwd":root.path(),"replayFrom":{"type":"start"}}),
        );
        assert_eq!(h.updates.last().unwrap()["state"], "idle");
        assert_eq!(resumed["configOptions"][0]["currentValue"], "vision");
        assert_eq!(
            h.raw(
                "session/set_config_option",
                json!({"configId":option,"type":"id","value":value}),
            )["error"]["code"],
            -32602
        );
        drop(h);
        let mut h = Harness::launch(root.path(), &[]);
        h.sid = sid;
        h.rpc("session/resume", json!({}));
        let request = h.end();
        assert_eq!(request["reasoning"]["effort"], "low");
        assert_eq!(request["input"][2]["content"][0]["text"], "queued");
        assert_eq!(h.prompt("queued"), queued);
    }
}

#[test]
fn interrupted_batch_preserves_the_last_handoff_and_interleaved_records() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("start");
    h.respond(&[compact("compact", "echo keep", 0)]);
    let before = h.respond(&[
        call("one", "echo first"),
        call("two", "sleep 30"),
        call("never", "touch unexpected"),
    ]);
    h.until("toolCallId", "two");
    h.rpc("session/set_title", json!({"title":"kept title"}));
    let queued = h.prompt("next");
    // Snapshot the ledger mid-batch; close normally so the child is reaped.
    let path = dir
        .path()
        .join(format!("sessions/{}.jsonl", h.sid.as_str().unwrap()));
    let interrupted = fs::read(&path).unwrap();
    h.rpc("session/close", json!({}));
    // Even syntactically valid JSON is uncommitted without its final newline.
    let mut torn = interrupted.clone();
    torn.extend_from_slice(br#"{"type":"title","title":"torn"}"#);
    fs::write(&path, torn).unwrap();
    assert_eq!(
        h.rpc("session/list", json!({}))["sessions"][0]["title"],
        "kept title"
    );
    h.updates.clear();
    h.rpc("session/resume", json!({}));
    let after = h.respond(&[call("inspect", r#"cat "$AGENT_SESSION""#)]);
    let history = history_lines(&h.end(), "inspect");
    assert_eq!(history.len(), 4);
    assert_eq!(history[1]["handoff"], "keep\n");
    assert_eq!(history[2]["interrupted"], true);
    assert_eq!(history[2]["stop_reason"], "cancelled");
    assert_eq!(history[2]["calls"][0]["output"], "first\n");
    assert_eq!(history[2]["calls"][1]["status"], "unknown");
    assert_eq!(history[2]["calls"][2]["status"], "unknown");
    assert_eq!(history[3]["text"], "next");
    assert!(fs::read(&path).unwrap().starts_with(&interrupted));
    assert!(h.updates.iter().any(|u| u["sessionUpdate"] == "notice"));
    assert!(h.updates.iter().any(|u| u["messageId"] == queued));
    assert!(!dir.path().join("unexpected").exists());
    assert_eq!(after["input"].as_array().unwrap().len(), 4);
    assert_eq!(after["input"][0], before["input"][0]);
    assert_eq!(after["input"][2]["content"][0]["text"], "next");
    // The interrupted step is still in the ledger; never reuse its number.
    let footer = meter(&after["input"][3]);
    assert!(footer.contains("Step 3 was interrupted"));
    assert!(footer.ends_with("[step=4 | last_ctx=8600/10000 (86%)]"));
    h.rpc("session/close", json!({}));
    h.updates.clear();
    h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
    assert!(
        !h.updates
            .iter()
            .any(|u| u["toolCallId"] == "one" || u["sessionUpdate"] == "notice")
    );
    assert_eq!(h.prompt("next"), queued);
    assert_eq!(
        h.rpc("session/list", json!({}))["sessions"][0]["title"],
        "kept title"
    );
}

#[test]
fn rewind_to_start_restores_guidance_and_keeps_session_preferences() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("AGENTS.md"), "original rules").unwrap();
    let mut h = Harness::new(root);
    h.prompt("start");
    let cursor = h.updates.last().unwrap()["cursorId"].clone();
    let initial = h.end();
    fs::write(root.join("AGENTS.md"), "changed rules").unwrap();
    h.rpc("session/set_title", json!({"title":"keep this"}));
    h.prompt("discard this too");
    h.end();
    h.rpc("session/rewind", json!({"cursorId":cursor}));
    let options = h
        .updates
        .iter()
        .rev()
        .find(|u| u["sessionUpdate"] == "config_option_update")
        .unwrap();
    assert_eq!(
        options["configOptions"][0]["options"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    h.rpc(
        "session/set_config_option",
        json!({"configId":"model","type":"id","value":"text"}),
    );
    h.rpc(
        "session/set_config_option",
        json!({"configId":"effort","type":"id","value":"none"}),
    );
    h.prompt("start");
    let next = h.end();
    assert_eq!(next["input"], initial["input"]);
    assert_ne!(initial["instructions"], next["instructions"]);
    assert_eq!(next["model"], "text");
    assert_eq!(next["reasoning"]["effort"], "none");
    let path = root.join(format!("sessions/{}.jsonl", h.sid.as_str().unwrap()));
    let records = fs::read_to_string(path).unwrap();
    assert!(!records.contains("discard this too"));
    let last: Value = serde_json::from_str(records.lines().last().unwrap()).unwrap();
    assert_eq!(last["turn"], 1);
    h.rpc("session/close", json!({}));
    let resumed = h.rpc("session/resume", json!({}));
    assert_eq!(resumed["configOptions"][0]["currentValue"], "text");
    assert_eq!(resumed["configOptions"][1]["currentValue"], "none");
    assert_eq!(
        h.rpc("session/list", json!({}))["sessions"][0]["title"],
        "keep this"
    );
}

#[test]
fn rewind_does_not_overwrite_external_edits() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    let original = h.prompt("start");
    let cursor = h.updates.last().unwrap()["cursorId"].clone();
    h.end();
    let path = dir
        .path()
        .join(format!("sessions/{}.jsonl", h.sid.as_str().unwrap()));
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{}", json!({"type":"title","title":"external"})).unwrap();
    let before = fs::read(&path).unwrap();
    assert!(h.raw("session/rewind", json!({"cursorId":cursor}))["error"].is_object());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(h.prompt("start"), original);
}

#[test]
fn fork_rewind_and_torn_line_recovery() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut h = Harness::new(root);
    let sid = h.sid.clone();
    h.rpc("session/set_title", json!({"title":"original"}));
    h.prompt("retain");
    h.respond(&[call(
        "setup",
        r#"touch workspace "$AGENT_SCRATCH/keep"; printf '\377'"#,
    )]);
    // The queue entry precedes the cut, but its user message does not.
    let removed = h.prompt("remove");
    h.end();
    let cursor = h.until("sessionUpdate", "cursor_update")["cursorId"].clone();
    let before = h.end();
    h.rpc("session/fork", json!({"cursorId":cursor,"cwd":root}));
    assert!(
        !root
            .join("scratch")
            .join(h.sid.as_str().unwrap())
            .join("keep")
            .exists()
    );
    h.prompt("remove");
    let branch = h.end();
    assert_same_prefix(&before, &branch);
    assert!(meter(&branch["input"][8]).contains("[step=4 | last_ctx=8600/10000 (86%)]"));
    assert_eq!(
        branch["input"].as_array().unwrap()[..7],
        before["input"].as_array().unwrap()[..7]
    );
    h.rpc("session/delete", json!({}));
    h.sid = sid.clone();
    let path = root.join(format!("sessions/{}.jsonl", sid.as_str().unwrap()));
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(b"{\"type\":\"title\",\"title\":\"\xf0\x9f")
        .unwrap();
    assert_eq!(
        h.rpc("session/list", json!({}))["sessions"][0]["title"],
        "original"
    );
    h.rpc(
        "session/resume",
        json!({"cwd":root,"replayFrom":{"type":"start"}}),
    );
    assert!(
        h.updates
            .iter()
            .any(|u| u["title"].as_str().is_some_and(|s| s.contains("torn")))
    );
    h.rpc("session/rewind", json!({"cursorId":cursor}));
    assert_eq!(
        h.updates.last().unwrap()["sessionUpdate"],
        "session_rewound"
    );
    let transcript = fs::read_to_string(&path).unwrap();
    assert!(!transcript.contains(removed.as_str().unwrap()));
    assert!(!transcript.contains(cursor.as_str().unwrap()));
    assert!(fs::File::open(&path).unwrap().try_lock().is_err());
    assert!(h.raw("session/rewind", json!({"cursorId":cursor}))["error"].is_object());
    h.rpc("session/close", json!({}));
    h.updates.clear();
    h.rpc(
        "session/resume",
        json!({"cwd":root,"replayFrom":{"type":"start"}}),
    );
    assert!(!h.updates.iter().any(|u| u["messageId"] == removed));
    assert!(h.terminal_outputs()[0].starts_with("�\n[exit=0"));
    assert!(root.join("workspace").exists());
    assert!(
        root.join("scratch")
            .join(sid.as_str().unwrap())
            .join("keep")
            .exists()
    );
    assert_ne!(h.prompt("remove"), removed);
    let rewound = h.end();
    assert_eq!(rewound, branch);
    let listed = h.rpc("session/list", json!({}));
    assert_eq!(listed["sessions"][0]["title"], "original");
}

#[test]
fn bash_exit_leaves_background_jobs_running_without_waiting_for_pipe_eof() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("background jobs");
    h.respond(&[
        call_with(
            "open",
            json!({
                "command":"(sleep 0.6; test -f next && touch inherited) & echo started; printf '%064d' 0",
                "max_inline_bytes":32
            })
        ),
        call_with(
            "redirected",
            json!({
                "command":"touch next; (sleep 0.1; touch redirected) >log 2>&1 & echo done; exit 42",
                "max_inline_bytes":0
            })
        ),
        compact("partial", "sleep 0.5 & echo handoff", 0),
        call_with(
            "check",
            json!({
                "command":"until test -f inherited && test -f redirected; do sleep 0.01; done",
                "timeout_sec":2
            })
        )
    ]);
    let body = h.end();
    let first = tool_text(&body, "open");
    assert!(first.starts_with("started\n") && first.contains("[exit=0 |"));
    assert!(first.contains("; partial log: "));
    let redirected = tool_text(&body, "redirected");
    assert!(redirected.contains("; full output: ") && redirected.contains("[exit=42 |"));
    let partial = tool_text(&body, "partial");
    assert!(partial.starts_with("Compaction aborted: output pipe was left open"));
    assert_eq!(
        fs::read(spill_path(partial, "partial log")).unwrap(),
        b"handoff\n"
    );
    assert!(tool_text(&body, "check").contains("[exit=0 |"));
}

#[test]
fn cancellation_scope_and_timeouts() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("go");
    let timeout = call_with(
        "timeout",
        // The TERM handler writes more than a pipe buffer before exiting.
        json!({"command":r#"trap 'printf "%098304d" 0; echo cleaned' TERM; echo started; sleep 30 & wait"#,"timeout_sec":0.25}),
    );
    h.respond(&[
        call("a", "echo ready; sleep 30"),
        call("b", "echo ready; sleep 30"),
        timeout,
    ]);
    h.until("toolCallId", "a");
    h.rpc("tool_call/cancel", json!({"toolCallId":"a"}));
    let tool = h.until("toolCallId", "b");
    h.rpc(
        "terminal/cancel",
        json!({"terminalId":tool["content"][0]["terminalId"]}),
    );
    let body = h.end();
    for id in ["a", "b"] {
        assert!(tool_text(&body, id).contains("cancelled"));
    }
    let partial = tool_text(&body, "timeout");
    assert!(partial.starts_with("started\n") && partial.contains("timed out after 0.25s"));
    assert!(partial.contains("cleaned") && partial.contains("; partial log: "));
    h.prompt("stop");
    h.respond(&[
        call("long", "echo ready; sleep 30"),
        call("skip", "touch skipped"),
    ]);
    h.until("toolCallId", "long");
    h.cancel();
    assert_eq!(h.until("state", "idle")["stopReason"], "cancelled");
    assert!(!dir.path().join("skipped").exists());
    h.prompt("stream");
    let _held = read_post(&h.provider, "/v1/responses");
    h.cancel();
    assert_eq!(h.until("state", "idle")["stopReason"], "cancelled");
    h.prompt("inspect cancellations");
    h.respond(&[call_with(
        "history",
        json!({"command":r#"cat "$AGENT_SESSION""#, "max_inline_bytes":65536}),
    )]);
    let body = h.end();
    let lines = history_lines(&body, "history");
    let timed_out = &lines[1]["calls"][2];
    assert_eq!(timed_out["status"], "failed");
    assert!(Path::new(timed_out["spill_path"].as_str().unwrap()).is_file());
    assert_eq!(lines[4]["calls"][0]["status"], "cancelled");
    assert_eq!(lines[4]["calls"][1]["status"], "skipped");
    assert_eq!(lines[4]["stop_reason"], "cancelled");
    assert!(lines[4].get("interrupted").is_none());
    assert_eq!(lines[5]["role"], "user");
    assert_eq!(lines[5]["stop_reason"], "cancelled");
}

#[test]
fn bash_history_is_one_read_only_line_per_prior_step() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.rpc(
        "session/prompt",
        json!({"prompt":[
            {"type":"text","text":"one\ntwo"},
            {"type":"image","mimeType":"image/png","data":PNG}
        ]}),
    );
    h.prompt("queued");
    let inspect = r#"cat "$AGENT_SESSION""#;
    let checked = r#"
        set -e
        [[ $(readlink "$AGENT_SESSION") == /memfd:* ]]
        [[ $(stat -Lc '%a' "$AGENT_SESSION") == 400 ]]
        if { echo bad >&"${AGENT_SESSION##*/}"; } 2>/dev/null; then exit 1; fi
        # Owner permissions alone do not prevent reopening /proc/self/fd/N.
        chmod 600 "$AGENT_SESSION"
        if { echo bad >> "$AGENT_SESSION"; } 2>/dev/null; then exit 1; fi
        if { : > "$AGENT_SESSION"; } 2>/dev/null; then exit 1; fi
        chmod 400 "$AGENT_SESSION"
        [[ $(wc -l < "$AGENT_SESSION") == 1 ]]
        cat "$AGENT_SESSION"
    "#;
    h.respond(&[
        json!({"type":"reasoning","encrypted_content":"secret","summary":[{"text":"visible"}]}),
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"checking"}]}),
        call("check", checked),
        call("again", inspect),
        call("media", r#"cp media/*.png "$AGENT_MEDIA/out.png"; printf 'a\nb'; exit 3"#),
    ]);
    let first = h.respond(&[
        compact("compact", "printf handoff", 0),
        call("skip", "echo skipped"),
    ]);
    let user = history_lines(&first, "check");
    assert_eq!(user, history_lines(&first, "again"));
    assert_eq!(user.len(), 1);
    assert_eq!(user[0]["text"], "one\ntwo");
    assert!(Path::new(user[0]["media"][0].as_str().unwrap()).is_file());
    h.respond(&[call("inspect", inspect)]);
    let history = history_lines(&h.end(), "inspect");
    assert_eq!(history.len(), 3);
    assert_eq!(history[0], user[0]);
    assert!(!json!(history).to_string().contains("secret"));
    assert_eq!(history[1]["text"], "checking");
    assert_eq!(history[1]["reasoning"], "visible");
    let calls = &history[1]["calls"];
    assert_eq!(calls[0]["command"], checked);
    assert_eq!(calls[2]["exit"], 3);
    assert_eq!(calls[2]["media"], user[0]["media"]);
    assert_eq!(calls[2]["output"], "a\nb");
    assert_eq!(history[2]["compact_after"], 0);
    assert_eq!(history[2]["handoff"], "handoff");
    assert!(history[2]["calls"][0].get("output").is_none());
    assert_eq!(history[2]["calls"][1]["status"], "skipped");
    h.respond(&[call("queued", r#"tail -n 2 "$AGENT_SESSION""#)]);
    let next = h.end();
    let mut lines = tool_text(&next, "queued").lines();
    let end: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    let queued: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(end["step"], 5);
    assert_eq!(end["stop_reason"], "end_turn");
    assert_eq!(
        queued,
        json!({"step":6,"turn":2,"role":"user","text":"queued"})
    );
    assert_eq!(
        h.raw(
            "session/set_config_option",
            json!({"configId":"effort","type":"id","value":"high"})
        )["error"]["code"],
        -32602
    );
}

#[test]
fn history_is_rebuilt_for_rewind_resume_and_fork() {
    let dir = tempdir().unwrap();
    let other = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("first");
    h.end();
    h.prompt("discard");
    let cursor = h.updates.last().unwrap()["cursorId"].clone();
    let inspect = call("inspect", r#"cat "$AGENT_SESSION""#);
    h.respond(std::slice::from_ref(&inspect));
    assert_eq!(history_lines(&h.end(), "inspect")[2]["text"], "discard");
    h.rpc("session/rewind", json!({"cursorId":cursor}));
    h.prompt("replace");
    let cursor = h.updates.last().unwrap()["cursorId"].clone();
    h.respond(std::slice::from_ref(&inspect));
    let history = history_lines(&h.end(), "inspect");
    assert_eq!(history.len(), 3);
    assert_eq!(history[2]["text"], "replace");
    h.rpc("session/close", json!({}));
    h.rpc("session/resume", json!({}));
    h.prompt("resume");
    h.respond(std::slice::from_ref(&inspect));
    assert_eq!(history_lines(&h.end(), "inspect")[..3], history);
    h.rpc(
        "session/fork",
        json!({"cursorId":cursor, "cwd":other.path()}),
    );
    h.prompt("branch");
    h.respond(&[inspect, call("directory", "pwd")]);
    let fork = h.end();
    assert!(tool_text(&fork, "directory").starts_with(other.path().to_str().unwrap()));
    let fork = history_lines(&fork, "inspect");
    assert_eq!(fork.len(), 3);
    assert_eq!(fork[..2], history[..2]);
    assert_eq!(fork[2]["text"], "branch");
}

#[test]
fn runtime_capabilities_freeze_at_first_acceptance_but_output_cap_is_tunable() {
    let root = tempdir().unwrap();
    let h = Harness::new(root.path());
    let sid = h.sid.clone();
    drop(h);

    // Even after restart, an unused session can take the current defaults for
    // the selected ID. No capabilities were promised to a provider yet.
    let text_only = r#"[{"id":"vision","context_window":12000}]"#;
    let mut h = Harness::launch(root.path(), &[("AGENT_MODELS", text_only)]);
    h.sid = sid.clone();
    h.rpc("session/resume", json!({}));
    h.prompt("first");
    let first = h.end();
    let instructions = first["instructions"].as_str().unwrap();
    assert!(instructions.ends_with("Supported inputs: text"));
    assert!(!instructions.contains("Context window:"));
    drop(h);

    let expanded = r#"[{"id":"vision","context_window":24000,"modalities":["image"],"max_output_tokens":1234}]"#;
    let mut h = Harness::launch(root.path(), &[("AGENT_MODELS", expanded)]);
    h.sid = sid;
    h.rpc("session/resume", json!({}));
    let image = json!({"prompt":[{"type":"image","mimeType":"image/png","data":PNG}]});
    assert!(h.raw("session/prompt", image)["error"].is_object());
    h.prompt("second");
    let second = h.end();
    assert_same_prefix(&first, &second);
    assert_eq!(
        meter(&second["input"][5]),
        "[step=3 | last_ctx=8600/12000 (71%)]"
    );
    assert_eq!(second["max_output_tokens"], 1234);
}

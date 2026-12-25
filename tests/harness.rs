use acp::v2;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};
use tempfile::tempdir;

const WAIT: Duration = Duration::from_secs(6);
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

fn read_post(stream: &mut TcpStream, path: &str) -> (Vec<String>, Value) {
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut reader = BufReader::new(stream);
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
    (headers, serde_json::from_slice(&bytes).unwrap())
}

struct Harness {
    child: Child,
    lines: Receiver<Value>,
    requests: Receiver<(Value, TcpStream)>,
    updates: Vec<Value>,
    sid: Value,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.child.stdin.take();
        assert!(self.child.wait().unwrap().success());
    }
}

impl Harness {
    fn launch(root: &Path) -> Self {
        Self::launch_with_env(root, &[])
    }

    fn launch_with_env(root: &Path, env: &[(&str, &str)]) -> Self {
        Self::launch_with(root, env, json!({"session":{"rewind":{}}}))
    }

    fn launch_with(root: &Path, env: &[(&str, &str)], capabilities: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_bash-harness"));
        let mut child = command
            .env("HOME", root)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("AGENT_PROJECT_INSTRUCTIONS")
            .env("AGENT_STATE_DIR", root)
            .env(
                "OPENAI_BASE_URL",
                format!("http://{}", listener.local_addr().unwrap()),
            )
            .env("AGENT_MODELS", r#"[{"id":"vision","modalities":["image"],"context_window":10000,"max_output_tokens":8192},{"id":"text","context_window":10000,"efforts":["high","none"]}]"#)
            .env_remove("OPENAI_API_KEY")
            .env_remove("AGENT_MEDIA_BYTES")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                if tx
                    .send(serde_json::from_str(&line.unwrap()).unwrap())
                    .is_err()
                {
                    break;
                }
            }
        });
        let (tx, requests) = mpsc::channel();
        listener.set_nonblocking(true).unwrap();
        let pid = child.id();
        thread::spawn(move || {
            while Path::new(&format!("/proc/{pid}")).exists() {
                let Ok((stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                let mut stream = stream;
                let (_, body) = read_post(&mut stream, "/v1/responses");
                if tx.send((body, stream)).is_err() {
                    break;
                }
            }
        });
        let mut h = Self {
            child,
            lines,
            requests,
            updates: vec![],
            sid: Value::Null,
        };
        assert_eq!(
            h.raw("initialize", json!({"protocolVersion":1}))["error"]["code"],
            -32022
        );
        let init = h.rpc(
            "initialize",
            json!({"protocolVersion":2,"info":{"name":"test","version":"1"},"capabilities":capabilities}),
        );
        let init: v2::InitializeResponse = serde_json::from_value(init).unwrap();
        assert!(init.capabilities.session.unwrap().fork.is_some());
        h
    }

    fn new(root: &Path) -> Self {
        let mut h = Self::launch(root);
        let result = h.rpc("session/new", json!({"cwd":root}));
        let parsed: v2::NewSessionResponse = serde_json::from_value(result.clone()).unwrap();
        assert_eq!(parsed.config_options.len(), 2);
        h.sid = result["sessionId"].clone();
        h
    }

    fn read(&mut self) -> Value {
        let msg = self
            .lines
            .recv_timeout(WAIT)
            .unwrap_or_else(|_| panic!("ACP timeout; last update: {:?}", self.updates.last()));
        if msg["method"] == "session/update" {
            let _: v2::UpdateSessionNotification =
                serde_json::from_value(msg["params"].clone()).unwrap();
            self.updates.push(msg["params"]["update"].clone());
        }
        msg
    }

    fn raw(&mut self, method: &str, mut p: Value) -> Value {
        if !self.sid.is_null() && p["sessionId"].is_null() {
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
        let reply = self.raw(method, p);
        assert!(reply.get("result").is_some(), "{method}: {reply}");
        reply["result"].clone()
    }

    fn cancel(&mut self) {
        let notification =
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.sid}});
        writeln!(self.child.stdin.as_mut().unwrap(), "{notification}").unwrap();
    }

    fn terminal_outputs(&self) -> Vec<String> {
        use base64::{Engine, engine::general_purpose::STANDARD as B64};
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

    fn until(&mut self, field: &str, value: &str) -> Value {
        loop {
            let update = &self.read()["params"]["update"];
            if update[field] == value {
                return update.clone();
            }
        }
    }

    fn respond(&self, output: Value) -> Value {
        let mut events = String::new();
        for (i, item) in output.as_array().unwrap().iter().enumerate() {
            let kind = match item["type"].as_str().unwrap() {
                "message" => "response.output_text.delta",
                "reasoning" => "response.reasoning_summary_text.delta",
                _ => continue,
            };
            let delta = json!({"type":kind,"delta":"partial","output_index":i});
            events.push_str(&format!("event: {kind}\r\ndata: {delta}\r\n\r\n"));
        }
        let event = json!({"type":"response.completed","response":{"output":output,"usage":{"input_tokens":8600,"output_tokens":500,"total_tokens":9100}}});
        events.push_str(&format!("data: {event}\n\n"));
        self.send_events(&events)
    }

    fn send_events(&self, events: &str) -> Value {
        let (body, mut stream) = self.requests.recv_timeout(WAIT).unwrap();
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{events}",events.len()).unwrap();
        body
    }

    fn end(&mut self) -> Value {
        let body = self.respond(json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}]));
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

fn call(name: &str, command: &str) -> Value {
    call_with(name, json!({"command":command}))
}

fn call_with(name: &str, args: Value) -> Value {
    json!({"type":"function_call","call_id":name,"name":"bash","arguments":args.to_string()})
}

fn compaction_log<'a>(output: &'a str, label: &str) -> &'a Path {
    let line = output.lines().nth(1).unwrap();
    let path = line
        .strip_prefix(&format!("[{label}: "))
        .unwrap()
        .strip_suffix(']')
        .unwrap();
    Path::new(path)
}

fn assert_same_prefix(original: &Value, replay: &Value) {
    for key in ["instructions", "tools", "prompt_cache_key"] {
        // Also check tool property order, which JSON object equality ignores.
        assert_eq!(original[key].to_string(), replay[key].to_string(), "{key}");
    }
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
    assert_eq!(records[1]["context"]["footer"], meter(&first["input"][1]));
    assert!(
        first["instructions"]
            .as_str()
            .unwrap()
            .contains("$AGENT_MCP_SOCKET")
    );

    // Simulate a ledger written by a build with different model-facing text.
    records[0]["instructions"] = json!("Original instructions.\n");
    records[0]["tools"][0]["description"] = json!("Original tool description.");
    records[1]["context"]["footer"] = json!("Original footer.");
    let mut file = fs::File::create(&path).unwrap();
    for record in &records {
        writeln!(file, "{record}").unwrap();
    }
    drop(file);

    let mut h = Harness::launch(root);
    h.sid = sid.clone();
    h.rpc(
        "session/resume",
        json!({"mcpServers":[{
            "type":"http", "name":"demo", "url":"https://example.invalid/mcp"
        }]}),
    );
    h.prompt("resume");
    let resumed = h.respond(json!([call("discover", "mcp list")]));
    assert_same_prefix(&records[0], &resumed);
    assert_eq!(meter(&resumed["input"][1]), "Original footer.");
    let result = h.end();
    let history = result["input"].as_array().unwrap();
    assert!(tool_text(&result, "discover").contains("demo"));
    h.sid = h.rpc("session/fork", json!({}))["sessionId"].clone();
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
    let repo = home.join("worktree");
    let cwd = repo.join("src/app");
    fs::create_dir_all(global.parent().unwrap()).unwrap();
    fs::create_dir_all(cwd.join("child")).unwrap();
    fs::write(&global, "personal defaults").unwrap();
    fs::write(home.join("AGENTS.md"), "outside repo").unwrap();
    fs::write(repo.join(".git"), "gitdir: /elsewhere").unwrap();
    fs::write(repo.join("AGENTS.md"), "repo conventions").unwrap();
    fs::write(repo.join("src/AGENTS.md"), "source rules").unwrap();
    fs::write(cwd.join("AGENTS.md"), "local rules").unwrap();
    fs::write(cwd.join("child/AGENTS.md"), "below cwd").unwrap();

    let mut h = Harness::launch(home);
    h.sid = h.rpc("session/new", json!({"cwd":cwd}))["sessionId"].clone();
    fs::remove_file(global).unwrap();
    fs::write(cwd.join("AGENTS.md"), "changed rules").unwrap();
    h.prompt("first");
    let first = h.end();
    assert_eq!(first["input"].as_array().unwrap().len(), 2);
    assert_eq!(first["input"][0]["role"], "user");
    let content = &first["input"][0]["content"];
    assert_eq!(content.as_array().unwrap().len(), 2);
    assert_eq!(content[0]["type"], "input_text");
    assert_eq!(content[1], json!({"type":"input_text", "text":"first"}));
    let guidance = content[0]["text"].as_str().unwrap();
    let (_, project) = guidance.split_once("personal defaults").unwrap();
    assert!(project.contains("local rules"));
    for text in [
        "outside repo",
        "repo conventions",
        "source rules",
        "below cwd",
        "changed rules",
    ] {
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
    h.prompt("remove");
    let cursor = h.updates.last().unwrap()["cursorId"].clone();
    let resumed = h.end();
    assert_same_prefix(&first, &resumed);
    assert_eq!(resumed["input"][0], first["input"][0]);
    assert_eq!(
        resumed["input"][4]["content"],
        json!([{"type":"input_text", "text":"remove"}])
    );
    h.rpc("session/rewind", json!({"cursorId":cursor}));
    h.sid = h.rpc("session/fork", json!({"cwd":home}))["sessionId"].clone();
    h.prompt("compact");
    let fork = h.respond(json!([call_with(
        "retain",
        json!({"command":"echo findings", "compact_after":1})
    )]));
    assert_same_prefix(&first, &fork);
    assert_eq!(fork["input"][0], first["input"][0]);
    let retained = h.respond(json!([call_with(
        "reset",
        json!({"command":"echo summary", "compact_after":0})
    )]));
    assert_eq!(retained["input"][0], first["input"][0]);
    let reset = h.end();
    assert_eq!(reset["input"].as_array().unwrap().len(), 2);
    assert_same_prefix(&first, &reset);
    assert!(!reset.to_string().contains("local rules"));
    assert!(!reset.to_string().contains("personal defaults"));
    h.rpc("session/close", json!({}));
    h.rpc("session/resume", json!({}));
    h.prompt("continue");
    let continued = h.end();
    assert_eq!(continued["input"][0], reset["input"][0]);
    assert!(!continued.to_string().contains("local rules"));

    h.sid = h.rpc("session/new", json!({"cwd":cwd}))["sessionId"].clone();
    h.prompt("new session");
    let updated = h.end();
    let guidance = updated["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(guidance.contains("changed rules"));
    assert!(!guidance.contains("personal defaults"));

    // A missing local file must not cause fallback to a parent in the same repo.
    fs::remove_file(cwd.join("AGENTS.md")).unwrap();
    h.sid = h.rpc("session/new", json!({"cwd":cwd}))["sessionId"].clone();
    h.prompt("no local guidance");
    let body = h.end();
    assert_eq!(
        body["input"][0]["content"],
        json!([{"type":"input_text", "text":"no local guidance"}])
    );
}

#[test]
fn guidance_outside_git_is_local_and_project_loading_can_be_disabled() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let cwd = home.join("work");
    fs::create_dir(&cwd).unwrap();
    fs::write(home.join("AGENTS.md"), "unrelated rules").unwrap();
    fs::write(cwd.join("AGENTS.md"), "workspace rules").unwrap();
    let mut h = Harness::launch(home);
    h.sid = h.rpc("session/new", json!({"cwd":cwd}))["sessionId"].clone();
    h.prompt("outside git");
    let body = h.end();
    let instructions = body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(instructions.contains("workspace rules"));
    assert!(!instructions.contains("unrelated rules"));

    let config = home.join("config");
    fs::create_dir_all(config.join("bash-harness")).unwrap();
    fs::write(config.join("bash-harness/AGENTS.md"), "global rules").unwrap();
    let mut h = Harness::launch_with_env(
        home,
        &[
            ("AGENT_PROJECT_INSTRUCTIONS", "0"),
            ("XDG_CONFIG_HOME", config.to_str().unwrap()),
        ],
    );
    h.sid = h.rpc("session/new", json!({"cwd":cwd}))["sessionId"].clone();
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
    let keep = call_with(
        "keep",
        json!({"command":"printf '%03000d' 0", "compact_after":1}),
    );
    let event = json!({"type":"response.completed", "response":{"output":[keep]}});
    let first = h.send_events(&format!("data: {event}\n\n"));
    assert_eq!(
        meter(&first["input"][1]),
        "[step=1 | last_ctx=0/10000 (0%)]"
    );
    let body = h.respond(json!([call_with(
        "reset",
        json!({"command":"printf '%03000d' 0", "compact_after":0})
    )]));
    let output = tool_text(&body, "keep");
    assert!(output.contains("too large") && !output.contains("0000000000"));
    assert_eq!(
        fs::read(compaction_log(output, "full output")).unwrap(),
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
    fs::create_dir_all(cwd.join(".git")).unwrap();
    let path = cwd.join("AGENTS.md");
    let mut h = Harness::launch(root);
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
fn model_defaults_select_effort_without_reordering_or_overriding_supported_choices() {
    let root = tempdir().unwrap();
    let models = r#"[
        {"id":"first","context_window":10000,"default_effort":"medium"},
        {"id":"second","context_window":10000,"efforts":["none","high"],"default_effort":"high"}
    ]"#;
    let mut h = Harness::launch_with_env(root.path(), &[("AGENT_MODELS", models)]);
    let new = h.rpc("session/new", json!({"cwd":root.path()}));
    h.sid = new["sessionId"].clone();
    let effort = &new["configOptions"][1];
    assert_eq!(effort["currentValue"], "medium");
    assert_eq!(effort["options"][0]["value"], "low");
    h.prompt("start");
    assert_eq!(h.end()["reasoning"]["effort"], "medium");

    let select = |id: &str| json!({"type":"id","configId":"model","value":id});
    let second = h.rpc("session/set_config_option", select("second"));
    assert_eq!(second["configOptions"][1]["currentValue"], "high");
    let first = h.rpc("session/set_config_option", select("first"));
    assert_eq!(first["configOptions"][1]["currentValue"], "high");
    h.rpc("session/close", json!({}));
    h.rpc("session/resume", json!({"cwd":root.path()}));
    h.prompt("resumed");
    assert_eq!(h.end()["reasoning"]["effort"], "high");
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
fn model_switch_updates_and_enforces_reasoning_options() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    let set = |id: &str, value: &str| json!({"type":"id","configId":id,"value":value});
    let method = "session/set_config_option";
    let options = h.rpc(method, set("model", "text"));
    let effort = &options["configOptions"][1];
    assert_eq!(effort["currentValue"], "high");
    assert_eq!(effort["options"].as_array().unwrap().len(), 2);
    assert!(
        h.raw(method, set("effort", "medium"))
            .get("error")
            .is_some()
    );
    h.rpc(method, set("effort", "none"));
    h.prompt("text only");
    let text = h.end();
    assert_eq!(text["reasoning"]["effort"], "none");
    assert!(text.get("max_output_tokens").is_none());
    let options = h.rpc(method, set("model", "vision"));
    assert_eq!(options["configOptions"][1]["currentValue"], "low");
    h.prompt("vision");
    assert_eq!(h.end()["max_output_tokens"], 8192);
}

#[test]
fn mcp_stdio_is_lazy_reused_and_scoped_to_the_open_session() {
    let root = tempdir().unwrap();
    let mut h = Harness::launch(root.path());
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
                  *'"plain":true'*) result='{"content":[{"type":"text","text":"plain"}]}' ;;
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
    h.sid = h.rpc("session/new", options)["sessionId"].clone();
    h.prompt("discover");
    let body = h.respond(json!([call(
        "list",
        "mcp list; echo $AGENT_MCP_SOCKET > socket"
    )]));
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(body["tools"][0]["name"], "bash");
    assert!(body["instructions"].as_str().unwrap().contains("mcp list"));
    assert!(!body.to_string().contains("PREFIX"));
    let list = h.end();
    assert!(tool_text(&list, "list").contains(r#"["demo"]"#));
    assert!(!root.path().join("starts").exists());
    let socket = fs::read_to_string(root.path().join("socket")).unwrap();
    h.prompt("use");
    h.respond(json!([
        call("tools", "mcp tools demo && mcp describe demo count"),
        call("first", "mcp call demo count"),
        call("second", "echo '{}' | mcp call --full demo count -"),
        call("plain", r#"mcp call demo count '{"plain":true}'"#),
        call("error", r#"mcp call demo count '{"fail":true}'"#),
        call(
            "full-error",
            r#"mcp call --full demo count '{"fail":true}'"#
        )
    ]));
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
    let resumed = h.respond(json!([call(
        "check",
        "[[ ! -v AGENT_MCP_SOCKET ]] && echo disconnected"
    )]));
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
    let mock = thread::spawn(move || {
        for method in ["initialize", "notifications/initialized", "tools/call"] {
            let (mut stream, _) = listener.accept().unwrap();
            let (headers, req) = read_post(&mut stream, "/mcp");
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
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
        }
    });
    h.prompt("lookup");
    h.respond(json!([call(
        "http",
        r#"mcp call local lookup '{"id":42}'"#
    )]));
    let body = h.end();
    let output = tool_text(&body, "http");
    assert_eq!(
        serde_json::from_str::<Value>(output.lines().next().unwrap()).unwrap(),
        json!([{"type":"text","text":"not found"}])
    );
    assert!(output.contains("[exit=1 |"), "{output}");
    mock.join().unwrap();
}

#[test]
fn mcp_lists_all_configured_servers_and_rejects_invalid_definitions() {
    let root = tempdir().unwrap();
    let mut h = Harness::launch(root.path());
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
    h.sid = h.rpc(
        "session/new",
        json!({"cwd":root.path(),"mcpServers":[remote,
            {"type":"stdio","name":"local","command":"/bin/bash","args":["-c","touch started"]}
        ]}),
    )["sessionId"]
        .clone();
    h.prompt("list");
    h.respond(json!([call("check", "mcp list; mcp tools missing")]));
    let body = h.end();
    let output = tool_text(&body, "check");
    assert!(
        output.contains(r#"["local","remote"]"#) && output.contains("unknown MCP server"),
        "{output}"
    );
    assert!(!root.path().join("started").exists());
}

#[test]
fn terminal_and_replay_use_the_final_inline_result_for_each_command() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("preview");
    h.respond(json!([
        call_with(
            "silent",
            json!({"command":r"printf 'out\0'; printf err >&2; printf end", "max_inline_bytes":0})
        ),
        call_with(
            "preview",
            json!({"command":"printf 'abc🌍middle🌍123456789'", "max_inline_bytes":16})
        ),
        call(
            "ordered",
            r"printf 'a\0'; printf b >&2; printf c; printf d >&2"
        ),
        call_with(
            "large",
            json!({"command":"printf '%0262145d' 1", "max_inline_bytes":262145})
        )
    ]));
    let input = h.end()["input"].clone();
    let silent = input[6]["output"].as_str().unwrap();
    assert!(silent.contains("showed 0 of 10 bytes") && !silent.contains("errend"));
    let preview = input[7]["output"].as_str().unwrap();
    assert!(
        preview.starts_with("abc\n[truncated: showed 12 of 26 bytes"),
        "{preview}"
    );
    assert!(preview.contains("]\n123456789") && !preview.contains('�'));
    assert!(input[8]["output"].as_str().unwrap().starts_with(r"a\0bcd"));
    let large = input[9]["output"].as_str().unwrap().lines().next().unwrap();
    assert_eq!(large.len(), 262145);
    assert!(large.ends_with('1'));
    let path = silent
        .split_once("full output: ")
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0;
    assert_eq!(fs::read(path).unwrap(), b"out\0errend");
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    for replay in [false, true] {
        if replay {
            h.rpc("session/close", json!({}));
            h.updates.clear();
            h.rpc(
                "session/resume",
                json!({"cwd":dir.path(),"replayFrom":{"type":"start"}}),
            );
        }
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
        let outputs = h.terminal_outputs();
        assert_eq!(outputs.len(), 4);
        for (i, text) in outputs.iter().enumerate() {
            assert!(!text.contains("[step="));
            assert_eq!(text, input[i + 6]["output"].as_str().unwrap());
        }
    }
}

#[test]
fn spill_limit_preserves_the_actual_tail_and_does_not_stop_the_command() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("lots of output");
    h.respond(json!([call_with("overflow", json!({
        "command":"printf HEAD; head -c 40199993 /dev/zero | tr '\\0' x; printf END >&2; touch completed",
        "max_inline_bytes":300
    }))]));
    let body = h.end();
    let text = tool_text(&body, "overflow");
    assert!(dir.path().join("completed").exists());
    assert!(
        text.starts_with("HEAD") && text.contains("END\n[exit=0"),
        "{text}"
    );
    assert!(text.contains("showed 300 of 40200000 bytes") && text.contains("partial log"));
    assert_eq!(h.terminal_outputs(), [text]);
    let file = fs::read_dir(dir.path().join("spills"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(file.metadata().unwrap().len(), 32 * 1024 * 1024);
    let mut start = [0; 4];
    fs::File::open(&file)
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
    h.rpc(
        "session/prompt",
        json!({"prompt":[{"type":"image","mimeType":"image/png","data":PNG}]}),
    );
    let first = h.respond(json!([call(
        "cleanup",
        r#"cp media/*.png "$AGENT_MEDIA/keep.png"
           find "$AGENT_SCRATCH" -mindepth 1 -delete
           echo "$AGENT_MEDIA" > drop-path"#
    )]));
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
    use base64::{Engine, engine::general_purpose::STANDARD as B64};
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
    h.rpc(
        "session/prompt",
        json!({"prompt":[{"type":"image","mimeType":"image/png","data":PNG}]}),
    );
    let first = h.respond(json!([call(
        "mixed",
        r#"
        cp media/*.png "$AGENT_MEDIA/good.png"
        printf '\211PNG\r\n\032\nbroken' > "$AGENT_MEDIA/corrupt.png"
    "#
    )]));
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
    let measured = json!({"type":"response.completed","response":{
        "output":[call("large", "printf '%09000d' 0"), call("small", "echo ok")],
        "usage":{"input_tokens":8000,"output_tokens":900,"total_tokens":8900}
    }});
    h.send_events(&format!("data: {measured}\n\n"));
    let missing = json!({"type":"response.completed","response":{
        "output":[call("missing", "echo no-count")],"usage":{"total_tokens":9800}
    }});
    let next = h.send_events(&format!("data: {missing}\n\n"));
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
    h.rpc(
        "session/set_config_option",
        json!({"configId":"model","type":"id","value":"text"}),
    );
    h.prompt("different model");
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
    h.rpc(
        "session/set_config_option",
        json!({"type":"id","configId":"effort","value":"high"}),
    );
    h.rpc(
        "session/prompt",
        json!({"prompt":[{"type":"image","mimeType":"image/png","data":PNG}]}),
    );
    let queued = h.prompt("next");
    assert_eq!(h.prompt("next"), queued);
    let thought = json!({"type":"reasoning","id":"rs_1","encrypted_content":"opaque","summary":[{"type":"summary_text","text":"plan"}]});
    let first = h.respond(json!([thought,
        call_with("a",json!({"command":r#"test -f "$AGENT_SESSION" && echo ok > "$AGENT_SCRATCH/result"; cd /; printf '%0600d' 1"#, "max_inline_bytes":512})),
        call("b",&format!(r#"test "$PWD" = '{}' && cat "$AGENT_SCRATCH/result"; cp media/*.png "$AGENT_MEDIA/test.png"; touch "$AGENT_MEDIA/bad.pdf"; mkdir "$AGENT_MEDIA/nested""#,root.display()))]));
    assert_eq!(first["prompt_cache_key"], sid);
    assert_eq!(first["reasoning"]["effort"], "high");
    assert!(first.get("parallel_tool_calls").is_none());
    assert_eq!(first["tools"].as_array().unwrap().len(), 1);
    let input = h.end()["input"].clone();
    assert_eq!(input[0], first["input"][0]);
    assert_eq!(input[2], thought);
    assert_eq!(meter(&input[1]), "[step=1 | last_ctx=0/10000 (0%)]");
    let first_result = input[5]["output"].as_str().unwrap();
    assert!(first_result.contains("full output:") && first_result.contains("[exit=0 |"));
    assert!(!first_result.contains("step=") && !first_result.contains("CONTEXT NEAR LIMIT"));
    assert!(
        input[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("[image/png, ")
    );
    let media_label = input[6]["output"][1]["text"].as_str().unwrap();
    assert!(media_label.starts_with("[test.png | image/png, ") && media_label.ends_with(".png]"));
    assert_eq!(input[6]["output"][2], input[0]["content"][1]);
    let text = input[6]["output"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("ok\n") && text.contains("[exit=0 |"));
    assert!(text.contains("Media error (bad.pdf): unsupported format"));
    assert!(text.contains("Media error (nested): directory; place files directly in $AGENT_MEDIA"));
    assert!(!text.contains(root.to_str().unwrap()));
    assert_eq!(input[6]["output"].as_array().unwrap().len(), 3);
    let status = meter(&input[7]);
    assert_eq!(status, "[step=2 | last_ctx=8600/10000 (86%)]");
    let next = h.end();
    assert_eq!(
        meter(&next["input"][9]),
        "[step=3 | last_ctx=8600/10000 (86%)]"
    );
    assert_eq!(next["input"][10]["content"][0]["text"], "next");
    assert!(meter(&next["input"][11]).contains("[step=4 | last_ctx=8600/10000 (86%)]"));
    for update in [
        "agent_message_chunk",
        "agent_thought_chunk",
        "agent_thought",
        "terminal_output_chunk",
    ] {
        assert!(h.updates.iter().any(|v| v["sessionUpdate"] == update));
    }
    let file = root.join(format!("sessions/{}.jsonl", sid.as_str().unwrap()));
    let ledger = fs::read_to_string(file).unwrap();
    assert!(ledger.contains("media://") && !ledger.contains(PNG));
    assert_eq!(fs::read_dir(root.join("media")).unwrap().count(), 1);
    let mut second = Harness::launch(root);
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
    let mut h = Harness::launch_with(root, &[], json!({"session":{"promptSuggestions":{}}}));
    h.sid = h.rpc("session/new", json!({"cwd":root}))["sessionId"].clone();
    let first = h.prompt("first");
    h.end();
    h.prompt("second");
    h.respond(json!([call_with(
        "cut",
        json!({"command":"echo handoff", "compact_after":1})
    )]));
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

    let mut h = Harness::launch_with(root, &[], json!({"session":{"cursors":{}}}));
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
    let initial = h.respond(json!([call("a", "echo one"), call("b", "echo two")]));
    let batch = h.respond(json!([call_with(
        "retain",
        json!({"command":"echo findings", "compact_after":2})
    )]));
    let retained = h.respond(json!([call_with(
        "reset",
        json!({"command":"echo summary", "compact_after":1})
    )]));
    let reset = h.respond(json!([call_with(
        "expired",
        json!({"command":"touch unexpected", "compact_after":3})
    )]));
    let last = h.end();

    let initial = initial["input"].as_array().unwrap();
    assert_eq!(initial.len(), 2);
    assert_eq!(
        initial[0]["content"],
        json!([{"type":"input_text", "text":"Investigate"}])
    );
    assert_eq!(meter(&initial[1]), "[step=1 | last_ctx=0/10000 (0%)]");
    let batch = batch["input"].as_array().unwrap();
    assert_eq!(&batch[..2], initial);
    assert_eq!(batch.len(), 7);
    for item in &batch[4..6] {
        assert_eq!(item["type"], "function_call_output");
        assert!(!item["output"].as_str().unwrap().contains("step="));
    }
    assert_eq!(meter(&batch[6]), "[step=2 | last_ctx=8600/10000 (86%)]");
    let retained = retained["input"].as_array().unwrap();
    assert_eq!(&retained[..batch.len()], batch);
    assert_eq!(meter(&retained[8]), "[step=3 | last_ctx=8600/10000 (86%)]");
    assert_eq!(&reset["input"].as_array().unwrap()[..2], initial);
    assert_eq!(reset["input"].as_array().unwrap().len(), 4);
    assert_eq!(reset["input"][2]["role"], "user");
    assert_eq!(reset["input"][2]["content"].as_array().unwrap().len(), 1);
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
    let first = h.respond(json!([call_with(
        "reset",
        json!({"command":"echo done", "compact_after":0})
    )]));
    let instructions = first["instructions"].as_str().unwrap();
    assert!(instructions.contains("Consider compacting at natural task boundaries"));
    assert!(instructions.contains("If last_ctx is 80% or higher, you must compact"));
    assert!(instructions.contains("Ignore last_ctx immediately after compaction"));
    let description = first["tools"][0]["parameters"]["properties"]["compact_after"]["description"]
        .as_str()
        .unwrap();
    assert!(
        description.contains("a handoff consisting of the command's combined output and media")
    );
    let fresh = json!({"type":"response.completed","response":{
        "output":[call("next", "echo ok")], "usage":{"input_tokens":1234}
    }});
    let reset = h.send_events(&format!("data: {fresh}\n\n"));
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
    let measured = json!({"type":"response.completed","response":{
        "output":[call("inspect", "echo findings")], "usage":{"input_tokens":8999}
    }});
    h.send_events(&format!("data: {measured}\n\n"));
    h.respond(json!([call_with(
        "cut",
        json!({"command":"echo handoff", "compact_after":1})
    )]));
    let after = h.end();
    assert!(tool_text(&after, "cut").contains("too large"));
}

#[test]
fn compaction_counts_unmeasured_tool_output_after_the_last_known_input() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("start");
    // 8,600 measured tokens + at least 500 in the retained tool result exceeds 90%.
    h.respond(json!([call("large", "printf '%02000d' 0")]));
    let cut = call_with("cut", json!({"command":"echo summary", "compact_after":2}));
    let missing = json!({"type":"response.completed","response":{"output":[cut]}});
    h.send_events(&format!("data: {missing}\n\n"));
    let after = h.end();
    assert!(tool_text(&after, "cut").contains("too large"));
    assert_eq!(
        meter(&after["input"][7]),
        "[step=3 | last_ctx=8600/10000 (86%)]"
    );
}

#[test]
fn compaction_uses_snapshot_instead_of_counting_encrypted_reasoning_as_text() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("investigate");
    h.respond(json!([
        {"type":"reasoning", "encrypted_content":"x".repeat(30_000), "summary":[]},
        call("inspect", "echo findings")
    ]));
    let before = h.respond(json!([call_with(
        "compact",
        json!({"command":"echo handoff", "compact_after":2})
    )]));
    let after = h.end();
    let inputs = after["input"].as_array().unwrap();
    assert_eq!(inputs.len(), 8);
    assert_eq!(&inputs[..6], before["input"].as_array().unwrap());
    let status = meter(&inputs[7]);
    assert_eq!(status, "[step=3 | last_ctx=8600/10000 (86%)]");
}

#[test]
fn compaction_preserves_prefix_and_invalidates_only_collapsed_cursors() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("first");
    h.end();
    h.prompt("second");
    let cursor = h.updates.last().unwrap()["cursorId"].clone();
    let prefix = h.respond(json!([call_with(
        "fail",
        json!({
            "command":r"printf 'private\0\xff'; printf diagnostic >&2; exit 1", "compact_after":0
        })
    )]));
    let retry = h.respond(json!([
        call_with(
            "cut",
            json!({
                "command":"echo handoff; echo stderr >&2; echo done", "compact_after":2, "max_inline_bytes":20
            })
        ),
        call("skip", "touch skipped")
    ]));
    let failed = tool_text(&retry, "fail");
    assert!(failed.starts_with("Compaction aborted: command exited with status 1\n"));
    assert!(failed.contains("\n[exit=1 |") && !failed.contains("diagnostic"));
    let file = compaction_log(failed, "full output");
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
    h.respond(json!([call_with(
        "timeout",
        json!({
            "command":"echo partial; echo diagnostic >&2; sleep 30",
            "timeout_sec":0.1, "compact_after":0
        })
    )]));
    let body = h.end();
    let output = tool_text(&body, "timeout");
    assert!(output.starts_with("Compaction aborted: Command timed out after 0.1s\n"));
    assert!(output.contains("\n[exit=failed |") && !output.contains("diagnostic"));
    let file = compaction_log(output, "partial log");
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
fn compaction_rejects_unfinished_steps_and_never_truncates_a_handoff() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("retain this");
    let original = h.respond(json!([
        call_with(
            "current",
            json!({"command":"touch unexpected", "compact_after":2})
        ),
        call_with(
            "long",
            json!({"command":"printf '1234'; printf '5' >&2", "compact_after":0, "max_inline_bytes":4})
        ),
        call("next", "echo continued")
    ]));
    let input = h.end()["input"].clone();
    assert!(!dir.path().join("unexpected").exists());
    assert_eq!(input[0], original["input"][0]);
    assert!(
        input[5]["output"]
            .as_str()
            .unwrap()
            .contains("completed step")
    );
    let error = input[6]["output"].as_str().unwrap();
    assert!(
        error.starts_with("Compaction aborted: handoff is 5 bytes")
            && error.contains("max_inline_bytes=4")
            && error.lines().count() == 3
    );
    assert_eq!(
        fs::read(compaction_log(error, "full output")).unwrap(),
        b"12345"
    );
    assert_eq!(fs::read_dir(dir.path().join("spills")).unwrap().count(), 1);
    assert!(
        input[7]["output"]
            .as_str()
            .unwrap()
            .starts_with("continued")
    );
}

#[test]
fn oversized_handoff_can_be_retried_from_its_spill() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("keep this");
    h.respond(json!([call_with(
        "generate",
        json!({
            "command":"printf '%020000d' 1; printf end >&2", "compact_after":0, "max_inline_bytes":0
        })
    )]));
    let failed = h.end();
    let output = tool_text(&failed, "generate");
    let path = compaction_log(output, "full output");
    assert_eq!(path.metadata().unwrap().len(), 20003);
    h.prompt("retry");
    h.respond(json!([call_with("retry", json!({
        "command":format!("cat '{}'", path.display()), "compact_after":0, "max_inline_bytes":20003
    }))]));
    let handoff = h.end();
    assert_eq!(handoff["input"].as_array().unwrap().len(), 2);
    assert_eq!(
        handoff["input"][0]["content"][0]["text"],
        format!("Handoff from step 5:\n{:020000}end", 1)
    );
    assert_eq!(fs::read_dir(dir.path().join("spills")).unwrap().count(), 1);
}

#[test]
fn failed_compaction_keeps_the_original_error_if_spilling_fails() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    fs::remove_dir(dir.path().join("spills")).unwrap();
    h.prompt("keep this");
    h.respond(json!([
        call_with("exit", json!({"command":"echo secret; exit 7", "compact_after":0})),
        call_with("overflow", json!({"command":"printf '%060000d' 1; touch completed", "compact_after":0, "max_inline_bytes":0})),
        call_with("empty", json!({"command":"exit 2", "compact_after":0}))
    ]));
    let input = h.end()["input"].clone();
    let failed = input[5]["output"].as_str().unwrap();
    assert!(failed.starts_with(
        "Compaction aborted: command exited with status 7\n[Could not save command output]"
    ));
    let long = input[6]["output"].as_str().unwrap();
    assert!(
        long.starts_with("Compaction aborted: handoff is 60000 bytes")
            && long.contains("[Could not save command output]")
    );
    assert!(dir.path().join("completed").exists());
    assert!(
        input[7]["output"]
            .as_str()
            .unwrap()
            .starts_with("Compaction aborted: command exited with status 2\n[exit=2 |")
    );
}

#[test]
fn compaction_checks_headroom_and_reseeds_with_media() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.rpc(
        "session/prompt",
        json!({"prompt":[{"type":"image","mimeType":"image/png","data":PNG}]}),
    );
    let original = h.respond(json!([call_with("oversize",json!({
        "command":r#"for n in 1 2 3 4 5; do cp media/*.png "$AGENT_MEDIA/$n.png"; done"#, "compact_after":0
    }))]));
    let retry = h.respond(json!([call_with(
        "invalid",
        json!({"command":"touch unexpected", "compact_after":"all"})
    )]));
    assert!(tool_text(&retry, "oversize").contains("too large"));
    let kept = h.respond(json!([call_with(
        "reset",
        json!({
            "command":r#"cp media/*.png "$AGENT_MEDIA/new.png"; echo fresh"#, "compact_after":0
        })
    )]));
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
    let image = json!({"prompt":[{"type":"image","mimeType":"image/png","data":PNG}],"idempotencyKey":"image"});
    let queued = h.rpc("session/prompt", image.clone());
    let media = root.join("media");
    let missing = root.join("unmounted");
    fs::rename(&media, &missing).unwrap();
    h.end();
    let notice = h.until("sessionUpdate", "notice");
    assert!(notice["title"].as_str().unwrap().contains("queue paused"));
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
fn missing_saved_model_can_be_replaced_before_draining_the_queue() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("active");
    let _held = h.requests.recv_timeout(WAIT).unwrap();
    let queued = h.prompt("queued");
    let sid = h.sid.clone();
    drop(h);
    let mut h = Harness::launch_with_env(
        root.path(),
        &[(
            "AGENT_MODELS",
            r#"[{"id":"replacement","context_window":10000}]"#,
        )],
    );
    h.sid = sid;
    h.rpc("session/resume", json!({"cwd":root.path()}));
    assert_eq!(h.updates.last().unwrap()["state"], "idle");
    h.rpc(
        "session/set_config_option",
        json!({"configId":"model","type":"id","value":"replacement"}),
    );
    assert_eq!(h.end()["model"], "replacement");
    assert_eq!(h.prompt("queued"), queued);
}

#[test]
fn interrupted_batch_preserves_the_last_handoff_and_interleaved_records() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("start");
    h.respond(json!([call_with(
        "compact",
        json!({"command":"echo keep","compact_after":0})
    )]));
    let before = h.respond(json!([
        call("one", "echo first"),
        call("two", "sleep 30"),
        call("never", "touch unexpected")
    ]));
    h.until("toolCallId", "two");
    h.rpc("session/set_title", json!({"title":"kept title"}));
    let queued = h.prompt("next");
    // Snapshot the ledger mid-batch; close normally so the child is reaped.
    let path = dir
        .path()
        .join(format!("sessions/{}.jsonl", h.sid.as_str().unwrap()));
    let interrupted = fs::read(&path).unwrap();
    h.rpc("session/close", json!({}));
    fs::write(path, interrupted).unwrap();
    h.updates.clear();
    h.rpc("session/resume", json!({}));
    let after = h.end();
    assert!(h.updates.iter().any(|u| u["sessionUpdate"] == "notice"));
    assert!(h.updates.iter().any(|u| u["messageId"] == queued));
    assert!(!dir.path().join("unexpected").exists());
    assert_eq!(after["input"].as_array().unwrap().len(), 4);
    assert_eq!(after["input"][0], before["input"][0]);
    assert_eq!(after["input"][2]["content"][0]["text"], "next");
    assert_eq!(
        meter(&after["input"][3]),
        "[step=3 | last_ctx=8600/10000 (86%)]"
    );
    assert_eq!(h.prompt("next"), queued);
    assert_eq!(
        h.rpc("session/list", json!({}))["sessions"][0]["title"],
        "kept title"
    );
}

#[test]
fn fork_rewind_and_torn_line_recovery() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut h = Harness::new(root);
    let sid = h.sid.clone();
    h.rpc("session/set_title", json!({"title":"original"}));
    h.prompt("retain");
    h.respond(json!([call(
        "setup",
        r#"touch workspace "$AGENT_SCRATCH/keep"; printf '\377'"#
    )]));
    h.end();
    let removed = h.prompt("remove");
    let cursor = h.updates.last().unwrap()["cursorId"].clone();
    let before = h.end();
    h.sid = h.rpc("session/fork", json!({"cursorId":cursor,"cwd":root}))["sessionId"].clone();
    assert!(
        !root
            .join("scratch")
            .join(h.sid.as_str().unwrap())
            .join("keep")
            .exists()
    );
    h.prompt("branch");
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
    file.write_all(b"{\"type\":").unwrap();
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
    h.rpc("session/close", json!({}));
    h.updates.clear();
    h.rpc(
        "session/resume",
        json!({"cwd":root,"replayFrom":{"type":"start"}}),
    );
    assert!(!h.updates.iter().any(|u| u["messageId"] == removed));
    assert!(h.terminal_outputs()[0].starts_with("�\n[exit=0"));
    assert!(root.join("workspace").exists());
    assert_ne!(h.prompt("remove"), removed);
    let rewound = h.end();
    assert_same_prefix(&before, &rewound);
    assert!(meter(&rewound["input"][8]).contains("[step=6 | last_ctx=8600/10000 (86%)]"));
    let listed = h.rpc("session/list", json!({}));
    assert_eq!(listed["sessions"][0]["title"], "original");
}

#[test]
fn bash_exit_leaves_background_jobs_running_without_waiting_for_pipe_eof() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("background jobs");
    h.respond(json!([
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
        call_with(
            "check",
            json!({
                "command":"until test -f inherited && test -f redirected; do sleep 0.01; done",
                "timeout_sec":2
            })
        )
    ]));
    let input = h.end()["input"].clone();
    let first = input[5]["output"].as_str().unwrap();
    assert!(first.starts_with("started\n") && first.contains("[exit=0 |"));
    assert!(first.contains("; partial log: "));
    let redirected = input[6]["output"].as_str().unwrap();
    assert!(redirected.contains("; full output: ") && redirected.contains("[exit=42 |"));
    assert!(input[7]["output"].as_str().unwrap().contains("[exit=0 |"));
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
    h.respond(json!([
        call("a", "echo ready; sleep 30"),
        call("b", "echo ready; sleep 30"),
        timeout
    ]));
    h.until("toolCallId", "a");
    h.rpc("tool_call/cancel", json!({"toolCallId":"a"}));
    let tool = h.until("toolCallId", "b");
    h.rpc(
        "terminal/cancel",
        json!({"terminalId":tool["content"][0]["terminalId"]}),
    );
    let body = h.end();
    for i in [5, 6] {
        assert!(
            body["input"][i]["output"]
                .as_str()
                .unwrap()
                .contains("cancelled")
        );
    }
    let partial = body["input"][7]["output"].as_str().unwrap();
    assert!(partial.starts_with("started\n") && partial.contains("timed out after 0.25s"));
    assert!(partial.contains("cleaned") && partial.contains("; partial log: "));
    h.prompt("stop");
    h.respond(json!([
        call("long", "echo ready; sleep 30"),
        call("skip", "touch skipped")
    ]));
    h.until("toolCallId", "long");
    h.cancel();
    assert_eq!(h.until("state", "idle")["stopReason"], "cancelled");
    assert!(!dir.path().join("skipped").exists());
    h.prompt("stream");
    let _held = h.requests.recv_timeout(WAIT).unwrap();
    h.cancel();
    assert_eq!(h.until("state", "idle")["stopReason"], "cancelled");
}

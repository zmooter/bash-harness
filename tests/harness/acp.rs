use super::*;

#[test]
fn initialization_negotiates_before_validating_and_respects_phase() {
    let root = tempdir().unwrap();
    let mut h = Harness::spawn(root.path(), json!({}), &[]);
    assert_eq!(h.raw("session/list", json!({}))["error"]["code"], -32600);
    for params in [
        json!({"protocolVersion":65536}),
        json!({"protocolVersion":2}),
        json!({"protocolVersion":2,"info":{"name":4,"version":"1"}}),
    ] {
        assert_eq!(h.raw("initialize", params)["error"]["code"], -32602);
    }
    let downgraded = h.rpc("initialize", json!({"protocolVersion":3,"info":"future"}));
    assert_eq!(downgraded["protocolVersion"], 2);
    h.initialize(json!({"rewind":{}}));
    let mismatch = h.raw("initialize", json!({"protocolVersion":1}));
    assert_eq!(mismatch["error"]["code"], -32022);
    assert_eq!(
        mismatch["error"]["data"],
        json!({"requested":1,"supported":[2]})
    );
    h.rpc("session/list", json!({}));
    for version in [1, 2, 3] {
        assert_eq!(
            h.raw("initialize", json!({"protocolVersion":version}))["error"]["code"],
            -32600
        );
    }
}

#[test]
fn request_ids_are_safe_integers_or_opaque_strings() {
    let root = tempdir().unwrap();
    let mut h = Harness::launch(root.path(), json!({}));
    let max = (1_i64 << 53) - 1;
    for id in [
        Value::Null,
        json!(false),
        json!(0.5),
        json!(max + 1),
        json!(-max - 1),
        json!(i64::MIN),
    ] {
        let frame =
            json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{"cwd":root.path()}});
        writeln!(h.child.stdin.as_mut().unwrap(), "{frame}").unwrap();
        let reply = h.read();
        assert_eq!(reply.get("id"), Some(&Value::Null));
        assert_eq!(reply["error"]["code"], -32600);
    }
    for id in [
        json!(max),
        json!(-max),
        json!("9007199254740992"),
        json!("1"),
        json!(1),
    ] {
        let frame = json!({"jsonrpc":"2.0","id":id,"method":"session/list"});
        writeln!(h.child.stdin.as_mut().unwrap(), "{frame}").unwrap();
        let reply = h.read();
        assert_eq!(reply["id"], id);
        assert_eq!(reply["result"]["sessions"], json!([]));
    }
}

#[test]
fn list_filters_and_unknown_session_errors() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    for filter in [
        json!({"cwd":"."}),
        json!({"cursor":"unknown"}),
        json!({"cursor":""}),
    ] {
        assert_eq!(h.raw("session/list", filter)["error"]["code"], -32602);
    }
    assert_eq!(
        h.rpc("session/list", json!({"cwd":root.path(),"cursor":null}))["sessions"][0]["sessionId"],
        h.sid
    );
    for sid in [h.sid.clone(), json!("other"), json!("../other")] {
        h.sid = sid.clone();
        h.rpc("session/delete", json!({}));
        h.rpc("session/delete", json!({}));
        for method in [
            "session/resume",
            "session/fork",
            "session/set_title",
            "session/prompt",
        ] {
            let response = h.raw(method, json!({"title":"ok"}));
            assert_eq!(response["error"]["code"], -32002);
            assert_eq!(response["error"]["data"]["sessionId"], sid);
        }
    }
}

#[test]
fn active_sessions_keep_workers_and_submission_keys_independent() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    let source = h.sid.clone();
    let original = h.prompt("shared");
    h.end();
    h.prompt("later");
    let cursor = h.cursor();
    let (_open, _) = read_post(&h.provider);
    h.rpc("session/fork", json!({"cursorId":cursor}));
    assert_ne!(h.prompt("shared"), original);
    let branch = h.end();
    assert_eq!(branch["input"][4]["content"][0]["text"], "shared");
    h.rpc("session/close", json!({}));
    h.sid = source;
    assert_eq!(h.prompt("shared"), original);
    h.rpc("session/resume", json!({}));
    assert_eq!(h.updates.last().unwrap()["state"], "running");
    h.cancel();
    assert_eq!(h.until("state", "idle")["stopReason"], "cancelled");
}

#[test]
fn close_and_rewind_cancel_all_waiters_without_reinsertion() {
    for method in ["session/close", "session/rewind"] {
        let root = tempdir().unwrap();
        let mut h = Harness::new(root.path());
        h.prompt("first");
        let cursor = h.cursor();
        let (_open, _) = read_post(&h.provider);
        let pending = [h.submit("a"), h.submit("b"), h.submit("a")];
        h.rpc("session/list", json!({}));
        assert!(h.replies.is_empty());
        h.updates.clear();
        h.rpc(method, json!({"cursorId":cursor}));
        assert_eq!(h.updates[0]["stopReason"], "cancelled");
        if method == "session/rewind" {
            assert_eq!(h.updates[1]["sessionUpdate"], "session_rewound");
            assert_eq!(h.updates[1]["cursorId"], cursor);
        }
        for id in pending {
            assert_eq!(h.reply(id)["error"]["code"], -32800);
        }
        h.replay();
        assert_eq!(h.updates.last().unwrap()["state"], "idle");
        assert!(
            !h.updates
                .iter()
                .any(|u| u["content"][0]["text"] == "a" || u["content"][0]["text"] == "b")
        );
        h.prompt("a");
        h.end();
    }
}

#[test]
fn replay_during_tool_restores_live_prefix_and_cancellation_target() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("run");
    h.respond(&[
        call("dup", "echo ready; sleep 15"),
        call("dup", "echo next"),
    ]);
    let chunk = h.until("sessionUpdate", "terminal_output_chunk");
    let id = chunk["terminalId"].clone();
    h.updates.clear();
    h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
    let calls: Vec<_> = h
        .updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call_update")
        .collect();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0]["toolCallId"], calls[1]["toolCallId"]);
    assert_eq!(calls[0]["status"], "in_progress");
    assert_eq!(calls[0]["capabilities"]["cancel"], json!({}));
    assert_eq!(calls[1]["status"], "pending");
    assert!(
        h.updates
            .iter()
            .any(|u| u["terminalId"] == id && u["output"]["data"] == chunk["data"])
    );
    assert_eq!(h.updates.last().unwrap()["state"], "running");
    h.rpc("terminal/cancel", json!({"terminalId":id}));
    h.end();
    assert!(h.terminal_outputs()[1].starts_with("next"));
}

#[test]
fn session_teardown_stops_background_groups_after_bash_exits() {
    for method in ["session/close", "session/delete", "session/rewind"] {
        let root = tempdir().unwrap();
        let mut h = Harness::new(root.path());
        h.prompt("launch");
        let cursor = h.cursor();
        // Hold a file lock past Bash exit. No timing assumption about when
        // a surviving job might have managed to write a marker file.
        h.respond(&[call("job", r#"(exec 3>lock; flock 3; touch ready; exec sleep 10) >/dev/null 2>&1 & until test -e ready; do sleep 0.01; done"#)]);
        h.end();
        let lock = fs::File::open(root.path().join("lock")).unwrap();
        assert!(lock.try_lock().is_err());
        h.rpc(method, json!({"cursorId":cursor}));
        let start = Instant::now();
        while lock.try_lock().is_err() {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "group survived {method}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn fork_replays_original_terminal_directory_and_first_appearance_order() {
    let root = tempdir().unwrap();
    let other = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("order");
    let done = json!({"type":"response.completed","response":{"output":[
        call("a","pwd"),{"type":"message","content":[{"text":"after"}]}
    ]}});
    h.send_events(&format!("data: {done}\n\n"));
    h.end();
    let positions = |h: &Harness| {
        let tool = h
            .updates
            .iter()
            .position(|u| u["sessionUpdate"] == "tool_call_update")
            .unwrap();
        let message = h
            .updates
            .iter()
            .position(|u| u["sessionUpdate"] == "agent_message")
            .unwrap();
        assert!(tool < message);
        assert!(
            h.updates
                .iter()
                .any(|u| u["command"] == "pwd" && u["cwd"] == json!(root.path()))
        );
    };
    positions(&h);
    h.rpc("session/fork", json!({"cwd":other.path()}));
    h.replay();
    positions(&h);
}

#[test]
fn failed_result_write_finalizes_tool_and_terminal_before_error() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("error");
    h.respond(&[
        call("running", "until test -f finish; do sleep 0.01; done"),
        call("pending", "touch unexpected"),
    ]);
    let tool = h.until("status", "in_progress");
    let mut log = fs::OpenOptions::new()
        .append(true)
        .open(h.ledger_path(root.path()))
        .unwrap();
    log.write_all(b"interrupted").unwrap();
    fs::write(root.path().join("finish"), "").unwrap();
    let idle = h.until("state", "idle");
    assert_eq!(idle["stopReason"], "error");
    assert_eq!(idle["error"]["code"], -32603);
    assert!(
        h.updates
            .iter()
            .any(|u| u["toolCallId"] == tool["toolCallId"] && u["status"] == "failed")
    );
    assert!(h.updates.iter().any(
        |u| u["terminalId"] == tool["content"][0]["terminalId"] && u["exitStatus"].is_object()
    ));
    assert!(h.updates.iter().any(|u| u["status"] == "cancelled"));
    assert!(!root.path().join("unexpected").exists());
}

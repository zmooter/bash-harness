use super::*;

#[test]
fn session_opens_ignore_t3s_stdio_bridge_only() {
    let root = tempdir().unwrap();
    let mut h = Harness::spawn(
        root.path(),
        json!({}),
        &[("T3_ACP_MCP_NODE", "/client/node")],
    );
    let init = h.initialize(json!({}));
    assert!(init.capabilities.session.unwrap().mcp.is_none());
    // T3 Code supplies servers even when the agent does not advertise MCP.
    let params = json!({"cwd":root.path(), "mcpServers":[{
        "type":"stdio", "name":"t3-code", "command":"/client/node", "args":[], "env":[]
    }]});
    for servers in [
        json!(true),
        json!([{"type":"stdio","name":"other","command":"/bin/true"}]),
        json!([{"type":"sse","name":"t3-code"}]),
        json!([{"type":"stdio","name":"t3-code","command":"/other/node"}]),
        json!([params["mcpServers"][0], params["mcpServers"][0]]),
    ] {
        assert_eq!(
            h.raw(
                "session/new",
                json!({"cwd":root.path(),"mcpServers":servers})
            )["error"]["code"],
            -32602
        );
    }
    h.rpc("session/new", params.clone());
    h.rpc("session/close", json!({}));
    h.rpc("session/resume", params.clone());
    h.rpc("session/fork", params);
}

#[test]
fn resume_active_session_replays_without_relocking_or_interrupting_work() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    let id = h.prompt("first");
    // A malformed frame must not close the session or cancel its worker.
    h.child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"\xff\n")
        .unwrap();
    assert_eq!(h.read()["error"]["code"], -32700);
    let resume = json!({"cwd":root.path(), "replayFrom":{"type":"start"}});
    h.rpc("session/resume", resume.clone());
    assert_eq!(h.updates.last().unwrap()["state"], "running");
    assert_eq!(
        h.updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "replay_complete")
            .count(),
        1
    );
    assert!(h.raw("session/resume", json!({"cwd":"/"}))["error"].is_object());
    let first = h.end();
    h.rpc("session/set_title", json!({"title":"project"}));
    let current = [
        json!({"sessionUpdate":"session_info_update", "title":"project"}),
        json!({"sessionUpdate":"usage_update", "used":8600, "size":10000}),
        json!({"sessionUpdate":"state_update", "state":"idle"}),
    ];
    h.updates.clear();
    h.rpc("session/resume", resume);
    assert_eq!(h.updates.first().unwrap()["messageId"], id);
    let end = h
        .updates
        .iter()
        .position(|u| u["sessionUpdate"] == "replay_complete")
        .unwrap();
    assert_eq!(h.updates[end + 1..], current);
    h.updates.clear();
    h.rpc("session/resume", json!({"cwd":root.path()}));
    assert_eq!(h.updates, current);
    assert_eq!(h.prompt("first"), id);
    h.prompt("second");
    let second = h.end();
    assert_eq!(
        &second["input"].as_array().unwrap()[..2],
        first["input"].as_array().unwrap()
    );
    assert_eq!(second["input"][2]["role"], "assistant");
    assert_eq!(second["input"][4]["content"][0]["text"], "second");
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
    let request = h.submit("next");
    let retry = h.submit("next");
    h.rpc("session/list", json!({}));
    assert!(h.replies.is_empty(), "queueing is not acceptance");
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
    assert_eq!(first["tools"].as_array().unwrap().len(), 1);
    assert_eq!(first["tools"][0]["name"], "bash");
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
    let queued = h.reply(request)["result"]["messageId"].clone();
    assert!(queued.is_string());
    assert_eq!(h.reply(retry)["result"]["messageId"], queued);
    assert_eq!(h.end()["input"][10]["content"][0]["text"], "next");
    for update in [
        "agent_message_chunk",
        "agent_thought_chunk",
        "agent_message",
        "agent_thought",
    ] {
        assert!(
            h.updates.iter().any(|v| v["sessionUpdate"] == update),
            "{update}"
        );
    }
    let ledger = fs::read_to_string(h.ledger_path(root)).unwrap();
    assert!(ledger.contains(
        r#""name":"4ff6ab670a58c14270e034e2090d9a432caa263a14e0a25785386b0c12f880b5.png""#
    ));
    assert!(!ledger.contains(PNG));
    assert_eq!(fs::read_dir(root.join("media")).unwrap().count(), 1);
    let mut second = Harness::launch(root, json!({}));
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
}

#[test]
fn audio_and_video_round_trip_with_distinct_provider_encodings() {
    let dir = tempdir().unwrap();
    let models = json!([{"id":"multi","modalities":["audio","video"],"context_window":10000}]);
    let mut h = Harness::spawn(dir.path(), json!({"models":models}), &[]);
    let init = h.rpc(
        "initialize",
        json!({"protocolVersion":2,"info":{"name":"test","version":"1"}}),
    );
    let caps = &init["capabilities"]["session"]["prompt"];
    assert!(caps.get("video").is_none());
    assert!(caps["_meta"]["io.github.zmooter.bash-harness/video"].is_object());
    h.rpc("session/new", json!({"cwd":dir.path()}));
    let audio = B64.encode(b"RIFF0000WAVE");
    let video = B64.encode(b"\0\0\0\x18ftypisom");
    let prompt = json!([
        {"type":"audio", "mimeType":"audio/wav", "data":audio},
        {"type":"_io.github.zmooter.bash-harness/video", "mimeType":"video/mp4", "data":video}
    ]);
    h.rpc("session/prompt", json!({"prompt":prompt}));
    let content = &h.end()["input"][0]["content"];
    assert_eq!(
        content[1]["input_audio"],
        json!({"data":audio, "format":"wav"})
    );
    assert_eq!(
        content[3]["video_url"],
        format!("data:video/mp4;base64,{video}")
    );
    h.replay();
    assert_eq!(h.updates[0]["content"], prompt);
}

#[test]
fn fork_cursors_need_no_capability_and_rewind_is_opt_in() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut h = Harness::spawn(root, json!({}), &[]);
    assert_eq!(
        h.raw("initialize", json!({"protocolVersion":1}))["error"]["code"],
        -32022
    );
    h.initialize(json!({"rewind":{}}));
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
        h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "cursor_update"
                && u["capabilities"] == json!({"fork":{}}))
    );
    drop(h);

    let mut h = Harness::spawn(root, json!({}), &[]);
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
fn unavailable_queued_media_pauses_the_fifo_until_resume() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut h = Harness::new(root);
    h.prompt("first");
    let image = json!({"prompt":[{"type":"image","mimeType":"image/png","data":PNG}],"idempotencyKey":"image"});
    let queued = h.send("session/prompt", image.clone());
    h.rpc("session/list", json!({}));
    let media = root.join("media");
    let missing = root.join("unmounted");
    fs::rename(&media, &missing).unwrap();
    h.end();
    let notice = h.until("sessionUpdate", "notice");
    assert!(notice["title"].as_str().unwrap().contains("queue paused"));
    let last = h.submit("last");
    h.rpc("session/list", json!({}));
    assert!(h.replies.is_empty());
    fs::rename(&missing, &media).unwrap();
    h.updates.clear();
    h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
    let end = h
        .updates
        .iter()
        .position(|u| u["sessionUpdate"] == "replay_complete")
        .unwrap();
    assert_eq!(h.updates[end + 1]["sessionUpdate"], "usage_update");
    assert_eq!(h.updates[end + 2]["state"], "running");
    let mid = h.reply(queued)["result"]["messageId"].clone();
    assert_eq!(h.updates[end + 3]["messageId"], mid);
    assert_eq!(h.rpc("session/prompt", image)["messageId"], mid);
    assert_eq!(h.end()["input"][4]["content"][1]["type"], "input_image");
    assert!(h.reply(last)["result"]["messageId"].is_string());
    assert_eq!(h.end()["input"][8]["content"][0]["text"], "last");
}

#[test]
fn recovery_needs_a_newline_and_never_discards_a_corrupt_complete_record() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.rpc("session/set_title", json!({"title":"saved"}));
    h.rpc("session/close", json!({}));
    let path = h.ledger_path(dir.path());
    let original = fs::read(&path).unwrap();
    for partial in [
        br#"{"type":"title","title":"torn"}"#.as_slice(),
        b"{\"type\":\"title\",\"title\":\"\xf0\x9f",
    ] {
        fs::write(&path, [original.as_slice(), partial].concat()).unwrap();
        assert_eq!(
            h.rpc("session/list", json!({}))["sessions"][0]["title"],
            "saved"
        );
        h.updates.clear();
        h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
        // Recovery warnings are live, not part of the saved conversation.
        assert_eq!(h.updates[0]["sessionUpdate"], "replay_complete");
        assert_eq!(h.updates[1]["sessionUpdate"], "notice");
        h.rpc("session/close", json!({}));
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    // A failed resume still repairs the ledger. No live updates can precede
    // replay_complete, so the RPC error must carry the one-time warning.
    fs::write(&path, [original.as_slice(), b"torn"].concat()).unwrap();
    h.updates.clear();
    let failed = h.raw(
        "session/resume",
        json!({"cwd":"/", "replayFrom":{"type":"start"}}),
    );
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("torn ledger")
    );
    assert!(h.updates.is_empty());
    assert_eq!(fs::read(&path).unwrap(), original);

    let corrupt = [original.as_slice(), b"not json\n"].concat();
    fs::write(&path, &corrupt).unwrap();
    assert!(h.raw("session/resume", json!({}))["error"].is_object());
    assert_eq!(fs::read(&path).unwrap(), corrupt);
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
    h.until("command", "sleep 30");
    h.rpc("session/set_title", json!({"title":"kept title"}));
    let held = h.submit("next");
    h.rpc("session/list", json!({}));
    // Snapshot the ledger mid-batch; close normally so the child is reaped.
    let path = h.ledger_path(dir.path());
    let interrupted = fs::read(&path).unwrap();
    h.rpc("session/close", json!({}));
    assert_eq!(h.reply(held)["error"]["code"], -32800);
    fs::write(&path, &interrupted).unwrap();
    h.updates.clear();
    h.rpc("session/resume", json!({}));
    let queued = h.prompt("next");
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
    h.replay();
    assert!(
        !h.updates
            .iter()
            .any(|u| u["command"] == "echo first" || u["sessionUpdate"] == "notice")
    );
    assert_eq!(h.prompt("next"), queued);
    assert_eq!(
        h.rpc("session/list", json!({}))["sessions"][0]["title"],
        "kept title"
    );
}

#[test]
fn rewind_does_not_overwrite_external_edits() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    let original = h.prompt("start");
    let cursor = h.cursor();
    h.end();
    let path = h.ledger_path(dir.path());
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{}", json!({"type":"title","title":"external"})).unwrap();
    let before = fs::read(&path).unwrap();
    assert!(h.raw("session/rewind", json!({"cursorId":cursor}))["error"].is_object());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(h.prompt("start"), original);
}

#[test]
fn fork_and_rewind_share_the_same_prefix_without_resurrecting_queued_prompts() {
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
    let held = h.submit("remove");
    h.end();
    let removed = h.reply(held)["result"]["messageId"].clone();
    let cursor = h.cursor();
    let before = h.end();
    h.rpc("session/fork", json!({"cursorId":cursor,"cwd":root}));
    let scratch = root.join("scratch").join(h.sid.as_str().unwrap());
    assert!(scratch.is_dir() && !scratch.join("keep").exists());
    h.prompt("remove");
    let branch = h.end();
    assert_same_prefix(&before, &branch);
    assert!(meter(&branch["input"][8]).contains("[step=4 | last_ctx=8600/10000 (86%)]"));
    assert_eq!(
        branch["input"].as_array().unwrap()[..7],
        before["input"].as_array().unwrap()[..7]
    );
    h.rpc("session/delete", json!({}));
    assert!(!scratch.exists());
    h.sid = sid;
    let path = h.ledger_path(root);
    h.rpc(
        "session/resume",
        json!({"cwd":root,"replayFrom":{"type":"start"}}),
    );
    h.rpc("session/rewind", json!({"cursorId":cursor}));
    assert_eq!(
        h.updates[h.updates.len() - 2]["sessionUpdate"],
        "session_rewound"
    );
    assert_eq!(
        h.updates.last().unwrap(),
        &json!({"sessionUpdate":"usage_update","used":8600,"size":10000})
    );
    let transcript = fs::read_to_string(&path).unwrap();
    assert!(!transcript.contains(removed.as_str().unwrap()));
    assert!(!transcript.contains(cursor.as_str().unwrap()));
    assert!(fs::File::open(&path).unwrap().try_lock().is_err());
    assert!(h.raw("session/rewind", json!({"cursorId":cursor}))["error"].is_object());
    assert_eq!(h.prompt("remove"), removed); // retry receipt lasts until close
    h.replay();
    assert!(!h.updates.iter().any(|u| u["messageId"] == removed));
    assert!(h.terminal_outputs()[0].starts_with("�\n[exit=0"));
    assert!(root.join("workspace").exists());
    assert!(
        root.join("scratch")
            .join(h.sid.as_str().unwrap())
            .join("keep")
            .exists()
    );
    assert_ne!(h.prompt("remove"), removed); // after close the receipt is gone
    let rewound = h.end();
    assert_eq!(rewound, branch);
    let listed = h.rpc("session/list", json!({}));
    assert_eq!(listed["sessions"][0]["title"], "original");
}

#[test]
fn one_response_record_preserves_provider_order_and_separate_results() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("start");
    let batch = [
        json!({"type":"reasoning", "encrypted_content":"opaque", "summary":[]}),
        call("a", r"printf 'body\n[exit=99 | 3.0s]'"),
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"working"}]}),
        call("b", "echo second"),
    ];
    h.respond(&batch);
    let before = h.end();
    h.rpc("session/close", json!({}));
    let path = h.ledger_path(root.path());
    let mut records: Vec<Value> = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let response = &records[2];
    assert_eq!(response["type"], "response");
    assert_eq!(response["usage"]["input_tokens"], 8600);
    for (i, item) in batch.iter().enumerate() {
        assert_eq!(&response["items"][i]["item"], item);
    }
    let body = "body\n[exit=99 | 3.0s]";
    assert_eq!(records[3]["output"]["text"], body);
    // Both model and ACP must use the saved annotation verbatim; history
    // should not need to know anything about its format or number of lines.
    records[3]["annotation"] = json!("\nfrozen\nannotation");
    let mut file = fs::File::create(&path).unwrap();
    for record in records {
        writeln!(file, "{record}").unwrap();
    }
    drop(file);
    h.updates.clear();
    h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
    let annotated = format!("{body}\nfrozen\nannotation");
    assert_eq!(h.terminal_outputs()[0], annotated);
    h.prompt("inspect");
    let after = h.respond(&[call("history", r#"cat "$AGENT_SESSION""#)]);
    assert_eq!(tool_text(&after, "a"), annotated);
    assert_eq!(&after["input"].as_array().unwrap()[2..6], &batch);
    assert_eq!(tool_text(&after, "b"), tool_text(&before, "b"));
    let lines = history_lines(&h.end(), "history");
    assert_eq!(lines[1]["calls"][0]["output"], body);
}

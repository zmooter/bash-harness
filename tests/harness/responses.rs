use super::*;

#[test]
fn transient_http_errors_retry_only_the_current_request() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt_image();
    h.respond(&[call("write", "echo once >> runs")]);
    let body = h.http_error(429, "0", "rate limited");
    // Retries reuse the request body without reading the attachment again.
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
fn disconnect_retracts_partial_output_and_cancels_pending_calls_before_retry() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("start");
    let (connection, body) = read_post(&h.provider);
    drop(connection);
    let abandoned = json!({"type":"response.output_item.done", "output_index":2,
        "item":call("abandoned", "touch unexpected")});
    let mut events = String::new();
    for kind in [
        "output_text",
        "reasoning_text",
        "reasoning_summary_text",
        "refusal",
    ] {
        let delta = json!({"type":format!("response.{kind}.delta"),"delta":"part"});
        events.push_str(&format!("data: {delta}\n\n"));
    }
    let next =
        json!({"type":"response.reasoning_summary_text.delta","output_index":1,"delta":"more"});
    events.push_str(&format!("data: {next}\n\ndata: {abandoned}\n\n"));
    assert_eq!(h.send_events(&events), body);
    let item = json!({"type":"response.output_item.done", "output_index":0,
        "item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}});
    let done = json!({"type":"response.completed","response":{}});
    assert_eq!(
        h.send_events(&format!("data: {item}\n\ndata: {done}\n\n")),
        body
    );
    assert_eq!(h.until("state", "idle")["stopReason"], "end_turn");
    assert!(!root.path().join("unexpected").exists());
    let chunks: Vec<_> = h
        .updates
        .iter()
        .filter(|u| u["sessionUpdate"].as_str().unwrap().ends_with("_chunk"))
        .collect();
    assert_eq!(chunks.len(), 5);
    assert_eq!(chunks[1]["messageId"], chunks[4]["messageId"]);
    let mut clears = 0;
    for update in &h.updates {
        if update["content"] == json!([]) {
            assert!(
                chunks
                    .iter()
                    .any(|chunk| chunk["messageId"] == update["messageId"])
            );
            clears += 1;
        }
    }
    assert_eq!(clears, 2);
    let abandoned = h
        .updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call_update")
        .collect::<Vec<_>>();
    assert_eq!(abandoned.len(), 2);
    assert_eq!(abandoned[0]["toolCallId"], abandoned[1]["toolCallId"]);
    assert_eq!(abandoned[0]["status"], "pending");
    assert_eq!(abandoned[1]["status"], "cancelled");
    assert!(abandoned[1]["rawInput"].is_null());
    let final_message = h
        .updates
        .iter()
        .find(|u| u["sessionUpdate"] == "agent_message" && u["content"] != json!([]))
        .unwrap();
    assert_eq!(final_message["content"][0]["text"], "done");
    assert!(
        chunks
            .iter()
            .all(|c| c["messageId"] != final_message["messageId"])
    );
    h.replay();
    assert!(
        !h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "tool_call_update" || u["content"] == json!([]))
    );
}

#[test]
fn timeouts_before_headers_and_after_deltas_retry_with_a_fresh_deadline() {
    let root = tempdir().unwrap();
    let mut h = Harness::with_config(root.path(), json!({"request_timeout_sec":1}));
    h.prompt("start");
    let (_no_headers, body) = read_post(&h.provider);
    let retry = |h: &mut Harness| {
        let notice = h.until("sessionUpdate", "notice");
        assert!(
            notice["title"]
                .as_str()
                .unwrap()
                .contains("timed out; retrying")
        );
    };
    retry(&mut h);
    let (mut stalled, second) = read_post(&h.provider);
    assert_eq!(second, body);
    let delta = json!({"type":"response.output_text.delta","delta":"partial"});
    write!(stalled, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\n").unwrap();
    retry(&mut h);
    assert_eq!(h.end(), body);
}

#[test]
fn timeout_without_retries_reports_an_error_and_advances_the_queue() {
    let root = tempdir().unwrap();
    let mut h = Harness::with_config(
        root.path(),
        json!({"request_timeout_sec":1,"max_retries":0}),
    );
    h.prompt("first");
    let held = h.submit("queued");
    let (_stalled, _) = read_post(&h.provider);
    assert_eq!(
        h.until("sessionUpdate", "notice")["title"],
        "Responses request timed out"
    );
    assert_eq!(h.until("state", "idle")["stopReason"], "error");
    assert!(h.reply(held)["result"]["messageId"].is_string());
    assert_eq!(h.end()["input"][2]["content"][0]["text"], "queued");
}

#[test]
fn timeout_reading_an_http_error_preserves_the_status() {
    let root = tempdir().unwrap();
    let mut h = Harness::with_config(root.path(), json!({"request_timeout_sec":1}));
    h.prompt("start");
    let (mut stalled, _) = read_post(&h.provider);
    write!(
        stalled,
        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 100\r\n\r\n"
    )
    .unwrap();
    assert_eq!(
        h.until("sessionUpdate", "notice")["title"],
        "Responses HTTP 401 Unauthorized: timed out reading error body"
    );
    let idle = h.until("state", "idle");
    assert_eq!(idle["stopReason"], "error");
    assert_eq!(idle["error"]["code"], -32000);
    assert!(idle["error"]["message"].as_str().unwrap().contains("401"));
}

#[test]
fn retry_budget_and_provider_wait_are_bounded() {
    let root = tempdir().unwrap();
    let mut h = Harness::with_config(root.path(), json!({"max_retries":2}));
    h.prompt("temporary");
    for status in [408, 409] {
        h.http_error(status, "0", "temporary");
        let notice = h.until("sessionUpdate", "notice");
        assert!(
            notice["title"]
                .as_str()
                .unwrap()
                .contains("retrying in 1.0s")
        );
    }
    h.http_error(502, "0", "still unavailable");
    assert_eq!(
        h.until("sessionUpdate", "notice")["title"],
        "Responses HTTP 502 Bad Gateway: still unavailable"
    );
    assert_eq!(h.until("state", "idle")["stopReason"], "error");

    // Neither a permanent HTTP error nor excessive Retry-After should retry,
    // even with the full budget available again.
    for (status, delay) in [(401, "0"), (429, "61")] {
        h.prompt(&status.to_string());
        h.http_error(status, delay, "stop");
        let notice = h.until("sessionUpdate", "notice");
        assert!(notice["title"].as_str().unwrap().ends_with(": stop"));
        assert_eq!(h.until("state", "idle")["stopReason"], "error");
    }
}

#[test]
fn no_retry_on_protocol_errors() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    for event in [
        r#"{"type":"response.failed","response":{"error":{"message":"bad"}}}"#,
        "invalid json",
    ] {
        h.prompt(event);
        let delta = json!({"type":"response.output_text.delta","delta":"partial"});
        h.send_events(&format!("data: {delta}\n\ndata: {event}\n\n"));
        let chunk = h.until("sessionUpdate", "agent_message_chunk");
        let clear = h.until("sessionUpdate", "agent_message");
        assert_eq!(clear["messageId"], chunk["messageId"]);
        assert_eq!(clear["content"], json!([]));
        let notice = h.until("sessionUpdate", "notice");
        assert!(!notice["title"].as_str().unwrap().contains("retrying"));
        assert_eq!(h.until("state", "idle")["stopReason"], "error");
    }
}

#[test]
fn cancellation_interrupts_retry_after_and_drops_held_prompts() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("first");
    let held = h.submit("queued");
    h.http_error(429, "30", "busy");
    let notice = h.until("sessionUpdate", "notice");
    assert!(notice["title"].as_str().unwrap().contains("30.0s"));
    h.cancel();
    let later = h.submit("later");
    assert_eq!(h.until("state", "idle")["stopReason"], "cancelled");
    assert_eq!(h.reply(held)["error"]["code"], -32800);
    assert!(h.reply(later)["result"]["messageId"].is_string());
    assert_eq!(h.end()["input"][2]["content"][0]["text"], "later");
}

#[test]
fn adjacent_reasoning_streams_and_replays_as_one_thought_without_changing_model_input() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("think");
    let mut socket = open_stream(&h);
    let summary = |text: &str| json!({"type":"reasoning","summary":[{"text":text}]});
    let opaque = json!({"type":"reasoning","summary":[],"encrypted_content":"secret"});
    let output = [
        opaque.clone(),
        summary("first"),
        opaque.clone(),
        summary("second"),
        call("run", "true"),
        summary("third"),
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"note"}]}),
        summary("fourth"),
        json!({"type":"reasoning","summary":[],"content":[{"text":"fifth"}]}),
    ];
    // No event for item 0. Item 2 has no text but doesn't interrupt the thought.
    let delta = |index: usize, text: &str| json!({"type":"response.reasoning_summary_text.delta","output_index":index,"delta":text});
    for event in [
        delta(1, "fir"),
        delta(1, "st"),
        json!({"type":"response.output_item.done","output_index":2,"item":opaque}),
        delta(3, "sec"),
        delta(3, "ond"),
        delta(5, "third"),
        delta(7, "fourth"),
    ] {
        write!(socket, "data: {event}\n\n").unwrap();
    }
    let chunks: Vec<_> = (0..6)
        .map(|_| h.until("sessionUpdate", "agent_thought_chunk"))
        .collect();
    assert!(
        chunks[..4]
            .iter()
            .all(|u| u["messageId"] == chunks[0]["messageId"])
    );
    let preview: String = chunks[..4]
        .iter()
        .map(|u| u["content"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(preview, "first\n\nsecond");
    assert_ne!(chunks[0]["messageId"], chunks[4]["messageId"]);
    assert_ne!(chunks[4]["messageId"], chunks[5]["messageId"]);

    let complete = json!({"type":"response.completed","response":{"output":output}});
    write!(socket, "data: {complete}\n\n").unwrap();
    let next = h.end();
    assert_eq!(
        &next["input"].as_array().unwrap()[2..2 + output.len()],
        &output
    );
    let thoughts = |h: &Harness| {
        h.updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "agent_thought")
            .cloned()
            .collect::<Vec<_>>()
    };
    let live = thoughts(&h);
    assert_eq!(live.len(), 3);
    for (snapshot, (chunk, text)) in
        live.iter()
            .zip([(0, "first\n\nsecond"), (4, "third"), (5, "fourth\n\nfifth")])
    {
        assert_eq!(snapshot["messageId"], chunks[chunk]["messageId"]);
        assert_eq!(snapshot["content"], json!([{"type":"text","text":text}]));
    }
    h.replay();
    assert_eq!(thoughts(&h), live);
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
    let chunk = h.until("sessionUpdate", "agent_thought_chunk");
    let snapshot = h.until("sessionUpdate", "agent_thought");
    assert_eq!(chunk["messageId"], snapshot["messageId"]);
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
fn empty_incomplete_response_preserves_usage_without_inventing_a_step() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("start");
    let event = json!({"type":"response.incomplete","response":{"output":[],"usage":{"input_tokens":3600}}});
    h.send_events(&format!("data: {event}\n\n"));
    assert_eq!(h.until("state", "idle")["stopReason"], "max_tokens");
    h.replay();
    assert!(
        h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "usage_update" && u["used"] == 3600)
    );
    h.prompt("continue");
    let body = h.end();
    assert_eq!(
        meter(&body["input"][3]),
        "[step=2 | last_ctx=3600/10000 (36%)]"
    );
}

fn open_stream(h: &Harness) -> TcpStream {
    let (mut socket, _) = read_post(&h.provider);
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    socket
}

#[test]
fn pending_tool_streams_raw_arguments_but_waits_for_the_complete_response() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("start");
    let mut socket = open_stream(&h);
    let item = call("pending", "echo once >> runs");
    let mut start = item.clone();
    start["arguments"] = json!("");
    let added = json!({"type":"response.output_item.added", "output_index":1,"item":start});
    let partial = r#"{"command":"echo once"#;
    let delta =
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":partial});
    write!(socket, "data: {added}\n\ndata: {delta}\n\n").unwrap();
    assert_eq!(
        h.until("sessionUpdate", "tool_call_update")["status"],
        "pending"
    );
    let preview = h.until("sessionUpdate", "tool_call_update");
    assert_eq!(preview["rawInput"], partial);
    let done = json!({"type":"response.function_call_arguments.done","output_index":1,"arguments":item["arguments"]});
    write!(socket, "data: {done}\n\n").unwrap();
    let ready = h.until("sessionUpdate", "tool_call_update");
    assert_eq!(ready["status"], "pending");
    assert_eq!(ready["rawInput"]["command"], "echo once >> runs");
    assert!(
        !h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "terminal_update")
    );
    assert!(!root.path().join("runs").exists());
    let item_done = json!({"type":"response.output_item.done", "output_index":1,"item":item});
    let complete = json!({"type":"response.completed","response":{"output":[{"type":"reasoning","summary":[]},item]}});
    write!(socket, "data: {item_done}\n\ndata: {complete}\n\n").unwrap();
    assert_eq!(
        h.until("sessionUpdate", "tool_call_update")["status"],
        "in_progress"
    );
    assert_eq!(
        h.until("sessionUpdate", "tool_call_update")["status"],
        "completed"
    );
    h.end();
    assert_eq!(
        fs::read_to_string(root.path().join("runs")).unwrap(),
        "once\n"
    );
}

#[test]
fn cancelling_a_stream_clears_messages_and_pending_tools() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("start");
    let mut socket = open_stream(&h);
    let delta = json!({"type":"response.output_text.delta","delta":"partial"});
    let added = json!({"type":"response.output_item.added", "output_index":1,"item":call("abandoned", "touch bad")});
    write!(socket, "data: {delta}\n\ndata: {added}\n\n").unwrap();
    let chunk = h.until("sessionUpdate", "agent_message_chunk");
    assert_eq!(
        h.until("sessionUpdate", "tool_call_update")["status"],
        "pending"
    );
    h.cancel();
    let clear = h.until("sessionUpdate", "agent_message");
    assert_eq!(clear["messageId"], chunk["messageId"]);
    assert_eq!(clear["content"], json!([]));
    assert_eq!(
        h.until("sessionUpdate", "tool_call_update")["status"],
        "cancelled"
    );
    assert_eq!(h.until("state", "idle")["stopReason"], "cancelled");
    assert!(!root.path().join("bad").exists());
}

#[test]
fn read_timeout_resets_on_heartbeats_but_fires_on_a_stalled_stream() {
    let root = tempdir().unwrap();
    let mut h = Harness::with_config(root.path(), json!({"read_timeout_sec":1,"max_retries":0}));
    h.prompt("think");
    let mut socket = open_stream(&h);
    for _ in 0..4 {
        thread::sleep(Duration::from_millis(350));
        write!(socket, ": heartbeat\n\n").unwrap();
    }
    let delta = json!({"type":"response.reasoning_summary_text.delta", "delta":"thinking"});
    write!(socket, "data: {delta}\n\n").unwrap();
    let chunk = h.until("sessionUpdate", "agent_thought_chunk");
    let clear = h.until("sessionUpdate", "agent_thought");
    assert_eq!(clear["messageId"], chunk["messageId"]);
    assert_eq!(clear["content"], json!([]));
    assert_eq!(
        h.until("sessionUpdate", "notice")["title"],
        "Responses request timed out"
    );
    assert_eq!(h.until("state", "idle")["stopReason"], "error");
}

#[test]
fn heartbeats_cannot_extend_the_absolute_deadline() {
    let root = tempdir().unwrap();
    let mut h = Harness::with_config(
        root.path(),
        json!({"request_timeout_sec":1,"read_timeout_sec":0,"max_retries":0}),
    );
    h.prompt("think");
    let mut socket = open_stream(&h);
    thread::sleep(Duration::from_millis(600));
    write!(socket, ": heartbeat\n\n").unwrap();
    let start = Instant::now();
    assert_eq!(
        h.until("sessionUpdate", "notice")["title"],
        "Responses request timed out"
    );
    assert!(start.elapsed() < Duration::from_millis(900));
    assert_eq!(h.until("state", "idle")["stopReason"], "error");
}

#[test]
fn interrupted_and_overlapping_replays_do_not_reset_the_stream() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("first");
    h.end();
    h.prompt_image();
    let mut stream = open_stream(&h);
    let delta = json!({"type":"response.output_text.delta","delta":"partial"});
    writeln!(stream, "data: {delta}\n").unwrap();
    let mid = h.until("sessionUpdate", "agent_message_chunk")["messageId"].clone();
    let replay = json!({"replayFrom":{"type":"start"}});
    let media = dir.path().join("media");
    let missing = dir.path().join("missing");
    fs::rename(&media, &missing).unwrap();
    h.updates.clear();
    assert!(h.raw("session/resume", replay.clone())["error"].is_object());
    assert_eq!(h.updates[0]["sessionUpdate"], "user_message");
    assert!(
        !h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "replay_complete")
    );
    fs::rename(missing, media).unwrap();
    h.updates.clear();
    let first = h.send("session/resume", replay.clone());
    let second = h.send("session/resume", replay);
    for id in [first, second] {
        assert!(h.reply(id)["result"].is_object());
        let end = h.updates.len();
        assert_eq!(h.updates[end - 4]["messageId"], mid);
        assert_eq!(h.updates[end - 4]["content"][0]["text"], "partial");
        assert_eq!(h.updates[end - 3]["sessionUpdate"], "replay_complete");
        assert_eq!(h.updates[end - 1]["state"], "running");
        assert_eq!(
            h.updates
                .iter()
                .filter(|u| u["sessionUpdate"] == "replay_complete")
                .count(),
            1
        );
        h.updates.clear();
    }
    let done = json!({"type":"response.completed","response":{"output":[{"type":"message","content":[{"text":"final"}]}]}});
    writeln!(stream, "data: {done}\n").unwrap();
    let final_message = h.until("sessionUpdate", "agent_message");
    assert_eq!(final_message["messageId"], mid);
    assert_eq!(final_message["content"][0]["text"], "final");
    assert_eq!(h.until("state", "idle")["stopReason"], "end_turn");
}

#[test]
fn active_replay_preserves_interleaved_previews_until_cancel() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("stream");
    let mut socket = open_stream(&h);
    // Deliberately different from output-index order. The message and thought
    // even share an index: neither a replay nor a retraction may merge them.
    for event in [
        json!({"type":"response.output_text.delta","output_index":2,"delta":"hel"}),
        json!({"type":"response.output_item.added","output_index":0,"item":{
            "type":"function_call","name":"bash","call_id":"x","arguments":""}}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":2,"delta":"plan"}),
        json!({"type":"response.output_text.delta","output_index":2,"delta":"lo"}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"command\":"}),
    ] {
        writeln!(socket, "data: {event}\n").unwrap();
    }
    let message = h.until("sessionUpdate", "agent_message_chunk")["messageId"].clone();
    let tool = h.until("status", "pending")["toolCallId"].clone();
    let thought = h.until("sessionUpdate", "agent_thought_chunk")["messageId"].clone();
    let partial = h.until("status", "pending");
    assert_eq!(partial["rawInput"], r#"{"command":"#);
    let replay = |h: &mut Harness, expected: &Value| {
        h.updates.clear();
        h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
        let i = h
            .updates
            .iter()
            .position(|u| u["sessionUpdate"] == "replay_complete")
            .unwrap();
        assert_eq!(h.updates[i - 3]["messageId"], message);
        assert_eq!(h.updates[i - 3]["content"][0]["text"], "hello");
        assert_eq!(&h.updates[i - 2], expected);
        assert_eq!(h.updates[i - 1]["messageId"], thought);
        assert_eq!(h.updates[i - 1]["content"][0]["text"], "plan");
    };
    replay(&mut h, &partial);
    let done = json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":r#"{"command":"touch bad"}"#});
    writeln!(socket, "data: {done}\n").unwrap();
    let complete = h.until("status", "pending");
    assert_eq!(complete["toolCallId"], tool);
    assert_eq!(complete["rawInput"]["command"], "touch bad");
    replay(&mut h, &complete);
    h.updates.clear();
    h.cancel();
    assert_eq!(h.until("state", "idle")["stopReason"], "cancelled");
    for mid in [message, thought] {
        assert!(
            h.updates
                .iter()
                .any(|u| u["messageId"] == mid && u["content"] == json!([]))
        );
    }
    assert!(
        h.updates
            .iter()
            .any(|u| u["toolCallId"] == tool && u["status"] == "cancelled")
    );
    assert!(!dir.path().join("bad").exists());
}

use super::*;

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
fn retry_budget_is_configurable_but_provider_wait_is_bounded() {
    let root = tempdir().unwrap();
    let mut h = Harness::launch(root.path(), &[("AGENT_MAX_RETRIES", "3")]);
    h.rpc("session/new", json!({"cwd":root.path()}));
    h.prompt("custom");
    for _ in 0..3 {
        h.http_error(503, "0", "busy");
    }
    h.end();
    h.prompt("too long");
    h.http_error(429, "61", "wait");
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
fn no_retry_after_visible_output_or_protocol_errors() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    for event in [
        r#"{"type":"response.output_text.delta","delta":"part"}"#,
        r#"{"type":"response.reasoning_text.delta","delta":"part"}"#,
        r#"{"type":"response.reasoning_summary_text.delta","delta":"part"}"#,
        r#"{"type":"response.refusal.delta","delta":"part"}"#,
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

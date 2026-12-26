use super::*;

#[test]
fn invalid_configuration_fails_at_startup() {
    let root = tempdir().unwrap();
    for (name, value, expected) in [
        ("AGENT_MAX_RETRIES", "-1", "nonnegative"),
        ("AGENT_READ_TIMEOUT_SEC", "-1", "AGENT_READ_TIMEOUT_SEC"),
        (
            "AGENT_READ_TIMEOUT_SEC",
            "18446744073709551615",
            "too large",
        ),
        ("AGENT_REQUEST_TIMEOUT_SEC", "0", "must be positive"),
        (
            "AGENT_REQUEST_TIMEOUT_SEC",
            "invalid",
            "AGENT_REQUEST_TIMEOUT_SEC",
        ),
        (
            "AGENT_MODELS",
            r#"[{"id":"limited","context_window":10000,"efforts":["low"],"default_effort":"high"}]"#,
            "default_effort",
        ),
    ] {
        let output = Harness::command(root.path())
            .env(name, value)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(expected), "{error}");
    }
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
    let first = h.rpc(method, set("model", "first"));
    assert_eq!(first["configOptions"][1]["currentValue"], "high");
    h.rpc(method, set("model", "second"));
    let selected = h.rpc(method, set("effort", "none"))["configOptions"].clone();
    assert_eq!(selected[0]["options"], new["configOptions"][0]["options"]);
    assert_eq!(
        selected[1]["options"],
        second["configOptions"][1]["options"]
    );
    h.updates.clear();
    h.prompt("start");
    let cursor = h.cursor();
    // Clients cache the offered choices across sessions, including for delegates.
    assert!(
        !h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "config_option_update")
    );
    assert_eq!(
        h.rpc(method, set("model", "second"))["configOptions"],
        selected
    );
    assert_eq!(
        h.raw(method, set("effort", "high"))["error"]["code"],
        -32602
    );
    let body = h.end();
    assert_eq!(body["reasoning"]["effort"], "none");
    assert!(body.get("max_output_tokens").is_none());
    let instructions = body["instructions"].as_str().unwrap();
    assert!(instructions.starts_with("You are running as second in bash-harness on "));
    assert_eq!(
        h.raw(method, set("model", "first"))["error"]["code"],
        -32602
    );
    h.rpc("session/close", json!({}));
    let resumed = h.rpc("session/resume", json!({"cwd":root.path()}));
    assert_eq!(resumed["configOptions"], selected);
    let branch = h.rpc("session/fork", json!({}));
    assert_eq!(branch["configOptions"], selected);
    h.prompt("follow-up");
    let later = h.cursor();
    assert_same_prefix(&body, &h.end());
    h.rpc("session/rewind", json!({"cursorId":later}));
    assert_eq!(
        h.raw(method, set("model", "first"))["error"]["code"],
        -32602
    );
    h.rpc("session/fork", json!({"cursorId":cursor}));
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
            .starts_with("You are running as first in bash-harness on ")
    );
}

#[test]
fn unavailable_settings_pause_the_queue_until_restored() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt_image();
    let _held = read_post(&h.provider);
    let queued = h.prompt("queued");
    let sid = h.sid.clone();
    drop(h);

    // Each restart must leave the *same* queued prompt untouched.
    for model in [
        json!({"id":"replacement", "context_window":10000}),
        json!({"id":"vision", "context_window":10000, "efforts":["high"], "modalities":["image"]}),
        json!({"id":"vision", "context_window":10000}),
        json!({"id":"vision", "context_window":5000, "modalities":["image"]}),
    ] {
        let mut h = Harness::launch(
            root.path(),
            &[("AGENT_MODELS", &json!([model]).to_string())],
        );
        let resumed = h.rpc(
            "session/resume",
            json!({"sessionId":sid, "replayFrom":{"type":"start"}}),
        );
        assert_eq!(h.updates.last().unwrap()["state"], "idle");
        let options = &resumed["configOptions"];
        assert_eq!(options[0]["options"][0]["value"], model["id"]);
        for (index, saved) in [(0, "vision"), (1, "low")] {
            let option = &options[index];
            assert_eq!(option["currentValue"], saved);
            let offered = option["options"].as_array().unwrap();
            assert!(offered.iter().any(|o| o["value"] == saved));
        }
    }
    let mut h = Harness::launch(root.path(), &[]);
    h.sid = sid;
    h.rpc("session/resume", json!({}));
    let request = h.end();
    assert_eq!(request["reasoning"]["effort"], "low");
    assert_eq!(request["input"][2]["content"][0]["text"], "queued");
    assert_eq!(h.prompt("queued"), queued);
}

#[test]
fn rewind_to_start_restores_guidance_and_keeps_session_preferences() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("AGENTS.md"), "original rules").unwrap();
    let mut h = Harness::new(root);
    h.prompt("start");
    let cursor = h.cursor();
    let initial = h.end();
    fs::write(root.join("AGENTS.md"), "changed rules").unwrap();
    h.rpc("session/set_title", json!({"title":"keep this"}));
    h.prompt("discard this too");
    h.end();
    h.rpc("session/rewind", json!({"cursorId":cursor}));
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

use super::*;

#[test]
fn config_path_and_state_defaults() {
    let root = tempdir().unwrap();
    let home = root.path();
    let default = home.join(".config/bash-harness/config.json");
    let xdg = home.join("xdg");
    let custom = xdg.join("bash-harness/config.json");
    let config = json!({"models":[{"id":"first","context_window":10000}]}).to_string();
    let mut cmd = Harness::command(home);
    cmd.current_dir(home).stdin(Stdio::null());
    fs::write(home.join("config.json"), &config).unwrap();
    let output = cmd.output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains(default.to_str().unwrap()));
    fs::create_dir_all(default.parent().unwrap()).unwrap();
    fs::write(&default, &config).unwrap();
    assert!(cmd.status().unwrap().success());
    assert!(home.join(".local/state/bash-harness/sessions").is_dir());

    fs::write(&default, "invalid").unwrap();
    fs::create_dir_all(custom.parent().unwrap()).unwrap();
    fs::write(&custom, &config).unwrap();
    cmd.env("XDG_CONFIG_HOME", &xdg);
    assert!(cmd.status().unwrap().success());
    cmd.env("AGENT_CONFIG", &default);
    let output = cmd.output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains(default.to_str().unwrap()));
    cmd.env("AGENT_CONFIG", "config.json");
    assert!(!cmd.output().unwrap().status.success());
}

#[test]
fn invalid_configuration_fails_at_startup() {
    let root = tempdir().unwrap();
    let path = root.path().join("invalid.json");
    let mut cmd = Harness::command(root.path());
    cmd.env("AGENT_CONFIG", &path);
    for (name, value, expected) in [
        ("max_retries", json!(-1), "max_retries"),
        ("read_timeout_sec", json!(u64::MAX), "read_timeout_sec"),
        ("request_timeout_sec", json!(0), "must be positive"),
        ("project_instructions", json!(1), "project_instructions"),
        ("state_dir", json!("relative"), "state_dir"),
        ("base_url", json!("file:///test"), "base_url"),
        ("max_retrys", json!(0), "max_retrys"),
        ("models", json!([]), "models"),
        (
            "models",
            json!([{"id":"typo","context_window":10000,"effort":"low"}]),
            "`effort`",
        ),
        (
            "models",
            json!([{"id":"limited","context_window":false}]),
            "models[0].context_window",
        ),
        (
            "models",
            json!([{"id":"limited","context_window":10000,"efforts":["low"],"default_effort":"high"}]),
            "default_effort",
        ),
    ] {
        let mut settings = json!({"models":[{"id":"test","context_window":10000}]});
        settings[name] = value;
        fs::write(&path, settings.to_string()).unwrap();
        let output = cmd.output().unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains(path.to_str().unwrap()) && error.contains(expected),
            "{error}"
        );
    }
    for invalid in [
        "{}",
        r#"{"models":[{"id":"test","context_window":10000}]} {}"#,
    ] {
        fs::write(&path, invalid).unwrap();
        assert!(!cmd.output().unwrap().status.success());
    }
}

const SET_OPTION: &str = "session/set_config_option";

fn option(id: &str, value: &str) -> Value {
    json!({"type":"id","configId":id,"value":value})
}

#[test]
fn model_selection_uses_catalog_defaults_and_switches_only_between_turns() {
    let root = tempdir().unwrap();
    let models = json!([
        {"id":"first","context_window":20000,"default_effort":"medium","max_output_tokens":8192,"modalities":["image"]},
        {"id":"second","context_window":10000,"efforts":["none","high"],"default_effort":"high"}
    ]);
    let mut h = Harness::launch(root.path(), json!({"models":models}));
    let guidance = root.path().join("AGENTS.md");
    fs::write(&guidance, "original guidance").unwrap();
    let new = h.rpc("session/new", json!({"cwd":root.path()}));
    let _: v2::NewSessionResponse = serde_json::from_value(new.clone()).unwrap();
    let effort = &new["configOptions"][1];
    assert_eq!(effort["currentValue"], "medium");
    assert_eq!(effort["options"][0]["value"], "low");
    assert!(h.raw("session/prompt", json!({"prompt":[]}))["error"].is_object());
    let second = h.rpc(SET_OPTION, option("model", "second"));
    let effort = &second["configOptions"][1];
    assert_eq!(effort["currentValue"], "high");
    assert_eq!(effort["options"].as_array().unwrap().len(), 2);
    assert_eq!(
        h.raw(SET_OPTION, option("effort", "medium"))["error"]["code"],
        -32602
    );
    let first = h.rpc(SET_OPTION, option("model", "first"));
    assert_eq!(first["configOptions"][1]["currentValue"], "high");
    h.rpc(SET_OPTION, option("model", "second"));
    let selected = h.rpc(SET_OPTION, option("effort", "none"));
    let options = &selected["configOptions"];
    assert_eq!(options[0]["options"], new["configOptions"][0]["options"]);
    assert_eq!(options[1]["options"], effort["options"]);
    h.updates.clear();
    h.prompt("start");
    // Clients cache the offered choices across sessions, including for delegates.
    assert!(
        !h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "config_option_update")
    );
    assert_eq!(h.rpc(SET_OPTION, option("model", "second")), selected);
    let next_selection = h.rpc(SET_OPTION, option("model", "first"));
    assert_eq!(next_selection["configOptions"][0]["currentValue"], "first");
    assert!(
        h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "config_option_update"
                && u["configOptions"] == next_selection["configOptions"])
    );
    let thought = json!({"type":"reasoning","id":"rs_1","encrypted_content":"opaque","summary":[{"text":"plan"}]});
    let progress = json!({
        "type":"message", "id":"msg_1", "status":"completed", "role":"assistant", "phase":"commentary",
        "content":[{"type":"output_text", "text":"Checking", "annotations":[]}]
    });
    let mut tool = call("test", "echo output");
    tool["id"] = json!("fc_1");
    tool["status"] = json!("completed");
    let body = h.respond(&[thought.clone(), progress.clone(), tool.clone()]);
    assert_eq!(body["reasoning"]["effort"], "none");
    assert!(body.get("max_output_tokens").is_none());
    // Switches before the first prompt never emit a switch notice.
    assert_eq!(body["input"].as_array().unwrap().len(), 2);
    let instructions = body["instructions"].as_str().unwrap();
    assert!(
        instructions.starts_with("You are running as second (effort: none) in bash-harness on ")
    );
    assert!(!instructions.contains("AGENT_MEDIA"));
    let batch = h.end();
    assert_eq!(batch["model"], "second");
    assert_eq!(batch["reasoning"]["effort"], "none");
    assert_eq!(
        &batch["input"].as_array().unwrap()[2..5],
        &[thought, progress, tool]
    );
    fs::write(guidance, "changed guidance").unwrap();
    let selected = h.rpc(SET_OPTION, option("model", "first"));
    let cleared = json!({"sessionUpdate":"usage_update","used":null,"size":20000});
    assert!(h.updates.contains(&cleared));
    h.rpc("session/close", json!({}));
    h.updates.clear();
    let resumed = h.rpc("session/resume", json!({"replayFrom":{"type":"start"}}));
    assert_eq!(resumed, selected);
    assert!(
        h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "agent_thought" && u["content"][0]["text"] == "plan")
    );
    assert!(h.updates.contains(&cleared));
    h.prompt("follow-up");
    let fresh = h.end();
    assert_eq!(fresh["model"], "first");
    assert_eq!(fresh["reasoning"]["effort"], "medium");
    assert_eq!(fresh["max_output_tokens"], 8192);
    let instructions = fresh["instructions"].as_str().unwrap();
    assert!(
        instructions.starts_with("You are running as first (effort: medium) in bash-harness on ")
    );
    assert!(instructions.contains(
        r#"- "$AGENT_MEDIA": Copy media files here to inspect them (supported: image)."#
    ));
    let input = fresh["input"].as_array().unwrap();
    assert_eq!(&input[..2], body["input"].as_array().unwrap());
    // Pre-switch response items drop reasoning and rebuild as fresh inputs without output IDs/status.
    assert_eq!(
        input[2],
        json!({"type":"message", "role":"assistant", "phase":"commentary", "content":"Checking"})
    );
    assert_eq!(input[3], call("test", "echo output"));
    assert_eq!(&input[4..6], &batch["input"].as_array().unwrap()[5..]);
    assert_eq!(
        input[6],
        json!({"type":"message", "role":"assistant", "content":"done"})
    );
    assert!(meter(&input[8]).contains("Model or reasoning effort changed"));
    assert_eq!(input[9]["content"][0]["text"], "follow-up");
    assert_eq!(
        meter(input.last().unwrap()),
        "[step=4 | last_ctx=0/20000 (0%)]"
    );
    assert!(
        h.updates
            .contains(&json!({"sessionUpdate":"usage_update","used":8600,"size":20000}))
    );
}

#[test]
fn effort_switch_replays_visible_text_and_stringifies_structured_call_arguments() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("first");
    let mut tool = call("inspect", "echo ok");
    tool["arguments"] = json!({"command":"echo ok"});
    h.respond(&[tool]);
    h.respond(&[
        json!({"type":"reasoning", "id":"rs_1", "summary":[], "encrypted_content":"private"}),
        json!({"type":"message", "role":"assistant", "id":"msg_1", "content":[
            {"type":"output_text", "text":"Checked."},
            {"type":"refusal", "refusal":"Cannot continue."}
        ]}),
    ]);
    assert_eq!(h.until("state", "idle")["stopReason"], "refusal");
    h.rpc(SET_OPTION, option("effort", "high"));
    h.prompt("next");
    let next = h.end();
    assert_eq!(next["input"][2], call("inspect", "echo ok"));
    assert!(tool_text(&next, "inspect").starts_with("ok\n"));
    assert_eq!(
        next["input"][5],
        json!({
            "type":"message", "role":"assistant", "content":"Checked.\nCannot continue."
        })
    );
}

#[test]
fn effort_switch_boundary_survives_branching_and_switching_back() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    let old = json!({"type":"reasoning","encrypted_content":"old","summary":[]});
    let new = json!({"type":"reasoning","encrypted_content":"new","summary":[]});
    h.prompt("first");
    h.respond(&[old.clone(), call("first", "true")]);
    let initial = h.end();
    h.prompt("second");
    let cursor = h.cursor();
    assert_eq!(h.end()["input"][2], old);
    h.rpc(SET_OPTION, option("effort", "high"));
    h.prompt("third");
    let changed = h.respond_with_usage(&[new.clone(), call("third", "true")], Value::Null);
    assert_eq!(initial["tools"], changed["tools"]);
    assert_eq!(initial["prompt_cache_key"], changed["prompt_cache_key"]);
    assert_ne!(initial["instructions"], changed["instructions"]);
    assert!(
        changed["instructions"]
            .as_str()
            .unwrap()
            .starts_with("You are running as vision (effort: high) in bash-harness on ")
    );
    assert_eq!(changed["reasoning"]["effort"], "high");
    let changed_input = changed["input"].as_array().unwrap();
    assert!(!changed_input.contains(&old));
    assert_eq!(
        changed_input
            .iter()
            .filter(|item| item["content"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("Model or reasoning effort changed")))
            .count(),
        1
    );
    let next = h.end();
    let input = next["input"].as_array().unwrap();
    assert!(input.contains(&new));
    assert_eq!(
        meter(input.last().unwrap()),
        "[step=7 | last_ctx=0/10000 (0%)]"
    );
    // No-op writes and a fork through the end preserve compatible reasoning.
    h.rpc(SET_OPTION, option("effort", "high"));
    h.rpc("session/fork", json!({}));
    h.replay();
    h.prompt("fourth");
    let fourth = h.end();
    let input = fourth["input"].as_array().unwrap();
    assert!(!input.contains(&old) && input.contains(&new));
    assert_eq!(
        meter(input.last().unwrap()),
        "[step=9 | last_ctx=8600/10000 (86%)]"
    );

    // Both kinds of cut retain the current selection even before its record.
    let sid = h.sid.clone();
    let fork = h.rpc("session/fork", json!({"cursorId":cursor}));
    assert_eq!(fork["configOptions"][1]["currentValue"], "high");
    h.prompt("branch");
    let branch = h.end();
    assert!(!branch["input"].as_array().unwrap().contains(&old));
    assert_eq!(
        meter(branch["input"].as_array().unwrap().last().unwrap()),
        "[step=4 | last_ctx=0/10000 (0%)]"
    );
    h.sid = sid;
    h.rpc("session/resume", json!({}));
    h.rpc("session/rewind", json!({"cursorId":cursor}));
    h.prompt("branch");
    assert_eq!(h.end(), branch);
    h.rpc(SET_OPTION, option("effort", "low"));
    h.prompt("back");
    let back = h.end();
    let back_input = back["input"].as_array().unwrap();
    assert!(!back_input.contains(&old));
    assert_eq!(
        back_input
            .iter()
            .filter(|item| item["content"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("Model or reasoning effort changed")))
            .count(),
        1
    );
}

#[test]
fn switching_substitutes_placeholders_for_saved_prompt_and_tool_media_only() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    let image = json!({"type":"image","mimeType":"image/png","data":PNG});
    let prompt = json!([{"type":"text","text":"before"}, image, {"type":"text","text":"after"}]);
    h.rpc("session/prompt", json!({"prompt":prompt}));
    h.respond(&[call(
        "image",
        r#"cp media/*.png "$AGENT_MEDIA/out.png"; echo result"#,
    )]);
    let original = h.end();
    let original = original["input"].as_array().unwrap();
    assert_eq!(original[0]["content"][2]["type"], "input_image");
    assert_eq!(original[3]["output"][2]["type"], "input_image");

    h.rpc(SET_OPTION, option("model", "text"));
    h.replay();
    assert_eq!(h.updates[0]["content"], prompt);
    assert!(h.terminal_outputs()[0].contains("out.png | image/png"));
    assert!(!h.terminal_outputs()[0].contains("media omitted"));
    // Filtering saved inputs does not relax validation of new submissions.
    assert!(h.raw("session/prompt", json!({"prompt":[image]}))["error"].is_object());
    let media = dir.path().join("media");
    let hidden = dir.path().join("unmounted");
    fs::rename(&media, &hidden).unwrap();
    h.prompt("text only");
    let text = h.end();
    assert_eq!(text["model"], "text");
    assert_eq!(
        text["input"][0]["content"],
        json!([
            {"type":"input_text","text":"before"},
            {"type":"input_text","text":omitted(&original[0]["content"][1])},
            {"type":"input_text","text":"after"}
        ])
    );
    let output = &original[3]["output"];
    assert_eq!(
        tool_text(&text, "image"),
        format!(
            "{}\n{}",
            output[0]["text"].as_str().unwrap(),
            omitted(&output[1])
        )
    );
    fs::rename(&hidden, &media).unwrap();
    h.rpc(SET_OPTION, option("model", "vision"));
    h.prompt("see again");
    assert_eq!(
        &h.end()["input"].as_array().unwrap()[..original.len()],
        original
    );
}

#[test]
fn unavailable_settings_pause_the_queue_until_restored() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt_image();
    let _held = read_post(&h.provider);
    h.submit("queued");
    let sid = h.sid.clone();
    drop(h);

    // Each restart must leave the *same* queued prompt untouched.
    for model in [
        json!({"id":"replacement", "context_window":10000}),
        json!({"id":"vision", "context_window":10000, "efforts":["high"], "modalities":["image"]}),
        json!({"id":"vision", "context_window":10000}),
        json!({"id":"vision", "context_window":5000, "modalities":["image"]}),
    ] {
        let mut h = Harness::launch(root.path(), json!({"models":[model]}));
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
    let mut h = Harness::launch(root.path(), json!({}));
    h.sid = sid;
    h.rpc("session/resume", json!({}));
    let request = h.end();
    assert_eq!(request["reasoning"]["effort"], "low");
    assert_eq!(request["input"][2]["content"][0]["text"], "queued");
    let mid = h
        .updates
        .iter()
        .find(|u| u["sessionUpdate"] == "user_message")
        .unwrap()["messageId"]
        .clone();
    assert_eq!(h.prompt("queued"), mid);
}

#[test]
fn switching_resumes_a_paused_queue_and_preserves_a_media_only_prompt() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("first");
    let _held = read_post(&h.provider);
    h.submit("queued");
    h.send(
        "session/prompt",
        json!({"prompt":[{"type":"image","mimeType":"image/png","data":PNG}]}),
    );
    let sid = h.sid.clone();
    drop(h);

    let models = json!([
        {"id":"text","context_window":10000},
        {"id":"replacement","context_window":10000,"modalities":["image"]}
    ]);
    let mut h = Harness::launch(dir.path(), json!({"models":models}));
    h.sid = sid;
    h.rpc("session/resume", json!({}));
    assert_eq!(h.updates.last().unwrap()["state"], "idle");
    h.rpc(SET_OPTION, option("model", "text"));
    assert!(
        h.updates
            .iter()
            .any(|u| u["content"][0]["text"] == "queued")
    );
    let body = h.end();
    assert_eq!(body["model"], "text");
    assert!(meter(&body["input"][2]).contains("Model or reasoning effort changed"));
    assert_eq!(body["input"][3]["content"][0]["text"], "queued");
    let text = h.end();
    let input = text["input"].as_array().unwrap();
    assert_eq!(input.len(), 9);
    assert_eq!(meter(&input[8]), "[step=4 | last_ctx=8600/10000 (86%)]");
    assert!(
        h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "user_message" && u["content"][0]["data"] == PNG)
    );
    h.rpc(SET_OPTION, option("model", "replacement"));
    h.prompt("restore");
    let restored = h.end();
    // Second switch moves the single boundary notice after step 4, so the
    // media-only prompt (step 4) shifts back to index 6 before the notice.
    let content = &restored["input"][6]["content"];
    assert_eq!(content[1]["type"], "input_image");
    assert_eq!(input[7]["role"], "user");
    assert_eq!(
        input[7]["content"],
        json!([{"type":"input_text","text":omitted(&content[0])}])
    );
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
    h.rpc(SET_OPTION, option("model", "text"));
    h.rpc(SET_OPTION, option("effort", "none"));
    h.rpc("session/rewind", json!({"cursorId":cursor}));
    h.rpc(
        "session/prompt",
        json!({"prompt":[{"type":"text","text":"start"}],"idempotencyKey":"revised"}),
    );
    let next = h.end();
    assert_eq!(next["input"], initial["input"]);
    assert_ne!(initial["instructions"], next["instructions"]);
    assert_eq!(next["model"], "text");
    assert_eq!(next["reasoning"]["effort"], "none");
    let records = fs::read_to_string(h.ledger_path(root)).unwrap();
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
    let text_only = json!([{"id":"vision","context_window":12000}]);
    let mut h = Harness::launch(root.path(), json!({"models":text_only}));
    h.sid = sid.clone();
    h.rpc("session/resume", json!({}));
    h.prompt("first");
    let first = h.end();
    let instructions = first["instructions"].as_str().unwrap();
    assert!(!instructions.contains("AGENT_MEDIA"));
    drop(h);

    let expanded = json!([{"id":"vision","context_window":24000,"modalities":["image"],"max_output_tokens":1234}]);
    let mut h = Harness::launch(root.path(), json!({"models":expanded}));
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

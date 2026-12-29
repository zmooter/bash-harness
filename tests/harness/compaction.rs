use super::*;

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
    assert!(!result.contains("[step="));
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
    let changed = h.respond(&[call("inspect", r#"cat "$AGENT_SESSION""#)]);
    assert_eq!(
        meter(changed["input"].as_array().unwrap().last().unwrap()),
        "[step=5 | last_ctx=8600/10000 (86%)]"
    );
    // Unlike the meter, history only reports each response's own measurement.
    let history = history_lines(&h.end(), "inspect");
    assert_eq!(history.len(), 5);
    assert!(history[0].get("input_tokens").is_none());
    assert_eq!(history[1]["input_tokens"], 8000);
    assert!(history[2].get("input_tokens").is_none());
    assert_eq!(history[3]["input_tokens"], 8600);
    assert!(history[4].get("input_tokens").is_none());
}

#[test]
fn compaction_can_keep_a_whole_batch_or_just_the_prompt_in_the_same_turn() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("Investigate");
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

    h.replay();
    assert_eq!(h.updates[0]["content"][0]["text"], "Investigate");
    h.prompt("continue");
    let resumed = h.end();
    assert_eq!(
        &resumed["input"].as_array().unwrap()[..7],
        last["input"].as_array().unwrap()
    );
    assert!(meter(&resumed["input"][10]).contains("[step=7 | last_ctx=8600/10000 (86%)]"));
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
fn compaction_after_a_switch_estimates_only_the_retained_model_input() {
    let dir = tempdir().unwrap();
    let models = json!([
        {"id":"large","context_window":20000},
        {"id":"small","context_window":4000}
    ]);
    let mut h = Harness::launch(dir.path(), json!({"models":models}));
    h.rpc("session/new", json!({"cwd":dir.path()}));
    h.prompt("keep");
    h.respond(&[
        json!({"type":"reasoning","summary":[{"text":"x".repeat(16_000)}]}),
        call("keep", "true"),
    ]);
    h.end();
    h.rpc(
        "session/set_config_option",
        json!({"configId":"model","type":"id","value":"small"}),
    );
    h.prompt("cut");
    // The new window must apply, even before it has a measurement.
    h.respond_with_usage(&[compact("large", "printf '%016000d' 0", 0)], Value::Null);
    // Neither the 8,600-token measurement before step 3 nor step 2's
    // reasoning summary belongs in the new model's retained prefix.
    let retry = h.respond_with_usage(&[compact("small", "echo summary", 2)], Value::Null);
    assert!(tool_text(&retry, "large").contains("too large"));
    let result = h.end();
    assert_eq!(
        result["input"][5]["content"][0]["text"],
        "Handoff from step 6:\nsummary\n"
    );
    assert_eq!(
        meter(&result["input"][6]),
        "[step=6 | last_ctx=0/4000 (0%)]"
    );
}

#[test]
fn compaction_counts_only_media_the_selected_model_receives() {
    let dir = tempdir().unwrap();
    let models = json!([
        {"id":"multi","context_window":10000,"modalities":["image","audio"]},
        {"id":"audio","context_window":4000,"modalities":["audio"]}
    ]);
    let mut h = Harness::launch(dir.path(), json!({"models":models}));
    h.rpc("session/new", json!({"cwd":dir.path()}));
    h.rpc(
        "session/prompt",
        json!({"prompt":[
            {"type":"image","mimeType":"image/png","data":PNG},
            {"type":"audio","mimeType":"audio/wav","data":B64.encode(b"RIFF0000WAVE")}
        ]}),
    );
    h.respond(&[call(
        "mixed",
        r#"cp media/*.png "$AGENT_MEDIA/a.png"; cp media/*.wav "$AGENT_MEDIA/b.wav""#,
    )]);
    let original = h.end();
    h.rpc(
        "session/set_config_option",
        json!({"configId":"model","type":"id","value":"audio"}),
    );
    h.prompt("cut");
    // One attachment (2,048 tokens) fits, two do not. A long handoff
    // would fit only if the supported audio were also dropped.
    let first = h.respond_with_usage(&[compact("long", "printf '%08000d' 0", 1)], Value::Null);
    let prompt = &original["input"][0]["content"];
    assert_eq!(
        first["input"][0]["content"],
        json!([
            {"type":"input_text","text":omitted(&prompt[0])}, prompt[2], prompt[3]
        ])
    );
    let output = &original["input"][3]["output"];
    assert_eq!(
        first["input"][3]["output"],
        json!([
            output[0], {"type":"input_text","text":omitted(&output[1])}, output[3], output[4]
        ])
    );
    let retry = h.respond_with_usage(&[compact("short", "echo summary", 1)], Value::Null);
    assert!(tool_text(&retry, "long").contains("too large"));
    let result = h.end();
    assert_eq!(result["input"][0], first["input"][0]);
    assert_eq!(
        result["input"][2]["content"][0]["text"],
        "Handoff from step 6:\nsummary\n"
    );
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
    let cursor = h.cursor();
    fs::write(dir.path().join("sample.png"), B64.decode(PNG).unwrap()).unwrap();
    let prefix = h.respond(&[compact(
        "fail",
        r#"cp sample.png "$AGENT_MEDIA"; printf 'private\0\xff'; printf diagnostic >&2; exit 1"#,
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
    assert_eq!(fs::read_dir(dir.path().join("media")).unwrap().count(), 0);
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
    let fresh = h.respond_with_usage(&[call("next", "echo ok")], json!({"input_tokens":1234}));
    assert_eq!(
        meter(&fresh["input"][1]),
        "[step=4 | last_ctx=8600/10000 (86%)]"
    );
    assert_eq!(
        meter(&h.end()["input"][4]),
        "[step=5 | last_ctx=1234/10000 (12%)]"
    );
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
    // Handoffs use the same projection as prompts and tool results.
    let model = |id| json!({"configId":"model","type":"id","value":id});
    h.rpc("session/set_config_option", model("text"));
    h.prompt("text only");
    let text = h.end();
    assert_eq!(
        text["input"][0]["content"],
        json!([
            fresh["input"][0]["content"][0],
            {"type":"input_text","text":omitted(&fresh["input"][0]["content"][1])}
        ])
    );
    h.rpc("session/set_config_option", model("vision"));
    h.prompt("another");
    let resumed = h.end();
    assert_eq!(resumed["input"][0], fresh["input"][0]);
}

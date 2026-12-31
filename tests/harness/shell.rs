use super::*;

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
            .position(|u| u["status"] == "in_progress" && u["rawInput"]["max_inline_bytes"] == 0)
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
    h.replay();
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
    h.replay();
    assert_eq!(h.terminal_outputs(), [text]);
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
        ln -s good.png "$AGENT_MEDIA/link.png"
        mkfifo "$AGENT_MEDIA/pipe.png"
        truncate -s 20971521 "$AGENT_MEDIA/large.png"
        find "$AGENT_SCRATCH" -mindepth 1 -delete
        echo "$AGENT_MEDIA" > drop-path
        printf '\211PNG\r\n\032\nbroken' > "$AGENT_MEDIA/corrupt.png"
    "#,
    )]);
    let after = h.end();
    let output = &after["input"][3]["output"];
    let diagnostics = output[0]["text"].as_str().unwrap();
    assert!(diagnostics.contains("Media error (corrupt.png)"));
    assert!(diagnostics.contains("Media error (large.png): reduce file to 20971520 bytes"));
    assert!(diagnostics.contains("Media error (link.png)"));
    assert!(diagnostics.contains("Media error (pipe.png)"));
    assert_eq!(output[2], first["input"][0]["content"][1]);
    assert!(!after.to_string().contains(&broken));
    let path = fs::read_to_string(root.join("drop-path")).unwrap();
    assert!(!Path::new(path.trim_end()).exists());
    assert_eq!(fs::read_dir(root.join("media")).unwrap().count(), 1);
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
    let tool = h.until("status", "in_progress");
    h.rpc("tool_call/cancel", json!({"toolCallId":tool["toolCallId"]}));
    let tool = h.until("status", "in_progress");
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
    h.until("status", "in_progress");
    h.cancel();
    assert_eq!(h.until("state", "idle")["stopReason"], "cancelled");
    assert!(!dir.path().join("skipped").exists());
    h.prompt("stream");
    let _held = read_post(&h.provider);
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
fn invalid_bash_arguments_never_run_and_leave_the_batch_usable() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("check arguments");
    let limit = 32 * 1024 * 1024;
    let first = h.respond(&[
        call_with("timeout", json!({"command":"touch bad", "timeout_sec":0})),
        call_with(
            "limit",
            json!({"command":"touch bad", "max_inline_bytes":-1}),
        ),
        call_with(
            "over",
            json!({"command":"touch bad", "max_inline_bytes":limit + 1}),
        ),
        call_with("cut", json!({"command":"touch bad", "compact_after":null})),
        call_with(
            "both",
            json!({"command":"touch bad", "compact_after":0, "timeout_sec":"1"}),
        ),
        call_with(
            "valid",
            json!({"command":"printf ok", "max_inline_bytes":limit}),
        ),
    ]);
    let schema = &first["tools"][0]["parameters"]["properties"]["max_inline_bytes"];
    assert_eq!(schema["maximum"], limit);
    let request = h.end();
    assert!(
        tool_text(&request, "over").contains(&format!("max_inline_bytes must be at most {limit}"))
    );
    assert!(!root.path().join("bad").exists());
    for id in ["timeout", "limit"] {
        assert!(tool_text(&request, id).starts_with("bash error:"));
    }
    for id in ["cut", "both"] {
        assert!(tool_text(&request, id).starts_with("Compaction aborted:"));
    }
    assert!(tool_text(&request, "valid").starts_with("ok\n"));
    let raw = h
        .updates
        .iter()
        .find(|u| u["rawInput"]["compact_after"] == 0 && u["rawInput"]["timeout_sec"].is_string())
        .unwrap();
    assert_eq!(raw["rawInput"]["timeout_sec"], "1");
}

#[test]
fn live_output_is_bounded_and_replaced_by_the_same_snapshot_as_replay() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("follow output");
    // Hold the command open until the client has actually seen its preview.
    h.respond(&[
        call_with("watch", json!({
            "command":"printf prefix; until test -f go; do sleep 0.01; done; printf '%01000000d' 1; printf END >&2; sleep 0.25",
            "max_inline_bytes":64,"timeout_sec":5
        })),
        call_with("hidden", json!({"command":"echo hidden; sleep 0.2", "max_inline_bytes":0})),
        compact("reject", "echo secret; sleep 0.2; exit 1", 0),
    ]);
    let first = h.until("sessionUpdate", "terminal_output_chunk");
    assert_eq!(
        B64.decode(first["data"].as_str().unwrap()).unwrap(),
        b"prefix"
    );
    fs::write(root.path().join("go"), "").unwrap();
    let body = h.end();
    let live = h
        .updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "terminal_output_chunk");
    let mut prefix = vec![];
    for chunk in live {
        assert_eq!(chunk["terminalId"], first["terminalId"]);
        prefix.extend(B64.decode(chunk["data"].as_str().unwrap()).unwrap());
    }
    assert!(prefix.len() <= 64);
    assert!(prefix.starts_with(b"prefix"));
    let text = tool_text(&body, "watch");
    assert!(text.contains("showed 64 of 1000009 bytes"));
    assert!(text.contains("END\n[exit=0"));
    let snapshots = h.terminal_outputs();
    assert_eq!(snapshots[0], text);
    assert!(!snapshots[1].contains("hidden"));
    assert!(!snapshots[2].contains("secret"));
    h.replay();
    assert_eq!(h.terminal_outputs(), snapshots);
    assert!(
        !h.updates
            .iter()
            .any(|u| u["sessionUpdate"] == "terminal_output_chunk")
    );
}

#[test]
fn large_live_previews_arrive_in_batches_and_cancel_cleanly() {
    let root = tempdir().unwrap();
    let mut h = Harness::new(root.path());
    h.prompt("cancel output");
    h.respond(&[call_with(
        "watch",
        json!({
            "command":"printf '%065536d' 1; sleep 30", "max_inline_bytes":65536
        }),
    )]);
    let mut preview = vec![];
    while preview.len() < 65536 {
        let chunk = h.until("sessionUpdate", "terminal_output_chunk");
        let bytes = B64.decode(chunk["data"].as_str().unwrap()).unwrap();
        assert!((1..=32768).contains(&bytes.len()));
        preview.extend(bytes);
    }
    h.cancel();
    assert_eq!(h.until("state", "idle")["stopReason"], "cancelled");
    let snapshots = h.terminal_outputs();
    assert!(snapshots[0].as_bytes().starts_with(&preview));
    assert!(snapshots[0].contains("Command cancelled"));
    h.replay();
    assert_eq!(h.terminal_outputs(), snapshots);
}

#[test]
fn finished_tool_call_updates_report_structured_raw_output_and_exit_code() {
    let dir = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("raw output");
    h.respond(&[
        call("ok", "echo ok"),
        call("fail", "echo nope; exit 2"),
        call_with("timeout", json!({"command":"sleep 5", "timeout_sec":0.1})),
        call_with(
            "aborted",
            json!({"command":"printf '%016d' 0", "compact_after":0, "max_inline_bytes":4}),
        ),
    ]);
    let body = h.end();
    let check = |h: &Harness| {
        let finished = |command: &str| {
            let id = &h
                .updates
                .iter()
                .find(|u| u["rawInput"]["command"] == command)
                .unwrap()["toolCallId"];
            h.updates
                .iter()
                .rev()
                .find(|u| {
                    u["sessionUpdate"] == "tool_call_update"
                        && &u["toolCallId"] == id
                        && u["rawOutput"].is_object()
                })
                .unwrap()
        };
        let ok = finished("echo ok");
        assert_eq!(ok["status"], "completed");
        assert_eq!(ok["rawOutput"]["output"], tool_text(&body, "ok"));
        assert_eq!(ok["rawOutput"]["exitCode"], 0);

        let fail = finished("echo nope; exit 2");
        assert_eq!(fail["status"], "failed");
        assert_eq!(fail["rawOutput"]["output"], tool_text(&body, "fail"));
        assert_eq!(fail["rawOutput"]["exitCode"], 2);

        let timed_out = finished("sleep 5");
        assert_eq!(timed_out["status"], "failed");
        assert_eq!(
            timed_out["rawOutput"]["output"],
            tool_text(&body, "timeout")
        );
        assert!(timed_out["rawOutput"].get("exitCode").is_none());

        let aborted = finished("printf '%016d' 0");
        assert_eq!(aborted["status"], "failed");
        assert_eq!(aborted["rawOutput"]["output"], tool_text(&body, "aborted"));
        assert_eq!(aborted["rawOutput"]["exitCode"], 0);
    };
    check(&h);
    h.replay();
    check(&h);
}

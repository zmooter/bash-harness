use super::*;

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
}

#[test]
fn history_is_rebuilt_for_rewind_resume_and_fork() {
    let dir = tempdir().unwrap();
    let other = tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    h.prompt("first");
    h.end();
    h.prompt("discard");
    let cursor = h.cursor();
    let inspect = call("inspect", r#"cat "$AGENT_SESSION""#);
    h.respond(std::slice::from_ref(&inspect));
    assert_eq!(history_lines(&h.end(), "inspect")[2]["text"], "discard");
    h.rpc("session/rewind", json!({"cursorId":cursor}));
    h.prompt("replace");
    let cursor = h.cursor();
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

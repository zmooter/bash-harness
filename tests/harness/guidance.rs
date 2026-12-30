use super::*;
use std::os::unix::fs::symlink;

#[test]
fn resume_and_fork_reuse_the_recorded_prefix_not_the_current_template() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut h = Harness::new(root);
    h.prompt("first");
    let first = h.end();
    let sid = h.sid.clone();
    let path = h.ledger_path(root);
    drop(h);

    let mut records: Vec<Value> = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_same_prefix(&first, &records[0]);
    assert_eq!(records[1]["footer"], meter(&first["input"][1]));

    // Simulate a ledger written by a build with different model-facing text.
    records[0]["instructions"] = json!("Original instructions.\n");
    records[0]["tools"][0]["description"] = json!("Original tool description.");
    records[1]["footer"] = json!("Original footer.");
    let mut file = fs::File::create(&path).unwrap();
    for record in &records {
        writeln!(file, "{record}").unwrap();
    }
    drop(file);

    let mut h = Harness::launch(root, json!({}));
    h.sid = sid.clone();
    h.rpc("session/resume", json!({}));
    h.prompt("resume");
    let resumed = h.end();
    assert_same_prefix(&records[0], &resumed);
    let history = resumed["input"].as_array().unwrap();
    assert_eq!(meter(&history[1]), "Original footer.");
    h.rpc("session/fork", json!({}));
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
    let cwd = home.join("work");
    fs::create_dir_all(global.parent().unwrap()).unwrap();
    fs::create_dir_all(cwd.join("child")).unwrap();
    fs::write(&global, "personal defaults").unwrap();
    fs::write(home.join("AGENTS.md"), "parent rules").unwrap();
    fs::write(cwd.join("rules.md"), "local rules").unwrap();
    symlink("rules.md", cwd.join("AGENTS.md")).unwrap();
    fs::write(cwd.join("child/AGENTS.md"), "child rules").unwrap();

    let mut h = Harness::launch(home, json!({}));
    h.rpc("session/new", json!({"cwd":cwd}));
    fs::remove_file(global).unwrap();
    fs::write(cwd.join("AGENTS.md"), "changed rules").unwrap();
    h.prompt("first");
    let first = h.end();
    let content = &first["input"][0]["content"];
    assert_eq!(content.as_array().unwrap().len(), 2);
    assert_eq!(content[0]["type"], "input_text");
    assert_eq!(content[1], json!({"type":"input_text", "text":"first"}));
    let guidance = content[0]["text"].as_str().unwrap();
    let (_, project) = guidance.split_once("personal defaults").unwrap();
    assert!(project.contains("local rules"));
    for text in ["parent rules", "child rules", "changed rules"] {
        assert!(!guidance.contains(text));
    }
    assert!(guidance.contains(cwd.join("AGENTS.md").to_str().unwrap()));
    let instructions = first["instructions"].as_str().unwrap();
    assert!(!instructions.contains("local rules") && !instructions.contains("personal defaults"));

    let original = json!([{"type":"text", "text":"first"}]);
    assert_eq!(h.updates[1]["content"], original);
    h.replay();
    assert_eq!(h.updates[0]["content"], original);
    h.prompt("second");
    let resumed = h.end();
    assert_eq!(resumed["input"][0], first["input"][0]);
    assert_eq!(
        resumed["input"][4]["content"],
        json!([{"type":"input_text", "text":"second"}])
    );

    h.rpc("session/fork", json!({"cwd":home}));
    h.prompt("compact");
    let fork = h.respond(&[compact("retain", "echo findings", 1)]);
    assert_eq!(fork["input"][0], first["input"][0]);
    let retained = h.respond(&[compact("reset", "echo summary", 0)]);
    assert_eq!(retained["input"][0], first["input"][0]);
    let reset = h.end();
    assert_same_prefix(&first, &reset);
    let input = reset["input"].to_string();
    assert!(!input.contains("local rules") && !input.contains("personal defaults"));
    h.rpc("session/new", json!({"cwd":cwd}));
    h.prompt("new session");
    let updated = h.end();
    let guidance = updated["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(guidance.contains("changed rules"));
    assert!(!guidance.contains("personal defaults"));

    // A missing local file must not cause fallback to a parent.
    fs::create_dir(home.join(".git")).unwrap();
    fs::remove_file(cwd.join("AGENTS.md")).unwrap();
    h.rpc("session/new", json!({"cwd":cwd}));
    h.prompt("no local guidance");
    let body = h.end();
    assert_eq!(
        body["input"][0]["content"],
        json!([{"type":"input_text", "text":"no local guidance"}])
    );
}

#[test]
fn disabling_project_guidance_still_loads_global_xdg_rules() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    fs::write(home.join("AGENTS.md"), "workspace rules").unwrap();
    let config = home.join("config");
    fs::create_dir_all(config.join("bash-harness")).unwrap();
    fs::write(config.join("bash-harness/AGENTS.md"), "global rules").unwrap();
    let mut h = Harness::spawn(
        home,
        json!({"project_instructions":false}),
        &[("XDG_CONFIG_HOME", config.to_str().unwrap())],
    );
    h.initialize(json!({}));
    h.rpc("session/new", json!({"cwd":home}));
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
    h.respond_with_usage(&[compact("keep", "printf '%03000d' 0", 1)], Value::Null);
    let body = h.respond(&[compact("reset", "printf '%03000d' 0", 0)]);
    let output = tool_text(&body, "keep");
    assert!(output.contains("too large") && !output.contains("0000000000"));
    assert_eq!(
        fs::read(spill_path(output, "full output")).unwrap(),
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
    fs::create_dir(&cwd).unwrap();
    let path = cwd.join("AGENTS.md");
    let global = root.join(".config/bash-harness/AGENTS.md");
    fs::create_dir_all(global.parent().unwrap()).unwrap();
    fs::write(global, "global rules").unwrap();
    let mut h = Harness::launch(root, json!({}));
    // The 64 KiB budget is shared with global guidance.
    for bytes in [vec![0xff], vec![b'x'; 64 * 1024]] {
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
    symlink("../outside", path).unwrap();
    assert!(h.raw("session/new", json!({"cwd":cwd}))["error"].is_object());
    assert_eq!(h.rpc("session/list", json!({}))["sessions"], json!([]));
}

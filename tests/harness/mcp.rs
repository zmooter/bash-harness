use super::*;

#[test]
fn mcp_stdio_is_lazy_reused_and_scoped_to_the_open_session() {
    let root = tempdir().unwrap();
    let mut h = Harness::launch(root.path(), &[]);
    let script = r#"
        echo $$ >> starts
        count=0
        while IFS= read -r line; do
            [[ $line =~ \"id\":([0-9]+) ]] || continue
            id=${BASH_REMATCH[1]}
            case "$line" in
              *'"initialize"'*) result='{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"demo","version":"1"},"instructions":"PRIVATE_GUIDANCE"}' ;;
              *'"tools/list"'*) result='{"tools":[{"name":"count","inputSchema":{"type":"object"}}]}' ;;
              *'"tools/call"'*)
                ((count++))
                case "$line" in
                  *'"fail":true'*) result='{"content":[{"type":"text","text":"failure"}],"structuredContent":{"code":42},"isError":true}' ;;
                  *'"plain":true'*) result='{"content":[{"type":"text","text":"plain"}],"structuredContent":null}' ;;
                  *) result=$(printf '{"content":[{"type":"text","text":"%s-%d"}],"structuredContent":{"count":%d}}' "$PREFIX" "$count" "$count") ;;
                esac ;;
              *) exit 2 ;;
            esac
            printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
        done
    "#;
    let options = json!({"cwd":root.path(),"mcpServers":[{
        "type":"stdio","name":"demo","command":"/bin/bash","args":["-c",script],
        "env":[{"name":"PREFIX","value":"seen"}]
    }]});
    h.rpc("session/new", options);
    h.prompt("discover");
    let body = h.respond(&[call("list", "mcp list; echo $AGENT_MCP_SOCKET > socket")]);
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(body["tools"][0]["name"], "bash");
    assert!(body["instructions"].as_str().unwrap().contains("mcp list"));
    assert!(!body.to_string().contains("PREFIX"));
    let list = h.end();
    assert!(tool_text(&list, "list").contains(r#"["demo"]"#));
    assert!(!root.path().join("starts").exists());
    let socket = fs::read_to_string(root.path().join("socket")).unwrap();
    h.prompt("use");
    h.respond(&[
        call("tools", "mcp tools demo && mcp describe demo count"),
        call("first", "mcp call demo count"),
        call("second", "echo '{}' | mcp call --full demo count -"),
        call("plain", r#"mcp call demo count '{"plain":true}'"#),
        call("error", r#"mcp call demo count '{"fail":true}'"#),
        call(
            "full-error",
            r#"mcp call --full demo count '{"fail":true}'"#,
        ),
    ]);
    let body = h.end();
    assert!(body.to_string().contains("inputSchema"));
    assert!(!body.to_string().contains("PRIVATE_GUIDANCE"));
    for (id, expected, status) in [
        ("first", json!({"count":1}), 0),
        (
            "second",
            json!({"content":[{"type":"text","text":"seen-2"}],"structuredContent":{"count":2}}),
            0,
        ),
        ("plain", json!([{"type":"text","text":"plain"}]), 0),
        ("error", json!({"code":42}), 1),
        (
            "full-error",
            json!({"content":[{"type":"text","text":"failure"}],"structuredContent":{"code":42},"isError":true}),
            1,
        ),
    ] {
        let output = tool_text(&body, id);
        assert_eq!(
            serde_json::from_str::<Value>(output.lines().next().unwrap()).unwrap(),
            expected
        );
        assert!(output.contains(&format!("[exit={status} |")), "{output}");
    }
    let pid = fs::read_to_string(root.path().join("starts")).unwrap();
    let process = format!("/proc/{}", pid.trim().parse::<u32>().unwrap());
    assert!(Path::new(&process).exists());
    h.rpc("session/close", json!({}));
    assert!(!Path::new(&process).exists());
    assert!(!Path::new(socket.trim()).exists());
    h.rpc("session/resume", json!({"cwd":root.path()}));
    h.prompt("no servers");
    let resumed = h.respond(&[call(
        "check",
        "[[ ! -v AGENT_MCP_SOCKET ]] && echo disconnected",
    )]);
    assert_same_prefix(&body, &resumed);
    h.end();
    assert!(
        h.terminal_outputs()
            .last()
            .unwrap()
            .starts_with("disconnected")
    );
}

#[test]
fn mcp_http_passes_headers_and_arguments_and_reports_tool_errors() {
    let root = tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let mut h = Harness::new(root.path());
    h.rpc("session/close", json!({}));
    h.rpc(
        "session/resume",
        json!({"cwd":root.path(), "mcpServers":[{
            "type":"http", "name":"local", "url":url,
            "headers":[{"name":"X-Example","value":"fixture"}]
        }]}),
    );
    h.prompt("lookup");
    h.respond(&[call("http", r#"mcp call local lookup '{"id":42}'"#)]);
    for method in ["initialize", "notifications/initialized", "tools/call"] {
        let (mut stream, headers, req) = read_post(&listener, "/mcp");
        assert!(headers.iter().any(|s| s == "x-example: fixture"));
        assert_eq!(req["method"], method);
        let result = match method {
            "initialize" => {
                json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"local","version":"1"}})
            }
            "notifications/initialized" => {
                write!(
                    stream,
                    "HTTP/1.1 202 Accepted\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                )
                .unwrap();
                continue;
            }
            _ => {
                assert_eq!(req["params"]["name"], "lookup");
                assert_eq!(req["params"]["arguments"], json!({"id":42}));
                json!({"content":[{"type":"text","text":"not found"}],"isError":true})
            }
        };
        let body = json!({"jsonrpc":"2.0","id":req["id"],"result":result}).to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    }
    let body = h.end();
    let output = tool_text(&body, "http");
    assert_eq!(
        serde_json::from_str::<Value>(output.lines().next().unwrap()).unwrap(),
        json!([{"type":"text","text":"not found"}])
    );
    assert!(output.contains("[exit=1 |"), "{output}");
}

#[test]
fn mcp_lists_all_configured_servers_and_rejects_invalid_definitions() {
    let root = tempdir().unwrap();
    let mut h = Harness::launch(root.path(), &[]);
    let remote = json!({"type":"http","name":"remote","url":"https://example.invalid/mcp"});
    for bad in [
        json!([remote, remote]),
        json!([{"type":"stdio","name":"remote","command":"relative"}]),
        json!([{"type":"unknown","name":"remote"}]),
    ] {
        assert_eq!(
            h.raw("session/new", json!({"cwd":root.path(),"mcpServers":bad}))["error"]["code"],
            -32602
        );
    }
    h.rpc(
        "session/new",
        json!({"cwd":root.path(),"mcpServers":[remote,
            {"type":"stdio","name":"local","command":"/bin/bash","args":["-c","touch started"]}
        ]}),
    );
    h.prompt("list");
    h.respond(&[
        call("check", "mcp list; mcp tools missing"),
        call("bad-args", "mcp call local test '[]'"),
    ]);
    let body = h.end();
    let output = tool_text(&body, "check");
    assert!(
        output.contains(r#"["local","remote"]"#) && output.contains("unknown MCP server"),
        "{output}"
    );
    assert!(output.contains("[exit=2 |"));
    assert!(tool_text(&body, "bad-args").contains("[exit=2 |"));
    assert!(!root.path().join("started").exists());
}

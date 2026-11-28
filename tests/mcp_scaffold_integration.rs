use std::fs;
use std::io::{BufRead, BufReader, Cursor, Write};
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use tempfile::tempdir;

use orquestador_personal_mcp::mcp::server::McpServer;

fn run_in_process(server: &mut McpServer, requests: &[Value]) -> Vec<Value> {
    let mut input = String::new();
    for req in requests {
        input.push_str(&req.to_string());
        input.push('\n');
    }

    let mut out = Vec::new();
    server
        .serve_stdio(Cursor::new(input.as_bytes()), &mut out)
        .unwrap();

    let text = String::from_utf8(out).unwrap();
    text.lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

#[test]
fn initialize_and_tools_list_expose_strict_fs_scaffold() {
    let base = tempdir().unwrap();
    let mut server = McpServer::new(vec![base.path().to_path_buf()]);

    let responses = run_in_process(
        &mut server,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "test-client", "version": "0.1.0" }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }),
        ],
    );

    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(
        responses[0]["result"]["serverInfo"]["name"],
        "orquestador-personal-mcp"
    );

    let tools = responses[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 9);
    assert_eq!(tools[0]["name"], "fs_scaffold");
    assert_eq!(tools[0]["inputSchema"]["additionalProperties"], false);
    assert_eq!(tools[1]["name"], "fs_comment_review");
    assert_eq!(tools[1]["inputSchema"]["additionalProperties"], false);
    assert_eq!(tools[2]["name"], "orchestrator_checkpoint");
    assert_eq!(tools[2]["inputSchema"]["additionalProperties"], false);
    assert_eq!(tools[3]["name"], "orchestrator_check_changes");
    assert_eq!(tools[3]["inputSchema"]["additionalProperties"], false);
    assert_eq!(tools[4]["name"], "orchestrator_status");
    assert_eq!(tools[4]["inputSchema"]["additionalProperties"], false);
    assert_eq!(tools[5]["name"], "docker_inspect_project");
    assert_eq!(tools[5]["inputSchema"]["additionalProperties"], false);
    assert_eq!(tools[6]["name"], "docker_run_ephemeral");
    assert_eq!(tools[6]["inputSchema"]["additionalProperties"], false);
    assert_eq!(tools[7]["name"], "docker_check_clean");
    assert_eq!(tools[7]["inputSchema"]["additionalProperties"], false);
    assert_eq!(tools[8]["name"], "workflow_run_checks");
    assert_eq!(tools[8]["inputSchema"]["additionalProperties"], false);
}

#[test]
fn tools_call_fs_scaffold_creates_empty_files_and_rejects_errors() {
    let allowed = tempdir().unwrap();
    let project = allowed.path().join("demo");
    let outside = tempdir().unwrap();
    fs::create_dir_all(&project).unwrap();

    let mut server = McpServer::new(vec![allowed.path().to_path_buf()]);
    let responses = run_in_process(
        &mut server,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "test-client", "version": "0.1.0" }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
            // Valid batch scaffold
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "fs_scaffold",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "paths": ["src/main.rs", "tests/smoke.rs"]
                    }
                }
            }),
            // Extra unknown argument rejected by additionalProperties: false
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "fs_scaffold",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "paths": ["other.rs"],
                        "content": "illegal"
                    }
                }
            }),
            // Unknown tool
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "fs_write",
                    "arguments": {}
                }
            }),
            // Outside allowed root
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "fs_scaffold",
                    "arguments": {
                        "workspace_path": outside.path().to_string_lossy(),
                        "paths": ["hack.rs"]
                    }
                }
            }),
            // Protected .env file
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "fs_scaffold",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "paths": [".env"]
                    }
                }
            }),
            // Already existing file
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "fs_scaffold",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "paths": ["src/main.rs"]
                    }
                }
            }),
        ],
    );

    assert_eq!(responses.len(), 7);
    assert_eq!(responses[0]["id"], 0);
    assert_eq!(responses[1]["result"]["isError"], false);
    assert_eq!(fs::metadata(project.join("src/main.rs")).unwrap().len(), 0);
    assert_eq!(
        fs::metadata(project.join("tests/smoke.rs")).unwrap().len(),
        0
    );

    assert_eq!(responses[2]["error"]["code"], -32602);
    assert_eq!(responses[3]["error"]["code"], -32602);
    assert_eq!(responses[4]["result"]["isError"], true);
    assert_eq!(responses[5]["result"]["isError"], true);
    assert_eq!(responses[6]["result"]["isError"], true);
}

#[test]
fn enforces_initialization_and_jsonrpc_validation() {
    let base = tempdir().unwrap();
    let mut server = McpServer::new(vec![base.path().to_path_buf()]);

    let responses = run_in_process(
        &mut server,
        &[
            // Missing jsonrpc: "2.0"
            json!({
                "id": 1,
                "method": "ping"
            }),
            // Missing method and missing id must still return invalid request error
            json!({
                "jsonrpc": "2.0"
            }),
            // ping before initialize -> -32002
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "ping"
            }),
            // tools/list before initialize -> -32002
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }),
            // initialize without notifications/initialized yet
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "initialize",
                "params": {}
            }),
            // tools/call before notifications/initialized -> -32002
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "fs_scaffold",
                    "arguments": {
                        "workspace_path": base.path().to_string_lossy(),
                        "paths": ["blocked.rs"]
                    }
                }
            }),
            // Complete initialization
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
            // Now ping and tools/list succeed
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "ping"
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/list"
            }),
        ],
    );

    assert_eq!(responses.len(), 8);
    assert_eq!(responses[0]["error"]["code"], -32600);
    assert_eq!(responses[1]["error"]["code"], -32600);
    assert_eq!(responses[2]["id"], 10);
    assert_eq!(responses[2]["error"]["code"], -32002);
    assert_eq!(responses[3]["error"]["code"], -32002);
    assert_eq!(responses[4]["id"], 3);
    assert_eq!(responses[5]["error"]["code"], -32002);
    assert!(!base.path().join("blocked.rs").exists());
    assert_eq!(responses[6]["id"], 11);
    assert_eq!(responses[6]["result"], json!({}));
    assert_eq!(responses[7]["id"], 5);
    assert_eq!(responses[7]["result"]["tools"].as_array().unwrap().len(), 9);
}

#[test]
fn real_stdio_binary_round_trip() {
    let allowed = tempdir().unwrap();
    let project = allowed.path().join("app");
    fs::create_dir_all(&project).unwrap();

    let bin = env!("CARGO_BIN_EXE_orquestador-personal-mcp");
    let mut child = Command::new(bin)
        .arg("--allowed-root")
        .arg(allowed.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());

        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "stdio-e2e", "version": "1.0" }
            }
        });
        writeln!(stdin, "{init_req}").unwrap();
        stdin.flush().unwrap();

        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let init_resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(init_resp["id"], 1);
        assert_eq!(init_resp["result"]["protocolVersion"], "2024-11-05");

        let init_notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        writeln!(stdin, "{init_notif}").unwrap();
        stdin.flush().unwrap();

        let call_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "fs_scaffold",
                "arguments": {
                    "workspace_path": project.to_string_lossy(),
                    "paths": ["src/lib.rs"]
                }
            }
        });
        writeln!(stdin, "{call_req}").unwrap();
        stdin.flush().unwrap();

        line.clear();
        stdout.read_line(&mut line).unwrap();
        let call_resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(call_resp["id"], 2);
        assert_eq!(call_resp["result"]["isError"], false);
    }

    drop(child.stdin.take());
    let status = child.wait().unwrap();
    assert!(status.success());
    assert_eq!(fs::metadata(project.join("src/lib.rs")).unwrap().len(), 0);
}

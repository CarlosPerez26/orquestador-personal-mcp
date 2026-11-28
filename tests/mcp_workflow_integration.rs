use std::fs;
use std::io::Cursor;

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

    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

#[test]
fn mcp_workflow_run_checks_validates_schema_and_allowlist() {
    let base = tempdir().unwrap();
    let project = base.path().join("demo");
    fs::create_dir_all(&project).unwrap();

    let mut server = McpServer::new(vec![base.path().to_path_buf()]);
    let responses = run_in_process(
        &mut server,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {}
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
            // Reject unknown argument
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "workflow_run_checks",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "command": ["cargo", "test"],
                        "phase": "RED"
                    }
                }
            }),
            // Reject non-allowlisted command
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "workflow_run_checks",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "command": ["bash", "-c", "cargo test"]
                    }
                }
            }),
        ],
    );

    assert_eq!(responses.len(), 3);
    assert_eq!(responses[1]["error"]["code"], -32602);
    assert_eq!(responses[2]["result"]["isError"], true);
}

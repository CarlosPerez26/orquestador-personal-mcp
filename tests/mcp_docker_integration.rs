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
fn mcp_docker_inspect_and_validation_errors() {
    let base = tempdir().unwrap();
    let project = base.path().join("demo");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();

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
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "docker_inspect_project",
                    "arguments": {
                        "workspace_path": project.to_string_lossy()
                    }
                }
            }),
            // Reject free `image` argument (additionalProperties: false)
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "docker_run_ephemeral",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "command": ["echo", "hi"],
                        "image": "alpine:latest"
                    }
                }
            }),
            // Reject running without .devcontainer
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "docker_run_ephemeral",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "command": ["echo", "hi"]
                    }
                }
            }),
        ],
    );

    assert_eq!(responses.len(), 4);
    assert_eq!(responses[1]["result"]["isError"], false);
    let inspect_text = responses[1]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let inspect: Value = serde_json::from_str(inspect_text).unwrap();
    assert_eq!(inspect["has_devcontainer"], false);
    assert_eq!(inspect["detected_manifests"], json!(["Cargo.toml"]));

    assert_eq!(responses[2]["error"]["code"], -32602);
    assert_eq!(responses[3]["result"]["isError"], true);
}

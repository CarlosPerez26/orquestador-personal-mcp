use std::fs;
use std::io::Cursor;

use serde_json::{json, Value};
use tempfile::tempdir;

use orquestador_personal_mcp::db::EventStore;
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
fn mcp_orchestrator_checkpoint_check_changes_and_status_flow() {
    let base = tempdir().unwrap();
    let project = base.path().join("app");
    fs::create_dir_all(&project).unwrap();
    let db_path = base.path().join("orch.db");

    let store = EventStore::open(&db_path).unwrap();
    let mut server = McpServer::with_store(vec![base.path().to_path_buf()], store, "main".into());

    // 1. Initialize + scaffold + checkpoint
    let r1 = run_in_process(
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
                    "name": "fs_scaffold",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "paths": ["src/main.rs", "src/helper.rs"]
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "orchestrator_checkpoint",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "intent": "implement CLI entry point",
                        "expected_files": [
                            { "path": "src/main.rs", "expected_role": "entry point" },
                            { "path": "src/helper.rs", "expected_role": "helper" }
                        ]
                    }
                }
            }),
        ],
    );

    assert_eq!(r1.len(), 3);
    assert_eq!(r1[1]["result"]["isError"], false);
    assert_eq!(r1[2]["result"]["isError"], false);

    // 2. Consumer edits src/main.rs and creates extra.rs
    fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(project.join("extra.rs"), "// extra\n").unwrap();

    // 3. Check changes + annotate + status
    let r2 = run_in_process(
        &mut server,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "orchestrator_check_changes",
                    "arguments": {
                        "workspace_path": project.to_string_lossy()
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "fs_comment_review",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "path": "src/main.rs",
                        "comments": [{
                            "line": 1,
                            "evidence_type": "contract",
                            "evidence_ref": "checkpoint_1",
                            "reason": "Falta parsear los argumentos de entrada requeridos"
                        }]
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "orchestrator_status",
                    "arguments": {
                        "workspace_path": project.to_string_lossy()
                    }
                }
            }),
        ],
    );

    assert_eq!(r2.len(), 3);
    assert_eq!(r2[0]["result"]["isError"], false);
    let changes_text = r2[0]["result"]["content"][0]["text"].as_str().unwrap();
    let changes: Value = serde_json::from_str(changes_text).unwrap();
    assert_eq!(changes["modified_expected"], json!(["src/main.rs"]));
    assert_eq!(changes["untouched_expected"], json!(["src/helper.rs"]));
    assert_eq!(changes["untracked_created"], json!(["extra.rs"]));

    assert_eq!(r2[1]["result"]["isError"], false);

    let status_text = r2[2]["result"]["content"][0]["text"].as_str().unwrap();
    let status: Value = serde_json::from_str(status_text).unwrap();
    assert_eq!(status["latest_intent"], "implement CLI entry point");
    assert_eq!(status["open_reviews"].as_array().unwrap().len(), 1);
    assert_eq!(status["total_events"], 3);
}

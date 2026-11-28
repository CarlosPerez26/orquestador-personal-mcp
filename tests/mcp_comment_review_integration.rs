use std::fs;
use std::io::Cursor;

use serde_json::{json, Value};
use tempfile::tempdir;

use orquestador_personal_mcp::db::{EventKind, EventStore};
use orquestador_personal_mcp::fingerprint::compute_functional_fingerprint;
use orquestador_personal_mcp::mcp::server::McpServer;
use orquestador_personal_mcp::workspace::WorkspaceContext;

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
fn mcp_fs_comment_review_annotates_and_persists_events() {
    let base = tempdir().unwrap();
    let project = base.path().join("svc");
    fs::create_dir_all(&project).unwrap();
    let target_file = project.join("lib.rs");
    fs::write(
        &target_file,
        "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
    )
    .unwrap();

    let db_path = base.path().join("orch.db");
    let ctx = WorkspaceContext::new(&project, &[base.path().to_path_buf()]).unwrap();
    let fp = compute_functional_fingerprint(&ctx, &[]).unwrap();

    let store = EventStore::open(&db_path).unwrap();
    let check_ev = store
        .append_event(
            ctx.workspace_id(),
            "main",
            EventKind::ChecksExecuted,
            &json!({
                "result_kind": "TEST_FAILURE",
                "functional_fingerprint": fp,
                "check_ref": "tests::adds_numbers"
            }),
        )
        .unwrap();

    let mut server = McpServer::with_store(vec![base.path().to_path_buf()], store, "main".into());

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
                    "name": "fs_comment_review",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "path": "lib.rs",
                        "comments": [{
                            "line": 2,
                            "evidence_type": "test",
                            "evidence_ref": format!("run_{}", check_ev.id),
                            "reason": "La suma esta restando los operandos en lugar de sumarlos"
                        }]
                    }
                }
            }),
            // Reject extra field in comment item (additionalProperties: false)
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "fs_comment_review",
                    "arguments": {
                        "workspace_path": project.to_string_lossy(),
                        "path": "lib.rs",
                        "comments": [{
                            "line": 1,
                            "evidence_type": "contract",
                            "evidence_ref": "README#1",
                            "reason": "Comentario con campo extra no permitido",
                            "extra": true
                        }]
                    }
                }
            }),
        ],
    );

    assert_eq!(responses.len(), 3);
    assert_eq!(responses[1]["result"]["isError"], false);
    assert_eq!(responses[2]["error"]["code"], -32602);

    let file_text = fs::read_to_string(&target_file).unwrap();
    assert!(file_text.contains(&format!(
        "    // REVIEW [test:run_{}]: La suma esta restando los operandos en lugar de sumarlos\n    a - b\n",
        check_ev.id
    )));

    let reopened = EventStore::open(&db_path).unwrap();
    let events = reopened.list_events(ctx.workspace_id(), "main").unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].event_kind, EventKind::ReviewAdded);
}

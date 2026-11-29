use std::fs;
use std::io::Cursor;

use orquestador_personal_mcp::db::EventStore;
use orquestador_personal_mcp::fingerprint::sha256_bytes;
use orquestador_personal_mcp::mcp::server::McpServer;
use serde_json::{json, Value};
use tempfile::tempdir;

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn run_in_process(server: &mut McpServer, messages: &[Value]) -> Vec<Value> {
    let mut input = String::new();
    for m in messages {
        input.push_str(&serde_json::to_string(m).unwrap());
        input.push('\n');
    }
    let mut output = Vec::new();
    server
        .serve_stdio(Cursor::new(input.as_bytes()), &mut output)
        .unwrap();
    String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

fn init_messages() -> Vec<Value> {
    vec![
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
    ]
}

fn parse_tool_payload(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

#[test]
fn default_deny_blocks_fs_write_and_fs_edit_even_after_scaffold_and_checkpoint() {
    let base = tempdir().unwrap();
    let ws = base.path().to_str().unwrap();
    let mut server = McpServer::new(vec![base.path().to_path_buf()]);

    let mut msgs = init_messages();
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "fs_scaffold",
            "arguments": { "workspace_path": ws, "paths": ["src/lib.rs"] }
        }
    }));
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "orchestrator_checkpoint",
            "arguments": {
                "workspace_path": ws,
                "intent": "preparacion inicial",
                "expected_files": [{ "path": "src/lib.rs", "expected_role": "modulo" }]
            }
        }
    }));
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "fs_write",
            "arguments": {
                "workspace_path": ws,
                "path": "src/lib.rs",
                "content": "pub fn x() -> i32 { 1 }\n",
                "expected_sha256": EMPTY_SHA256
            }
        }
    }));
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "fs_edit",
            "arguments": {
                "workspace_path": ws,
                "path": "src/lib.rs",
                "expected_sha256": EMPTY_SHA256,
                "edits": [{ "old_text": "fn x() {}", "new_text": "pub fn x() {}\n" }]
            }
        }
    }));

    let resps = run_in_process(&mut server, &msgs);
    assert_eq!(resps[1]["result"]["isError"], false);
    assert_eq!(resps[2]["result"]["isError"], false);
    assert_eq!(resps[3]["result"]["isError"], true);
    assert_eq!(resps[4]["result"]["isError"], true);
}

#[test]
fn authorize_phase_scopes_fs_write_and_fs_edit_and_rejects_stale_sha256() {
    let base = tempdir().unwrap();
    let ws = base.path().to_str().unwrap();
    let mut server = McpServer::new(vec![base.path().to_path_buf()]);

    let mut msgs = init_messages();
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "fs_scaffold",
            "arguments": { "workspace_path": ws, "paths": ["src/lib.rs"] }
        }
    }));
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "orchestrator_checkpoint",
            "arguments": {
                "workspace_path": ws,
                "intent": "fase docs",
                "expected_files": [{ "path": "src/lib.rs", "expected_role": "modulo" }]
            }
        }
    }));
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "orchestrator_authorize_phase",
            "arguments": {
                "workspace_path": ws,
                "phase": "DOCS",
                "allowed_files": ["src/lib.rs", "README.md"],
                "allowed_ops": ["write", "edit"]
            }
        }
    }));
    // Empty existing file must reject expected_sha256: null
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "fs_write",
            "arguments": {
                "workspace_path": ws,
                "path": "src/lib.rs",
                "content": "// doc\n",
                "expected_sha256": null
            }
        }
    }));
    // Empty existing file succeeds with EMPTY_SHA256
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "tools/call",
        "params": {
            "name": "fs_write",
            "arguments": {
                "workspace_path": ws,
                "path": "src/lib.rs",
                "content": "// doc v1\n",
                "expected_sha256": EMPTY_SHA256
            }
        }
    }));
    // Nonexistent file succeeds with expected_sha256: null
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {
            "name": "fs_write",
            "arguments": {
                "workspace_path": ws,
                "path": "README.md",
                "content": "# Demo\n",
                "expected_sha256": null
            }
        }
    }));
    // Unauthorized file must fail
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "tools/call",
        "params": {
            "name": "fs_write",
            "arguments": {
                "workspace_path": ws,
                "path": "other.md",
                "content": "nope\n",
                "expected_sha256": null
            }
        }
    }));

    let resps = run_in_process(&mut server, &msgs);
    assert_eq!(resps[3]["result"]["isError"], false);
    assert_eq!(resps[4]["result"]["isError"], true);
    assert_eq!(resps[5]["result"]["isError"], false);
    assert_eq!(resps[6]["result"]["isError"], false);
    assert_eq!(resps[7]["result"]["isError"], true);

    let write_payload = parse_tool_payload(&resps[5]);
    let sha_after = write_payload["sha256_after"].as_str().unwrap().to_string();

    // Simulate external manual edit by user before fs_edit
    fs::write(base.path().join("src/lib.rs"), "// user edited\n").unwrap();
    let stale_edit = run_in_process(
        &mut server,
        &[json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "fs_edit",
                "arguments": {
                    "workspace_path": ws,
                    "path": "src/lib.rs",
                    "expected_sha256": sha_after,
                    "edits": [{ "old_text": "// doc v1", "new_text": "// doc v2" }]
                }
            }
        })],
    );
    assert_eq!(stale_edit[0]["result"]["isError"], true);
}

#[test]
fn scope_accepted_only_invocation_does_not_enable_writes_and_unblocks_acceptance_checkpoint() {
    let base = tempdir().unwrap();
    let ws = base.path().to_str().unwrap();
    let db_path = base.path().join("state.db");
    let store = EventStore::open(&db_path).unwrap();
    let mut server = McpServer::with_store(vec![base.path().to_path_buf()], store, "main".into());

    let mut msgs = init_messages();
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "orchestrator_checkpoint",
            "arguments": {
                "workspace_path": ws,
                "intent": "inicio",
                "expected_files": []
            }
        }
    }));
    let resps1 = run_in_process(&mut server, &msgs);
    assert_eq!(resps1[1]["result"]["isError"], false);

    // User creates unexpected file manually
    fs::write(base.path().join("manual.txt"), "hola\n").unwrap();

    // Acceptance checkpoint must fail before orchestrator_check_changes
    let resps2 = run_in_process(
        &mut server,
        &[json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "orchestrator_checkpoint",
                "arguments": {
                    "workspace_path": ws,
                    "intent": "aceptar manual",
                    "expected_files": [{ "path": "manual.txt", "expected_role": "manual" }]
                }
            }
        })],
    );
    assert_eq!(resps2[0]["result"]["isError"], true);

    // Run orchestrator_check_changes -> returns examined_physical_fingerprint & changes_event_id
    let resps3 = run_in_process(
        &mut server,
        &[json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "orchestrator_check_changes",
                "arguments": { "workspace_path": ws }
            }
        })],
    );
    assert_eq!(resps3[0]["result"]["isError"], false);
    let changes_payload = parse_tool_payload(&resps3[0]);
    let changes_event_id = changes_payload["changes_event_id"].as_i64().unwrap();
    assert!(changes_payload["examined_physical_fingerprint"]
        .as_str()
        .is_some());

    // Acceptance checkpoint still fails before SCOPE_ACCEPTED
    let resps4 = run_in_process(
        &mut server,
        &[json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "orchestrator_checkpoint",
                "arguments": {
                    "workspace_path": ws,
                    "intent": "aceptar manual",
                    "expected_files": [{ "path": "manual.txt", "expected_role": "manual" }]
                }
            }
        })],
    );
    assert_eq!(resps4[0]["result"]["isError"], true);

    // Accept scope ONLY (allowed_files: [], allowed_ops: []) -> no PHASE_AUTHORIZED, writes stay denied
    let resps5 = run_in_process(
        &mut server,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "orchestrator_authorize_phase",
                    "arguments": {
                        "workspace_path": ws,
                        "phase": "DOCS",
                        "allowed_files": [],
                        "allowed_ops": [],
                        "accept_changes_event_id": changes_event_id
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "fs_write",
                    "arguments": {
                        "workspace_path": ws,
                        "path": "manual.txt",
                        "content": "override\n",
                        "expected_sha256": null
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": {
                    "name": "orchestrator_checkpoint",
                    "arguments": {
                        "workspace_path": ws,
                        "intent": "aceptar manual",
                        "expected_files": [{ "path": "manual.txt", "expected_role": "manual" }]
                    }
                }
            }),
        ],
    );
    assert_eq!(resps5[0]["result"]["isError"], false);
    assert_eq!(resps5[1]["result"]["isError"], true);
    assert_eq!(resps5[2]["result"]["isError"], false);
}

#[test]
fn external_changes_invalidate_authorization_and_scope_accepted_does_not_reactivate() {
    let base = tempdir().unwrap();
    let ws = base.path().to_str().unwrap();
    let mut server = McpServer::new(vec![base.path().to_path_buf()]);

    let mut msgs = init_messages();
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "fs_scaffold",
            "arguments": { "workspace_path": ws, "paths": ["src/lib.rs"] }
        }
    }));
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "orchestrator_checkpoint",
            "arguments": {
                "workspace_path": ws,
                "intent": "fase docs",
                "expected_files": [{ "path": "src/lib.rs", "expected_role": "modulo" }]
            }
        }
    }));
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "orchestrator_authorize_phase",
            "arguments": {
                "workspace_path": ws,
                "phase": "DOCS",
                "allowed_files": ["src/lib.rs"],
                "allowed_ops": ["write", "edit"]
            }
        }
    }));
    // Harmless orchestrator_check_changes with no external modifications must NOT invalidate auth
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "orchestrator_check_changes",
            "arguments": { "workspace_path": ws }
        }
    }));
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "tools/call",
        "params": {
            "name": "fs_write",
            "arguments": {
                "workspace_path": ws,
                "path": "src/lib.rs",
                "content": "// v1\n",
                "expected_sha256": EMPTY_SHA256
            }
        }
    }));

    let resps = run_in_process(&mut server, &msgs);
    assert_eq!(resps[3]["result"]["isError"], false);
    assert_eq!(resps[4]["result"]["isError"], false);
    assert_eq!(resps[5]["result"]["isError"], false);

    // User manually edits the authorized file
    let manual_content = "// manual edit\n";
    fs::write(base.path().join("src/lib.rs"), manual_content).unwrap();
    let manual_sha = sha256_bytes(manual_content.as_bytes());

    // Detect external changes
    let check_res = run_in_process(
        &mut server,
        &[json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "orchestrator_check_changes",
                "arguments": { "workspace_path": ws }
            }
        })],
    );
    assert_eq!(check_res[0]["result"]["isError"], false);
    let changes_event_id = parse_tool_payload(&check_res[0])["changes_event_id"]
        .as_i64()
        .unwrap();

    // SCOPE_ACCEPTED without write permissions must NOT reactivate prior PHASE_AUTHORIZED
    let scope_and_write = run_in_process(
        &mut server,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": {
                    "name": "orchestrator_authorize_phase",
                    "arguments": {
                        "workspace_path": ws,
                        "phase": "DOCS",
                        "allowed_files": [],
                        "allowed_ops": [],
                        "accept_changes_event_id": changes_event_id
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "orchestrator_status",
                    "arguments": { "workspace_path": ws }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "fs_edit",
                    "arguments": {
                        "workspace_path": ws,
                        "path": "src/lib.rs",
                        "expected_sha256": manual_sha,
                        "edits": [{ "old_text": "// manual edit", "new_text": "// v2" }]
                    }
                }
            }),
        ],
    );
    assert_eq!(scope_and_write[0]["result"]["isError"], false);
    assert_eq!(
        parse_tool_payload(&scope_and_write[1])["active_phase_authorization"],
        Value::Null
    );
    assert_eq!(scope_and_write[2]["result"]["isError"], true);

    // Re-authorizing explicitly restores write capability
    let reauth = run_in_process(
        &mut server,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "orchestrator_authorize_phase",
                    "arguments": {
                        "workspace_path": ws,
                        "phase": "DOCS",
                        "allowed_files": ["src/lib.rs"],
                        "allowed_ops": ["edit"]
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": {
                    "name": "fs_edit",
                    "arguments": {
                        "workspace_path": ws,
                        "path": "src/lib.rs",
                        "expected_sha256": manual_sha,
                        "edits": [{ "old_text": "// manual edit", "new_text": "// v2" }]
                    }
                }
            }),
        ],
    );
    assert_eq!(reauth[0]["result"]["isError"], false);
    assert_eq!(reauth[1]["result"]["isError"], false);
}

#[test]
fn preparacion_phase_cannot_authorize_writes() {
    let base = tempdir().unwrap();
    let ws = base.path().to_str().unwrap();
    let mut server = McpServer::new(vec![base.path().to_path_buf()]);

    let mut msgs = init_messages();
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "fs_scaffold",
            "arguments": { "workspace_path": ws, "paths": ["src/lib.rs"] }
        }
    }));
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "orchestrator_checkpoint",
            "arguments": {
                "workspace_path": ws,
                "intent": "preparacion",
                "expected_files": [{ "path": "src/lib.rs", "expected_role": "modulo" }]
            }
        }
    }));
    msgs.push(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "orchestrator_authorize_phase",
            "arguments": {
                "workspace_path": ws,
                "phase": "PREPARACION",
                "allowed_files": ["src/lib.rs"],
                "allowed_ops": ["write"]
            }
        }
    }));

    let resps = run_in_process(&mut server, &msgs);
    assert_eq!(resps[1]["result"]["isError"], false);
    assert_eq!(resps[2]["result"]["isError"], false);
    assert_eq!(resps[3]["result"]["isError"], true);
}

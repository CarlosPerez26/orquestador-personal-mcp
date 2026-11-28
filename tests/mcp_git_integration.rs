use std::fs;
use std::io::Cursor;
use std::process::Command;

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
fn mcp_git_status_branch_commit_and_merge_flow() {
    let base = tempdir().unwrap();
    let repo = base.path().join("proj");
    fs::create_dir_all(&repo).unwrap();

    Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "init", "-b", "main"])
        .output()
        .unwrap();
    Command::new("git")
        .args([
            "-C",
            repo.to_str().unwrap(),
            "config",
            "user.name",
            "Test User",
        ])
        .output()
        .unwrap();
    Command::new("git")
        .args([
            "-C",
            repo.to_str().unwrap(),
            "config",
            "user.email",
            "test@example.com",
        ])
        .output()
        .unwrap();
    fs::write(repo.join("README.md"), "# proj\n").unwrap();
    Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "add", "README.md"])
        .output()
        .unwrap();
    Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "commit", "-m", "chore: init"])
        .output()
        .unwrap();

    let mut server = McpServer::new(vec![base.path().to_path_buf()]);
    let r1 = run_in_process(
        &mut server,
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "git_status",
                    "arguments": { "workspace_path": repo.to_string_lossy() }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "git_branch_new",
                    "arguments": {
                        "workspace_path": repo.to_string_lossy(),
                        "branch_name": "feat/docs"
                    }
                }
            }),
        ],
    );

    assert_eq!(r1.len(), 3);
    assert_eq!(r1[1]["result"]["isError"], false);
    assert_eq!(r1[2]["result"]["isError"], false);

    fs::write(repo.join("GUIDE.md"), "# guide\n").unwrap();

    let r2 = run_in_process(
        &mut server,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "git_commit",
                    "arguments": {
                        "workspace_path": repo.to_string_lossy(),
                        "files": ["GUIDE.md"],
                        "commit_type": "docs",
                        "summary": "add user guide",
                        "why": "help novices",
                        "proof": "reviewed"
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "git_merge_ff",
                    "arguments": {
                        "workspace_path": repo.to_string_lossy(),
                        "branch_name": "feat/docs"
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "git_status",
                    "arguments": { "workspace_path": repo.to_string_lossy() }
                }
            }),
        ],
    );

    assert_eq!(r2.len(), 3);
    assert_eq!(r2[0]["result"]["isError"], false);
    assert_eq!(r2[1]["result"]["isError"], false);
    assert_eq!(r2[2]["result"]["isError"], false);
    let status_text = r2[2]["result"]["content"][0]["text"].as_str().unwrap();
    let status: Value = serde_json::from_str(status_text).unwrap();
    let branches = status["local_branches"].as_array().unwrap();
    assert!(branches.iter().any(|b| b["name"] == "feat/docs"));
}

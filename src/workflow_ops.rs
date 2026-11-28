use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::db::{EventKind, EventStore};
use crate::docker_ops::{run_ephemeral, DockerRunRequest, DockerRunner};
use crate::error::OrchestratorError;
use crate::fingerprint::compute_functional_fingerprint;
use crate::output::BoundedCommandResult;
use crate::workspace::WorkspaceContext;

const ALLOWED_CHECK_COMMANDS: &[&[&str]] = &[
    &["cargo", "test"],
    &["cargo", "clippy", "--all-targets", "--", "-D", "warnings"],
    &["cargo", "check"],
    &["cargo", "fmt", "--check"],
    &["npm", "test"],
    &["npm", "run", "check"],
    &["npm", "run", "lint"],
    &["npm", "run", "typecheck"],
    &["npm", "run", "fmt:check"],
    &["pnpm", "test"],
    &["pnpm", "run", "check"],
    &["pnpm", "run", "lint"],
    &["node", "--test"],
    &["pytest"],
    &["python", "-m", "pytest"],
    &["ruff", "check", "."],
];

/// Deterministic classification of a check execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ResultKind {
    Pass,
    TestFailure,
    BuildFailure,
    InfrastructureFailure,
    Timeout,
    Unknown,
}

impl ResultKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::TestFailure => "TEST_FAILURE",
            Self::BuildFailure => "BUILD_FAILURE",
            Self::InfrastructureFailure => "INFRASTRUCTURE_FAILURE",
            Self::Timeout => "TIMEOUT",
            Self::Unknown => "UNKNOWN",
        }
    }
}

/// Result returned by `workflow_run_checks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowCheckReport {
    pub event_id: i64,
    pub command: Vec<String>,
    pub result_kind: ResultKind,
    pub fingerprint_before: String,
    pub fingerprint_after: String,
    pub fingerprint_valid: bool,
    pub output: BoundedCommandResult,
}

/// Validates that `command` matches an exact allowlisted ecosystem check command.
pub fn is_allowed_check_command(command: &[String]) -> bool {
    ALLOWED_CHECK_COMMANDS.iter().any(|allowed| {
        allowed.len() == command.len()
            && allowed
                .iter()
                .zip(command.iter())
                .all(|(a, b)| *a == b.as_str())
    })
}

/// Executes an allowlisted check inside the project's `--rm` container, classifies `result_kind`,
/// verifies `fingerprint_before == fingerprint_after`, and records `CHECKS_EXECUTED` in SQLite.
pub fn run_checks(
    ctx: &WorkspaceContext,
    store: &mut EventStore,
    runner: &dyn DockerRunner,
    branch: &str,
    command: &[String],
    timeout_seconds: u64,
) -> Result<WorkflowCheckReport, OrchestratorError> {
    if !is_allowed_check_command(command) {
        return Err(OrchestratorError::InvalidInput(format!(
            "command is not in the exact ecosystem allowlist: {:?}",
            command
        )));
    }

    let fingerprint_before = compute_functional_fingerprint(ctx, &[])?;

    let docker_output = match run_ephemeral(
        ctx,
        runner,
        &DockerRunRequest {
            command: command.to_vec(),
            build_if_missing: false,
            publish_ports: false,
            use_running_session: false,
            timeout_seconds,
        },
    ) {
        Ok(report) => report.output,
        Err(OrchestratorError::Infrastructure(msg)) => {
            let fingerprint_after = compute_functional_fingerprint(ctx, &[])?;
            let fingerprint_valid = fingerprint_before == fingerprint_after;
            let output = crate::output::BoundedCommandResult {
                stdout: crate::output::StreamOutput {
                    captured_bytes: 0,
                    truncated: false,
                    head: String::new(),
                    tail: String::new(),
                },
                stderr: crate::output::StreamOutput {
                    captured_bytes: msg.len(),
                    truncated: false,
                    head: msg,
                    tail: String::new(),
                },
                execution: crate::output::ExecutionMetadata {
                    exit_code: None,
                    duration_ms: 0,
                    timed_out: false,
                },
            };
            let ev = store.append_event(
                ctx.workspace_id(),
                branch,
                EventKind::ChecksExecuted,
                &json!({
                    "command": command,
                    "exit_code": serde_json::Value::Null,
                    "result_kind": ResultKind::InfrastructureFailure.as_str(),
                    "fingerprint_before": fingerprint_before,
                    "fingerprint_after": fingerprint_after,
                    "functional_fingerprint": fingerprint_after,
                    "fingerprint_valid": fingerprint_valid,
                    "duration_ms": 0,
                    "timed_out": false,
                }),
            )?;
            return Ok(WorkflowCheckReport {
                event_id: ev.id,
                command: command.to_vec(),
                result_kind: ResultKind::InfrastructureFailure,
                fingerprint_before,
                fingerprint_after,
                fingerprint_valid,
                output,
            });
        }
        Err(other) => return Err(other),
    };

    let fingerprint_after = compute_functional_fingerprint(ctx, &[])?;
    let fingerprint_valid = fingerprint_before == fingerprint_after;
    let result_kind = classify_result(command, &docker_output, fingerprint_valid);

    let ev = store.append_event(
        ctx.workspace_id(),
        branch,
        EventKind::ChecksExecuted,
        &json!({
            "command": command,
            "exit_code": docker_output.execution.exit_code,
            "result_kind": result_kind.as_str(),
            "fingerprint_before": fingerprint_before,
            "fingerprint_after": fingerprint_after,
            "functional_fingerprint": fingerprint_after,
            "fingerprint_valid": fingerprint_valid,
            "duration_ms": docker_output.execution.duration_ms,
            "timed_out": docker_output.execution.timed_out,
        }),
    )?;

    Ok(WorkflowCheckReport {
        event_id: ev.id,
        command: command.to_vec(),
        result_kind,
        fingerprint_before,
        fingerprint_after,
        fingerprint_valid,
        output: docker_output,
    })
}

fn classify_result(
    command: &[String],
    output: &BoundedCommandResult,
    fingerprint_valid: bool,
) -> ResultKind {
    if output.execution.timed_out {
        return ResultKind::Timeout;
    }

    if !fingerprint_valid {
        return ResultKind::Unknown;
    }

    if output.execution.exit_code == Some(0) {
        return ResultKind::Pass;
    }

    let combined = format!(
        "{}\n{}\n{}\n{}",
        output.stdout.head, output.stdout.tail, output.stderr.head, output.stderr.tail
    );
    let combined_lower = combined.to_ascii_lowercase();

    if combined_lower.contains("cannot connect to the docker daemon")
        || combined_lower.contains("is the docker daemon running")
    {
        return ResultKind::InfrastructureFailure;
    }

    let program = command.first().map(String::as_str).unwrap_or("");
    let is_cargo_test = program == "cargo" && command.get(1).map(String::as_str) == Some("test");
    let is_pytest = program == "pytest"
        || (program == "python" && command.get(2).map(String::as_str) == Some("pytest"));
    let is_node_test = program == "node" && command.get(1).map(String::as_str) == Some("--test");

    if (is_cargo_test && combined.contains("test result: FAILED"))
        || (is_pytest && (combined.contains("FAILED ") || combined.contains("failed")))
        || (is_node_test && (combined.contains("not ok ") || combined.contains("fail ")))
    {
        return ResultKind::TestFailure;
    }

    if combined.contains("error[E")
        || combined.contains("could not compile")
        || combined.contains("Diff in ")
        || combined.contains("SyntaxError")
    {
        return ResultKind::BuildFailure;
    }

    ResultKind::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_comment_review::{insert_review_comments, EvidenceType, ReviewCommentInput};
    use crate::output::{ExecutionMetadata, StreamOutput};
    use std::cell::RefCell;
    use std::fs;
    use std::time::Duration;
    use tempfile::tempdir;

    struct FakeRunner {
        responses: RefCell<Vec<BoundedCommandResult>>,
    }

    impl FakeRunner {
        fn new(responses: Vec<BoundedCommandResult>) -> Self {
            Self {
                responses: RefCell::new(responses),
            }
        }
    }

    impl DockerRunner for FakeRunner {
        fn run_control(&self, _args: &[String]) -> Result<BoundedCommandResult, OrchestratorError> {
            Ok(self.responses.borrow_mut().remove(0))
        }

        fn run_workload(
            &self,
            _args: &[String],
            _timeout: Duration,
        ) -> Result<BoundedCommandResult, OrchestratorError> {
            Ok(self.responses.borrow_mut().remove(0))
        }
    }

    fn make_res(
        code: Option<i32>,
        stdout: &str,
        stderr: &str,
        timed_out: bool,
    ) -> BoundedCommandResult {
        BoundedCommandResult {
            stdout: StreamOutput {
                captured_bytes: stdout.len(),
                truncated: false,
                head: stdout.to_string(),
                tail: String::new(),
            },
            stderr: StreamOutput {
                captured_bytes: stderr.len(),
                truncated: false,
                head: stderr.to_string(),
                tail: String::new(),
            },
            execution: ExecutionMetadata {
                exit_code: code,
                duration_ms: 10,
                timed_out,
            },
        }
    }

    #[test]
    fn rejects_non_allowlisted_commands_and_arbitrary_flags() {
        assert!(is_allowed_check_command(&["cargo".into(), "test".into()]));
        assert!(!is_allowed_check_command(&[
            "cargo".into(),
            "test".into(),
            "--nocapture".into()
        ]));
        assert!(!is_allowed_check_command(&[
            "sh".into(),
            "-c".into(),
            "cargo test".into()
        ]));
    }

    #[test]
    fn classifies_test_failure_and_links_with_fs_comment_review() {
        let base = tempdir().unwrap();
        let proj = base.path().join("app");
        fs::create_dir_all(proj.join(".devcontainer")).unwrap();
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"build":{"dockerfile":"Dockerfile"}}"#,
        )
        .unwrap();
        fs::write(proj.join("lib.rs"), "pub fn ok() -> bool {\n    false\n}\n").unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();
        let runner = FakeRunner::new(vec![
            make_res(Some(0), "[{}]", "", false),
            make_res(
                Some(101),
                "test result: FAILED. 0 passed; 1 failed;",
                "",
                false,
            ),
        ]);

        let report = run_checks(
            &ctx,
            &mut store,
            &runner,
            "main",
            &["cargo".into(), "test".into()],
            60,
        )
        .unwrap();

        assert_eq!(report.result_kind, ResultKind::TestFailure);
        assert!(report.fingerprint_valid);

        let inserted = insert_review_comments(
            &ctx,
            &mut store,
            "main",
            "lib.rs",
            &[ReviewCommentInput {
                line: 2,
                evidence_type: EvidenceType::Test,
                evidence_ref: format!("run_{}", report.event_id),
                reason: "El test falla porque ok() devuelve false en lugar de true".into(),
            }],
        )
        .unwrap();
        assert_eq!(inserted.len(), 1);
    }

    #[test]
    fn classifies_pass_build_failure_and_timeout() {
        let base = tempdir().unwrap();
        let proj = base.path().join("app");
        fs::create_dir_all(proj.join(".devcontainer")).unwrap();
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"build":{"dockerfile":"Dockerfile"}}"#,
        )
        .unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();

        let runner = FakeRunner::new(vec![
            make_res(Some(0), "[{}]", "", false),
            make_res(Some(0), "test result: ok. 2 passed;", "", false),
            make_res(Some(0), "[{}]", "", false),
            make_res(Some(101), "", "error[E0308]: mismatched types", false),
            make_res(Some(0), "[{}]", "", false),
            make_res(None, "", "", true),
            make_res(Some(0), "", "", false),
            make_res(Some(0), "", "", false),
        ]);

        let r_pass = run_checks(
            &ctx,
            &mut store,
            &runner,
            "main",
            &["cargo".into(), "test".into()],
            30,
        )
        .unwrap();
        assert_eq!(r_pass.result_kind, ResultKind::Pass);

        let r_build = run_checks(
            &ctx,
            &mut store,
            &runner,
            "main",
            &["cargo".into(), "check".into()],
            30,
        )
        .unwrap();
        assert_eq!(r_build.result_kind, ResultKind::BuildFailure);

        let r_timeout = run_checks(
            &ctx,
            &mut store,
            &runner,
            "main",
            &["cargo".into(), "test".into()],
            30,
        )
        .unwrap();
        assert_eq!(r_timeout.result_kind, ResultKind::Timeout);
    }

    #[test]
    fn records_infrastructure_failure_when_docker_daemon_is_unavailable() {
        let base = tempdir().unwrap();
        let proj = base.path().join("app");
        fs::create_dir_all(proj.join(".devcontainer")).unwrap();
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"build":{"dockerfile":"Dockerfile"}}"#,
        )
        .unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();

        let runner = FakeRunner::new(vec![
            make_res(
                Some(1),
                "",
                "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?",
                false,
            ),
            make_res(Some(1), "", "Error: No such image: devcontainer-app:latest", false),
        ]);

        let report = run_checks(
            &ctx,
            &mut store,
            &runner,
            "main",
            &["cargo".into(), "test".into()],
            30,
        )
        .unwrap();
        assert_eq!(report.result_kind, ResultKind::InfrastructureFailure);

        let events = store.list_events(ctx.workspace_id(), "main").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind, EventKind::ChecksExecuted);
        assert_eq!(events[0].payload["result_kind"], "INFRASTRUCTURE_FAILURE");

        // Truly missing image must still return an error instead of INFRASTRUCTURE_FAILURE
        let err = run_checks(
            &ctx,
            &mut store,
            &runner,
            "main",
            &["cargo".into(), "test".into()],
            30,
        )
        .unwrap_err();
        assert!(matches!(err, OrchestratorError::InvalidInput(_)));
    }
}

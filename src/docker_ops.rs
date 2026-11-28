use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::OrchestratorError;
use crate::output::{run_command_bounded, BoundedCommandResult, OutputLimits};
use crate::workspace::{normalize_path_str, WorkspaceContext};

static EPHEMERAL_SEQ: AtomicU64 = AtomicU64::new(1);

const MANIFEST_CANDIDATES: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "requirements.txt",
    "go.mod",
];

/// Abstraction over Docker CLI execution for testability without requiring a live daemon in unit tests.
pub trait DockerRunner {
    fn run_control(&self, args: &[String]) -> Result<BoundedCommandResult, OrchestratorError>;
    fn run_workload(
        &self,
        args: &[String],
        timeout: Duration,
    ) -> Result<BoundedCommandResult, OrchestratorError>;
}

/// Real Docker CLI runner executing `docker` directly without `sudo`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemDockerRunner;

impl DockerRunner for SystemDockerRunner {
    fn run_control(&self, args: &[String]) -> Result<BoundedCommandResult, OrchestratorError> {
        let mut cmd = Command::new("docker");
        cmd.args(args);
        run_command_bounded(&mut cmd, Duration::from_secs(15), OutputLimits::default())
    }

    fn run_workload(
        &self,
        args: &[String],
        timeout: Duration,
    ) -> Result<BoundedCommandResult, OrchestratorError> {
        let mut cmd = Command::new("docker");
        cmd.args(args);
        run_command_bounded(&mut cmd, timeout, OutputLimits::default())
    }
}

/// Parsed `.devcontainer` metadata for a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevcontainerConfig {
    pub config_path: String,
    pub dockerfile_path: Option<String>,
    pub project_slug: String,
    pub container_name: String,
    pub image_name: String,
    pub workspace_folder: String,
    pub forward_ports: Vec<u16>,
    pub mounts: Vec<String>,
}

/// Result of `docker_inspect_project` (L0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerInspectReport {
    pub workspace_id: String,
    pub has_devcontainer: bool,
    pub devcontainer: Option<DevcontainerConfig>,
    pub detected_manifests: Vec<String>,
    pub container_collision: Option<String>,
    pub port_collisions: Vec<u16>,
    pub docker_available: bool,
    pub docker_error: Option<String>,
}

/// Input request for `docker_run_ephemeral`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerRunRequest {
    pub command: Vec<String>,
    pub build_if_missing: bool,
    pub publish_ports: bool,
    pub use_running_session: bool,
    pub timeout_seconds: u64,
}

/// Result of `docker_run_ephemeral`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerRunReport {
    pub image_name: String,
    pub container_name: String,
    pub used_running_session: bool,
    pub built_image: bool,
    pub output: BoundedCommandResult,
}

/// Result of `docker_check_clean` (L0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerCleanReport {
    pub project_slug: String,
    pub container_prefix: String,
    pub leftover_containers: Vec<String>,
    pub active_port_collisions: Vec<u16>,
    pub is_clean: bool,
}

/// L0 read-only inspection of `.devcontainer/` and active Docker collisions.
pub fn inspect_project(
    ctx: &WorkspaceContext,
    runner: &dyn DockerRunner,
) -> Result<DockerInspectReport, OrchestratorError> {
    let detected_manifests = scan_root_manifests(ctx.root());
    let parsed = load_devcontainer_config(ctx)?;

    let Some(cfg) = parsed else {
        return Ok(DockerInspectReport {
            workspace_id: ctx.workspace_id().to_string(),
            has_devcontainer: false,
            devcontainer: None,
            detected_manifests,
            container_collision: None,
            port_collisions: Vec::new(),
            docker_available: true,
            docker_error: None,
        });
    };

    let mut docker_available = true;
    let mut docker_error = None;
    let container_collision = match inspect_container_mounts(
        runner,
        &cfg.container_name,
        ctx.root(),
        &cfg.workspace_folder,
    ) {
        Ok(collision) => collision,
        Err(err) => {
            docker_available = false;
            docker_error = Some(err);
            None
        }
    };

    let port_collisions = if docker_available && !cfg.forward_ports.is_empty() {
        find_busy_ports(runner, &cfg.forward_ports).unwrap_or_default()
    } else {
        Vec::new()
    };

    Ok(DockerInspectReport {
        workspace_id: ctx.workspace_id().to_string(),
        has_devcontainer: true,
        devcontainer: Some(cfg),
        detected_manifests,
        container_collision,
        port_collisions,
        docker_available,
        docker_error,
    })
}

/// Runs a command inside the project's ephemeral (`--rm`) container or verified running session.
pub fn run_ephemeral(
    ctx: &WorkspaceContext,
    runner: &dyn DockerRunner,
    req: &DockerRunRequest,
) -> Result<DockerRunReport, OrchestratorError> {
    if req.command.is_empty() {
        return Err(OrchestratorError::InvalidInput(
            "command cannot be empty".to_string(),
        ));
    }
    if !(5..=600).contains(&req.timeout_seconds) {
        return Err(OrchestratorError::InvalidInput(
            "timeout_seconds must be between 5 and 600".to_string(),
        ));
    }

    let cfg = load_devcontainer_config(ctx)?.ok_or_else(|| {
        OrchestratorError::InvalidInput(
            "no .devcontainer configuration found in workspace".to_string(),
        )
    })?;

    if cfg.mounts.iter().any(|m| m.contains("docker.sock")) {
        return Err(OrchestratorError::ProtectedPath(
            "mounting docker.sock is prohibited".to_string(),
        ));
    }

    if req.use_running_session {
        if let Some(collision) = inspect_container_mounts(
            runner,
            &cfg.container_name,
            ctx.root(),
            &cfg.workspace_folder,
        )
        .map_err(OrchestratorError::InvalidInput)?
        {
            return Err(OrchestratorError::InvalidInput(collision));
        }

        let is_running = is_container_running(runner, &cfg.container_name)
            .map_err(OrchestratorError::InvalidInput)?;
        if !is_running {
            return Err(OrchestratorError::InvalidInput(format!(
                "running session '{}' is not active",
                cfg.container_name
            )));
        }

        let mut args = vec![
            "exec".to_string(),
            "-w".to_string(),
            cfg.workspace_folder.clone(),
            cfg.container_name.clone(),
        ];
        args.extend(req.command.iter().cloned());

        let output = runner.run_workload(&args, Duration::from_secs(req.timeout_seconds))?;
        return Ok(DockerRunReport {
            image_name: cfg.image_name,
            container_name: cfg.container_name,
            used_running_session: true,
            built_image: false,
            output,
        });
    }

    let mut built_image = false;
    let has_image = match image_exists(runner, &cfg.image_name) {
        Ok(exists) => exists,
        Err(infra_err) => return Err(OrchestratorError::Infrastructure(infra_err)),
    };
    if !has_image {
        if !req.build_if_missing {
            return Err(OrchestratorError::InvalidInput(format!(
                "image '{}' not found locally and build_if_missing is false",
                cfg.image_name
            )));
        }
        let Some(dockerfile_rel) = &cfg.dockerfile_path else {
            return Err(OrchestratorError::InvalidInput(
                "cannot build missing image without a Dockerfile".to_string(),
            ));
        };
        let dockerfile_abs = ctx.root().join(dockerfile_rel);
        let build_ctx = dockerfile_abs.parent().unwrap_or(ctx.root());
        let build_args = vec![
            "build".to_string(),
            "-t".to_string(),
            cfg.image_name.clone(),
            "-f".to_string(),
            dockerfile_abs.to_string_lossy().to_string(),
            build_ctx.to_string_lossy().to_string(),
        ];
        let build_res = runner.run_workload(&build_args, Duration::from_secs(300))?;
        if build_res.execution.exit_code != Some(0) {
            return Err(OrchestratorError::InvalidInput(format!(
                "docker build failed (exit {:?}): {}{}",
                build_res.execution.exit_code, build_res.stderr.head, build_res.stderr.tail
            )));
        }
        built_image = true;
    }

    let seq = EPHEMERAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let ephemeral_name = format!("dev-{}-{}-{}", cfg.project_slug, std::process::id(), seq);

    let mut args = vec![
        "run".to_string(),
        "--rm".to_string(),
        "--name".to_string(),
        ephemeral_name.clone(),
        "-v".to_string(),
        format!(
            "{}:{}",
            normalize_path_str(ctx.root()),
            cfg.workspace_folder
        ),
        "-w".to_string(),
        cfg.workspace_folder.clone(),
    ];

    for mount in &cfg.mounts {
        let expanded = expand_local_env(mount);
        args.push("--mount".to_string());
        args.push(expanded);
    }

    if req.publish_ports && !cfg.forward_ports.is_empty() {
        let busy =
            find_busy_ports(runner, &cfg.forward_ports).map_err(OrchestratorError::InvalidInput)?;
        if !busy.is_empty() {
            return Err(OrchestratorError::InvalidInput(format!(
                "cannot publish ports, already in use: {busy:?}"
            )));
        }
        for port in &cfg.forward_ports {
            args.push("-p".to_string());
            args.push(format!("{port}:{port}"));
        }
    }

    args.push(cfg.image_name.clone());
    args.extend(req.command.iter().cloned());

    let output = runner.run_workload(&args, Duration::from_secs(req.timeout_seconds))?;
    if output.execution.timed_out {
        cleanup_timed_out_container(runner, &ephemeral_name)?;
    }

    Ok(DockerRunReport {
        image_name: cfg.image_name,
        container_name: ephemeral_name,
        used_running_session: false,
        built_image,
        output,
    })
}

fn cleanup_timed_out_container(
    runner: &dyn DockerRunner,
    container_name: &str,
) -> Result<(), OrchestratorError> {
    let rm_res = runner.run_control(&[
        "rm".to_string(),
        "-f".to_string(),
        container_name.to_string(),
    ])?;
    if rm_res.execution.exit_code != Some(0) {
        let err_text = format!("{}{}", rm_res.stderr.head, rm_res.stderr.tail);
        if !err_text.contains("No such container") && !err_text.contains("No such object") {
            return Err(OrchestratorError::InvalidInput(format!(
                "timed out and failed to remove container '{container_name}': {}",
                err_text.trim()
            )));
        }
    }

    let check_res = runner.run_control(&[
        "ps".to_string(),
        "-a".to_string(),
        "--filter".to_string(),
        format!("name=^{container_name}$"),
        "--format".to_string(),
        "{{.Names}}".to_string(),
    ])?;
    if check_res.execution.exit_code != Some(0) {
        return Err(OrchestratorError::InvalidInput(format!(
            "timed out and could not verify cleanup of container '{container_name}': {}{}",
            check_res.stderr.head, check_res.stderr.tail
        )));
    }
    let remaining = format!("{}{}", check_res.stdout.head, check_res.stdout.tail);
    if remaining.lines().any(|line| line.trim() == container_name) {
        return Err(OrchestratorError::InvalidInput(format!(
            "timed out and container '{container_name}' is still present after docker rm -f"
        )));
    }
    Ok(())
}

/// L0 read-only check verifying no stopped/orphan containers or port collisions remain.
pub fn check_clean(
    ctx: &WorkspaceContext,
    runner: &dyn DockerRunner,
) -> Result<DockerCleanReport, OrchestratorError> {
    let project_slug = sanitize_project_slug(ctx.root());
    let container_prefix = format!("dev-{project_slug}");

    let ps_res = runner.run_control(&[
        "ps".to_string(),
        "-a".to_string(),
        "--filter".to_string(),
        format!("name={container_prefix}"),
        "--format".to_string(),
        "{{.Names}} ({{.Status}})".to_string(),
    ])?;

    if ps_res.execution.exit_code != Some(0) {
        return Err(OrchestratorError::InvalidInput(format!(
            "docker ps -a failed: {}{}",
            ps_res.stderr.head, ps_res.stderr.tail
        )));
    }

    let combined = format!("{}{}", ps_res.stdout.head, ps_res.stdout.tail);
    let leftover_containers: Vec<String> = combined
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToString::to_string)
        .collect();

    let forward_ports = load_devcontainer_config(ctx)?
        .map(|c| c.forward_ports)
        .unwrap_or_default();

    let active_port_collisions = if forward_ports.is_empty() {
        Vec::new()
    } else {
        find_busy_ports(runner, &forward_ports).map_err(OrchestratorError::InvalidInput)?
    };

    let is_clean = leftover_containers.is_empty() && active_port_collisions.is_empty();
    Ok(DockerCleanReport {
        project_slug,
        container_prefix,
        leftover_containers,
        active_port_collisions,
        is_clean,
    })
}

fn load_devcontainer_config(
    ctx: &WorkspaceContext,
) -> Result<Option<DevcontainerConfig>, OrchestratorError> {
    let root = ctx.root();
    let candidate_a = root.join(".devcontainer/devcontainer.json");
    let candidate_b = root.join(".devcontainer.json");

    let (config_abs, config_rel) = if candidate_a.is_file() {
        (candidate_a, ".devcontainer/devcontainer.json")
    } else if candidate_b.is_file() {
        (candidate_b, ".devcontainer.json")
    } else {
        return Ok(None);
    };

    let raw = fs::read_to_string(&config_abs)?;
    let stripped = strip_jsonc_comments(&raw);
    let parsed: Value = serde_json::from_str(&stripped)
        .map_err(|e| OrchestratorError::InvalidInput(format!("invalid {config_rel} JSON: {e}")))?;

    let slug = sanitize_project_slug(root);
    let default_image = format!("devcontainer-{slug}:latest");
    let image_name = parsed
        .get("image")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| default_image.clone());

    if image_name != default_image {
        return Err(OrchestratorError::InvalidInput(format!(
            "external or cross-project image is prohibited: expected '{default_image}', found '{image_name}'"
        )));
    }

    let container_name = parsed
        .get("name")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("dev-{slug}"));

    let workspace_folder = parsed
        .get("workspaceFolder")
        .and_then(Value::as_str)
        .unwrap_or("/workspace")
        .to_string();

    let dockerfile_rel = match parsed
        .get("build")
        .and_then(|b| b.get("dockerfile"))
        .and_then(Value::as_str)
    {
        Some(df) => {
            let parent = Path::new(config_rel)
                .parent()
                .unwrap_or_else(|| Path::new(""));
            let joined = normalize_path_str(&parent.join(df));
            let resolved_abs = ctx.resolve_relative_path(&joined)?;
            let rel = resolved_abs
                .strip_prefix(ctx.root())
                .map_err(|e| OrchestratorError::InvalidInput(e.to_string()))?;
            Some(normalize_path_str(rel))
        }
        None => {
            if root.join(".devcontainer/Dockerfile").is_file() {
                let resolved_abs = ctx.resolve_relative_path(".devcontainer/Dockerfile")?;
                let rel = resolved_abs
                    .strip_prefix(ctx.root())
                    .map_err(|e| OrchestratorError::InvalidInput(e.to_string()))?;
                Some(normalize_path_str(rel))
            } else {
                None
            }
        }
    };

    let forward_ports: Vec<u16> = parsed
        .get("forwardPorts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_u64().and_then(|n| u16::try_from(n).ok()))
                .collect()
        })
        .unwrap_or_default();

    let mounts: Vec<String> = parsed
        .get("mounts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();

    Ok(Some(DevcontainerConfig {
        config_path: config_rel.to_string(),
        dockerfile_path: dockerfile_rel,
        project_slug: slug,
        container_name,
        image_name,
        workspace_folder,
        forward_ports,
        mounts,
    }))
}

fn inspect_container_mounts(
    runner: &dyn DockerRunner,
    container_name: &str,
    workspace_root: &Path,
    workspace_folder: &str,
) -> Result<Option<String>, String> {
    let res = runner
        .run_control(&[
            "inspect".to_string(),
            "--format".to_string(),
            "{{json .Mounts}}".to_string(),
            container_name.to_string(),
        ])
        .map_err(|e| e.to_string())?;

    if res.execution.exit_code != Some(0) {
        let err_text = format!("{}{}", res.stderr.head, res.stderr.tail);
        if err_text.contains("No such object") || err_text.contains("No such container") {
            return Ok(None);
        }
        return Err(err_text.trim().to_string());
    }

    let out = format!("{}{}", res.stdout.head, res.stdout.tail);
    let mounts: Value = serde_json::from_str(out.trim())
        .map_err(|e| format!("invalid .Mounts JSON for container '{container_name}': {e}"))?;
    let expected = normalize_path_str(workspace_root);

    let arr = mounts
        .as_array()
        .ok_or_else(|| format!("unexpected .Mounts format for container '{container_name}'"))?;

    let mut found_expected_mount = false;
    for m in arr {
        let dest = m.get("Destination").and_then(Value::as_str).unwrap_or("");
        let src = m.get("Source").and_then(Value::as_str).unwrap_or("");
        if dest == workspace_folder {
            let src_norm = src.replace('\\', "/");
            if src_norm != expected {
                return Ok(Some(format!(
                    "container '{container_name}' is mounted to '{src_norm}', expected '{expected}'"
                )));
            }
            found_expected_mount = true;
        }
    }

    if !found_expected_mount {
        return Ok(Some(format!(
            "container '{container_name}' does not mount workspace folder '{workspace_folder}' from '{expected}'"
        )));
    }

    Ok(None)
}

fn is_container_running(runner: &dyn DockerRunner, container_name: &str) -> Result<bool, String> {
    let res = runner
        .run_control(&[
            "inspect".to_string(),
            "--format".to_string(),
            "{{.State.Running}}".to_string(),
            container_name.to_string(),
        ])
        .map_err(|e| e.to_string())?;

    if res.execution.exit_code != Some(0) {
        return Ok(false);
    }
    let out = format!("{}{}", res.stdout.head, res.stdout.tail);
    Ok(out.trim() == "true")
}

fn image_exists(runner: &dyn DockerRunner, image_name: &str) -> Result<bool, String> {
    let res = runner
        .run_control(&[
            "image".to_string(),
            "inspect".to_string(),
            image_name.to_string(),
        ])
        .map_err(|e| e.to_string())?;
    if res.execution.exit_code == Some(0) {
        return Ok(true);
    }
    let err_text = format!("{}{}", res.stderr.head, res.stderr.tail);
    let err_lower = err_text.to_ascii_lowercase();
    if err_lower.contains("no such image") || err_lower.contains("no such object") {
        return Ok(false);
    }
    Err(format!(
        "docker daemon/infrastructure error during image inspect: {}",
        err_text.trim()
    ))
}

fn find_busy_ports(runner: &dyn DockerRunner, ports: &[u16]) -> Result<Vec<u16>, String> {
    let res = runner
        .run_control(&[
            "ps".to_string(),
            "--format".to_string(),
            "{{.Ports}}".to_string(),
        ])
        .map_err(|e| e.to_string())?;

    if res.execution.exit_code != Some(0) {
        return Err(format!("{}{}", res.stderr.head, res.stderr.tail));
    }

    let out = format!("{}{}", res.stdout.head, res.stdout.tail);
    let wanted: HashSet<u16> = ports.iter().copied().collect();
    let mut busy = Vec::new();
    for port in wanted {
        let needle = format!(":{port}->");
        if out.contains(&needle) {
            busy.push(port);
        }
    }
    busy.sort_unstable();
    Ok(busy)
}

fn scan_root_manifests(root: &Path) -> Vec<String> {
    MANIFEST_CANDIDATES
        .iter()
        .filter(|name| root.join(name).is_file())
        .map(|name| (*name).to_string())
        .collect()
}

fn sanitize_project_slug(root: &Path) -> String {
    let raw = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project")
        .to_ascii_lowercase();
    let slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "project".to_string()
    } else {
        trimmed.to_string()
    }
}

fn expand_local_env(input: &str) -> String {
    let mut out = input.to_string();
    for var in ["HOME", "DISPLAY", "XDG_RUNTIME_DIR"] {
        let token = format!("${{localEnv:{var}}}");
        if out.contains(&token) {
            let val = std::env::var(var).unwrap_or_default();
            out = out.replace(&token, &val);
        }
    }
    out
}

fn strip_jsonc_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;

    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }

        if c == '"' {
            in_string = true;
            out.push(c);
            continue;
        }

        if c == '/' {
            if chars.peek() == Some(&'/') {
                chars.next();
                for nc in chars.by_ref() {
                    if nc == '\n' {
                        out.push('\n');
                        break;
                    }
                }
                continue;
            }
            if chars.peek() == Some(&'*') {
                chars.next();
                while let Some(nc) = chars.next() {
                    if nc == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        break;
                    }
                }
                continue;
            }
        }

        out.push(c);
    }

    out
}

/// Resolves workspace path from allowed roots for Docker helpers.
pub fn resolve_docker_workspace(
    workspace_path: &str,
    allowed_roots: &[PathBuf],
) -> Result<WorkspaceContext, OrchestratorError> {
    WorkspaceContext::new(Path::new(workspace_path), allowed_roots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::{ExecutionMetadata, StreamOutput};
    use std::cell::RefCell;

    struct FakeDockerRunner {
        calls: RefCell<Vec<Vec<String>>>,
        responses: RefCell<Vec<BoundedCommandResult>>,
    }

    impl FakeDockerRunner {
        fn with_responses(responses: Vec<BoundedCommandResult>) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                responses: RefCell::new(responses),
            }
        }
    }

    impl DockerRunner for FakeDockerRunner {
        fn run_control(&self, args: &[String]) -> Result<BoundedCommandResult, OrchestratorError> {
            self.calls.borrow_mut().push(args.to_vec());
            Ok(self.responses.borrow_mut().remove(0))
        }

        fn run_workload(
            &self,
            args: &[String],
            _timeout: Duration,
        ) -> Result<BoundedCommandResult, OrchestratorError> {
            self.calls.borrow_mut().push(args.to_vec());
            Ok(self.responses.borrow_mut().remove(0))
        }
    }

    fn ok_result(stdout: &str) -> BoundedCommandResult {
        BoundedCommandResult {
            stdout: StreamOutput {
                captured_bytes: stdout.len(),
                truncated: false,
                head: stdout.to_string(),
                tail: String::new(),
            },
            stderr: StreamOutput {
                captured_bytes: 0,
                truncated: false,
                head: String::new(),
                tail: String::new(),
            },
            execution: ExecutionMetadata {
                exit_code: Some(0),
                duration_ms: 5,
                timed_out: false,
            },
        }
    }

    fn err_result(exit_code: i32, stderr: &str) -> BoundedCommandResult {
        BoundedCommandResult {
            stdout: StreamOutput {
                captured_bytes: 0,
                truncated: false,
                head: String::new(),
                tail: String::new(),
            },
            stderr: StreamOutput {
                captured_bytes: stderr.len(),
                truncated: false,
                head: stderr.to_string(),
                tail: String::new(),
            },
            execution: ExecutionMetadata {
                exit_code: Some(exit_code),
                duration_ms: 5,
                timed_out: false,
            },
        }
    }

    #[test]
    fn inspect_reports_missing_devcontainer_with_root_manifests() {
        let base = tempfile::tempdir().unwrap();
        let proj = base.path().join("my-app");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("Cargo.toml"), "[package]\nname=\"my-app\"\n").unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let runner = FakeDockerRunner::with_responses(vec![]);
        let report = inspect_project(&ctx, &runner).unwrap();

        assert!(!report.has_devcontainer);
        assert_eq!(report.detected_manifests, vec!["Cargo.toml"]);
        assert!(runner.calls.borrow().is_empty());
    }

    #[test]
    fn inspect_detects_container_mount_and_port_collisions() {
        let base = tempfile::tempdir().unwrap();
        let proj = base.path().join("web-api");
        fs::create_dir_all(proj.join(".devcontainer")).unwrap();
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"name":"dev-web-api","forwardPorts":[8080],"build":{"dockerfile":"Dockerfile"}}"#,
        )
        .unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let runner = FakeDockerRunner::with_responses(vec![
            ok_result(r#"[{"Source":"/other/project","Destination":"/workspace"}]"#),
            ok_result("0.0.0.0:8080->8080/tcp\n"),
        ]);

        let report = inspect_project(&ctx, &runner).unwrap();
        assert!(report.has_devcontainer);
        assert!(report.container_collision.is_some());
        assert_eq!(report.port_collisions, vec![8080]);
    }

    #[test]
    fn run_ephemeral_injects_rm_and_rejects_cross_project_image() {
        let base = tempfile::tempdir().unwrap();
        let proj = base.path().join("cli-tool");
        fs::create_dir_all(proj.join(".devcontainer")).unwrap();
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"name":"dev-cli-tool","build":{"dockerfile":"Dockerfile"}}"#,
        )
        .unwrap();
        fs::write(proj.join(".devcontainer/Dockerfile"), "FROM rust:1\n").unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let runner = FakeDockerRunner::with_responses(vec![
            ok_result("[{}]"), // image inspect exists
            ok_result("running tests ok\n"),
        ]);

        let report = run_ephemeral(
            &ctx,
            &runner,
            &DockerRunRequest {
                command: vec!["cargo".into(), "test".into()],
                build_if_missing: false,
                publish_ports: false,
                use_running_session: false,
                timeout_seconds: 60,
            },
        )
        .unwrap();

        assert!(!report.used_running_session);
        assert_eq!(report.image_name, "devcontainer-cli-tool:latest");
        let calls = runner.calls.borrow();
        assert!(calls[1].contains(&"--rm".to_string()));
        assert!(calls[1].contains(&"devcontainer-cli-tool:latest".to_string()));

        // External image (e.g. alpine:latest) is rejected
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"image":"alpine:latest"}"#,
        )
        .unwrap();
        let err = run_ephemeral(
            &ctx,
            &runner,
            &DockerRunRequest {
                command: vec!["cargo".into(), "test".into()],
                build_if_missing: false,
                publish_ports: false,
                use_running_session: false,
                timeout_seconds: 60,
            },
        )
        .unwrap_err();
        assert!(matches!(err, OrchestratorError::InvalidInput(_)));
    }

    #[test]
    fn timeout_triggers_explicit_container_cleanup() {
        let base = tempfile::tempdir().unwrap();
        let proj = base.path().join("cli-tool");
        fs::create_dir_all(proj.join(".devcontainer")).unwrap();
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"name":"custom-name","build":{"dockerfile":"Dockerfile"}}"#,
        )
        .unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let mut timed_out_res = ok_result("partial");
        timed_out_res.execution.timed_out = true;
        timed_out_res.execution.exit_code = None;

        let runner = FakeDockerRunner::with_responses(vec![
            ok_result("[{}]"), // image exists
            timed_out_res,     // docker run timed out
            ok_result(""),     // docker rm -f
            ok_result(""),     // docker ps -a verification
        ]);

        let report = run_ephemeral(
            &ctx,
            &runner,
            &DockerRunRequest {
                command: vec!["sleep".into(), "99".into()],
                build_if_missing: false,
                publish_ports: false,
                use_running_session: false,
                timeout_seconds: 5,
            },
        )
        .unwrap();

        assert!(report.output.execution.timed_out);
        assert!(report.container_name.starts_with("dev-cli-tool-"));
        let calls = runner.calls.borrow();
        assert_eq!(calls[2][0], "rm");
        assert_eq!(calls[2][1], "-f");
        assert_eq!(calls[2][2], report.container_name);
        assert_eq!(calls[3][0], "ps");
    }

    #[test]
    fn check_clean_detects_ephemeral_container_with_custom_devcontainer_name() {
        let base = tempfile::tempdir().unwrap();
        let proj = base.path().join("svc");
        fs::create_dir_all(proj.join(".devcontainer")).unwrap();
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"name":"totally-custom-name","build":{"dockerfile":"Dockerfile"}}"#,
        )
        .unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let runner = FakeDockerRunner::with_responses(vec![
            ok_result("[{}]"),
            ok_result("ok\n"),
            ok_result("dev-svc-999-1 (Exited (0))\n"),
        ]);

        let run_rep = run_ephemeral(
            &ctx,
            &runner,
            &DockerRunRequest {
                command: vec!["echo".into(), "ok".into()],
                build_if_missing: false,
                publish_ports: false,
                use_running_session: false,
                timeout_seconds: 10,
            },
        )
        .unwrap();
        assert!(run_rep.container_name.starts_with("dev-svc-"));

        let clean_rep = check_clean(&ctx, &runner).unwrap();
        assert!(!clean_rep.is_clean);
        assert_eq!(clean_rep.container_prefix, "dev-svc");
        assert_eq!(
            clean_rep.leftover_containers,
            vec!["dev-svc-999-1 (Exited (0))"]
        );
    }

    #[test]
    fn check_clean_reports_leftover_containers_and_busy_ports() {
        let base = tempfile::tempdir().unwrap();
        let proj = base.path().join("svc");
        fs::create_dir_all(proj.join(".devcontainer")).unwrap();
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"forwardPorts":[3000]}"#,
        )
        .unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let runner = FakeDockerRunner::with_responses(vec![
            ok_result("dev-svc-123 (Exited (0))\n"),
            ok_result("0.0.0.0:3000->3000/tcp\n"),
        ]);

        let report = check_clean(&ctx, &runner).unwrap();
        assert!(!report.is_clean);
        assert_eq!(report.leftover_containers, vec!["dev-svc-123 (Exited (0))"]);
        assert_eq!(report.active_port_collisions, vec![3000]);

        let clean_runner = FakeDockerRunner::with_responses(vec![ok_result(""), ok_result("")]);
        let clean = check_clean(&ctx, &clean_runner).unwrap();
        assert!(clean.is_clean);

        // Propagate docker ps error instead of reporting clean
        let err_runner = FakeDockerRunner::with_responses(vec![err_result(1, "daemon down")]);
        assert!(check_clean(&ctx, &err_runner).is_err());
    }

    #[test]
    fn timeout_cleanup_fails_explicitly_when_verification_ps_fails() {
        let base = tempfile::tempdir().unwrap();
        let proj = base.path().join("cli-tool");
        fs::create_dir_all(proj.join(".devcontainer")).unwrap();
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"build":{"dockerfile":"Dockerfile"}}"#,
        )
        .unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let mut timed_out_res = ok_result("partial");
        timed_out_res.execution.timed_out = true;
        timed_out_res.execution.exit_code = None;

        let runner = FakeDockerRunner::with_responses(vec![
            ok_result("[{}]"),
            timed_out_res,
            ok_result(""),
            err_result(1, "daemon stopped responding"),
        ]);

        let err = run_ephemeral(
            &ctx,
            &runner,
            &DockerRunRequest {
                command: vec!["sleep".into(), "99".into()],
                build_if_missing: false,
                publish_ports: false,
                use_running_session: false,
                timeout_seconds: 5,
            },
        )
        .unwrap_err();
        assert!(matches!(err, OrchestratorError::InvalidInput(_)));
    }

    #[test]
    fn inspect_detects_mount_collision_with_custom_workspace_folder() {
        let base = tempfile::tempdir().unwrap();
        let proj = base.path().join("web-api");
        fs::create_dir_all(proj.join(".devcontainer")).unwrap();
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"name":"dev-web-api","workspaceFolder":"/workspaces/custom-app","build":{"dockerfile":"Dockerfile"}}"#,
        )
        .unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let runner = FakeDockerRunner::with_responses(vec![ok_result(
            r#"[{"Source":"/other/project","Destination":"/workspaces/custom-app"}]"#,
        )]);

        let report = inspect_project(&ctx, &runner).unwrap();
        assert!(report.container_collision.is_some());
    }

    #[test]
    fn inspect_detects_missing_workspace_mount_on_existing_container() {
        let base = tempfile::tempdir().unwrap();
        let proj = base.path().join("web-api");
        fs::create_dir_all(proj.join(".devcontainer")).unwrap();
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"name":"dev-web-api","workspaceFolder":"/workspaces/custom-app","build":{"dockerfile":"Dockerfile"}}"#,
        )
        .unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let runner = FakeDockerRunner::with_responses(vec![ok_result(
            r#"[{"Source":"/some/other","Destination":"/other"}]"#,
        )]);

        let report = inspect_project(&ctx, &runner).unwrap();
        assert!(report.container_collision.is_some());
    }

    #[test]
    fn rejects_dockerfile_traversal_and_symlink_escape() {
        let base = tempfile::tempdir().unwrap();
        let proj = base.path().join("app");
        fs::create_dir_all(proj.join(".devcontainer")).unwrap();
        fs::write(
            proj.join(".devcontainer/devcontainer.json"),
            r#"{"build":{"dockerfile":"../../outside/Dockerfile"}}"#,
        )
        .unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        let runner = FakeDockerRunner::with_responses(vec![]);
        let err = inspect_project(&ctx, &runner).unwrap_err();
        assert!(matches!(err, OrchestratorError::PathOutsideWorkspace(_)));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside_df = base.path().join("outside.Dockerfile");
            fs::write(&outside_df, "FROM rust:1\n").unwrap();
            symlink(&outside_df, proj.join(".devcontainer/Dockerfile")).unwrap();
            fs::write(
                proj.join(".devcontainer/devcontainer.json"),
                r#"{"build":{"dockerfile":"Dockerfile"}}"#,
            )
            .unwrap();
            let err_sym = inspect_project(&ctx, &runner).unwrap_err();
            assert!(matches!(err_sym, OrchestratorError::SymlinkRejected(_)));
        }
    }
}

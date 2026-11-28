use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::db::{EventKind, EventStore};
use crate::error::OrchestratorError;
use crate::fingerprint::compute_functional_fingerprint;
use crate::output::{run_command_bounded, OutputLimits};
use crate::workspace::WorkspaceContext;

/// Summary of a local branch and its latest commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchSummary {
    pub name: String,
    pub head_short: String,
    pub subject: String,
    pub is_active: bool,
}

/// Result of `git_status` (L0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatusReport {
    pub branch: String,
    pub head_short: String,
    pub is_clean: bool,
    pub staged: Vec<String>,
    pub unstaged: Vec<String>,
    pub untracked: Vec<String>,
    pub local_branches: Vec<BranchSummary>,
}

/// Result of `git_diff` (L0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiffReport {
    pub mode: String,
    pub lines_returned: usize,
    pub truncated: bool,
    pub diff: String,
}

/// Causal/heuristic impact entry for `git_dep_graph` (L0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentImpact {
    pub parent: String,
    pub impacted_by: Vec<String>,
}

/// Result of `git_dep_graph` (L0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDepGraphReport {
    pub base_ref: String,
    pub target_ref: String,
    pub parent_impacts: Vec<ParentImpact>,
    pub independent_modified: Vec<String>,
    pub unresolved: Vec<String>,
    pub formatted: Option<String>,
}

/// Result of `git_commit` (L2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitCommitReport {
    pub branch: String,
    pub commit_hash: String,
    pub files: Vec<String>,
    pub event_id: i64,
}

fn run_git(root: &Path, args: &[&str]) -> Result<String, OrchestratorError> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(root).args(args);
    let res = run_command_bounded(&mut cmd, Duration::from_secs(30), OutputLimits::default())?;
    let stdout = format!("{}{}", res.stdout.head, res.stdout.tail);
    let stderr = format!("{}{}", res.stderr.head, res.stderr.tail);
    if res.execution.exit_code != Some(0) {
        return Err(OrchestratorError::InvalidInput(format!(
            "git {} failed: {}",
            args.join(" "),
            stderr.trim()
        )));
    }
    Ok(stdout)
}

fn current_branch_name(root: &Path) -> Result<String, OrchestratorError> {
    let out = run_git(root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    Ok(out.trim().to_string())
}

fn head_short_hash(root: &Path) -> String {
    run_git(root, &["rev-parse", "--short", "HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unborn".to_string())
}

fn resolve_commit_oid(root: &Path, ref_name: &str) -> Result<String, OrchestratorError> {
    let trimmed = ref_name.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(OrchestratorError::InvalidInput(format!(
            "invalid git reference: '{ref_name}'"
        )));
    }
    let spec = format!("{trimmed}^{{commit}}");
    let out = run_git(root, &["rev-parse", "--verify", "--end-of-options", &spec])?;
    Ok(out.trim().to_string())
}

fn ensure_local_branch_exists(root: &Path, branch_name: &str) -> Result<(), OrchestratorError> {
    let trimmed = branch_name.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.contains("..") {
        return Err(OrchestratorError::InvalidInput(format!(
            "invalid local branch name: '{branch_name}'"
        )));
    }
    let full_ref = format!("refs/heads/{trimmed}");
    run_git(root, &["show-ref", "--verify", "--quiet", &full_ref]).map_err(|_| {
        OrchestratorError::InvalidInput(format!("local branch does not exist: '{trimmed}'"))
    })?;
    Ok(())
}

fn base_branch_name(root: &Path) -> Result<String, OrchestratorError> {
    if run_git(root, &["rev-parse", "--verify", "main"]).is_ok() {
        return Ok("main".to_string());
    }
    if run_git(root, &["rev-parse", "--verify", "master"]).is_ok() {
        return Ok("master".to_string());
    }
    Err(OrchestratorError::InvalidInput(
        "neither 'main' nor 'master' branch exists".to_string(),
    ))
}

/// L0 read-only status including separated `staged`, `unstaged`, `untracked`, and local branch summaries.
pub fn git_status(ctx: &WorkspaceContext) -> Result<GitStatusReport, OrchestratorError> {
    let root = ctx.root();
    let branch = current_branch_name(root)?;
    let head_short = head_short_hash(root);
    let porcelain = run_git(root, &["status", "--porcelain"])?;

    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut untracked = Vec::new();

    for line in porcelain.lines() {
        if line.len() < 4 {
            continue;
        }
        let x = line.as_bytes()[0] as char;
        let y = line.as_bytes()[1] as char;
        let file = line[3..].trim().to_string();

        if x == '?' && y == '?' {
            untracked.push(file);
            continue;
        }
        if x != ' ' {
            staged.push(file.clone());
        }
        if y != ' ' {
            unstaged.push(file);
        }
    }

    let is_clean = staged.is_empty() && unstaged.is_empty() && untracked.is_empty();

    let branches_raw = run_git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname:short)\t%(objectname:short)\t%(subject)",
            "refs/heads",
        ],
    )
    .unwrap_or_default();

    let mut local_branches = Vec::new();
    for line in branches_raw.lines() {
        let parts: Vec<&str> = line.splitn(3, '\t').collect();
        if parts.len() == 3 {
            local_branches.push(BranchSummary {
                name: parts[0].to_string(),
                head_short: parts[1].to_string(),
                subject: parts[2].to_string(),
                is_active: parts[0] == branch,
            });
        }
    }

    Ok(GitStatusReport {
        branch,
        head_short,
        is_clean,
        staged,
        unstaged,
        untracked,
        local_branches,
    })
}

/// L0 bounded diff for `unstaged`, `staged`, or `range`.
pub fn git_diff(
    ctx: &WorkspaceContext,
    mode: &str,
    base_ref: Option<&str>,
    target_ref: Option<&str>,
    path_filter: Option<&str>,
    max_lines: usize,
) -> Result<GitDiffReport, OrchestratorError> {
    let clamped = max_lines.clamp(20, 500);
    if let Some(p) = path_filter {
        ctx.resolve_relative_path(p)?;
    }

    let mut args: Vec<String> = vec!["diff".to_string()];
    match mode {
        "unstaged" => {}
        "staged" => args.push("--cached".to_string()),
        "range" => {
            let base = base_ref.ok_or_else(|| {
                OrchestratorError::InvalidInput("base_ref is required when mode is 'range'".into())
            })?;
            let target = target_ref.unwrap_or("HEAD");
            let base_oid = resolve_commit_oid(ctx.root(), base)?;
            let target_oid = resolve_commit_oid(ctx.root(), target)?;
            args.push(format!("{base_oid}..{target_oid}"));
        }
        _ => {
            return Err(OrchestratorError::InvalidInput(format!(
                "invalid diff mode: {mode}"
            )));
        }
    }

    if let Some(p) = path_filter {
        args.push("--".to_string());
        args.push(p.to_string());
    }

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let raw = run_git(ctx.root(), &arg_refs)?;

    let mut lines = Vec::new();
    let mut truncated = false;
    for (idx, line) in raw.lines().enumerate() {
        if idx >= clamped {
            truncated = true;
            break;
        }
        lines.push(line);
    }

    Ok(GitDiffReport {
        mode: mode.to_string(),
        lines_returned: lines.len(),
        truncated,
        diff: lines.join("\n"),
    })
}

/// L2 creates and switches to a decoupled branch; requires a clean working tree.
pub fn git_branch_new(
    ctx: &WorkspaceContext,
    branch_name: &str,
) -> Result<String, OrchestratorError> {
    let trimmed = branch_name.trim();
    if trimmed.len() < 2
        || trimmed.len() > 80
        || trimmed.starts_with('-')
        || matches!(trimmed, "main" | "master" | "HEAD")
        || trimmed.contains(' ')
        || trimmed.contains("..")
    {
        return Err(OrchestratorError::InvalidInput(format!(
            "invalid or reserved branch name: '{branch_name}'"
        )));
    }

    let status = git_status(ctx)?;
    if !status.is_clean {
        return Err(OrchestratorError::InvalidInput(
            "working tree must be clean before creating a new branch".into(),
        ));
    }

    run_git(ctx.root(), &["switch", "-c", trimmed])?;
    Ok(trimmed.to_string())
}

/// L2 stages explicit files, scans for secrets, verifies `PASS` evidence (unless `docs`/`chore`),
/// commits locally (never pushes), and records `COMMIT_CREATED` in SQLite.
pub fn git_commit(
    ctx: &WorkspaceContext,
    store: &mut EventStore,
    files: &[String],
    commit_type: &str,
    summary: &str,
    why: &str,
    proof: &str,
) -> Result<GitCommitReport, OrchestratorError> {
    if files.is_empty() {
        return Err(OrchestratorError::InvalidInput(
            "files list cannot be empty".into(),
        ));
    }
    if !matches!(
        commit_type,
        "feat" | "fix" | "refactor" | "test" | "docs" | "chore"
    ) {
        return Err(OrchestratorError::InvalidInput(format!(
            "invalid commit_type: {commit_type}"
        )));
    }

    let mut expected_set = BTreeSet::new();
    for f in files {
        if matches!(f.as_str(), "." | "*" | "-A" | "--all") {
            return Err(OrchestratorError::InvalidInput(format!(
                "wildcard or blanket staging is prohibited: '{f}'"
            )));
        }
        let abs = ctx.resolve_relative_path(f)?;
        let rel = abs
            .strip_prefix(ctx.root())
            .map_err(|e| OrchestratorError::InvalidInput(e.to_string()))?;
        expected_set.insert(rel.to_string_lossy().replace('\\', "/"));
    }

    let branch = current_branch_name(ctx.root())?;

    // Require valid PASS check for code-bearing commits
    if !matches!(commit_type, "docs" | "chore") {
        let current_fp = compute_functional_fingerprint(ctx, &[])?;
        let events = store.list_events(ctx.workspace_id(), &branch)?;
        let has_valid_pass = events.iter().rev().any(|ev| {
            ev.event_kind == EventKind::ChecksExecuted
                && ev.payload.get("result_kind").and_then(|v| v.as_str()) == Some("PASS")
                && ev
                    .payload
                    .get("fingerprint_valid")
                    .and_then(|v| v.as_bool())
                    == Some(true)
                && ev
                    .payload
                    .get("functional_fingerprint")
                    .and_then(|v| v.as_str())
                    == Some(current_fp.as_str())
        });
        if !has_valid_pass {
            return Err(OrchestratorError::InvalidInput(
                "commit requires a valid PASS CHECKS_EXECUTED event matching current functional_fingerprint".into(),
            ));
        }
    }

    let mut add_args = vec!["add", "--"];
    let file_vec: Vec<String> = expected_set.iter().cloned().collect();
    for f in &file_vec {
        add_args.push(f.as_str());
    }
    run_git(ctx.root(), &add_args)?;

    let cached_names_raw = run_git(ctx.root(), &["diff", "--cached", "--name-only"])?;
    let cached_set: BTreeSet<String> = cached_names_raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| l.replace('\\', "/"))
        .collect();

    if cached_set != expected_set {
        return Err(OrchestratorError::InvalidInput(format!(
            "staged files mismatch: expected {expected_set:?}, found {cached_set:?}"
        )));
    }

    let staged_diff = run_git(ctx.root(), &["diff", "--cached"])?;
    if contains_secret(&staged_diff) {
        return Err(OrchestratorError::ProtectedPath(
            "secret or private key pattern detected in staged diff".into(),
        ));
    }

    let msg = format!(
        "{commit_type}: {}\n\nWhy: {}\nProof: {}",
        summary.trim(),
        why.trim(),
        proof.trim()
    );
    run_git(ctx.root(), &["commit", "-m", &msg])?;
    let commit_hash = head_short_hash(ctx.root());

    let ev = store.append_event(
        ctx.workspace_id(),
        &branch,
        EventKind::CommitCreated,
        &json!({
            "branch": branch,
            "commit_hash": commit_hash,
            "files": file_vec,
        }),
    )?;

    Ok(GitCommitReport {
        branch,
        commit_hash,
        files: file_vec,
        event_id: ev.id,
    })
}

/// L2 rebases current decoupled branch onto `main` (or `master`); requires clean tree.
pub fn git_rebase_main(ctx: &WorkspaceContext) -> Result<String, OrchestratorError> {
    let status = git_status(ctx)?;
    if !status.is_clean {
        return Err(OrchestratorError::InvalidInput(
            "working tree must be clean before rebase".into(),
        ));
    }
    let base = base_branch_name(ctx.root())?;
    if status.branch == base {
        return Err(OrchestratorError::InvalidInput(format!(
            "cannot rebase '{base}' onto itself"
        )));
    }

    if let Err(err) = run_git(ctx.root(), &["rebase", &base]) {
        let _ = run_git(ctx.root(), &["rebase", "--abort"]);
        return Err(err);
    }

    Ok(format!("rebased '{}' onto '{base}'", status.branch))
}

/// L2 fast-forward merges a decoupled branch into `main` (or `master`), optionally deleting it safely (`-d`).
pub fn git_merge_ff(
    ctx: &WorkspaceContext,
    branch_name: &str,
    delete_branch: bool,
) -> Result<String, OrchestratorError> {
    let trimmed = branch_name.trim();
    if matches!(trimmed, "main" | "master" | "HEAD" | "") || trimmed.starts_with('-') {
        return Err(OrchestratorError::InvalidInput(format!(
            "invalid target branch for merge: '{branch_name}'"
        )));
    }

    ensure_local_branch_exists(ctx.root(), trimmed)?;

    let status = git_status(ctx)?;
    if !status.is_clean {
        return Err(OrchestratorError::InvalidInput(
            "working tree must be clean before merge".into(),
        ));
    }

    let base = base_branch_name(ctx.root())?;
    if run_git(ctx.root(), &["merge-base", "--is-ancestor", &base, trimmed]).is_err() {
        return Err(OrchestratorError::InvalidInput(format!(
            "branch '{trimmed}' cannot be fast-forward merged into '{base}'; rebase first"
        )));
    }

    let original_branch = status.branch;
    run_git(ctx.root(), &["switch", &base])?;
    if let Err(err) = run_git(ctx.root(), &["merge", "--ff-only", trimmed]) {
        let _ = run_git(ctx.root(), &["switch", &original_branch]);
        return Err(err);
    }
    if delete_branch {
        run_git(ctx.root(), &["branch", "-d", trimmed])?;
    }

    Ok(format!("merged '{trimmed}' into '{base}' with --ff-only"))
}

/// L0 heuristic language-aware impact analysis between `base_ref` and `target_ref` (or `WORKTREE`).
pub fn git_dep_graph(
    ctx: &WorkspaceContext,
    base_ref: &str,
    target_ref: &str,
    format: &str,
) -> Result<GitDepGraphReport, OrchestratorError> {
    let root = ctx.root();
    let base_oid = resolve_commit_oid(root, base_ref)?;

    let (changed_raw, target_oid_opt) = if target_ref == "WORKTREE" {
        (run_git(root, &["diff", "--name-only", &base_oid])?, None)
    } else {
        let target_oid = resolve_commit_oid(root, target_ref)?;
        let raw = run_git(
            root,
            &["diff", "--name-only", &format!("{base_oid}..{target_oid}")],
        )?;
        (raw, Some(target_oid))
    };

    let modified: BTreeSet<String> = changed_raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| l.replace('\\', "/"))
        .collect();

    let tracked_raw = match &target_oid_opt {
        Some(oid) => run_git(root, &["ls-tree", "-r", "--name-only", oid])?,
        None => run_git(root, &["ls-files"])?,
    };
    let tracked: Vec<String> = tracked_raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| l.replace('\\', "/"))
        .collect();

    let mut parent_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut impacted_children = HashSet::new();
    let mut unresolved = Vec::new();

    for file in &tracked {
        let ext = Path::new(file)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");

        if !matches!(ext, "rs" | "ts" | "tsx" | "js" | "jsx" | "py") {
            if modified.contains(file) {
                unresolved.push(format!(
                    "{file} (unsupported language for heuristic imports)"
                ));
            }
            continue;
        }

        let content_opt = match &target_oid_opt {
            Some(oid) => run_git(root, &["show", &format!("{oid}:{file}")]).ok(),
            None => fs::read_to_string(root.join(file)).ok(),
        };
        let Some(content) = content_opt else {
            continue;
        };

        for mod_file in &modified {
            if mod_file == file {
                continue;
            }
            if file_references_target(&content, ext, mod_file) {
                parent_map
                    .entry(file.clone())
                    .or_default()
                    .insert(mod_file.clone());
                impacted_children.insert(mod_file.clone());
            }
        }
    }

    let parent_impacts: Vec<ParentImpact> = parent_map
        .into_iter()
        .map(|(parent, deps)| ParentImpact {
            parent,
            impacted_by: deps.into_iter().collect(),
        })
        .collect();

    let independent_modified: Vec<String> = modified
        .into_iter()
        .filter(|m| !impacted_children.contains(m))
        .collect();

    let formatted = match format {
        "json" => None,
        "mermaid" => {
            let mut lines = vec!["flowchart LR".to_string()];
            for p in &parent_impacts {
                for dep in &p.impacted_by {
                    lines.push(format!("    \"{dep}\" --> \"{}\"", p.parent));
                }
            }
            Some(lines.join("\n"))
        }
        _ => {
            let mut out = Vec::new();
            for p in &parent_impacts {
                out.push(format!("parent: {}", p.parent));
                for dep in &p.impacted_by {
                    out.push(format!("  <- {dep}"));
                }
            }
            for ind in &independent_modified {
                out.push(format!("independent: {ind}"));
            }
            Some(out.join("\n"))
        }
    };

    Ok(GitDepGraphReport {
        base_ref: base_ref.to_string(),
        target_ref: target_ref.to_string(),
        parent_impacts,
        independent_modified,
        unresolved,
        formatted,
    })
}

fn file_references_target(content: &str, ext: &str, target_path: &str) -> bool {
    let stem = Path::new(target_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if stem.is_empty() || stem == "mod" || stem == "lib" || stem == "index" {
        return false;
    }
    match ext {
        "rs" => {
            content.contains(&format!("mod {stem};"))
                || content.contains(&format!("crate::{stem}"))
                || content.contains(&format!("::{stem}::"))
        }
        "py" => {
            content.contains(&format!("import {stem}")) || content.contains(&format!("from {stem}"))
        }
        "ts" | "tsx" | "js" | "jsx" => {
            content.contains(&format!("/{stem}'"))
                || content.contains(&format!("/{stem}\""))
                || content.contains(&format!("./{stem}"))
        }
        _ => false,
    }
}

fn contains_secret(diff: &str) -> bool {
    let patterns = [
        "PRIVATE KEY-----",
        "AKIA",
        "ghp_",
        "github_pat_",
        "sk_live_",
        "AWS_SECRET_ACCESS_KEY",
    ];
    patterns.iter().any(|p| diff.contains(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fingerprint::compute_functional_fingerprint;
    use tempfile::tempdir;

    fn init_temp_repo() -> (tempfile::TempDir, WorkspaceContext) {
        let base = tempdir().unwrap();
        let proj = base.path().join("repo");
        fs::create_dir_all(&proj).unwrap();

        run_git(&proj, &["init", "-b", "main"]).unwrap();
        run_git(&proj, &["config", "user.name", "Test User"]).unwrap();
        run_git(&proj, &["config", "user.email", "test@example.com"]).unwrap();

        fs::write(proj.join("README.md"), "# repo\n").unwrap();
        run_git(&proj, &["add", "README.md"]).unwrap();
        run_git(&proj, &["commit", "-m", "chore: initial commit"]).unwrap();

        let ctx = WorkspaceContext::new(&proj, &[base.path().to_path_buf()]).unwrap();
        (base, ctx)
    }

    #[test]
    fn status_branch_commit_rebase_and_ff_merge_lifecycle() {
        let (_base, ctx) = init_temp_repo();
        let mut store = EventStore::open_in_memory().unwrap();

        let st = git_status(&ctx).unwrap();
        assert_eq!(st.branch, "main");
        assert!(st.is_clean);

        git_branch_new(&ctx, "feat/demo").unwrap();
        fs::write(ctx.root().join("src_mod.rs"), "pub fn x() {}\n").unwrap();
        fs::write(ctx.root().join("lib.rs"), "mod src_mod;\n").unwrap();

        // Commit code without PASS check is rejected
        let err_no_pass = git_commit(
            &ctx,
            &mut store,
            &["src_mod.rs".into(), "lib.rs".into()],
            "feat",
            "add module",
            "needed for demo",
            "cargo test",
        )
        .unwrap_err();
        assert!(matches!(err_no_pass, OrchestratorError::InvalidInput(_)));

        // Record matching PASS check
        let fp = compute_functional_fingerprint(&ctx, &[]).unwrap();
        store
            .append_event(
                ctx.workspace_id(),
                "feat/demo",
                EventKind::ChecksExecuted,
                &json!({
                    "result_kind": "PASS",
                    "fingerprint_valid": true,
                    "functional_fingerprint": fp
                }),
            )
            .unwrap();

        let commit_rep = git_commit(
            &ctx,
            &mut store,
            &["src_mod.rs".into(), "lib.rs".into()],
            "feat",
            "add module",
            "needed for demo",
            "cargo test ok",
        )
        .unwrap();
        assert_eq!(commit_rep.branch, "feat/demo");

        // Rebase onto main & fast-forward merge back into main
        git_rebase_main(&ctx).unwrap();
        git_merge_ff(&ctx, "feat/demo", true).unwrap();

        let final_st = git_status(&ctx).unwrap();
        assert_eq!(final_st.branch, "main");
        assert!(final_st.is_clean);
        assert_eq!(final_st.local_branches.len(), 1);
    }

    #[test]
    fn commit_blocks_secrets_and_pre_staged_extra_files() {
        let (_base, ctx) = init_temp_repo();
        let mut store = EventStore::open_in_memory().unwrap();

        fs::write(ctx.root().join("extra.md"), "extra\n").unwrap();
        fs::write(ctx.root().join("notes.md"), "notes\n").unwrap();
        run_git(ctx.root(), &["add", "extra.md"]).unwrap();

        // Pre-staged extra file aborts commit
        let err_mismatch = git_commit(
            &ctx,
            &mut store,
            &["notes.md".into()],
            "docs",
            "add notes",
            "doc update",
            "manual review",
        )
        .unwrap_err();
        assert!(matches!(err_mismatch, OrchestratorError::InvalidInput(_)));

        // Clean staging and test secret scanner
        run_git(ctx.root(), &["reset"]).unwrap();
        fs::write(
            ctx.root().join("notes.md"),
            "token=ghp_1234567890abcdef1234567890abcdef\n",
        )
        .unwrap();
        let err_secret = git_commit(
            &ctx,
            &mut store,
            &["notes.md".into()],
            "docs",
            "add secret",
            "test",
            "none",
        )
        .unwrap_err();
        assert!(matches!(err_secret, OrchestratorError::ProtectedPath(_)));
    }

    #[test]
    fn dep_graph_detects_parent_impact_and_unsupported_extensions() {
        let (_base, ctx) = init_temp_repo();
        fs::write(ctx.root().join("helper.rs"), "pub fn h() {}\n").unwrap();
        fs::write(ctx.root().join("main.rs"), "mod helper;\nfn main() {}\n").unwrap();
        fs::write(ctx.root().join("data.txt"), "hello\n").unwrap();
        run_git(ctx.root(), &["add", "helper.rs", "main.rs", "data.txt"]).unwrap();
        run_git(ctx.root(), &["commit", "-m", "feat: add files"]).unwrap();

        fs::write(ctx.root().join("helper.rs"), "pub fn h() -> i32 { 1 }\n").unwrap();
        fs::write(ctx.root().join("data.txt"), "world\n").unwrap();

        let graph = git_dep_graph(&ctx, "HEAD", "WORKTREE", "compact").unwrap();
        assert_eq!(graph.parent_impacts.len(), 1);
        assert_eq!(graph.parent_impacts[0].parent, "main.rs");
        assert_eq!(graph.parent_impacts[0].impacted_by, vec!["helper.rs"]);
        assert_eq!(graph.independent_modified, vec!["data.txt"]);
        assert_eq!(graph.unresolved.len(), 1);
    }

    #[test]
    fn rejects_dash_prefixed_git_refs_and_branches() {
        let (_base, ctx) = init_temp_repo();

        assert!(git_diff(
            &ctx,
            "range",
            Some("--output=/tmp/evil"),
            Some("HEAD"),
            None,
            50
        )
        .is_err());
        assert!(git_dep_graph(&ctx, "--output=/tmp/evil", "WORKTREE", "compact").is_err());
        assert!(git_dep_graph(&ctx, "HEAD", "--output=/tmp/evil", "compact").is_err());
        assert!(git_branch_new(&ctx, "--orphan").is_err());
        assert!(git_merge_ff(&ctx, "--abort", false).is_err());
    }

    #[test]
    fn merge_ff_failure_preserves_original_active_branch() {
        let (_base, ctx) = init_temp_repo();

        git_branch_new(&ctx, "feat/diverged").unwrap();
        fs::write(ctx.root().join("feat.md"), "feat\n").unwrap();
        run_git(ctx.root(), &["add", "feat.md"]).unwrap();
        run_git(ctx.root(), &["commit", "-m", "docs: feat commit"]).unwrap();

        run_git(ctx.root(), &["switch", "main"]).unwrap();
        fs::write(ctx.root().join("main.md"), "main\n").unwrap();
        run_git(ctx.root(), &["add", "main.md"]).unwrap();
        run_git(ctx.root(), &["commit", "-m", "docs: main advance"]).unwrap();

        run_git(ctx.root(), &["switch", "feat/diverged"]).unwrap();
        let err = git_merge_ff(&ctx, "feat/diverged", false).unwrap_err();
        assert!(matches!(err, OrchestratorError::InvalidInput(_)));
        assert_eq!(git_status(&ctx).unwrap().branch, "feat/diverged");
    }

    #[test]
    fn dep_graph_reads_target_ref_content_even_when_checked_out_on_another_branch() {
        let (_base, ctx) = init_temp_repo();

        git_branch_new(&ctx, "feat/target").unwrap();
        fs::write(ctx.root().join("auth.rs"), "pub fn check() {}\n").unwrap();
        fs::write(ctx.root().join("app.rs"), "mod auth;\nfn main() {}\n").unwrap();
        run_git(ctx.root(), &["add", "auth.rs", "app.rs"]).unwrap();
        run_git(ctx.root(), &["commit", "-m", "feat: add auth and app"]).unwrap();

        // Switch back to main (where auth.rs and app.rs do not exist on disk)
        run_git(ctx.root(), &["switch", "main"]).unwrap();
        assert!(!ctx.root().join("app.rs").exists());

        let graph = git_dep_graph(&ctx, "main", "feat/target", "compact").unwrap();
        assert_eq!(graph.parent_impacts.len(), 1);
        assert_eq!(graph.parent_impacts[0].parent, "app.rs");
        assert_eq!(graph.parent_impacts[0].impacted_by, vec!["auth.rs"]);
    }
}

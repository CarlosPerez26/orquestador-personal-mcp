use std::fs::{self, Permissions};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::db::{EventKind, EventStore};
use crate::error::OrchestratorError;
use crate::fingerprint::sha256_bytes;
use crate::fs_comment_review::atomic_write_file;
use crate::orchestrator::{
    active_phase_authorization_from_events, workspace_has_unreviewed_external_changes,
    ActivePhaseAuthorization,
};
use crate::workspace::{normalize_path_str, WorkspaceContext};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[derive(Debug, Clone, Deserialize)]
pub struct EditPatchInput {
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlledWriteResult {
    pub event_id: i64,
    pub auth_id: i64,
    pub phase: String,
    pub op: String,
    pub path: String,
    pub sha256_before: Option<String>,
    pub sha256_after: String,
}

struct PreviousFileState {
    existed: bool,
    bytes: Vec<u8>,
    perms: Permissions,
}

pub fn controlled_write(
    ctx: &WorkspaceContext,
    store: &mut EventStore,
    branch: &str,
    rel_path: &str,
    content: &str,
    expected_sha256: Option<&str>,
) -> Result<ControlledWriteResult, OrchestratorError> {
    let abs = ctx.resolve_relative_path(rel_path)?;
    let norm = normalize_relative(ctx, &abs)?;
    let auth = require_active_authorization(ctx, store, branch, &norm, "write")?;

    let prev = match fs::symlink_metadata(&abs) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(OrchestratorError::SymlinkRejected(norm));
            }
            if !meta.is_file() {
                return Err(OrchestratorError::InvalidInput(format!(
                    "target path is not a regular file: {norm}"
                )));
            }
            let bytes = fs::read(&abs)?;
            let actual_sha = sha256_bytes(&bytes);
            let Some(expected) = expected_sha256 else {
                return Err(OrchestratorError::InvalidInput(format!(
                    "expected_sha256 was null, but file already exists ({norm}, sha256={actual_sha})"
                )));
            };
            if actual_sha != expected {
                return Err(OrchestratorError::InvalidInput(format!(
                    "expected_sha256 mismatch for {norm}: expected {expected}, found {actual_sha}"
                )));
            }
            PreviousFileState {
                existed: true,
                bytes,
                perms: meta.permissions(),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(expected) = expected_sha256 {
                return Err(OrchestratorError::InvalidInput(format!(
                    "expected_sha256 '{expected}' provided, but file does not exist: {norm}"
                )));
            }
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent)?;
            }
            PreviousFileState {
                existed: false,
                bytes: Vec::new(),
                perms: default_file_permissions(),
            }
        }
        Err(e) => return Err(OrchestratorError::Io(e)),
    };

    let sha_before = if prev.existed {
        Some(sha256_bytes(&prev.bytes))
    } else {
        None
    };
    let new_bytes = content.as_bytes();
    let sha_after = sha256_bytes(new_bytes);

    atomic_write_file(&abs, new_bytes, &prev.perms)?;
    persist_write_event_or_rollback(
        ctx, store, branch, &auth, "fs_write", &norm, &abs, &prev, sha_before, sha_after,
    )
}

pub fn controlled_edit(
    ctx: &WorkspaceContext,
    store: &mut EventStore,
    branch: &str,
    rel_path: &str,
    expected_sha256: &str,
    edits: &[EditPatchInput],
) -> Result<ControlledWriteResult, OrchestratorError> {
    if edits.is_empty() {
        return Err(OrchestratorError::InvalidInput(
            "edits cannot be empty".to_string(),
        ));
    }

    let abs = ctx.resolve_relative_path(rel_path)?;
    let norm = normalize_relative(ctx, &abs)?;
    let auth = require_active_authorization(ctx, store, branch, &norm, "edit")?;

    let meta = fs::symlink_metadata(&abs).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            OrchestratorError::InvalidInput(format!("target file does not exist: {norm}"))
        } else {
            OrchestratorError::Io(e)
        }
    })?;
    if meta.file_type().is_symlink() {
        return Err(OrchestratorError::SymlinkRejected(norm));
    }
    if !meta.is_file() {
        return Err(OrchestratorError::InvalidInput(format!(
            "target path is not a regular file: {norm}"
        )));
    }

    let prev_bytes = fs::read(&abs)?;
    let sha_before = sha256_bytes(&prev_bytes);
    if sha_before != expected_sha256 {
        return Err(OrchestratorError::InvalidInput(format!(
            "expected_sha256 mismatch for {norm}: expected {expected_sha256}, found {sha_before}"
        )));
    }

    let mut text = String::from_utf8(prev_bytes.clone()).map_err(|_| {
        OrchestratorError::InvalidInput(format!("target file is not valid UTF-8: {norm}"))
    })?;
    for (idx, patch) in edits.iter().enumerate() {
        if patch.old_text.is_empty() {
            return Err(OrchestratorError::InvalidInput(format!(
                "edit #{idx} old_text cannot be empty"
            )));
        }
        let matches = text.match_indices(&patch.old_text).count();
        if matches == 0 {
            return Err(OrchestratorError::InvalidInput(format!(
                "edit #{idx} old_text not found in {norm}"
            )));
        }
        if matches > 1 {
            return Err(OrchestratorError::InvalidInput(format!(
                "edit #{idx} old_text matched {matches} times in {norm}; must be unique"
            )));
        }
        text = text.replacen(&patch.old_text, &patch.new_text, 1);
    }

    let prev = PreviousFileState {
        existed: true,
        bytes: prev_bytes,
        perms: meta.permissions(),
    };
    let new_bytes = text.as_bytes();
    let sha_after = sha256_bytes(new_bytes);

    atomic_write_file(&abs, new_bytes, &prev.perms)?;
    persist_write_event_or_rollback(
        ctx,
        store,
        branch,
        &auth,
        "fs_edit",
        &norm,
        &abs,
        &prev,
        Some(sha_before),
        sha_after,
    )
}

fn normalize_relative(ctx: &WorkspaceContext, abs: &Path) -> Result<String, OrchestratorError> {
    let rel = abs
        .strip_prefix(ctx.root())
        .map_err(|e| OrchestratorError::InvalidInput(e.to_string()))?;
    Ok(normalize_path_str(rel))
}

fn require_active_authorization(
    ctx: &WorkspaceContext,
    store: &EventStore,
    branch: &str,
    norm_path: &str,
    required_op: &str,
) -> Result<ActivePhaseAuthorization, OrchestratorError> {
    let events = store.list_events(ctx.workspace_id(), branch)?;
    let auth = active_phase_authorization_from_events(&events).ok_or_else(|| {
        OrchestratorError::InvalidInput(
            "no active PHASE_AUTHORIZED exists; request orchestrator_authorize_phase first"
                .to_string(),
        )
    })?;

    if workspace_has_unreviewed_external_changes(ctx, &events)? {
        return Err(OrchestratorError::InvalidInput(
            "workspace has unreviewed external changes; run orchestrator_check_changes and request a new PHASE_AUTHORIZED"
                .to_string(),
        ));
    }

    if !auth.allowed_files.iter().any(|p| p == norm_path) {
        return Err(OrchestratorError::InvalidInput(format!(
            "path '{norm_path}' is not in active PHASE_AUTHORIZED allowed_files"
        )));
    }
    if !auth.allowed_ops.iter().any(|op| op == required_op) {
        return Err(OrchestratorError::InvalidInput(format!(
            "operation '{required_op}' is not in active PHASE_AUTHORIZED allowed_ops"
        )));
    }

    Ok(auth)
}

#[allow(clippy::too_many_arguments)]
fn persist_write_event_or_rollback(
    ctx: &WorkspaceContext,
    store: &mut EventStore,
    branch: &str,
    auth: &ActivePhaseAuthorization,
    op: &str,
    norm_path: &str,
    abs_path: &Path,
    prev: &PreviousFileState,
    sha_before: Option<String>,
    sha_after: String,
) -> Result<ControlledWriteResult, OrchestratorError> {
    let payload = json!({
        "auth_id": auth.auth_id,
        "phase": auth.phase,
        "op": op,
        "path": norm_path,
        "sha256_before": sha_before,
        "sha256_after": sha_after,
    });

    match store.append_event(
        ctx.workspace_id(),
        branch,
        EventKind::WriteApplied,
        &payload,
    ) {
        Ok(ev) => Ok(ControlledWriteResult {
            event_id: ev.id,
            auth_id: auth.auth_id,
            phase: auth.phase.clone(),
            op: op.to_string(),
            path: norm_path.to_string(),
            sha256_before: sha_before,
            sha256_after: sha_after,
        }),
        Err(db_err) => {
            let rollback_res = if prev.existed {
                atomic_write_file(abs_path, &prev.bytes, &prev.perms)
            } else {
                fs::remove_file(abs_path).map_err(OrchestratorError::Io)
            };
            match rollback_res {
                Ok(()) => Err(OrchestratorError::InvalidInput(format!(
                    "failed to persist WRITE_APPLIED in SQLite ({db_err}); disk change was rolled back"
                ))),
                Err(rb_err) => Err(OrchestratorError::InvalidInput(format!(
                    "failed to persist WRITE_APPLIED in SQLite ({db_err}) AND rollback failed ({rb_err}); disk state may be modified without event"
                ))),
            }
        }
    }
}

#[cfg(unix)]
fn default_file_permissions() -> Permissions {
    Permissions::from_mode(0o644)
}

#[cfg(not(unix))]
fn default_file_permissions() -> Permissions {
    fs::metadata(std::env::current_exe().unwrap_or_else(|_| Path::new(".").to_path_buf()))
        .map(|m| m.permissions())
        .unwrap_or_else(|_| unreachable!())
}

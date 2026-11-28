use std::fs;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::OrchestratorError;

/// Validated workspace boundary anchored to an explicitly allowed root directory.
#[derive(Debug, Clone)]
pub struct WorkspaceContext {
    root: PathBuf,
    workspace_id: String,
}

impl WorkspaceContext {
    /// Creates a new `WorkspaceContext` if `workspace_path` is inside one of `allowed_roots`.
    pub fn new(
        workspace_path: &Path,
        allowed_roots: &[PathBuf],
    ) -> Result<Self, OrchestratorError> {
        if allowed_roots.is_empty() {
            return Err(OrchestratorError::InvalidRoot(
                "at least one allowed root is required".to_string(),
            ));
        }

        let canonical_ws = fs::canonicalize(workspace_path).map_err(|_| {
            OrchestratorError::PathOutsideWorkspace(workspace_path.display().to_string())
        })?;

        if !canonical_ws.is_dir() {
            return Err(OrchestratorError::PathOutsideWorkspace(
                canonical_ws.display().to_string(),
            ));
        }

        let mut authorized = false;
        for root in allowed_roots {
            let canonical_root = fs::canonicalize(root)
                .map_err(|e| OrchestratorError::InvalidRoot(format!("{}: {e}", root.display())))?;
            if canonical_ws.starts_with(&canonical_root) {
                authorized = true;
                break;
            }
        }

        if !authorized {
            return Err(OrchestratorError::PathOutsideWorkspace(
                canonical_ws.display().to_string(),
            ));
        }

        let normalized = normalize_path_str(&canonical_ws);
        let mut hasher = Sha256::new();
        hasher.update(normalized.as_bytes());
        let workspace_id = hex::encode(hasher.finalize());

        Ok(Self {
            root: canonical_ws,
            workspace_id,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    /// Resolves a relative path inside the workspace, rejecting traversal, protected files, and symlinks.
    pub fn resolve_relative_path(&self, rel: &str) -> Result<PathBuf, OrchestratorError> {
        self.resolve_relative_internal(rel, false)
    }

    /// Resolves a declared input path for fingerprinting only, still rejecting traversal, `.git`, and symlinks,
    /// while permitting `.env` / `.env.*` so their existence/hash can be tracked without exposing content.
    pub fn resolve_fingerprint_input_path(&self, rel: &str) -> Result<PathBuf, OrchestratorError> {
        self.resolve_relative_internal(rel, true)
    }

    fn resolve_relative_internal(
        &self,
        rel: &str,
        allow_env_files: bool,
    ) -> Result<PathBuf, OrchestratorError> {
        if rel.trim().is_empty() {
            return Err(OrchestratorError::InvalidInput(
                "relative path cannot be empty".to_string(),
            ));
        }

        let rel_path = Path::new(rel);
        if rel_path.is_absolute() {
            return Err(OrchestratorError::PathOutsideWorkspace(rel.to_string()));
        }

        let mut clean_parts = Vec::new();
        for comp in rel_path.components() {
            match comp {
                Component::Normal(seg) => {
                    let s = seg.to_string_lossy();
                    let is_env = s == ".env" || s.starts_with(".env.");
                    if s == ".git" || (is_env && !allow_env_files) {
                        return Err(OrchestratorError::ProtectedPath(rel.to_string()));
                    }
                    clean_parts.push(seg);
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(OrchestratorError::PathOutsideWorkspace(rel.to_string()));
                }
            }
        }

        if clean_parts.is_empty() {
            return Err(OrchestratorError::InvalidInput(
                "relative path resolves to workspace root".to_string(),
            ));
        }

        let mut current = self.root.clone();
        for part in clean_parts {
            current.push(part);
            if let Ok(meta) = fs::symlink_metadata(&current) {
                if meta.file_type().is_symlink() {
                    return Err(OrchestratorError::SymlinkRejected(
                        current.display().to_string(),
                    ));
                }
            }
        }

        Ok(current)
    }
}

/// Normalizes path separators to `/` for portable workspace IDs and deterministic fingerprints.
pub fn normalize_path_str(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    #[test]
    fn accepts_workspace_inside_allowed_root() {
        let base = tempdir().unwrap();
        let project = base.path().join("demo");
        fs::create_dir_all(&project).unwrap();

        let ctx = WorkspaceContext::new(&project, &[base.path().to_path_buf()]).unwrap();
        assert_eq!(ctx.root(), fs::canonicalize(&project).unwrap());
        assert_eq!(ctx.workspace_id().len(), 64);
    }

    #[test]
    fn rejects_workspace_outside_allowed_root() {
        let allowed = tempdir().unwrap();
        let outside = tempdir().unwrap();

        let err =
            WorkspaceContext::new(outside.path(), &[allowed.path().to_path_buf()]).unwrap_err();
        assert!(matches!(err, OrchestratorError::PathOutsideWorkspace(_)));
    }

    #[test]
    fn rejects_traversal_absolute_and_protected_paths() {
        let base = tempdir().unwrap();
        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();

        assert!(matches!(
            ctx.resolve_relative_path("../secret.txt").unwrap_err(),
            OrchestratorError::PathOutsideWorkspace(_)
        ));
        assert!(matches!(
            ctx.resolve_relative_path("/etc/passwd").unwrap_err(),
            OrchestratorError::PathOutsideWorkspace(_)
        ));
        assert!(matches!(
            ctx.resolve_relative_path(".git/config").unwrap_err(),
            OrchestratorError::ProtectedPath(_)
        ));
        assert!(matches!(
            ctx.resolve_relative_path(".env").unwrap_err(),
            OrchestratorError::ProtectedPath(_)
        ));
        assert!(matches!(
            ctx.resolve_relative_path(".env.local").unwrap_err(),
            OrchestratorError::ProtectedPath(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape_inside_workspace() {
        let base = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let link_path = base.path().join("escape");
        symlink(outside.path(), &link_path).unwrap();

        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();
        let err = ctx.resolve_relative_path("escape/file.rs").unwrap_err();
        assert!(matches!(err, OrchestratorError::SymlinkRejected(_)));
    }
}

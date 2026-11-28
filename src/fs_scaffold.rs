use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::path::PathBuf;

use crate::error::OrchestratorError;
use crate::workspace::WorkspaceContext;

/// Metadata returned for each empty file created by `scaffold_empty_files`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaffoldedFile {
    pub relative_path: String,
    pub bytes: u64,
}

/// Pre-validates a batch of paths atomically and creates strictly empty (0-byte) files.
/// Fails before writing anything if any path is invalid, protected, duplicated, or already exists.
/// If a write error occurs mid-batch, performs best-effort rollback of newly created files and
/// empty directories without touching pre-existing entries.
pub fn scaffold_empty_files(
    ctx: &WorkspaceContext,
    paths: &[String],
) -> Result<Vec<ScaffoldedFile>, OrchestratorError> {
    if paths.is_empty() {
        return Err(OrchestratorError::InvalidInput(
            "paths list cannot be empty".to_string(),
        ));
    }

    let mut seen = HashSet::new();
    let mut resolved: Vec<(String, PathBuf)> = Vec::with_capacity(paths.len());

    for rel in paths {
        let abs = ctx.resolve_relative_path(rel)?;
        if !seen.insert(abs.clone()) {
            return Err(OrchestratorError::InvalidInput(format!(
                "duplicate path in batch: {rel}"
            )));
        }
        if fs::symlink_metadata(&abs).is_ok() {
            return Err(OrchestratorError::FileAlreadyExists(rel.clone()));
        }
        resolved.push((rel.clone(), abs));
    }

    let mut created = Vec::with_capacity(resolved.len());
    let mut created_paths: Vec<PathBuf> = Vec::with_capacity(resolved.len());
    let mut created_dirs: Vec<PathBuf> = Vec::new();

    for (rel, abs) in resolved {
        let create_result = (|| -> Result<(), OrchestratorError> {
            if let Some(parent) = abs.parent() {
                let mut missing_dirs = Vec::new();
                let mut cur = parent;
                while cur != ctx.root() && !cur.exists() {
                    missing_dirs.push(cur.to_path_buf());
                    match cur.parent() {
                        Some(p) => cur = p,
                        None => break,
                    }
                }
                fs::create_dir_all(parent)?;
                for dir in missing_dirs.into_iter().rev() {
                    created_dirs.push(dir);
                }
            }
            OpenOptions::new().write(true).create_new(true).open(&abs)?;
            Ok(())
        })();

        if let Err(err) = create_result {
            for path in created_paths.iter().rev() {
                let _ = fs::remove_file(path);
            }
            for dir in created_dirs.iter().rev() {
                let _ = fs::remove_dir(dir);
            }
            return Err(err);
        }

        created_paths.push(abs);
        created.push(ScaffoldedFile {
            relative_path: rel,
            bytes: 0,
        });
    }

    Ok(created)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn scaffolds_empty_files_in_batch() {
        let base = tempdir().unwrap();
        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();

        let res = scaffold_empty_files(
            &ctx,
            &["src/lib.rs".to_string(), "tests/core_test.rs".to_string()],
        )
        .unwrap();

        assert_eq!(res.len(), 2);
        assert_eq!(
            fs::metadata(base.path().join("src/lib.rs")).unwrap().len(),
            0
        );
        assert_eq!(
            fs::metadata(base.path().join("tests/core_test.rs"))
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn batch_is_atomic_when_one_file_already_exists() {
        let base = tempdir().unwrap();
        fs::write(base.path().join("existing.rs"), "fn main() {}").unwrap();
        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();

        let err = scaffold_empty_files(
            &ctx,
            &["new_file.rs".to_string(), "existing.rs".to_string()],
        )
        .unwrap_err();

        assert!(matches!(err, OrchestratorError::FileAlreadyExists(_)));
        assert!(!base.path().join("new_file.rs").exists());
    }

    #[test]
    fn rejects_protected_or_duplicate_paths() {
        let base = tempdir().unwrap();
        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();

        assert!(matches!(
            scaffold_empty_files(&ctx, &[".env".to_string()]).unwrap_err(),
            OrchestratorError::ProtectedPath(_)
        ));
        assert!(matches!(
            scaffold_empty_files(&ctx, &["a.rs".to_string(), "./a.rs".to_string()]).unwrap_err(),
            OrchestratorError::InvalidInput(_)
        ));
    }

    #[test]
    fn rolls_back_created_files_when_later_creation_fails() {
        let base = tempdir().unwrap();
        let blocker = base.path().join("blocker_file");
        fs::write(&blocker, "keep me").unwrap();
        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();

        let err = scaffold_empty_files(
            &ctx,
            &[
                "nested/dir/created_first.rs".to_string(),
                "blocker_file/child.rs".to_string(),
            ],
        )
        .unwrap_err();

        assert!(matches!(err, OrchestratorError::Io(_)));
        assert!(!base.path().join("nested/dir/created_first.rs").exists());
        assert!(!base.path().join("nested").exists());
        assert_eq!(fs::read_to_string(&blocker).unwrap(), "keep me");
    }
}

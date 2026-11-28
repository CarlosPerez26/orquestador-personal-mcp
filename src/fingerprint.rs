use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::error::OrchestratorError;
use crate::workspace::{normalize_path_str, WorkspaceContext};

const VOLATILE_DIRS: &[&str] = &[".git", "target", "node_modules"];
const REVIEW_PREFIXES: &[&str] = &[
    "// REVIEW:",
    "// REVIEW [",
    "# REVIEW:",
    "# REVIEW [",
    "-- REVIEW:",
    "-- REVIEW [",
    "/* REVIEW:",
    "/* REVIEW [",
    "<!-- REVIEW:",
    "<!-- REVIEW [",
];

/// Computes the physical SHA-256 hex digest of raw bytes.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Returns true if a line is an exact `REVIEW:` annotation comment line.
pub fn is_review_annotation_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    REVIEW_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

/// Strips `REVIEW:` annotation lines so functional checks remain valid across review comments.
pub fn strip_review_lines(bytes: &[u8]) -> Vec<u8> {
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            let mut out = String::with_capacity(text.len());
            for line in text.split_inclusive('\n') {
                if !is_review_annotation_line(line) {
                    out.push_str(line);
                }
            }
            out.into_bytes()
        }
        Err(_) => bytes.to_vec(),
    }
}

/// Computes a deterministic SHA-256 filesystem fingerprint of the workspace.
/// Note: currently walks the filesystem directly (Git `HEAD`, staged index, and `.gitignore`
/// integration will be added alongside the Git/checks module).
/// - Lexicographical path order with `/` separators
/// - Distinguishes missing vs empty (0-byte) files
/// - Includes executable bit (Unix) and symlink targets
/// - Excludes volatile directories (`.git`, `target`, `node_modules`) and `*.db*` files
/// - Strips exact `REVIEW:` annotation lines from text files
/// - Includes existence/hash of declared local inputs without storing secrets
pub fn compute_functional_fingerprint(
    ctx: &WorkspaceContext,
    declared_ignored_inputs: &[String],
) -> Result<String, OrchestratorError> {
    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    collect_dir_entries(ctx.root(), ctx.root(), &mut entries)?;

    for rel in declared_ignored_inputs {
        let abs = ctx.resolve_relative_path(rel)?;
        let key = format!("declared:{}", rel.replace('\\', "/"));
        match fs::symlink_metadata(&abs) {
            Ok(meta) if meta.is_file() => {
                let bytes = fs::read(&abs)?;
                entries.insert(
                    key,
                    format!("file:{}:{}", bytes.len(), sha256_bytes(&bytes)),
                );
            }
            Ok(_) => {
                entries.insert(key, "other".to_string());
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                entries.insert(key, "missing".to_string());
            }
            Err(e) => {
                return Err(OrchestratorError::Io(e));
            }
        }
    }

    let mut hasher = Sha256::new();
    for (path, digest) in entries {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(digest.as_bytes());
        hasher.update(b"\n");
    }

    Ok(hex::encode(hasher.finalize()))
}

fn collect_dir_entries(
    root: &Path,
    dir: &Path,
    entries: &mut BTreeMap<String, String>,
) -> Result<(), OrchestratorError> {
    let mut children: Vec<_> = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    children.sort_by_key(|e| e.file_name());

    for entry in children {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;

        if meta.is_dir() {
            if VOLATILE_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            collect_dir_entries(root, &path, entries)?;
            continue;
        }

        if is_volatile_db_file(&name_str) {
            continue;
        }

        let rel = path
            .strip_prefix(root)
            .map_err(|e| OrchestratorError::InvalidInput(e.to_string()))?;
        let key = normalize_path_str(rel);

        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path)?;
            entries.insert(key, format!("symlink:{}", normalize_path_str(&target)));
        } else if meta.is_file() {
            let raw = fs::read(&path)?;
            let functional = strip_review_lines(&raw);
            let mode = executable_mode_bits(&meta);
            entries.insert(
                key,
                format!(
                    "file:mode={mode:o}:len={}:{}",
                    functional.len(),
                    sha256_bytes(&functional)
                ),
            );
        }
    }

    Ok(())
}

#[cfg(unix)]
fn executable_mode_bits(meta: &fs::Metadata) -> u32 {
    meta.permissions().mode() & 0o111
}

#[cfg(not(unix))]
fn executable_mode_bits(_meta: &fs::Metadata) -> u32 {
    0
}

fn is_volatile_db_file(name: &str) -> bool {
    name.ends_with(".db")
        || name.ends_with(".db-wal")
        || name.ends_with(".db-shm")
        || name.ends_with(".sqlite")
        || name.ends_with(".sqlite3")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn fingerprint_is_deterministic_and_ignores_review_lines() {
        let base = tempdir().unwrap();
        let file = base.path().join("main.rs");
        fs::write(&file, "fn main() {\n    println!(\"hi\");\n}\n").unwrap();

        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();
        let fp1 = compute_functional_fingerprint(&ctx, &[]).unwrap();
        let fp2 = compute_functional_fingerprint(&ctx, &[]).unwrap();
        assert_eq!(fp1, fp2);

        fs::write(
            &file,
            "// REVIEW [test:run_1]: Fix greeting message\nfn main() {\n    println!(\"hi\");\n}\n",
        )
        .unwrap();
        let fp_with_review = compute_functional_fingerprint(&ctx, &[]).unwrap();
        assert_eq!(fp1, fp_with_review);

        fs::write(
            &file,
            "// REVIEW [test:run_1]: Fix greeting message\nfn main() {\n    println!(\"bye\");\n}\n",
        )
        .unwrap();
        let fp_modified = compute_functional_fingerprint(&ctx, &[]).unwrap();
        assert_ne!(fp1, fp_modified);
    }

    #[test]
    fn distinguishes_missing_from_empty_and_tracks_declared_ignored_inputs() {
        let base = tempdir().unwrap();
        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();

        let fp_missing =
            compute_functional_fingerprint(&ctx, &["local.config.json".to_string()]).unwrap();

        fs::write(base.path().join("empty.rs"), "").unwrap();
        let fp_empty_file =
            compute_functional_fingerprint(&ctx, &["local.config.json".to_string()]).unwrap();
        assert_ne!(fp_missing, fp_empty_file);

        fs::write(base.path().join("local.config.json"), "{\"port\":3000}\n").unwrap();
        let fp_with_input =
            compute_functional_fingerprint(&ctx, &["local.config.json".to_string()]).unwrap();
        assert_ne!(fp_empty_file, fp_with_input);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_traversal_protected_and_symlink_in_declared_ignored_inputs() {
        use std::os::unix::fs::symlink;

        let base = tempdir().unwrap();
        let outside = tempdir().unwrap();
        symlink(outside.path(), base.path().join("escape")).unwrap();
        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();

        assert!(matches!(
            compute_functional_fingerprint(&ctx, &["../outside.txt".to_string()]).unwrap_err(),
            OrchestratorError::PathOutsideWorkspace(_)
        ));
        assert!(matches!(
            compute_functional_fingerprint(&ctx, &[".env.local".to_string()]).unwrap_err(),
            OrchestratorError::ProtectedPath(_)
        ));
        assert!(matches!(
            compute_functional_fingerprint(&ctx, &["escape/file.txt".to_string()]).unwrap_err(),
            OrchestratorError::SymlinkRejected(_)
        ));
    }

    #[test]
    fn propagates_non_not_found_error_for_declared_ignored_input() {
        let base = tempdir().unwrap();
        fs::write(base.path().join("regular_file"), "content").unwrap();
        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();

        let err = compute_functional_fingerprint(&ctx, &["regular_file/child.txt".to_string()])
            .unwrap_err();
        assert!(matches!(err, OrchestratorError::Io(_)));
    }
}

use std::collections::HashSet;
use std::fs::{self, OpenOptions, Permissions};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::db::{EventKind, EventStore};
use crate::error::OrchestratorError;
use crate::fingerprint::{compute_functional_fingerprint, is_review_annotation_line};
use crate::workspace::WorkspaceContext;

/// Supported evidence categories for `fs_comment_review`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceType {
    Test,
    Documentation,
    StaticAnalysis,
    Contract,
}

impl EvidenceType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Documentation => "documentation",
            Self::StaticAnalysis => "static_analysis",
            Self::Contract => "contract",
        }
    }
}

/// Single review annotation item targeting a 1-indexed line in an existing file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewCommentInput {
    pub line: usize,
    pub evidence_type: EvidenceType,
    pub evidence_ref: String,
    pub reason: String,
}

/// Metadata returned for each inserted `REVIEW:` annotation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsertedReview {
    pub line: usize,
    pub comment_line: String,
    pub event_id: i64,
}

#[derive(Debug, Clone, Copy)]
enum CommentStyle {
    LinePrefix(&'static str),
    HtmlComment,
}

impl CommentStyle {
    fn format_review(&self, indent: &str, item: &ReviewCommentInput, eol: &str) -> String {
        let tag = format!(
            "REVIEW [{}:{}]: {}",
            item.evidence_type.as_str(),
            item.evidence_ref.trim(),
            item.reason.trim()
        );
        match self {
            Self::LinePrefix(prefix) => format!("{indent}{prefix} {tag}{eol}"),
            Self::HtmlComment => format!("{indent}<!-- {tag} -->{eol}"),
        }
    }
}

/// Inserts evidence-linked `REVIEW:` comments above target lines without altering existing code
/// or line endings (CRLF, LF, or mixed). Preserves original file permissions and persists
/// `REVIEW_ADDED` events in a single SQLite transaction, restoring the file if DB persistence fails.
pub fn insert_review_comments(
    ctx: &WorkspaceContext,
    store: &mut EventStore,
    branch: &str,
    rel_path: &str,
    comments: &[ReviewCommentInput],
) -> Result<Vec<InsertedReview>, OrchestratorError> {
    if comments.is_empty() {
        return Err(OrchestratorError::InvalidInput(
            "comments list cannot be empty".to_string(),
        ));
    }

    let abs_path = ctx.resolve_relative_path(rel_path)?;
    let meta = fs::symlink_metadata(&abs_path)?;
    if !meta.is_file() {
        return Err(OrchestratorError::InvalidInput(format!(
            "target path is not a regular file: {rel_path}"
        )));
    }
    let orig_perms = meta.permissions();

    let style = comment_style_for_path(&abs_path)?;
    let raw_bytes = fs::read(&abs_path)?;
    let raw = std::str::from_utf8(&raw_bytes).map_err(|e| {
        OrchestratorError::InvalidInput(format!("target file must be valid UTF-8: {e}"))
    })?;

    let mut lines: Vec<String> = raw.split_inclusive('\n').map(ToString::to_string).collect();
    if lines.is_empty() {
        return Err(OrchestratorError::ReviewRejected(
            "cannot annotate an empty file".to_string(),
        ));
    }

    let current_fp = compute_functional_fingerprint(ctx, &[])?;
    let events = store.list_events(ctx.workspace_id(), branch)?;

    let mut seen_lines = HashSet::new();
    for item in comments {
        if item.line == 0 || item.line > lines.len() {
            return Err(OrchestratorError::InvalidInput(format!(
                "line {} out of bounds (1..={})",
                item.line,
                lines.len()
            )));
        }
        if !seen_lines.insert(item.line) {
            return Err(OrchestratorError::InvalidInput(format!(
                "duplicate target line in batch: {}",
                item.line
            )));
        }

        validate_comment_text(&item.evidence_ref, &item.reason)?;
        validate_evidence_ref(item, &events, &current_fp)?;

        let target_line = &lines[item.line - 1];
        if is_review_annotation_line(target_line) {
            return Err(OrchestratorError::ReviewRejected(format!(
                "line {} already contains a REVIEW annotation",
                item.line
            )));
        }
        if item.line > 1 && is_review_annotation_line(&lines[item.line - 2]) {
            return Err(OrchestratorError::ReviewRejected(format!(
                "line {} already has an adjacent REVIEW annotation above it",
                item.line
            )));
        }
    }

    let mut sorted: Vec<ReviewCommentInput> = comments.to_vec();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.line));

    let mut planned_inserts = Vec::with_capacity(sorted.len());
    for item in sorted {
        let target_line = &lines[item.line - 1];
        let indent: String = target_line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let eol = if target_line.ends_with("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let formatted_with_eol = style.format_review(&indent, &item, eol);
        let formatted_trimmed = formatted_with_eol
            .trim_end_matches(&['\r', '\n'][..])
            .to_string();
        lines.insert(item.line - 1, formatted_with_eol);
        planned_inserts.push((item, formatted_trimmed));
    }

    let new_content = lines.concat();
    atomic_write_file(&abs_path, new_content.as_bytes(), &orig_perms)?;

    let batch_items: Vec<(EventKind, serde_json::Value)> = planned_inserts
        .iter()
        .rev()
        .map(|(item, _)| {
            (
                EventKind::ReviewAdded,
                json!({
                    "file": rel_path.replace('\\', "/"),
                    "line": item.line,
                    "evidence_type": item.evidence_type.as_str(),
                    "evidence_ref": item.evidence_ref.trim(),
                    "reason": item.reason.trim(),
                    "functional_fingerprint": current_fp,
                }),
            )
        })
        .collect();

    let persisted = match store.append_events_batch(ctx.workspace_id(), branch, &batch_items) {
        Ok(records) => records,
        Err(db_err) => {
            let restore_status = match atomic_write_file(&abs_path, &raw_bytes, &orig_perms) {
                Ok(()) => "file restored to original bytes".to_string(),
                Err(restore_err) => format!("rollback restore also failed: {restore_err}"),
            };
            return Err(OrchestratorError::ReviewRejected(format!(
                "failed to persist REVIEW_ADDED events ({db_err}); {restore_status}"
            )));
        }
    };

    let results = planned_inserts
        .into_iter()
        .rev()
        .zip(persisted)
        .map(|((item, formatted), ev)| InsertedReview {
            line: item.line,
            comment_line: formatted,
            event_id: ev.id,
        })
        .collect();

    Ok(results)
}

fn comment_style_for_path(path: &Path) -> Result<CommentStyle, OrchestratorError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            OrchestratorError::InvalidInput("target file must have a supported extension".into())
        })?;

    match ext.as_str() {
        "rs" | "ts" | "tsx" | "js" | "jsx" | "go" | "c" | "h" | "cpp" | "hpp" | "java" | "kt"
        | "swift" => Ok(CommentStyle::LinePrefix("//")),
        "py" | "sh" | "bash" | "toml" | "yaml" | "yml" | "rb" => Ok(CommentStyle::LinePrefix("#")),
        "sql" | "lua" => Ok(CommentStyle::LinePrefix("--")),
        "md" | "html" | "xml" | "svelte" => Ok(CommentStyle::HtmlComment),
        _ => Err(OrchestratorError::InvalidInput(format!(
            "unsupported file extension for review comments: .{ext}"
        ))),
    }
}

fn validate_comment_text(evidence_ref: &str, reason: &str) -> Result<(), OrchestratorError> {
    let ref_trimmed = evidence_ref.trim();
    let reason_trimmed = reason.trim();

    if ref_trimmed.is_empty() {
        return Err(OrchestratorError::ReviewRejected(
            "evidence_ref cannot be empty".to_string(),
        ));
    }
    if reason_trimmed.len() < 8 {
        return Err(OrchestratorError::ReviewRejected(
            "reason is too short; explain what is wrong and what to fix".to_string(),
        ));
    }
    if ref_trimmed.contains('\n')
        || ref_trimmed.contains('\r')
        || reason_trimmed.contains('\n')
        || reason_trimmed.contains('\r')
    {
        return Err(OrchestratorError::ReviewRejected(
            "newlines are not allowed in review comments".to_string(),
        ));
    }
    if contains_code_snippet(reason_trimmed) {
        return Err(OrchestratorError::ReviewRejected(
            "code snippets are not allowed inside REVIEW comments".to_string(),
        ));
    }
    Ok(())
}

fn contains_code_snippet(text: &str) -> bool {
    if text.contains('`')
        || text.contains('{')
        || text.contains('}')
        || text.contains(';')
        || text.contains("=>")
    {
        return true;
    }

    let lower = text.to_ascii_lowercase();
    ["fn ", "def ", "function ", "class ", "let mut "]
        .iter()
        .any(|kw| lower.contains(kw))
}

fn validate_evidence_ref(
    item: &ReviewCommentInput,
    events: &[crate::db::EventRecord],
    current_fp: &str,
) -> Result<(), OrchestratorError> {
    let reference = item.evidence_ref.trim();
    match item.evidence_type {
        EvidenceType::Test | EvidenceType::StaticAnalysis => {
            let matching = events.iter().rev().find(|ev| {
                ev.event_kind == EventKind::ChecksExecuted
                    && (ev.id.to_string() == reference
                        || format!("run_{}", ev.id) == reference
                        || ev.payload.get("check_ref").and_then(|v| v.as_str()) == Some(reference))
            });

            let Some(ev) = matching else {
                return Err(OrchestratorError::ReviewRejected(format!(
                    "no recorded CHECKS_EXECUTED evidence matching '{reference}'"
                )));
            };

            let recorded_fp = ev
                .payload
                .get("functional_fingerprint")
                .and_then(|v| v.as_str());
            if recorded_fp != Some(current_fp) {
                return Err(OrchestratorError::ReviewRejected(format!(
                    "evidence '{reference}' fingerprint does not match current functional state"
                )));
            }
            Ok(())
        }
        EvidenceType::Documentation => {
            let has_version_and_section = reference.contains('@') && reference.contains('#');
            if !has_version_and_section {
                return Err(OrchestratorError::ReviewRejected(
                    "documentation evidence_ref must identify source@version#section".to_string(),
                ));
            }
            Ok(())
        }
        EvidenceType::Contract => {
            let matches_checkpoint = events.iter().any(|ev| {
                ev.event_kind == EventKind::CheckpointCreated
                    && (ev.id.to_string() == reference
                        || format!("checkpoint_{}", ev.id) == reference)
            });
            let matches_contract_ref =
                reference.starts_with("contract:") || reference.starts_with("README#");
            if !matches_checkpoint && !matches_contract_ref {
                return Err(OrchestratorError::ReviewRejected(format!(
                    "contract evidence_ref '{reference}' must match a CHECKPOINT_CREATED event or contract/README section"
                )));
            }
            Ok(())
        }
    }
}

pub(crate) fn atomic_write_file(
    target: &Path,
    bytes: &[u8],
    perms: &Permissions,
) -> Result<(), OrchestratorError> {
    let parent = target.parent().ok_or_else(|| {
        OrchestratorError::InvalidInput("target file has no parent directory".to_string())
    })?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| OrchestratorError::InvalidInput("invalid target file name".to_string()))?;

    let tmp_path = parent.join(format!(".{file_name}.review.tmp.{}", std::process::id()));
    let write_res = (|| -> Result<(), std::io::Error> {
        let mut tmp = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        tmp.write_all(bytes)?;
        tmp.sync_all()?;
        drop(tmp);
        fs::set_permissions(&tmp_path, perms.clone())?;
        replace_existing_file(&tmp_path, target)?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(OrchestratorError::Io(e));
    }

    Ok(())
}

#[cfg(not(windows))]
fn replace_existing_file(tmp_path: &Path, target: &Path) -> std::io::Result<()> {
    fs::rename(tmp_path, target)
}

#[cfg(windows)]
fn replace_existing_file(tmp_path: &Path, target: &Path) -> std::io::Result<()> {
    let backup = target.with_extension(format!("review.bak.{}", std::process::id()));
    if target.exists() {
        fs::rename(target, &backup)?;
    }
    match fs::rename(tmp_path, target) {
        Ok(()) => {
            let _ = fs::remove_file(&backup);
            Ok(())
        }
        Err(replace_err) => {
            if backup.exists() {
                if let Err(restore_err) = fs::rename(&backup, target) {
                    return Err(std::io::Error::new(
                        restore_err.kind(),
                        format!(
                            "failed to replace target ({replace_err}); failed to restore backup at {} ({restore_err})",
                            backup.display()
                        ),
                    ));
                }
            }
            Err(replace_err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn inserts_comments_bottom_up_without_altering_code_or_functional_fingerprint() {
        let base = tempdir().unwrap();
        let file = base.path().join("auth.rs");
        fs::write(
            &file,
            "fn verify(token: &str) -> bool {\n    let ok = !token.is_empty();\n    ok\n}\n",
        )
        .unwrap();

        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();
        let fp_before = compute_functional_fingerprint(&ctx, &[]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();
        let check_ev = store
            .append_event(
                ctx.workspace_id(),
                "main",
                EventKind::ChecksExecuted,
                &json!({
                    "result_kind": "TEST_FAILURE",
                    "functional_fingerprint": fp_before,
                    "check_ref": "tests::rejects_revoked"
                }),
            )
            .unwrap();

        let inserted = insert_review_comments(
            &ctx,
            &mut store,
            "main",
            "auth.rs",
            &[
                ReviewCommentInput {
                    line: 2,
                    evidence_type: EvidenceType::Test,
                    evidence_ref: format!("run_{}", check_ev.id),
                    reason: "Falta validar si el token fue revocado antes de aceptarlo".into(),
                },
                ReviewCommentInput {
                    line: 3,
                    evidence_type: EvidenceType::Documentation,
                    evidence_ref: "auth-spec@v1#revocation".into(),
                    reason: "Asegurar que el retorno refleje el estado de revocacion".into(),
                },
            ],
        )
        .unwrap();

        assert_eq!(inserted.len(), 2);
        let updated = fs::read_to_string(&file).unwrap();
        assert_eq!(
            updated,
            format!(
                "fn verify(token: &str) -> bool {{\n    // REVIEW [test:run_{}]: Falta validar si el token fue revocado antes de aceptarlo\n    let ok = !token.is_empty();\n    // REVIEW [documentation:auth-spec@v1#revocation]: Asegurar que el retorno refleje el estado de revocacion\n    ok\n}}\n",
                check_ev.id
            )
        );

        let fp_after = compute_functional_fingerprint(&ctx, &[]).unwrap();
        assert_eq!(fp_before, fp_after);

        let events = store.list_events(ctx.workspace_id(), "main").unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[1].event_kind, EventKind::ReviewAdded);
        assert_eq!(events[2].event_kind, EventKind::ReviewAdded);
    }

    #[test]
    fn preserves_crlf_and_mixed_line_endings() {
        let base = tempdir().unwrap();
        let file = base.path().join("mixed.rs");
        let original = "fn a() {}\r\nfn b() {}\nfn c() {}";
        fs::write(&file, original.as_bytes()).unwrap();

        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();

        insert_review_comments(
            &ctx,
            &mut store,
            "main",
            "mixed.rs",
            &[ReviewCommentInput {
                line: 1,
                evidence_type: EvidenceType::Contract,
                evidence_ref: "README#1".into(),
                reason: "Falta documentar el comportamiento de esta funcion".into(),
            }],
        )
        .unwrap();

        let updated = fs::read_to_string(&file).unwrap();
        assert_eq!(
            updated,
            "// REVIEW [contract:README#1]: Falta documentar el comportamiento de esta funcion\r\nfn a() {}\r\nfn b() {}\nfn c() {}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn preserves_existing_file_permissions_on_replacement() {
        use std::os::unix::fs::PermissionsExt;

        let base = tempdir().unwrap();
        let script = base.path().join("run.sh");
        fs::write(&script, "#!/usr/bin/env bash\necho ok\n").unwrap();
        fs::set_permissions(&script, Permissions::from_mode(0o755)).unwrap();

        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();

        insert_review_comments(
            &ctx,
            &mut store,
            "main",
            "run.sh",
            &[ReviewCommentInput {
                line: 2,
                evidence_type: EvidenceType::Contract,
                evidence_ref: "README#3".into(),
                reason: "Validar argumentos antes de imprimir salida".into(),
            }],
        )
        .unwrap();

        let mode = fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn restores_original_file_if_sqlite_persistence_fails() {
        let base = tempdir().unwrap();
        let file = base.path().join("service.rs");
        let original = "fn run() {\r\n    let x = 1;\r\n}\r\n";
        fs::write(&file, original.as_bytes()).unwrap();

        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();
        store.force_read_only_for_test();

        let err = insert_review_comments(
            &ctx,
            &mut store,
            "main",
            "service.rs",
            &[ReviewCommentInput {
                line: 2,
                evidence_type: EvidenceType::Contract,
                evidence_ref: "README#1".into(),
                reason: "Falta validar el valor inicial antes de usarlo".into(),
            }],
        )
        .unwrap_err();

        assert!(matches!(err, OrchestratorError::ReviewRejected(_)));
        assert_eq!(fs::read(&file).unwrap(), original.as_bytes());
    }

    #[test]
    fn rejects_code_snippets_newlines_duplicates_and_unverified_evidence() {
        let base = tempdir().unwrap();
        let file = base.path().join("app.py");
        fs::write(&file, "def run():\n    return True\n").unwrap();

        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();

        let err_ev = insert_review_comments(
            &ctx,
            &mut store,
            "main",
            "app.py",
            &[ReviewCommentInput {
                line: 2,
                evidence_type: EvidenceType::Test,
                evidence_ref: "run_999".into(),
                reason: "El test falla por valor incorrecto".into(),
            }],
        )
        .unwrap_err();
        assert!(matches!(err_ev, OrchestratorError::ReviewRejected(_)));

        let err_code = insert_review_comments(
            &ctx,
            &mut store,
            "main",
            "app.py",
            &[ReviewCommentInput {
                line: 2,
                evidence_type: EvidenceType::Contract,
                evidence_ref: "README#5".into(),
                reason: "Cambia esto por `return False` ahora".into(),
            }],
        )
        .unwrap_err();
        assert!(matches!(err_code, OrchestratorError::ReviewRejected(_)));

        let err_nl = insert_review_comments(
            &ctx,
            &mut store,
            "main",
            "app.py",
            &[ReviewCommentInput {
                line: 2,
                evidence_type: EvidenceType::Contract,
                evidence_ref: "README#5".into(),
                reason: "Primera linea\nreturn False".into(),
            }],
        )
        .unwrap_err();
        assert!(matches!(err_nl, OrchestratorError::ReviewRejected(_)));

        insert_review_comments(
            &ctx,
            &mut store,
            "main",
            "app.py",
            &[ReviewCommentInput {
                line: 2,
                evidence_type: EvidenceType::Contract,
                evidence_ref: "README#5".into(),
                reason: "El retorno debe depender de la validacion previa".into(),
            }],
        )
        .unwrap();

        let err_dup = insert_review_comments(
            &ctx,
            &mut store,
            "main",
            "app.py",
            &[ReviewCommentInput {
                line: 3,
                evidence_type: EvidenceType::Contract,
                evidence_ref: "README#5".into(),
                reason: "Otra observacion en la misma linea".into(),
            }],
        )
        .unwrap_err();
        assert!(matches!(err_dup, OrchestratorError::ReviewRejected(_)));
    }
}

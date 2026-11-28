use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::db::{EventKind, EventRecord, EventStore};
use crate::error::OrchestratorError;
use crate::fingerprint::{compute_functional_fingerprint, sha256_bytes};
use crate::workspace::{normalize_path_str, WorkspaceContext};

const VOLATILE_DIRS: &[&str] = &[".git", "target", "node_modules"];

/// Expected file entry recorded when creating a checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedFileInput {
    pub path: String,
    pub expected_role: String,
}

/// Result returned by `orchestrator_checkpoint`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointCreatedResult {
    pub checkpoint_event_id: i64,
    pub workspace_id: String,
    pub branch: String,
    pub intent: String,
    pub functional_fingerprint: String,
    pub tracked_files_count: usize,
}

/// Heuristic rename detected by matching physical SHA-256 hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferredRename {
    pub from: String,
    pub to: String,
    pub rename_inferred: bool,
}

/// Diff report returned by `orchestrator_check_changes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangesReport {
    pub checkpoint_event_id: i64,
    pub changes_event_id: i64,
    pub modified_expected: Vec<String>,
    pub untouched_expected: Vec<String>,
    pub deleted_expected: Vec<String>,
    pub renamed_expected: Vec<InferredRename>,
    pub renamed_unexpected: Vec<InferredRename>,
    pub unexpected_modified: Vec<String>,
    pub deleted_unexpected: Vec<String>,
    pub untracked_created: Vec<String>,
}

/// Open `REVIEW:` observation projected from `REVIEW_ADDED` / `REVIEW_RESOLVED` events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenReviewProjection {
    pub event_id: i64,
    pub file: String,
    pub line: u64,
    pub evidence_type: String,
    pub evidence_ref: String,
    pub reason: String,
}

/// Latest check execution summary projected from `CHECKS_EXECUTED`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatestCheckProjection {
    pub event_id: i64,
    pub result_kind: String,
    pub recorded_functional_fingerprint: String,
    pub matches_current_functional_state: bool,
}

/// Current state projection returned by `orchestrator_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrchestratorStatus {
    pub workspace_id: String,
    pub branch: String,
    pub total_events: usize,
    pub latest_intent: Option<String>,
    pub latest_checkpoint_id: Option<i64>,
    pub current_functional_fingerprint: String,
    pub open_reviews: Vec<OpenReviewProjection>,
    pub latest_check: Option<LatestCheckProjection>,
}

/// Creates a `CHECKPOINT_CREATED` event capturing intent, expected files, physical hashes, and functional fingerprint.
pub fn create_checkpoint(
    ctx: &WorkspaceContext,
    store: &mut EventStore,
    branch: &str,
    intent: &str,
    expected_files: &[ExpectedFileInput],
) -> Result<CheckpointCreatedResult, OrchestratorError> {
    let intent_trimmed = intent.trim();
    if intent_trimmed.is_empty() {
        return Err(OrchestratorError::InvalidInput(
            "intent cannot be empty".to_string(),
        ));
    }

    let mut seen = HashSet::new();
    let mut normalized_expected = Vec::with_capacity(expected_files.len());
    for entry in expected_files {
        let abs = ctx.resolve_relative_path(&entry.path)?;
        let meta = fs::symlink_metadata(&abs).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                OrchestratorError::InvalidInput(format!(
                    "expected file does not exist: {}",
                    entry.path
                ))
            } else {
                OrchestratorError::Io(e)
            }
        })?;
        if !meta.is_file() {
            return Err(OrchestratorError::InvalidInput(format!(
                "expected path is not a regular file: {}",
                entry.path
            )));
        }

        let rel = abs
            .strip_prefix(ctx.root())
            .map_err(|e| OrchestratorError::InvalidInput(e.to_string()))?;
        let norm = normalize_path_str(rel);
        if !seen.insert(norm.clone()) {
            return Err(OrchestratorError::InvalidInput(format!(
                "duplicate expected file path: {}",
                entry.path
            )));
        }
        if entry.expected_role.trim().is_empty() {
            return Err(OrchestratorError::InvalidInput(format!(
                "expected_role cannot be empty for {}",
                entry.path
            )));
        }
        normalized_expected.push(ExpectedFileInput {
            path: norm,
            expected_role: entry.expected_role.trim().to_string(),
        });
    }

    let snapshot = collect_physical_file_hashes(ctx.root())?;
    let functional_fingerprint = compute_functional_fingerprint(ctx, &[])?;

    let payload = json!({
        "intent": intent_trimmed,
        "expected_files": normalized_expected,
        "snapshot": snapshot,
        "functional_fingerprint": functional_fingerprint,
    });

    let ev = store.append_event(
        ctx.workspace_id(),
        branch,
        EventKind::CheckpointCreated,
        &payload,
    )?;

    Ok(CheckpointCreatedResult {
        checkpoint_event_id: ev.id,
        workspace_id: ctx.workspace_id().to_string(),
        branch: branch.to_string(),
        intent: intent_trimmed.to_string(),
        functional_fingerprint,
        tracked_files_count: snapshot.len(),
    })
}

/// Compares current workspace files against the latest `CHECKPOINT_CREATED` event and emits `CHANGES_DETECTED`.
pub fn check_changes(
    ctx: &WorkspaceContext,
    store: &mut EventStore,
    branch: &str,
) -> Result<ChangesReport, OrchestratorError> {
    let events = store.list_events(ctx.workspace_id(), branch)?;
    let checkpoint = events
        .iter()
        .rev()
        .find(|ev| ev.event_kind == EventKind::CheckpointCreated)
        .ok_or_else(|| {
            OrchestratorError::InvalidInput(
                "no CHECKPOINT_CREATED event found for workspace and branch".to_string(),
            )
        })?;

    let prev_snapshot: BTreeMap<String, String> = checkpoint
        .payload
        .get("snapshot")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .ok_or_else(|| {
            OrchestratorError::InvalidInput("checkpoint event missing valid snapshot".to_string())
        })?;

    let expected_list: Vec<ExpectedFileInput> = checkpoint
        .payload
        .get("expected_files")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let expected_set: HashSet<String> = expected_list.into_iter().map(|e| e.path).collect();

    let curr_snapshot = collect_physical_file_hashes(ctx.root())?;

    let mut disappeared: BTreeMap<String, String> = BTreeMap::new();
    for (path, hash) in &prev_snapshot {
        if !curr_snapshot.contains_key(path) {
            disappeared.insert(path.clone(), hash.clone());
        }
    }

    let mut appeared: BTreeMap<String, String> = BTreeMap::new();
    for (path, hash) in &curr_snapshot {
        if !prev_snapshot.contains_key(path) {
            appeared.insert(path.clone(), hash.clone());
        }
    }

    // Heuristic 1:1 rename inference by matching physical SHA-256 hashes.
    let mut hash_to_appeared: HashMap<String, Vec<String>> = HashMap::new();
    for (path, hash) in &appeared {
        hash_to_appeared
            .entry(hash.clone())
            .or_default()
            .push(path.clone());
    }

    let mut renamed_expected = Vec::new();
    let mut renamed_unexpected = Vec::new();
    let mut matched_disappeared = HashSet::new();
    let mut matched_appeared = HashSet::new();

    for (old_path, old_hash) in &disappeared {
        if let Some(candidates) = hash_to_appeared.get_mut(old_hash) {
            if let Some(new_path) = candidates.pop() {
                matched_disappeared.insert(old_path.clone());
                matched_appeared.insert(new_path.clone());
                let rename = InferredRename {
                    from: old_path.clone(),
                    to: new_path,
                    rename_inferred: true,
                };
                if expected_set.contains(old_path) {
                    renamed_expected.push(rename);
                } else {
                    renamed_unexpected.push(rename);
                }
            }
        }
    }

    let mut modified_expected = Vec::new();
    let mut untouched_expected = Vec::new();
    let mut deleted_expected = Vec::new();
    let mut unexpected_modified = Vec::new();
    let mut deleted_unexpected = Vec::new();
    let mut untracked_created = Vec::new();

    for exp in &expected_set {
        if matched_disappeared.contains(exp) {
            continue;
        }
        match (prev_snapshot.get(exp), curr_snapshot.get(exp)) {
            (Some(old_h), Some(new_h)) => {
                if old_h == new_h {
                    untouched_expected.push(exp.clone());
                } else {
                    modified_expected.push(exp.clone());
                }
            }
            (Some(_), None) => deleted_expected.push(exp.clone()),
            (None, Some(_)) => modified_expected.push(exp.clone()),
            (None, None) => untouched_expected.push(exp.clone()),
        }
    }

    for (path, old_h) in &prev_snapshot {
        if expected_set.contains(path) || matched_disappeared.contains(path) {
            continue;
        }
        match curr_snapshot.get(path) {
            Some(new_h) if new_h != old_h => unexpected_modified.push(path.clone()),
            None => deleted_unexpected.push(path.clone()),
            _ => {}
        }
    }

    for path in appeared.keys() {
        if !expected_set.contains(path) && !matched_appeared.contains(path) {
            untracked_created.push(path.clone());
        }
    }

    modified_expected.sort();
    untouched_expected.sort();
    deleted_expected.sort();
    unexpected_modified.sort();
    deleted_unexpected.sort();
    untracked_created.sort();

    let payload = json!({
        "checkpoint_event_id": checkpoint.id,
        "modified_expected": modified_expected,
        "untouched_expected": untouched_expected,
        "deleted_expected": deleted_expected,
        "renamed_expected": renamed_expected,
        "renamed_unexpected": renamed_unexpected,
        "unexpected_modified": unexpected_modified,
        "deleted_unexpected": deleted_unexpected,
        "untracked_created": untracked_created,
    });

    let ev = store.append_event(
        ctx.workspace_id(),
        branch,
        EventKind::ChangesDetected,
        &payload,
    )?;

    Ok(ChangesReport {
        checkpoint_event_id: checkpoint.id,
        changes_event_id: ev.id,
        modified_expected,
        untouched_expected,
        deleted_expected,
        renamed_expected,
        renamed_unexpected,
        unexpected_modified,
        deleted_unexpected,
        untracked_created,
    })
}

/// Projects current orchestration status from the append-only `EventStore`.
pub fn project_status(
    ctx: &WorkspaceContext,
    store: &EventStore,
    branch: &str,
) -> Result<OrchestratorStatus, OrchestratorError> {
    let events = store.list_events(ctx.workspace_id(), branch)?;
    let current_fp = compute_functional_fingerprint(ctx, &[])?;

    let mut latest_intent = None;
    let mut latest_checkpoint_id = None;
    let mut open_reviews_map: BTreeMap<i64, OpenReviewProjection> = BTreeMap::new();
    let mut latest_check_ev: Option<&EventRecord> = None;

    for ev in &events {
        match ev.event_kind {
            EventKind::CheckpointCreated => {
                latest_checkpoint_id = Some(ev.id);
                if let Some(intent) = ev.payload.get("intent").and_then(Value::as_str) {
                    latest_intent = Some(intent.to_string());
                }
            }
            EventKind::ReviewAdded => {
                if let (Some(file), Some(line), Some(ev_type), Some(ev_ref), Some(reason)) = (
                    ev.payload.get("file").and_then(Value::as_str),
                    ev.payload.get("line").and_then(Value::as_u64),
                    ev.payload.get("evidence_type").and_then(Value::as_str),
                    ev.payload.get("evidence_ref").and_then(Value::as_str),
                    ev.payload.get("reason").and_then(Value::as_str),
                ) {
                    open_reviews_map.insert(
                        ev.id,
                        OpenReviewProjection {
                            event_id: ev.id,
                            file: file.to_string(),
                            line,
                            evidence_type: ev_type.to_string(),
                            evidence_ref: ev_ref.to_string(),
                            reason: reason.to_string(),
                        },
                    );
                }
            }
            EventKind::ReviewResolved => {
                if let Some(resolved_id) = ev.payload.get("review_event_id").and_then(Value::as_i64)
                {
                    open_reviews_map.remove(&resolved_id);
                }
            }
            EventKind::ChecksExecuted => {
                latest_check_ev = Some(ev);
            }
            EventKind::ChangesDetected | EventKind::ScopeAccepted | EventKind::CommitCreated => {}
        }
    }

    let latest_check = latest_check_ev.map(|ev| {
        let recorded_fp = ev
            .payload
            .get("functional_fingerprint")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let result_kind = ev
            .payload
            .get("result_kind")
            .and_then(Value::as_str)
            .unwrap_or("UNKNOWN")
            .to_string();
        LatestCheckProjection {
            event_id: ev.id,
            result_kind,
            matches_current_functional_state: recorded_fp == current_fp,
            recorded_functional_fingerprint: recorded_fp,
        }
    });

    Ok(OrchestratorStatus {
        workspace_id: ctx.workspace_id().to_string(),
        branch: branch.to_string(),
        total_events: events.len(),
        latest_intent,
        latest_checkpoint_id,
        current_functional_fingerprint: current_fp,
        open_reviews: open_reviews_map.into_values().collect(),
        latest_check,
    })
}

fn collect_physical_file_hashes(
    root: &Path,
) -> Result<BTreeMap<String, String>, OrchestratorError> {
    let mut entries = BTreeMap::new();
    walk_physical(root, root, &mut entries)?;
    Ok(entries)
}

fn walk_physical(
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

        if meta.file_type().is_symlink() {
            return Err(OrchestratorError::SymlinkRejected(
                path.display().to_string(),
            ));
        }

        if meta.is_dir() {
            if VOLATILE_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            walk_physical(root, &path, entries)?;
            continue;
        }

        if name_str.ends_with(".db")
            || name_str.ends_with(".db-wal")
            || name_str.ends_with(".db-shm")
            || name_str.ends_with(".sqlite")
            || name_str.ends_with(".sqlite3")
        {
            continue;
        }

        if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| OrchestratorError::InvalidInput(e.to_string()))?;
            let bytes = fs::read(&path)?;
            entries.insert(normalize_path_str(rel), sha256_bytes(&bytes));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn checkpoint_and_check_changes_classify_all_change_categories() {
        let base = tempdir().unwrap();
        fs::write(base.path().join("expected_mod.rs"), "fn a() {}\n").unwrap();
        fs::write(base.path().join("expected_same.rs"), "fn b() {}\n").unwrap();
        fs::write(base.path().join("expected_del.rs"), "fn c() {}\n").unwrap();
        fs::write(
            base.path().join("expected_ren_old.rs"),
            "fn unique_renamed_fn() { let v = 42; }\n",
        )
        .unwrap();
        fs::write(base.path().join("other_mod.rs"), "fn d() {}\n").unwrap();
        fs::write(base.path().join("other_del.rs"), "fn e() {}\n").unwrap();

        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();

        let cp = create_checkpoint(
            &ctx,
            &mut store,
            "main",
            "implement module",
            &[
                ExpectedFileInput {
                    path: "expected_mod.rs".into(),
                    expected_role: "impl".into(),
                },
                ExpectedFileInput {
                    path: "expected_same.rs".into(),
                    expected_role: "impl".into(),
                },
                ExpectedFileInput {
                    path: "expected_del.rs".into(),
                    expected_role: "impl".into(),
                },
                ExpectedFileInput {
                    path: "expected_ren_old.rs".into(),
                    expected_role: "impl".into(),
                },
            ],
        )
        .unwrap();
        assert_eq!(cp.tracked_files_count, 6);

        // Apply consumer changes
        fs::write(
            base.path().join("expected_mod.rs"),
            "fn a() { let x = 1; }\n",
        )
        .unwrap();
        fs::remove_file(base.path().join("expected_del.rs")).unwrap();
        fs::rename(
            base.path().join("expected_ren_old.rs"),
            base.path().join("expected_ren_new.rs"),
        )
        .unwrap();
        fs::write(base.path().join("other_mod.rs"), "fn d() { let y = 2; }\n").unwrap();
        fs::remove_file(base.path().join("other_del.rs")).unwrap();
        fs::write(base.path().join("brand_new.rs"), "fn f() {}\n").unwrap();

        let report = check_changes(&ctx, &mut store, "main").unwrap();
        assert_eq!(report.modified_expected, vec!["expected_mod.rs"]);
        assert_eq!(report.untouched_expected, vec!["expected_same.rs"]);
        assert_eq!(report.deleted_expected, vec!["expected_del.rs"]);
        assert_eq!(
            report.renamed_expected,
            vec![InferredRename {
                from: "expected_ren_old.rs".into(),
                to: "expected_ren_new.rs".into(),
                rename_inferred: true,
            }]
        );
        assert_eq!(report.unexpected_modified, vec!["other_mod.rs"]);
        assert_eq!(report.deleted_unexpected, vec!["other_del.rs"]);
        assert_eq!(report.untracked_created, vec!["brand_new.rs"]);
    }

    #[test]
    fn status_projects_intent_open_reviews_and_check_validity() {
        let base = tempdir().unwrap();
        fs::write(base.path().join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();

        let cp = create_checkpoint(&ctx, &mut store, "main", "add v()", &[]).unwrap();
        let rev = store
            .append_event(
                ctx.workspace_id(),
                "main",
                EventKind::ReviewAdded,
                &json!({
                    "file": "lib.rs",
                    "line": 1,
                    "evidence_type": "contract",
                    "evidence_ref": "README#1",
                    "reason": "Need doc comment"
                }),
            )
            .unwrap();
        store
            .append_event(
                ctx.workspace_id(),
                "main",
                EventKind::ChecksExecuted,
                &json!({
                    "result_kind": "PASS",
                    "functional_fingerprint": cp.functional_fingerprint
                }),
            )
            .unwrap();

        let status = project_status(&ctx, &store, "main").unwrap();
        assert_eq!(status.latest_intent.as_deref(), Some("add v()"));
        assert_eq!(status.latest_checkpoint_id, Some(cp.checkpoint_event_id));
        assert_eq!(status.open_reviews.len(), 1);
        assert_eq!(status.open_reviews[0].event_id, rev.id);
        assert!(
            status
                .latest_check
                .unwrap()
                .matches_current_functional_state
        );

        // Resolving the review removes it from open_reviews without mutating history
        store
            .append_event(
                ctx.workspace_id(),
                "main",
                EventKind::ReviewResolved,
                &json!({ "review_event_id": rev.id }),
            )
            .unwrap();
        let status_after = project_status(&ctx, &store, "main").unwrap();
        assert!(status_after.open_reviews.is_empty());
        assert_eq!(status_after.total_events, 4);
    }

    #[test]
    fn normalizes_dot_slash_expected_path_and_detects_modification() {
        let base = tempdir().unwrap();
        fs::create_dir_all(base.path().join("src")).unwrap();
        fs::write(base.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();

        create_checkpoint(
            &ctx,
            &mut store,
            "main",
            "normalize path",
            &[ExpectedFileInput {
                path: "./src/main.rs".into(),
                expected_role: "entry".into(),
            }],
        )
        .unwrap();

        fs::write(
            base.path().join("src/main.rs"),
            "fn main() { let x = 1; }\n",
        )
        .unwrap();
        let report = check_changes(&ctx, &mut store, "main").unwrap();
        assert_eq!(report.modified_expected, vec!["src/main.rs"]);
        assert!(report.untouched_expected.is_empty());
        assert!(report.unexpected_modified.is_empty());
    }

    #[test]
    fn rejects_missing_expected_file_on_checkpoint() {
        let base = tempdir().unwrap();
        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();

        let err = create_checkpoint(
            &ctx,
            &mut store,
            "main",
            "missing file",
            &[ExpectedFileInput {
                path: "src/missing.rs".into(),
                expected_role: "impl".into(),
            }],
        )
        .unwrap_err();
        assert!(matches!(err, OrchestratorError::InvalidInput(_)));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_during_snapshot_capture() {
        use std::os::unix::fs::symlink;

        let base = tempdir().unwrap();
        let outside = tempdir().unwrap();
        symlink(outside.path(), base.path().join("link")).unwrap();

        let ctx = WorkspaceContext::new(base.path(), &[base.path().to_path_buf()]).unwrap();
        let mut store = EventStore::open_in_memory().unwrap();

        let err = create_checkpoint(&ctx, &mut store, "main", "symlink check", &[]).unwrap_err();
        assert!(matches!(err, OrchestratorError::SymlinkRejected(_)));
    }
}

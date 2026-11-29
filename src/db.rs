use std::path::Path;

use chrono::Utc;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::OrchestratorError;

/// Append-only lifecycle event types persisted in SQLite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EventKind {
    CheckpointCreated,
    ChangesDetected,
    ReviewAdded,
    ReviewResolved,
    ChecksExecuted,
    ScopeAccepted,
    CommitCreated,
    PhaseAuthorized,
    WriteApplied,
}

impl EventKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CheckpointCreated => "CHECKPOINT_CREATED",
            Self::ChangesDetected => "CHANGES_DETECTED",
            Self::ReviewAdded => "REVIEW_ADDED",
            Self::ReviewResolved => "REVIEW_RESOLVED",
            Self::ChecksExecuted => "CHECKS_EXECUTED",
            Self::ScopeAccepted => "SCOPE_ACCEPTED",
            Self::CommitCreated => "COMMIT_CREATED",
            Self::PhaseAuthorized => "PHASE_AUTHORIZED",
            Self::WriteApplied => "WRITE_APPLIED",
        }
    }

    pub fn parse(s: &str) -> Result<Self, OrchestratorError> {
        match s {
            "CHECKPOINT_CREATED" => Ok(Self::CheckpointCreated),
            "CHANGES_DETECTED" => Ok(Self::ChangesDetected),
            "REVIEW_ADDED" => Ok(Self::ReviewAdded),
            "REVIEW_RESOLVED" => Ok(Self::ReviewResolved),
            "CHECKS_EXECUTED" => Ok(Self::ChecksExecuted),
            "SCOPE_ACCEPTED" => Ok(Self::ScopeAccepted),
            "COMMIT_CREATED" => Ok(Self::CommitCreated),
            "PHASE_AUTHORIZED" => Ok(Self::PhaseAuthorized),
            "WRITE_APPLIED" => Ok(Self::WriteApplied),
            _ => Err(OrchestratorError::InvalidInput(format!(
                "unknown event kind: {s}"
            ))),
        }
    }
}

/// Immutable event record stored in the append-only `events` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRecord {
    pub id: i64,
    pub workspace_id: String,
    pub branch: String,
    pub event_kind: EventKind,
    pub payload: Value,
    pub created_at: String,
}

/// Append-only SQLite store for orchestration audit events.
pub struct EventStore {
    conn: Connection,
}

impl EventStore {
    /// Opens a file-backed SQLite database in WAL mode and initializes the schema.
    pub fn open(path: &Path) -> Result<Self, OrchestratorError> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    /// Opens an in-memory SQLite database for testing.
    pub fn open_in_memory() -> Result<Self, OrchestratorError> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> Result<(), OrchestratorError> {
        self.conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                workspace_id TEXT NOT NULL,
                branch TEXT NOT NULL,
                event_kind TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_events_ws_branch
                ON events (workspace_id, branch, id);
            ",
        )?;
        Ok(())
    }

    /// Appends a new immutable event and returns the persisted record.
    pub fn append_event(
        &self,
        workspace_id: &str,
        branch: &str,
        event_kind: EventKind,
        payload: &Value,
    ) -> Result<EventRecord, OrchestratorError> {
        let payload_json = serde_json::to_string(payload)?;
        let created_at = Utc::now().to_rfc3339();

        self.conn.execute(
            "INSERT INTO events (workspace_id, branch, event_kind, payload_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                workspace_id,
                branch,
                event_kind.as_str(),
                payload_json,
                created_at
            ],
        )?;

        let id = self.conn.last_insert_rowid();
        Ok(EventRecord {
            id,
            workspace_id: workspace_id.to_string(),
            branch: branch.to_string(),
            event_kind,
            payload: payload.clone(),
            created_at,
        })
    }

    /// Appends a batch of immutable events atomically inside a single SQLite transaction.
    pub fn append_events_batch(
        &mut self,
        workspace_id: &str,
        branch: &str,
        items: &[(EventKind, Value)],
    ) -> Result<Vec<EventRecord>, OrchestratorError> {
        let tx = self.conn.transaction()?;
        let mut records = Vec::with_capacity(items.len());
        let created_at = Utc::now().to_rfc3339();

        for (event_kind, payload) in items {
            let payload_json = serde_json::to_string(payload)?;
            tx.execute(
                "INSERT INTO events (workspace_id, branch, event_kind, payload_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    workspace_id,
                    branch,
                    event_kind.as_str(),
                    payload_json,
                    created_at
                ],
            )?;
            let id = tx.last_insert_rowid();
            records.push(EventRecord {
                id,
                workspace_id: workspace_id.to_string(),
                branch: branch.to_string(),
                event_kind: *event_kind,
                payload: payload.clone(),
                created_at: created_at.clone(),
            });
        }

        tx.commit()?;
        Ok(records)
    }

    #[cfg(test)]
    pub(crate) fn force_read_only_for_test(&self) {
        self.conn
            .pragma_update(None, "query_only", "ON")
            .expect("enable query_only for test");
    }

    /// Lists all events for a workspace and branch in chronological append order.
    pub fn list_events(
        &self,
        workspace_id: &str,
        branch: &str,
    ) -> Result<Vec<EventRecord>, OrchestratorError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, workspace_id, branch, event_kind, payload_json, created_at
             FROM events
             WHERE workspace_id = ?1 AND branch = ?2
             ORDER BY id ASC",
        )?;

        let rows = stmt.query_map(params![workspace_id, branch], |row| {
            let id: i64 = row.get(0)?;
            let ws_id: String = row.get(1)?;
            let br: String = row.get(2)?;
            let kind_str: String = row.get(3)?;
            let payload_str: String = row.get(4)?;
            let created_at: String = row.get(5)?;
            Ok((id, ws_id, br, kind_str, payload_str, created_at))
        })?;

        let mut records = Vec::new();
        for row in rows {
            let (id, ws_id, br, kind_str, payload_str, created_at) = row?;
            records.push(EventRecord {
                id,
                workspace_id: ws_id,
                branch: br,
                event_kind: EventKind::parse(&kind_str)?,
                payload: serde_json::from_str(&payload_str)?,
                created_at,
            });
        }
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn appends_and_projects_events_in_order() {
        let store = EventStore::open_in_memory().unwrap();

        let e1 = store
            .append_event(
                "ws-1",
                "main",
                EventKind::CheckpointCreated,
                &json!({ "intent": "init core" }),
            )
            .unwrap();
        let e2 = store
            .append_event(
                "ws-1",
                "main",
                EventKind::ChecksExecuted,
                &json!({ "result_kind": "PASS" }),
            )
            .unwrap();
        store
            .append_event(
                "ws-1",
                "feat/other",
                EventKind::CommitCreated,
                &json!({ "hash": "abc123" }),
            )
            .unwrap();

        let main_events = store.list_events("ws-1", "main").unwrap();
        assert_eq!(main_events.len(), 2);
        assert_eq!(main_events[0].id, e1.id);
        assert_eq!(main_events[1].id, e2.id);
        assert_eq!(main_events[0].event_kind, EventKind::CheckpointCreated);
        assert_eq!(main_events[1].event_kind, EventKind::ChecksExecuted);
    }

    #[test]
    fn file_backed_store_persists_across_reopen() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("orchestrator.db");

        {
            let store = EventStore::open(&db_path).unwrap();
            store
                .append_event(
                    "ws-1",
                    "main",
                    EventKind::ReviewAdded,
                    &json!({ "file": "src/lib.rs", "line": 4 }),
                )
                .unwrap();
        }

        let reopened = EventStore::open(&db_path).unwrap();
        let events = reopened.list_events("ws-1", "main").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind, EventKind::ReviewAdded);
    }
}

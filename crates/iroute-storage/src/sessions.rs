use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;

use super::{Store, StoreError};

#[derive(Serialize)]
pub struct SessionRecord {
    pub id: String,
    pub created_at: String,
    pub updated_at: String,
    pub overrides: Value,
    pub runs: Vec<String>,
}

impl Store {
    pub fn create_session(&mut self, root: &str, id: &str) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS terminal_sessions (
                 id TEXT PRIMARY KEY, root TEXT NOT NULL, overrides_json TEXT NOT NULL DEFAULT '{}',
                 created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
                 updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
             );
             CREATE TABLE IF NOT EXISTS terminal_session_runs (
                 session_id TEXT NOT NULL REFERENCES terminal_sessions(id) ON DELETE CASCADE,
                 run_id TEXT NOT NULL REFERENCES runs(id),
                 PRIMARY KEY (session_id, run_id)
             );",
        )?;
        tx.execute(
            "INSERT INTO terminal_sessions (id, root) VALUES (?1, ?2)",
            params![id, root],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn sessions(
        &self,
        root: &str,
        id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionRecord>, StoreError> {
        let tx = self.0.unchecked_transaction()?;
        let exists = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'terminal_sessions')",
            [], |row| row.get::<_, bool>(0),
        )?;
        if !exists {
            return Ok(Vec::new());
        }
        let mut query = tx.prepare(
            "SELECT id, created_at, updated_at, overrides_json
             FROM terminal_sessions WHERE root = ?1 AND (?2 IS NULL OR id = ?2)
             ORDER BY updated_at DESC, rowid DESC LIMIT ?3",
        )?;
        let mut linked = tx.prepare(
            "SELECT run_id FROM terminal_session_runs WHERE session_id = ?1 ORDER BY rowid DESC",
        )?;
        let rows = query.query_map(params![root, id, limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut records = Vec::new();
        for row in rows {
            let (id, created_at, updated_at, overrides) = row?;
            let runs = linked
                .query_map([&id], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            records.push(SessionRecord {
                id,
                created_at,
                updated_at,
                overrides: serde_json::from_str(&overrides)?,
                runs,
            });
        }
        Ok(records)
    }

    pub fn update_session(
        &mut self,
        root: &str,
        id: &str,
        overrides: &impl Serialize,
    ) -> Result<(), StoreError> {
        let changed = self.0.execute(
            "UPDATE terminal_sessions SET overrides_json = ?3,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
             WHERE id = ?1 AND root = ?2",
            params![id, root, serde_json::to_string(overrides)?],
        )?;
        if changed != 1 {
            return Err(StoreError::InvalidTransition);
        }
        Ok(())
    }

    pub fn link_session_run(
        &mut self,
        root: &str,
        id: &str,
        run_id: &str,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO terminal_session_runs (session_id, run_id)
             SELECT s.id, r.id FROM terminal_sessions s
             JOIN projects p ON p.canonical_root = s.root
             JOIN plans ON plans.project_id = p.id JOIN runs r ON r.plan_id = plans.id
             WHERE s.id = ?1 AND s.root = ?2 AND r.id = ?3",
            params![id, root, run_id],
        )?;
        tx.execute(
            "UPDATE terminal_sessions SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
             WHERE id = ?1 AND root = ?2",
            params![id, root],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn delete_session(&mut self, root: &str, id: &str) -> Result<bool, StoreError> {
        Ok(self
            .0
            .query_row(
                "DELETE FROM terminal_sessions WHERE id = ?1 AND root = ?2 RETURNING id",
                params![id, root],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .is_some())
    }
}

use rusqlite::{OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Store, StoreError, event};

#[derive(Deserialize, Serialize)]
pub struct CacheAdmission {
    pub key: String,
    pub observed_ms: u64,
    pub expires_ms: u64,
}

pub struct CacheWrite<'a> {
    pub admission: &'a CacheAdmission,
    pub project_id: &'a str,
    pub now_ms: u64,
    pub expires_ms: u64,
    pub artifact_bytes: usize,
    pub max_bytes: i64,
}

#[derive(Serialize)]
pub struct CacheEntry {
    pub key: String,
    pub run_id: String,
    pub created_ms: u64,
    pub expires_ms: u64,
    pub artifact_bytes: u64,
}

pub struct CacheLookup {
    pub entry: CacheEntry,
    pub artifact_path: String,
    pub artifact_sha256: String,
    pub plan_id: String,
}

#[derive(Default, Serialize)]
pub struct CacheStats {
    pub entries: u64,
    pub active_entries: u64,
    pub artifact_bytes: u64,
}

#[derive(Clone, Copy)]
pub struct CachePrune {
    pub expires_through: Option<u64>,
    pub created_through: Option<u64>,
}

impl Store {
    fn has_cache(&self) -> Result<bool, StoreError> {
        Ok(self
            .0
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?
            >= 3)
    }

    pub fn cache_stats(
        &self,
        project: &str,
        now_ms: u64,
        expired_created_through: Option<u64>,
    ) -> Result<CacheStats, StoreError> {
        if !self.has_cache()? {
            return Ok(CacheStats::default());
        }
        Ok(self.0.query_row(
            "SELECT COUNT(*), COALESCE(SUM(artifact_bytes), 0),
                COUNT(CASE WHEN expires_ms > ?2 AND created_ms <= ?2 AND (?3 IS NULL OR created_ms > ?3) THEN 1 END)
             FROM cache_entries WHERE project_id = ?1",
            params![project, now_ms, expired_created_through],
            |row| Ok(CacheStats { entries: row.get(0)?, artifact_bytes: row.get(1)?, active_entries: row.get(2)? }),
        )?)
    }

    pub fn cache_entry(&self, project: &str, key: &str) -> Result<Option<CacheEntry>, StoreError> {
        if !self.has_cache()? {
            return Ok(None);
        }
        Ok(self.0.query_row(
            "SELECT cache_key, run_id, created_ms, expires_ms, artifact_bytes FROM cache_entries WHERE project_id = ?1 AND cache_key = ?2",
            params![project, key], entry_from_row,
        ).optional()?)
    }

    pub fn cache_lookup(
        &self,
        project: &str,
        key: &str,
        now_ms: u64,
    ) -> Result<Option<CacheLookup>, StoreError> {
        Ok(self.0.query_row(
            "SELECT c.cache_key, c.run_id, c.created_ms, c.expires_ms, c.artifact_bytes, a.path, a.sha256, p.id
             FROM cache_entries c
             JOIN runs r ON r.id = c.run_id AND r.status = 'completed'
             JOIN plans p ON p.id = r.plan_id AND p.project_id = c.project_id
             JOIN artifacts a ON a.run_id = r.id AND a.task_id = 'report' AND a.media_type = 'application/json'
             WHERE c.project_id = ?1 AND c.cache_key = ?2 AND c.created_ms <= ?3 AND c.expires_ms > ?3",
            params![project, key, now_ms],
            |row| Ok(CacheLookup { entry: entry_from_row(row)?, artifact_path: row.get(5)?, artifact_sha256: row.get(6)?, plan_id: row.get(7)? }),
        ).optional()?)
    }

    pub fn cache_prune(
        &self,
        project: &str,
        scope: CachePrune,
        dry_run: bool,
    ) -> Result<u64, StoreError> {
        if !self.has_cache()? {
            return Ok(0);
        }
        const FILTER: &str = "WHERE project_id = ?1 AND (expires_ms <= ?2 OR created_ms <= ?3)";
        let args = params![project, scope.expires_through, scope.created_through];
        if dry_run {
            Ok(self.0.query_row(
                &format!("SELECT COUNT(*) FROM cache_entries {FILTER}"),
                args,
                |row| row.get(0),
            )?)
        } else {
            Ok(self
                .0
                .execute(&format!("DELETE FROM cache_entries {FILTER}"), args)?
                as u64)
        }
    }
}

fn entry_from_row(row: &Row<'_>) -> rusqlite::Result<CacheEntry> {
    Ok(CacheEntry {
        key: row.get(0)?,
        run_id: row.get(1)?,
        created_ms: row.get(2)?,
        expires_ms: row.get(3)?,
        artifact_bytes: row.get(4)?,
    })
}

pub(super) fn admit(
    tx: &Transaction<'_>,
    run_id: &str,
    record: CacheWrite<'_>,
) -> Result<(), StoreError> {
    let bytes = record.artifact_bytes as i64;
    if bytes > record.max_bytes
        || record.expires_ms <= record.now_ms
        || record.admission.observed_ms > record.now_ms
    {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM cache_entries WHERE project_id = ?1 AND expires_ms <= ?2",
        params![record.project_id, record.now_ms],
    )?;
    let admitted = tx.execute(
        "INSERT INTO cache_entries (project_id, cache_key, run_id, created_ms, expires_ms, artifact_bytes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (project_id, cache_key) DO UPDATE SET run_id = excluded.run_id,
            created_ms = excluded.created_ms, expires_ms = excluded.expires_ms, artifact_bytes = excluded.artifact_bytes
         WHERE cache_entries.created_ms <= excluded.created_ms",
        params![record.project_id, record.admission.key, run_id, record.admission.observed_ms, record.expires_ms, bytes],
    )?;
    tx.execute(
        "DELETE FROM cache_entries WHERE project_id = ?1 AND cache_key IN (
            SELECT cache_key FROM (
                SELECT cache_key, SUM(artifact_bytes) OVER (ORDER BY created_ms DESC, cache_key DESC) AS retained
                FROM cache_entries WHERE project_id = ?1
            ) WHERE retained > ?2
        )",
        params![record.project_id, record.max_bytes],
    )?;
    if admitted != 0 {
        event(
            tx,
            run_id,
            None,
            "cache.admitted",
            json!({"key": record.admission.key, "expires_ms": record.expires_ms}),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn capacity_and_expiry_trim_references_without_touching_runs() {
        let connection = Connection::open_in_memory().unwrap();
        for migration in [
            include_str!("schema.sql"),
            include_str!("recovery.sql"),
            include_str!("cache.sql"),
        ] {
            connection.execute_batch(migration).unwrap();
        }
        connection.execute_batch(
            "INSERT INTO projects (id, canonical_root) VALUES ('project','/workspace');
             INSERT INTO plans (id, project_id, source_digest, plan_json) VALUES ('plan','project','digest','{}');
             INSERT INTO runs (id, plan_id, limits_json, status) VALUES
               ('old','plan','{}','completed'), ('fresh','plan','{}','completed'), ('oversize','plan','{}','completed');"
        ).unwrap();
        let mut store = Store(connection);
        for (key, observed_ms, bytes) in
            [("old", 100, 60), ("fresh", 200, 60), ("oversize", 250, 150)]
        {
            let tx = store.0.transaction().unwrap();
            let admission = CacheAdmission {
                key: key.into(),
                observed_ms,
                expires_ms: 300,
            };
            admit(
                &tx,
                key,
                CacheWrite {
                    admission: &admission,
                    project_id: "project",
                    now_ms: observed_ms,
                    expires_ms: admission.expires_ms,
                    artifact_bytes: bytes,
                    max_bytes: 100,
                },
            )
            .unwrap();
            tx.commit().unwrap();
        }
        assert!(store.cache_entry("project", "old").unwrap().is_none());
        assert!(store.cache_entry("project", "oversize").unwrap().is_none());
        assert_eq!(
            store
                .cache_stats("project", 299, None)
                .unwrap()
                .active_entries,
            1
        );
        assert_eq!(
            store
                .cache_stats("project", 300, None)
                .unwrap()
                .active_entries,
            0
        );
        let scope = CachePrune {
            expires_through: Some(300),
            created_through: None,
        };
        assert_eq!(store.cache_prune("project", scope, true).unwrap(), 1);
        assert_eq!(store.cache_prune("project", scope, false).unwrap(), 1);
        let runs: u64 = store
            .0
            .query_row("SELECT count(*) FROM runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(runs, 3);
    }
}

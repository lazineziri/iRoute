mod cache;
#[cfg(feature = "coding")]
mod coding_batch;
mod history;
mod patch;
mod recovery;
#[cfg(feature = "coding")]
mod repository_index;
mod sessions;

#[cfg(feature = "coding")]
pub use coding_batch::CodingBatchRecord;
pub use history::{
    CommittedReport, HistoryCounts, ProjectHistory, ReportReference, RunHistory, RunTasks,
};
pub use recovery::{
    ChatGptPreview, CompletedRun, RecoverySpec, ReportCheckpoint, RunCandidate, RunSnapshot,
    StepIntent,
};
#[cfg(feature = "coding")]
pub use repository_index::{
    IndexChanges, IndexFile, IndexFileKind, IndexMetadata, RepositoryIndex,
};
pub use sessions::SessionRecord;

use std::{fs::OpenOptions, io, path::Path, time::Duration};

use iroute_core::{
    Budget,
    report::{
        DRAFT_TASK, ModelExecutor, PATCH_TASK, REPORT_TASK, REVIEW_TASK, TaskPlan, TaskResult,
        Usage,
    },
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde_json::{Value, json};

const SCHEMA_VERSION: u32 = 4;

pub struct Store(Connection);

#[derive(Debug)]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    Io(io::Error),
    UnsupportedSchema,
    InvalidTransition,
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

pub struct StoredArtifact<'a> {
    pub path: &'a str,
    pub sha256: &'a str,
    pub media_type: &'a str,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(StoreError::Io(error)),
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let mut connection = Connection::open_with_flags(path, flags)?;
        connection.busy_timeout(Duration::from_secs(3))?;
        connection.pragma_update(None, "foreign_keys", true)?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;

        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = tx.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchema);
        }
        if version == 0 {
            tx.execute_batch(include_str!("schema.sql"))?;
        }
        if version < 2 {
            tx.execute_batch(include_str!("recovery.sql"))?;
        }
        if version < 3 {
            tx.execute_batch(include_str!("cache.sql"))?;
        }
        tx.commit()?;
        Ok(Self(connection))
    }

    pub fn open_read_only(path: &Path) -> Result<Self, StoreError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let connection = Connection::open_with_flags(path, flags)?;
        connection.busy_timeout(Duration::from_secs(3))?;
        if connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?
            > SCHEMA_VERSION
        {
            return Err(StoreError::UnsupportedSchema);
        }
        Ok(Self(connection))
    }

    pub fn save_plan(&mut self, plan: &TaskPlan, root: &str) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        insert_plan(&tx, plan, root)?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(feature = "coding")]
    pub fn save_coding_plan(
        &mut self,
        id: &str,
        project_id: &str,
        root: &str,
        checksum: &str,
        payload: &str,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        insert_plan_record(&tx, id, project_id, root, checksum, payload)?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(feature = "coding")]
    pub fn coding_plan(
        &self,
        project_id: &str,
        plan_id: Option<&str>,
        target: Option<&str>,
    ) -> Result<Option<(String, String, String)>, StoreError> {
        Ok(self
            .0
            .query_row(
                "SELECT id, source_digest, plan_json FROM plans
             WHERE project_id = ?1 AND (?2 IS NULL OR id = ?2)
               AND json_extract(plan_json, '$.kind') = 'coding_plan'
               AND (?3 IS NULL OR json_extract(plan_json, '$.task.target.path') = ?3)
             ORDER BY rowid DESC LIMIT 1",
                params![project_id, plan_id, target],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?)
    }

    pub fn load_patch_plan(
        path: &Path,
        project_id: &str,
        plan_id: Option<&str>,
    ) -> Result<Option<TaskPlan>, StoreError> {
        let store = Self::open_read_only(path)?;
        let row: Option<(String, String, String)> = store
            .0
            .query_row(
                "SELECT id, source_digest, plan_json FROM plans
             WHERE project_id = ?1 AND (?2 IS NULL OR id = ?2)
               AND json_type(plan_json, '$.patch') = 'object'
               AND json_extract(plan_json, '$.patch.coding_verification') IS NULL
             ORDER BY rowid DESC LIMIT 1",
                params![project_id, plan_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((id, source_digest, stored)) = row else {
            return Ok(None);
        };
        let plan: TaskPlan = serde_json::from_str(&stored)?;
        if plan.schema_version != 1
            || plan.id != id
            || plan.project_id != project_id
            || plan.source_digest != source_digest
        {
            return Err(StoreError::InvalidTransition);
        }
        Ok(Some(plan))
    }

    pub fn begin_run(
        &mut self,
        run_id: &str,
        plan: &TaskPlan,
        root: &str,
        budget: &Budget,
        recovery: &RecoverySpec,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        insert_plan(&tx, plan, root)?;
        insert_run(&tx, run_id, plan, budget, recovery)?;
        event(
            &tx,
            run_id,
            None,
            "plan.created",
            json!({ "plan_id": plan.id }),
        )?;
        event(&tx, run_id, Some(DRAFT_TASK), "task.ready", json!({}))?;
        tx.commit()?;
        Ok(())
    }

    pub fn start_model(
        &mut self,
        run_id: &str,
        executor: &ModelExecutor,
        action_digest: &str,
        routing: &Value,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        transition_task(&tx, run_id, DRAFT_TASK, "pending", "running")?;
        recovery::model_intent(&tx, run_id, action_digest)?;
        event(
            &tx,
            run_id,
            Some(DRAFT_TASK),
            "model.started",
            json!({ "provider": executor.provider, "model": executor.model, "slot": executor.slot, "routing": routing }),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_model_usage(
        &mut self,
        run_id: &str,
        executor: &ModelExecutor,
        usage: &Usage,
        review: bool,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        event(
            &tx,
            run_id,
            Some(if review { REVIEW_TASK } else { DRAFT_TASK }),
            "model.completed",
            json!({ "provider": executor.provider, "model": executor.model, "usage": usage }),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn complete_run(
        &mut self,
        result: &TaskResult,
        artifact: StoredArtifact<'_>,
        cache: Option<CacheWrite<'_>>,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        let run_id = &result.run_id;
        transition_task(&tx, run_id, REPORT_TASK, "pending", "completed")?;
        if result.task_id == PATCH_TASK {
            let verified: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks t JOIN step_intents s
                 ON s.run_id = t.run_id AND s.task_id = t.id
                 WHERE t.run_id = ?1 AND t.id = ?2 AND t.status = 'completed' AND s.state = 'applied')",
                params![run_id, PATCH_TASK],
                |row| row.get(0),
            )?;
            if !verified {
                return Err(StoreError::InvalidTransition);
            }
        } else {
            let removed =
                tx.execute("DELETE FROM report_checkpoints WHERE run_id = ?1", [run_id])?;
            if removed != 1 {
                return Err(StoreError::InvalidTransition);
            }
        }
        tx.execute(
            "INSERT INTO artifacts (run_id, task_id, path, sha256, media_type)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                run_id,
                REPORT_TASK,
                artifact.path,
                artifact.sha256,
                artifact.media_type
            ],
        )?;
        let changed = tx.execute(
            "UPDATE runs SET status = 'completed', result_json = ?2,
             finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = ?1 AND status = 'running'",
            params![run_id, serde_json::to_string(result)?],
        )?;
        if changed != 1 {
            return Err(StoreError::InvalidTransition);
        }
        event(
            &tx,
            run_id,
            None,
            "run.completed",
            json!({ "artifact_sha256": artifact.sha256 }),
        )?;
        if let Some(cache) = cache {
            cache::admit(&tx, run_id, cache)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn fail_run(&mut self, run_id: &str, code: &str) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        let changed = tx.execute(
            "UPDATE runs SET status = 'failed', error_code = ?2,
             finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = ?1 AND status = 'running'",
            params![run_id, code],
        )?;
        if changed != 1 {
            return Err(StoreError::InvalidTransition);
        }
        transition_task(&tx, run_id, REPORT_TASK, "pending", "blocked")?;
        let changed = tx.execute(
            "UPDATE tasks SET status = 'failed'
             WHERE run_id = ?1 AND id = ?2 AND status IN ('pending', 'running')",
            params![run_id, DRAFT_TASK],
        )?;
        if changed != 1 {
            return Err(StoreError::InvalidTransition);
        }
        event(
            &tx,
            run_id,
            Some(DRAFT_TASK),
            "task.failed",
            json!({ "error": code }),
        )?;
        event(&tx, run_id, None, "run.failed", json!({ "error": code }))?;
        tx.commit()?;
        Ok(())
    }
}

fn insert_run(
    tx: &Transaction<'_>,
    run_id: &str,
    plan: &TaskPlan,
    budget: &Budget,
    recovery: &RecoverySpec,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO runs (id, plan_id, status, limits_json) VALUES (?1, ?2, 'running', ?3)",
        params![run_id, plan.id, serde_json::to_string(budget)?],
    )?;
    tx.execute(
        "INSERT INTO run_recovery (run_id, request_json) VALUES (?1, ?2)",
        params![run_id, serde_json::to_string(recovery)?],
    )?;
    for task in &plan.tasks {
        tx.execute(
            "INSERT INTO tasks (run_id, id, kind, status, dependencies_json)
             VALUES (?1, ?2, ?3, 'pending', ?4)",
            params![
                run_id,
                task.id,
                task.kind,
                serde_json::to_string(&task.dependencies)?
            ],
        )?;
    }
    event(tx, run_id, None, "run.created", json!({}))
}

fn insert_plan(tx: &Transaction<'_>, plan: &TaskPlan, root: &str) -> Result<(), StoreError> {
    insert_plan_record(
        tx,
        &plan.id,
        &plan.project_id,
        root,
        &plan.source_digest,
        &serde_json::to_string(plan)?,
    )
}

fn insert_plan_record(
    tx: &Transaction<'_>,
    id: &str,
    project_id: &str,
    root: &str,
    source_digest: &str,
    payload: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO projects (id, canonical_root) VALUES (?1, ?2) ON CONFLICT(id) DO NOTHING",
        params![project_id, root],
    )?;
    tx.execute(
        "INSERT INTO plans (id, project_id, source_digest, plan_json) VALUES (?1, ?2, ?3, ?4)",
        params![id, project_id, source_digest, payload],
    )?;
    Ok(())
}

fn transition_task(
    tx: &Transaction<'_>,
    run_id: &str,
    task_id: &str,
    old: &str,
    new: &str,
) -> Result<(), StoreError> {
    let changed = tx.execute(
        "UPDATE tasks SET status = ?4 WHERE run_id = ?1 AND id = ?2 AND status = ?3",
        params![run_id, task_id, old, new],
    )?;
    if changed != 1 {
        return Err(StoreError::InvalidTransition);
    }
    Ok(())
}

fn event(
    tx: &Transaction<'_>,
    run_id: &str,
    task_id: Option<&str>,
    event_type: &str,
    payload: Value,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO journal_events (run_id, task_id, trace_id, event_type, payload_json)
         VALUES (?1, ?2, ?1, ?3, ?4)",
        params![
            run_id,
            task_id,
            event_type,
            serde_json::to_string(&payload)?
        ],
    )?;
    Ok(())
}
pub use cache::{CacheAdmission, CacheEntry, CacheLookup, CachePrune, CacheStats, CacheWrite};

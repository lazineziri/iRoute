use iroute_core::{
    Budget,
    report::{
        CARGO_TEST_STEP, DRAFT_TASK, ModelExecutor, ModelReview, REPORT_TASK, REVIEW_TASK,
        TaskPlan, TaskResult,
    },
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{CacheAdmission, Store, StoreError, event, transition_task};

#[derive(Deserialize, Serialize)]
pub struct RecoverySpec {
    pub route_digest: String,
    pub reporting_digest: String,
    pub export_path: Option<String>,
    pub started_at_ms: u64,
    #[serde(default)]
    pub remote_allowed: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reuse: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chatgpt_preview: Option<ChatGptPreview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_batches: Option<usize>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChatGptPreview {
    pub account: String,
    pub model: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !value
}

pub struct RunSnapshot {
    pub status: String,
    pub canonical_root: String,
    pub plan: TaskPlan,
    pub budget: Budget,
    pub recovery: Option<RecoverySpec>,
    pub completed: Option<CompletedRun>,
}

#[derive(Serialize)]
pub struct RunCandidate {
    pub run_id: String,
    pub goal: String,
    pub started_at: String,
}

pub(super) fn unfinished_runs(
    connection: &Connection,
    project_id: &str,
    root: &str,
) -> Result<Vec<RunCandidate>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT r.id, json_extract(pl.plan_json, '$.goal'), r.created_at
         FROM runs r
         JOIN plans pl ON pl.id = r.plan_id
         JOIN projects p ON p.id = pl.project_id
         WHERE r.status = 'running' AND p.id = ?1 AND p.canonical_root = ?2
         ORDER BY r.created_at DESC, r.rowid DESC",
    )?;
    let rows = statement.query_map(params![project_id, root], |row| {
        Ok(RunCandidate {
            run_id: row.get(0)?,
            goal: row.get(1)?,
            started_at: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub struct CompletedRun {
    pub result: TaskResult,
    pub artifact_path: String,
    pub sha256: String,
    pub media_type: String,
}

pub struct ReportCheckpoint {
    pub draft_json: String,
    pub result: TaskResult,
    pub sha256: String,
    pub cache_admission: Option<CacheAdmission>,
}

pub struct StepIntent {
    pub action_digest: String,
    pub state: String,
    pub result_digest: Option<String>,
}

impl Store {
    pub fn start_cargo_test(&mut self, run_id: &str, action: &str) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        transition_task(&tx, run_id, DRAFT_TASK, "pending", "running")?;
        tx.execute(
            "INSERT INTO step_intents (run_id, step_id, task_id, action_digest, approval, state)
             VALUES (?1, ?2, ?3, ?4, 'interactive', 'pending')",
            params![run_id, CARGO_TEST_STEP, DRAFT_TASK, action],
        )?;
        event(
            &tx,
            run_id,
            Some(DRAFT_TASK),
            "step.intent",
            json!({"step_id": CARGO_TEST_STEP}),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn checkpoint_cargo_test(
        &mut self,
        checkpoint: &ReportCheckpoint,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        let run_id = &checkpoint.result.run_id;
        finish_step(&tx, run_id, CARGO_TEST_STEP, DRAFT_TASK, &checkpoint.sha256)?;
        transition_task(&tx, run_id, DRAFT_TASK, "running", "completed")?;
        insert_checkpoint(&tx, checkpoint)?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_cargo_exit(
        &mut self,
        run_id: &str,
        captured: serde_json::Value,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        event(&tx, run_id, Some(DRAFT_TASK), "sandbox.exited", captured)?;
        tx.commit()?;
        Ok(())
    }

    pub fn load_review(&self, run_id: &str) -> Result<Option<ModelReview>, StoreError> {
        let stored: Option<String> = self.0.query_row(
            "SELECT payload_json FROM journal_events WHERE run_id = ?1 AND event_type = 'review.completed'",
            [run_id], |row| row.get(0),
        ).optional()?;
        Ok(stored.as_deref().map(serde_json::from_str).transpose()?)
    }

    pub fn start_review(
        &mut self,
        run_id: &str,
        executor: &ModelExecutor,
        action: &str,
        routing: &serde_json::Value,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        transition_task(&tx, run_id, REVIEW_TASK, "pending", "running")?;
        tx.execute(
            "INSERT INTO step_intents (run_id, step_id, task_id, action_digest, approval, state)
             VALUES (?1, 'review-model', ?2, ?3, 'explicit_review', 'pending')",
            params![run_id, REVIEW_TASK, action],
        )?;
        event(
            &tx,
            run_id,
            Some(REVIEW_TASK),
            "step.intent",
            json!({"step_id": "review-model"}),
        )?;
        event(
            &tx,
            run_id,
            Some(REVIEW_TASK),
            "model.started",
            json!({"provider": executor.provider, "model": executor.model, "slot": executor.slot, "routing": routing}),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn complete_review(
        &mut self,
        run_id: &str,
        review: &ModelReview,
        digest: &str,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        finish_step(&tx, run_id, "review-model", REVIEW_TASK, digest)?;
        transition_task(
            &tx,
            run_id,
            REVIEW_TASK,
            "running",
            if review.accepted {
                "completed"
            } else {
                "failed"
            },
        )?;
        event(
            &tx,
            run_id,
            Some(REVIEW_TASK),
            "review.completed",
            json!(review),
        )?;
        if !review.accepted {
            transition_task(&tx, run_id, REPORT_TASK, "pending", "blocked")?;
            tx.execute("UPDATE runs SET status = 'failed', error_code = 'review_rejected',
                        finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1 AND status = 'running'", [run_id])?;
            event(
                &tx,
                run_id,
                None,
                "run.failed",
                json!({"error": "review_rejected"}),
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn unfinished_runs(
        &self,
        project_id: &str,
        root: &str,
    ) -> Result<Vec<RunCandidate>, StoreError> {
        unfinished_runs(&self.0, project_id, root)
    }

    pub fn load_run(&self, run_id: &str) -> Result<Option<RunSnapshot>, StoreError> {
        let mut statement = self.0.prepare(
            "SELECT r.status, p.canonical_root, pl.plan_json, r.limits_json, rec.request_json,
                    r.result_json, a.path, a.sha256, a.media_type
             FROM runs r
             JOIN plans pl ON pl.id = r.plan_id
             JOIN projects p ON p.id = pl.project_id
             LEFT JOIN run_recovery rec ON rec.run_id = r.id
             LEFT JOIN artifacts a ON a.run_id = r.id AND a.task_id = 'report'
             WHERE r.id = ?1",
        )?;
        let mut rows = statement.query([run_id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let status: String = row.get(0)?;
        let completed = if status == "completed" {
            let result_json: String = row.get(5)?;
            Some(CompletedRun {
                result: serde_json::from_str(&result_json)?,
                artifact_path: row.get(6)?,
                sha256: row.get(7)?,
                media_type: row.get(8)?,
            })
        } else {
            None
        };
        let plan_json: String = row.get(2)?;
        let limits_json: String = row.get(3)?;
        let recovery_json: Option<String> = row.get(4)?;
        Ok(Some(RunSnapshot {
            status,
            canonical_root: row.get(1)?,
            plan: serde_json::from_str(&plan_json)?,
            budget: serde_json::from_str(&limits_json)?,
            recovery: recovery_json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
            completed,
        }))
    }

    pub fn step(&self, run_id: &str, step_id: &str) -> Result<Option<StepIntent>, StoreError> {
        Ok(self
            .0
            .query_row(
                "SELECT action_digest, state, result_digest FROM step_intents WHERE run_id = ?1 AND step_id = ?2",
                params![run_id, step_id],
                |row| {
                    Ok(StepIntent {
                        action_digest: row.get(0)?,
                        state: row.get(1)?,
                        result_digest: row.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn start_review_part(
        &mut self,
        run_id: &str,
        index: usize,
        step: &str,
        executor: &ModelExecutor,
        action: &str,
        routing: &serde_json::Value,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        if index == 0 {
            transition_task(&tx, run_id, DRAFT_TASK, "pending", "running")?;
        }
        start_model_step(&tx, run_id, step, action)?;
        event(
            &tx,
            run_id,
            Some(DRAFT_TASK),
            "model.started",
            json!({
                "step_id": step, "provider": executor.provider, "model": executor.model,
                "slot": executor.slot, "routing": routing,
            }),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn checkpoint_review_part<T: Serialize>(
        &mut self,
        run_id: &str,
        step: &str,
        part: &T,
        checksum: &str,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        finish_step(&tx, run_id, step, DRAFT_TASK, checksum)?;
        event(
            &tx,
            run_id,
            Some(DRAFT_TASK),
            "review.part_verified",
            json!({"step_id": step, "part": part}),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn review_part<T: serde::de::DeserializeOwned>(
        &self,
        run_id: &str,
        step: &str,
    ) -> Result<Option<T>, StoreError> {
        let part: Option<String> = self
            .0
            .query_row(
                "SELECT json_extract(payload_json, '$.part') FROM journal_events
            WHERE run_id = ?1 AND event_type = 'review.part_verified'
            AND json_extract(payload_json, '$.step_id') = ?2",
                params![run_id, step],
                |row| row.get(0),
            )
            .optional()?;
        Ok(part.as_deref().map(serde_json::from_str).transpose()?)
    }

    pub fn checkpoint_combined_review(
        &mut self,
        checkpoint: &ReportCheckpoint,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        transition_task(
            &tx,
            &checkpoint.result.run_id,
            DRAFT_TASK,
            "running",
            "completed",
        )?;
        insert_checkpoint(&tx, checkpoint)?;
        tx.commit()?;
        Ok(())
    }

    pub fn mark_uncertain(&mut self, run_id: &str, step_id: &str) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        let changed = tx.execute(
            "UPDATE step_intents SET state = 'uncertain'
             WHERE run_id = ?1 AND step_id = ?2 AND state = 'pending'",
            params![run_id, step_id],
        )?;
        if changed != 0 {
            event(
                &tx,
                run_id,
                None,
                "step.uncertain",
                json!({"step_id": step_id}),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn checkpoint_report(&mut self, checkpoint: &ReportCheckpoint) -> Result<(), StoreError> {
        let result = &checkpoint.result;
        let run_id = &result.run_id;
        let tx = self.0.transaction()?;
        if let Some(hit) = &result.cache {
            transition_task(&tx, run_id, DRAFT_TASK, "pending", "completed")?;
            event(&tx, run_id, Some(DRAFT_TASK), "cache.hit", json!(hit))?;
        } else if result.executor.kind == "tool" {
            transition_task(&tx, run_id, DRAFT_TASK, "pending", "completed")?;
            event(
                &tx,
                run_id,
                Some(DRAFT_TASK),
                "tool.completed",
                json!({"tool": "source-summary"}),
            )?;
        } else {
            finish_step(&tx, run_id, "model", DRAFT_TASK, &checkpoint.sha256)?;
            transition_task(&tx, run_id, DRAFT_TASK, "running", "completed")?;
        }
        insert_checkpoint(&tx, checkpoint)?;
        tx.commit()?;
        Ok(())
    }

    pub fn load_checkpoint(&self, run_id: &str) -> Result<Option<ReportCheckpoint>, StoreError> {
        let row = self.0.query_row(
            "SELECT draft_json, result_json, report_sha256, cache_admission_json FROM report_checkpoints WHERE run_id = ?1",
            [run_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?)),
        ).optional()?;
        row.map(|(draft_json, result_json, sha256, cache)| {
            Ok(ReportCheckpoint {
                draft_json,
                result: serde_json::from_str(&result_json)?,
                sha256,
                cache_admission: cache.as_deref().map(serde_json::from_str).transpose()?,
            })
        })
        .transpose()
    }

    pub fn begin_output(
        &mut self,
        run_id: &str,
        step_id: &str,
        path: &str,
        sha256: &str,
        action_digest: &str,
        approval: &str,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO step_intents
                (run_id, step_id, task_id, action_digest, approval, before_digest,
                 expected_path, expected_digest, state)
             VALUES (?1, ?2, ?3, ?4, ?5, 'absent', ?6, ?7, 'pending')",
            params![
                run_id,
                step_id,
                REPORT_TASK,
                action_digest,
                approval,
                path,
                sha256
            ],
        )?;
        event(
            &tx,
            run_id,
            Some(REPORT_TASK),
            "step.intent",
            json!({"step_id": step_id}),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn finish_output(
        &mut self,
        run_id: &str,
        step_id: &str,
        sha256: &str,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        finish_step(&tx, run_id, step_id, REPORT_TASK, sha256)?;
        tx.commit()?;
        Ok(())
    }
}

fn insert_checkpoint(
    tx: &Transaction<'_>,
    checkpoint: &ReportCheckpoint,
) -> Result<(), StoreError> {
    let result = &checkpoint.result;
    tx.execute(
        "INSERT INTO report_checkpoints (run_id, draft_json, result_json, report_sha256, cache_admission_json)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            result.run_id,
            checkpoint.draft_json,
            serde_json::to_string(result)?,
            checkpoint.sha256,
            checkpoint.cache_admission.as_ref().map(serde_json::to_string).transpose()?,
        ],
    )?;
    event(
        tx,
        &result.run_id,
        Some(DRAFT_TASK),
        "task.verification_passed",
        json!(result.verification),
    )
}

pub(super) fn model_intent(
    tx: &Transaction<'_>,
    run_id: &str,
    action_digest: &str,
) -> Result<(), StoreError> {
    start_model_step(tx, run_id, "model", action_digest)
}

fn start_model_step(
    tx: &Transaction<'_>,
    run_id: &str,
    step: &str,
    action_digest: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO step_intents (run_id, step_id, task_id, action_digest, approval, state)
         VALUES (?1, ?2, ?3, ?4, 'explicit_run', 'pending')",
        params![run_id, step, DRAFT_TASK, action_digest],
    )?;
    event(
        tx,
        run_id,
        Some(DRAFT_TASK),
        "step.intent",
        json!({"step_id": step}),
    )
}

pub(super) fn finish_step(
    tx: &Transaction<'_>,
    run_id: &str,
    step_id: &str,
    task_id: &str,
    sha256: &str,
) -> Result<(), StoreError> {
    let changed = tx.execute(
        "UPDATE step_intents SET state = 'applied', result_digest = ?3
         WHERE run_id = ?1 AND step_id = ?2 AND state = 'pending'
           AND (expected_digest IS NULL OR expected_digest = ?3)",
        params![run_id, step_id, sha256],
    )?;
    if changed != 1 {
        return Err(StoreError::InvalidTransition);
    }
    event(
        tx,
        run_id,
        Some(task_id),
        "step.result",
        json!({"step_id": step_id, "sha256": sha256}),
    )
}
